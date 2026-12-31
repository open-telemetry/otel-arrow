// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Render and deploy one isolated YAML pipeline, then submit acknowledged OTLP logs.

use crate::{
    fixture_session::{self, Observer},
    fixtures::rendered,
    pipeline_node::otlp_payload,
};
use anyhow::{Result, ensure};
use otel_arrow_dfe_admin_api::{
    operations::OperationOptions,
    pipelines::{ProbeStatus, ShutdownOutcome},
};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceResponse;
use otel_arrow_dfe_validation::deployment::{Engine, EngineSession, wait_for};
use prost::Message;
use serde_json::{Value, json};
use std::{
    fs,
    net::{SocketAddr, TcpListener},
};

/// Protocol violations are distinct from connection or decoding errors.
#[derive(Debug)]
pub(crate) struct InputViolation(pub &'static str);

impl std::fmt::Display for InputViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InputViolation {}

/// One isolated deployment with reserved listeners, a private data directory
/// and an ingress client that cannot retry or follow redirects.
pub struct Pipeline {
    pub session: EngineSession,
    name: &'static str,
    input: SocketAddr,
    second: Option<SocketAddr>,
    _input: fixture_session::ReservedPort,
    sender: reqwest::Client,
    dir: tempfile::TempDir,
    observer: Option<Observer>,
}

/// Own the process and its files for the whole scenario. Workloads borrow
/// the pipeline, so early returns cannot bypass engine shutdown.
pub struct Deployment<'a> {
    engine: &'a Engine,
    pipeline: Option<Pipeline>,
}

impl<'a> Deployment<'a> {
    pub(super) fn new(engine: &'a Engine) -> Self {
        Self {
            engine,
            pipeline: None,
        }
    }

    pub(super) async fn finish(self, result: Result<String>) -> Result<String> {
        match self.pipeline {
            Some(pipeline) => pipeline.session.finish_with(result).await,
            None => result,
        }
    }

    /// Deploy the selected pipeline by itself on one core.
    pub async fn start(
        &mut self,
        name: &'static str,
        template: &Value,
        services: Value,
    ) -> Result<&Pipeline> {
        self.deploy(name, template, services, None).await
    }

    /// The unrelated observer must deliver before the workload and again after shutdown.
    pub async fn start_observed(
        &mut self,
        name: &'static str,
        template: &Value,
        services: Value,
    ) -> Result<&Pipeline> {
        let observer = TcpListener::bind(("127.0.0.1", 0))?;
        self.deploy(name, template, services, Some(observer)).await
    }

    /// Reserve all engine-owned sockets together until just before spawning the child.
    async fn deploy(
        &mut self,
        name: &'static str,
        template: &Value,
        services: Value,
        observer: Option<TcpListener>,
    ) -> Result<&Pipeline> {
        ensure!(self.pipeline.is_none(), "scenario already has a pipeline");
        let dir = tempfile::tempdir()?;
        let admin = TcpListener::bind(("127.0.0.1", 0))?;
        let mut input = fixture_session::ReservedPort::receiver()?;
        let second = template["nodes"]
            .get("second")
            .map(|_| TcpListener::bind(("127.0.0.1", 0)))
            .transpose()?;
        let second_address = second.as_ref().map(TcpListener::local_addr).transpose()?;
        let otap = template["nodes"]
            .get("reader")
            .map(|_| TcpListener::bind(("127.0.0.1", 0)))
            .transpose()?;
        let otap_address = otap.as_ref().map(TcpListener::local_addr).transpose()?;
        let admin_address = admin.local_addr()?;
        let input_address = SocketAddr::from(([127, 0, 0, 1], input.port));
        let pipeline = rendered(
            template,
            minijinja::context!(
                dir => dir.path(),
                input_address => input_address.to_string(),
                otap_address => otap_address.map(|a| a.to_string()),
                second_address => second_address.map(|a| a.to_string()),
                ..minijinja::Value::from_serialize(services)
            ),
        )?;
        ensure!(
            pipeline["nodes"]["input"]["type"] == "receiver:otlp"
                && pipeline["nodes"]["input"]["config"]["protocols"]["http"]["listening_addr"]
                    == input_address.to_string(),
            "the input must use the reserved OTLP/HTTP listener"
        );
        if let Some(address) = second_address {
            ensure!(
                pipeline["nodes"]["second"]["config"]["protocols"]["http"]["listening_addr"]
                    == address.to_string(),
                "the second input must use the reserved OTLP/HTTP listener"
            );
        }
        let mut config = json!({
            "version": "otel_dataflow/v1",
            "engine": {
                "http_admin": {"bind_address": admin_address.to_string()},
                "telemetry": {"reporting_interval":"100ms"}
            },
            "policies": {"resources": {"core_allocation": {"type":"core_count","count":1}}},
            "groups": {"default": {"pipelines": {(name): pipeline}}}
        });
        let mut pipelines = vec![("default", name, 1)];
        let observer_port = observer
            .as_ref()
            .map(TcpListener::local_addr)
            .transpose()?
            .map(|a| a.port());
        if let Some(port) = observer_port {
            config["groups"]["default"]["pipelines"]["observer"] =
                fixture_session::pipeline(port, dir.path(), "observer")?;
            pipelines.push(("default", "observer", 1));
        }
        let path = dir.path().join("engine.json");
        fs::write(&path, serde_json::to_vec(&config)?)?;
        let sender = reqwest::Client::builder()
            .no_proxy()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        input.release();
        drop((admin, otap, second, observer));
        let session = EngineSession::start(
            self.engine,
            &path,
            &[],
            format!("http://{admin_address}"),
            &pipelines,
        )
        .await?;
        let pipeline = self.pipeline.insert(Pipeline {
            session,
            name,
            input: input_address,
            _input: input,
            second: second_address,
            sender,
            dir,
            observer: None,
        });
        wait_for(&format!("{name} pipeline ready"), async || {
            Ok(pipeline
                .session
                .client()
                .pipelines()
                .readyz("default", name)
                .await?
                .status
                == ProbeStatus::Ok)
        })
        .await?;
        if let Some(port) = observer_port {
            let witness = Observer::attach(&pipeline.session, port).await?;
            witness
                .verify(
                    &pipeline.session,
                    pipeline.dir.path(),
                    &format!("before-{name}"),
                )
                .await?;
            pipeline.observer = Some(witness);
        }
        Ok(pipeline)
    }
}

impl Pipeline {
    /// Identify the exact workload even if a previous deployment has left stale data.
    pub fn marker(&self, n: usize) -> String {
        format!(
            "{}-{}-{n}",
            self.name,
            self.dir
                .path()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
        )
    }

    /// Sequential marked logs let each acknowledgement establish the next admission.
    pub async fn send_ids(&self, count: u8) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for n in 0..usize::from(count) {
            let id = self.marker(n);
            self.send(&id, otlp_payload(&id, self.name, false).1)
                .await?;
            ids.push(id);
        }
        Ok(ids)
    }

    /// Submit one OTLP request and reject partial success with any dropped logs.
    pub async fn send(&self, id: &str, bytes: Vec<u8>) -> Result<()> {
        tokio::time::timeout(
            std::time::Duration::from_secs(12),
            self.send_at(0, id, bytes),
        )
        .await
        .map_err(|_| InputViolation("input acknowledgement deadline exceeded"))?
    }

    /// Alternate between both receiver instances for a fan-in workload.
    pub async fn send_at(&self, index: usize, id: &str, bytes: Vec<u8>) -> Result<()> {
        let input = if index % 2 == 1 {
            self.second.unwrap_or(self.input)
        } else {
            self.input
        };
        let response = self
            .sender
            .post(format!("http://{input}/v1/logs"))
            .header("content-type", "application/x-protobuf")
            .body(bytes)
            .send()
            .await?;
        if response.status() != 200 {
            return Err(anyhow::Error::new(InputViolation("input refused"))
                .context(format!("input returned {} for {id}", response.status())));
        }
        let ack = ExportLogsServiceResponse::decode(response.bytes().await?)?;
        if ack
            .partial_success
            .is_some_and(|p| p.rejected_log_records != 0)
        {
            return Err(anyhow::Error::new(InputViolation("partial refusal"))
                .context(format!("input rejected {id}")));
        }
        Ok(())
    }

    /// Close the observation window before checking for duplicates or missing records.
    pub async fn shutdown(&self) -> Result<()> {
        let shutdown = self
            .session
            .client()
            .pipelines()
            .shutdown(
                "default",
                self.name,
                &OperationOptions {
                    wait: true,
                    timeout_secs: 15,
                },
            )
            .await?;
        ensure!(
            matches!(shutdown, ShutdownOutcome::Completed(_)),
            "{} shutdown: {shutdown:?}",
            self.name
        );
        Ok(())
    }

    /// Account for observer continuity separately from the admin shutdown result.
    pub async fn verify_observer(&self) -> Result<()> {
        let observer = self
            .observer
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("observer missing"))?;
        observer
            .verify(
                &self.session,
                self.dir.path(),
                &format!("after-{}", self.name),
            )
            .await
    }
}
