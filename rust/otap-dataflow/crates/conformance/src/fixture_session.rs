// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The target and observer pipelines shared by the deployment scenarios.
use super::{
    fixtures::{Fixture, Probe, Service},
    pipeline_node,
};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::pipelines::RolloutStatus;
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value,
};
use otel_arrow_dfe_validation::deployment::{
    Engine, EngineSession,
    syslog::{self, send},
    wait_for as until,
};
use prost::Message;
use serde_json::{Value, json};
use std::{fs, net::TcpListener, path::Path};
use wiremock::MockServer;

/// File exporter pattern shared by the baseline and per-operation observations.
pub(super) fn output_path(dir: &Path, prefix: &str) -> std::path::PathBuf {
    dir.join(format!(
        "{prefix}-{{signal}}-{{core_id}}-{{generation}}.jsonl"
    ))
}

pub(super) fn pipeline(port: u16, dir: &Path, name: &str) -> Result<Value> {
    let template = serde_yaml::from_str(include_str!("../fixtures/baseline-pipeline.yaml"))?;
    super::fixtures::rendered(
        &template,
        minijinja::context!(
            input_address => format!("127.0.0.1:{port}"),
            output_file => output_path(dir, name),
        ),
    )
}

/// All candidate ports are reserved together. A listener is released immediately
/// before the engine needs to bind it. Probes retain its address.
pub(super) struct ReservedPort {
    pub(super) port: u16,
    listener: Option<TcpListener>,
    #[cfg(target_os = "linux")]
    _lease: Option<tokio::net::TcpSocket>,
}

impl ReservedPort {
    fn bind() -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        Ok(Self {
            port: listener.local_addr()?.port(),
            listener: Some(listener),
            #[cfg(target_os = "linux")]
            _lease: None,
        })
    }

    /// Keep Linux's ephemeral allocator from giving a retired listener's port
    /// to another fixture before the refusal probe. Only the engine listens.
    /// Its TCP effect handler also enables SO_REUSEPORT.
    pub(super) fn receiver() -> std::io::Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let lease = tokio::net::TcpSocket::new_v4()?;
            lease.set_reuseport(true)?;
            lease.bind(([127, 0, 0, 1], 0).into())?;
            Ok(Self {
                port: lease.local_addr()?.port(),
                listener: None,
                _lease: Some(lease),
            })
        }
        #[cfg(not(target_os = "linux"))]
        Self::bind()
    }

    pub(super) fn release(&mut self) {
        drop(self.listener.take());
    }
}

/// An independent syslog pipeline must still serve through its original generation.
pub(super) struct Observer {
    port: u16,
    generation: u64,
}

impl Observer {
    pub(super) async fn attach(engine: &EngineSession, port: u16) -> Result<Self> {
        let generation = engine
            .details("default", "observer")
            .await?
            .active_generation
            .context("missing observer generation")?;
        Ok(Self { port, generation })
    }

    pub(super) async fn verify(
        &self,
        engine: &EngineSession,
        dir: &Path,
        marker: &str,
    ) -> Result<()> {
        syslog::assert_delivery(self.port, dir, "observer", marker, None).await?;
        ensure!(
            engine
                .details("default", "observer")
                .await?
                .active_generation
                == Some(self.generation),
            "observer changed generation at {marker}"
        );
        Ok(())
    }
}

/// A running engine with a target pipeline (`main`) and an independent `observer`.
/// The validation crate owns engine startup and shutdown. This session owns the
/// fixture's files, ports and baseline configuration for the lifetime of the probes.
pub(super) struct FixtureSession {
    pub(super) engine: EngineSession,
    pub(super) directory: tempfile::TempDir,
    pub(super) input: u16,
    observer: Observer,
    pub(super) original: Value,
    pub(super) add_listener: ReservedPort,
    pub(super) change_listener: ReservedPort,
    pub(super) remove_listener: ReservedPort,
    pub(super) tls: Option<super::tls::TlsCapture>,
}

impl FixtureSession {
    /// Configure local peers, start both pipelines, and verify initial delivery on each.
    /// Capture the committed target graph and the observer's serving generation before any rollout.
    pub(super) async fn start(
        engine: &Engine,
        fixture: Option<&Fixture>,
        services: &MockServer,
        configure: impl FnOnce(&mut Value, &Path),
    ) -> Result<Self> {
        // The engine rejects state under shared writable ancestors such as /tmp.
        // Keep checkpoints and inputs in the same private, per-run directory.
        let needs_state = fixture.is_some_and(|f| f.services.contains(&Service::StateDirectory));
        let temp = if needs_state {
            let parent = std::env::var_os("OTAP_STATE_DIR_TEST_PARENT")
                .or_else(|| std::env::var_os("HOME"))
                .context("set OTAP_STATE_DIR_TEST_PARENT to a trusted directory")?;
            let mut builder = tempfile::Builder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = builder.permissions(fs::Permissions::from_mode(0o700));
            }
            builder.prefix("otap-conformance-").tempdir_in(parent)?
        } else {
            tempfile::tempdir()?
        };
        let header_probe = fixture.and_then(|fixture| match &fixture.probe {
            Probe::OtlpHttpHeader(probe) => Some(probe),
            _ => None,
        });
        let mut env = Vec::new();
        let tls = if fixture.is_some_and(|f| f.services.contains(&Service::Geneva)) {
            let tls = super::tls::TlsCapture::start(temp.path(), *services.address()).await?;
            pipeline_node::geneva_services(services, &tls.url).await;
            env.push((
                "SSL_CERT_FILE",
                temp.path().join("fixture-ca.pem").display().to_string(),
            ));
            Some(tls)
        } else {
            None
        };
        if fixture.is_some_and(|f| f.services.contains(&Service::AzureIdentity)) {
            env.push(("IDENTITY_ENDPOINT", format!("{}/identity", services.uri())));
            env.push(("IDENTITY_HEADER", "fixture".into()));
        }
        if fixture.is_some_and(|f| matches!(f.probe, Probe::OtlpAuthorization)) {
            let path = temp.path().join("kubeconfig");
            fs::write(
                &path,
                serde_json::to_vec(&json!({
                    "apiVersion":"v1","kind":"Config","current-context":"fixture",
                    "contexts":[{"name":"fixture","context":{"cluster":"fixture","user":"fixture"}}],
                    "clusters":[{"name":"fixture","cluster":{"server":services.uri()}}],
                    "users":[{"name":"fixture","user":{}}]
                }))?,
            )?;
            env.push(("KUBECONFIG", path.display().to_string()));
        }
        let admin_listener = ReservedPort::bind()?;
        let input_listener = ReservedPort::bind()?;
        let observer_listener = ReservedPort::bind()?;
        let reserve = match fixture.map(|f| &f.probe) {
            Some(Probe::PipelineNode(node)) if node.check_tcp_listener => ReservedPort::receiver,
            _ => ReservedPort::bind,
        };
        let add_listener = reserve()?;
        let change_listener = reserve()?;
        let remove_listener = ReservedPort::bind()?;
        let (admin, input, observer) = (
            admin_listener.port,
            input_listener.port,
            observer_listener.port,
        );
        let mut main = pipeline(input, temp.path(), "main")?;
        if let Some(probe) = header_probe {
            main["nodes"]["out"] = probe.consumer(&services.uri(), false)?;
        }
        let observer_pipeline = pipeline(observer, temp.path(), "observer")?;
        let mut config = json!({"version":"otel_dataflow/v1","engine":{"http_admin":{"bind_address":format!("127.0.0.1:{admin}")}},
        "policies":{"resources":{"core_allocation":{"type":"core_count","count":1}}},
        "groups":{"default":{"pipelines":{"main":main,"observer":observer_pipeline}}}});
        if needs_state {
            config["engine"]["state_dir"] = json!(temp.path().join("state"));
        }
        if fixture.is_some_and(|f| f.services.contains(&Service::Topics)) {
            config["groups"]["default"]["topics"] = json!({"add":{"impl_selection":"force_mixed"},"change":{"impl_selection":"force_mixed"}});
        }
        configure(&mut config, temp.path());
        let path = temp.path().join("engine.json");
        fs::write(&path, serde_json::to_vec(&config)?)?;
        drop((admin_listener, input_listener, observer_listener));
        let engine = EngineSession::start(
            engine,
            &path,
            &env,
            format!("http://127.0.0.1:{admin}"),
            &[("default", "main", 1), ("default", "observer", 1)],
        )
        .await?;
        let observer = Observer::attach(&engine, observer).await?;
        let original = serde_json::to_value(engine.details("default", "main").await?.pipeline)?;
        let session = Self {
            engine,
            directory: temp,
            input,
            observer,
            original,
            add_listener,
            change_listener,
            remove_listener,
            tls,
        };
        if header_probe.is_some() {
            http_probe(services, input, &session.marker("initial-main"), None).await?;
        } else {
            session
                .probe(input, "main", &session.marker("initial-main"), None)
                .await?;
        }
        session.observer("initial-observer").await?;
        Ok(session)
    }

    /// Await shutdown even after a failed check. Keep the original failure if
    /// shutdown also fails, and never report a clean run if shutdown alone fails.
    pub(super) async fn finish<T>(self, result: Result<T>) -> Result<T> {
        self.engine.finish_with(result).await
    }

    /// A run-specific suffix prevents a late delivery from matching another fixture.
    pub(super) fn marker(&self, label: &str) -> String {
        let id = self
            .directory
            .path()
            .file_name()
            .expect("fixture directory");
        format!("{label}-{}", id.to_string_lossy())
    }

    /// Send a syslog marker and wait for the expected file output and optional attribute check.
    pub(super) async fn probe(
        &self,
        port: u16,
        prefix: &str,
        marker: &str,
        attribute: Option<(&str, Option<&str>)>,
    ) -> Result<()> {
        syslog::assert_delivery(port, self.directory.path(), prefix, marker, attribute).await
    }

    /// Require a fresh delivery from the observer and the generation recorded at startup.
    pub(super) async fn observer(&self, marker: &str) -> Result<()> {
        self.observer
            .verify(&self.engine, self.directory.path(), &self.marker(marker))
            .await
    }

    /// Submit a replacement for `main` and probe the observer after submission and again after commit.
    pub(super) async fn rollout(&self, pipeline: &Value, step: &str) -> Result<RolloutStatus> {
        let request = serde_json::from_value(json!({"pipeline":pipeline}))?;
        let receipt = self
            .engine
            .rollout("default", "main", &request, async || {
                self.observer(&format!("submitted-{step}")).await
            })
            .await
            .with_context(|| format!("{step} rollout"))?;
        self.observer(&format!("after-{step}"))
            .await
            .with_context(|| format!("rollout {}", receipt.rollout_id))?;
        Ok(receipt)
    }

    /// Reapply `main` and require a successful no-op with the same configuration and serving generation.
    pub(super) async fn noop(&self, pipeline: &Value) -> Result<()> {
        let request = serde_json::from_value(json!({"pipeline":pipeline}))?;
        self.engine.assert_noop("default", "main", &request).await
    }
}

/// Find the marked export at the capture server. When a header check is supplied,
/// an absent expected value means the header must have disappeared from the request.
pub(super) async fn http_probe(
    server: &MockServer,
    input: u16,
    marker: &str,
    header: Option<(&str, Option<&str>)>,
) -> Result<()> {
    send(input, marker).await?;
    until(marker, async || {
        for req in server
            .received_requests()
            .await
            .context("capture disabled")?
        {
            if req.method == "POST"
                && req.url.path() == "/v1/logs"
                && contains_syslog_marker(&req.body, marker)?
            {
                if let Some((key, expected)) = header {
                    ensure!(
                        req.headers.get(key).map(|v| v.as_bytes()) == expected.map(str::as_bytes),
                        "unexpected {key} on {marker} (expected present={}, received present={})",
                        expected.is_some(),
                        req.headers.contains_key(key)
                    );
                }
                return Ok(true);
            }
        }
        Ok(false)
    })
    .await
}

/// Match the same record attribute as the file probe. An unrelated field,
/// earlier marker or arbitrary substring in the protobuf cannot satisfy it.
fn contains_syslog_marker(body: &[u8], marker: &str) -> Result<bool> {
    let request = ExportLogsServiceRequest::decode(body)?;
    Ok(request
        .resource_logs
        .iter()
        .flat_map(|r| &r.scope_logs)
        .flat_map(|s| &s.log_records)
        .flat_map(|record| &record.attributes)
        .any(|attr| {
            attr.key == "syslog.message"
                && matches!(attr.value.as_ref().and_then(|v| v.value.as_ref()),
                Some(any_value::Value::StringValue(value)) if value == marker)
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_pdata::proto::opentelemetry::{
        common::v1::{AnyValue, KeyValue},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    };

    /// Scenario: captures include another fixture's marker or a matching string on an unrelated attribute.
    /// Guarantees: the header assertion is applied only to an exact syslog.message match in an OTLP record.
    #[test]
    fn capture_requires_the_exact_message() -> Result<()> {
        let payload = |key: &str| {
            ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord {
                            attributes: vec![KeyValue {
                                key: key.into(),
                                value: Some(AnyValue {
                                    value: Some(any_value::Value::StringValue(
                                        "record-run1".into(),
                                    )),
                                }),
                            }],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec()
        };
        let bytes = payload("syslog.message");
        assert!(contains_syslog_marker(&bytes, "record-run1")?);
        assert!(!contains_syslog_marker(&bytes, "record")?);
        assert!(!contains_syslog_marker(&payload("host"), "record-run1")?);
        Ok(())
    }
}
