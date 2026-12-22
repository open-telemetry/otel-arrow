// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Drive a real OTLP -> retry -> OTLP/HTTP pipeline through a transient refusal.
//! The backend witnesses what crossed the wire. The processor counters establish
//! which node scheduled the retry and observed its downstream acknowledgement.
mod recipe;
#[cfg(test)]
mod tests;

use super::{fixtures::rendered, pipeline_node::otlp_payload};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::{
    operations::OperationOptions,
    pipelines::{ProbeStatus, ShutdownOutcome},
    telemetry::{AttributeValue, MetricValue, MetricsOptions, MetricsResponse},
};
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse},
    common::v1::any_value,
    logs::v1::LogRecord,
};
use otel_arrow_dfe_validation::deployment::{Engine, EngineSession, wait_for};
use prost::Message;
use recipe::Recipe;
use serde_json::json;
use std::{
    fs,
    net::TcpListener,
    sync::{Arc, Mutex},
    time::Duration,
};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

/// Record both the backend decision and the single log that caused it.
struct Attempt {
    status: u16,
    record: Result<LogRecord>,
}

fn decode_log(bytes: &[u8]) -> Result<LogRecord> {
    let mut logs = ExportLogsServiceRequest::decode(bytes)?
        .resource_logs
        .into_iter()
        .flat_map(|resource| resource.scope_logs)
        .flat_map(|scope| scope.log_records);
    let log = logs.next().context("empty log export")?;
    ensure!(logs.next().is_none(), "expected one log per attempt");
    Ok(log)
}

/// Serve a finite response sequence. Retain at most one extra attempt as
/// evidence of a duplicate and reject further requests without retrying.
async fn backend(recipe: &Recipe) -> (MockServer, Arc<Mutex<Vec<Attempt>>>) {
    let server = MockServer::builder()
        .disable_request_recording()
        .start()
        .await;
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&attempts);
    let responses = recipe.responses.repeat(usize::from(recipe.records));
    Mock::given(method("POST"))
        .and(path("/v1/logs"))
        .respond_with(move |req: &wiremock::Request| {
            let mut attempts = capture.lock().expect("capture lock");
            let status = responses.get(attempts.len()).copied().unwrap_or(400);
            if attempts.len() <= responses.len() {
                attempts.push(Attempt {
                    status,
                    record: decode_log(&req.body),
                });
            }
            ResponseTemplate::new(status).set_body_raw(Vec::new(), "application/x-protobuf")
        })
        .mount(&server)
        .await;
    (server, attempts)
}

/// Verify every request after shutdown so a late duplicate cannot escape the count.
fn verify_attempts(attempts: &[Attempt], ids: &[String], statuses: &[u16]) -> Result<()> {
    let actual: Vec<_> = attempts.iter().map(|a| a.status).collect();
    let expected = statuses.repeat(ids.len());
    ensure!(
        actual == expected,
        "expected HTTP {expected:?}, observed {actual:?}"
    );
    for (id, group) in ids.iter().zip(attempts.chunks_exact(statuses.len())) {
        let mut first = None;
        for attempt in group {
            let log = attempt
                .record
                .as_ref()
                .map_err(|e| anyhow::anyhow!("invalid OTLP export: {e:#}"))?;
            ensure!(
                matches!(log.body.as_ref().and_then(|v| v.value.as_ref()),
                Some(any_value::Value::StringValue(body)) if body == id),
                "HTTP {} did not carry the submitted log {id}",
                attempt.status
            );
            ensure!(
                *first.get_or_insert(log) == log,
                "log {id} changed across retry"
            );
        }
        ensure!(
            group.iter().filter(|a| a.status == 200).count() == 1,
            "expected exactly one acceptance of {id}"
        );
    }
    Ok(())
}

/// Only the subject's logs series in this pipeline can establish recovery.
fn counter(snapshot: &MetricsResponse, name: &str) -> Result<Option<u64>> {
    let mut found = None;
    for set in &snapshot.metric_sets {
        let matches = |key: &str, value: &str| matches!(set.attributes.get(key), Some(AttributeValue::String(v)) if v == value);
        if set.name != "processor.retry"
            || !matches("pipeline.id", "retry")
            || !matches("node.id", "subject")
        {
            continue;
        }
        for point in &set.metrics {
            if name.strip_prefix("processor.retry.") != Some(point.metadata.name.as_str())
                || !matches!(point.attributes.get("signal"), Some(AttributeValue::String(v)) if v == "logs")
            {
                continue;
            }
            let MetricValue::U64(value) = point.value else {
                anyhow::bail!("{name} is not an integer counter");
            };
            ensure!(
                found.replace(value).is_none(),
                "ambiguous logs counter {name}"
            );
        }
    }
    Ok(found)
}

/// The fresh engine may omit a zero-valued series until the first log arrives.
async fn increases(
    session: &EngineSession,
    before: &MetricsResponse,
    names: &[String],
) -> Result<Vec<String>> {
    let mut evidence = Vec::new();
    let mut pending = Vec::new();
    wait_for("retry processor counters to increase", async || {
        let after = session
            .client()
            .telemetry()
            .metrics(&MetricsOptions::default())
            .await?;
        evidence.clear();
        pending.clear();
        for name in names {
            let initial = counter(before, name)?.unwrap_or(0);
            match counter(&after, name)? {
                Some(value) if value > initial => {
                    evidence.push(format!("{name} +{}", value - initial))
                }
                Some(value) => {
                    pending.push(format!("{name} did not increase ({initial} -> {value})"))
                }
                None => pending.push(format!("{name} has no logs sample on subject")),
            }
        }
        Ok(pending.is_empty())
    })
    .await
    .with_context(|| format!("retry evidence missing: {}", pending.join(", ")))?;
    Ok(evidence)
}

/// Run the same bounded experiment in full, component and standalone plans.
pub(super) async fn run(engine: &Engine) -> Result<String> {
    let recipe = Recipe::parse(recipe::YAML).context("retry-recovery.yaml")?;
    let (server, attempts) = backend(&recipe).await;
    let result = tokio::time::timeout(Duration::from_secs(45), deploy(engine, &recipe, &server))
        .await
        .context("retry recovery timed out")
        .and_then(|result| result);
    let attempts = attempts.lock().expect("capture lock");
    let (ids, evidence) = result.with_context(|| {
        let actual: Vec<_> = attempts.iter().map(|a| a.status).collect();
        if actual == recipe.statuses.repeat(usize::from(recipe.records)) {
            format!("backend returned HTTP {actual:?}")
        } else {
            format!(
                "backend returned HTTP {actual:?}, expected {:?} per log",
                recipe.statuses
            )
        }
    })?;
    verify_attempts(&attempts, &ids, &recipe.statuses)?;
    Ok(format!(
        "Backend HTTP {:?} per log, {} accepted exactly once. {}.",
        recipe.statuses,
        ids.len(),
        evidence.join(", ")
    ))
}

/// Start only the pipeline under test, then stop it before evaluating the final capture.
async fn deploy(
    engine: &Engine,
    recipe: &Recipe,
    server: &MockServer,
) -> Result<(Vec<String>, Vec<String>)> {
    let dir = tempfile::tempdir()?;
    let admin = TcpListener::bind(("127.0.0.1", 0))?;
    let input = TcpListener::bind(("127.0.0.1", 0))?;
    let admin_address = admin.local_addr()?;
    let input_address = input.local_addr()?;
    let pipeline = rendered(
        &recipe.pipeline,
        minijinja::context!(
            input_address => input_address.to_string(), backend => json!({"url":server.uri()})
        ),
    )?;
    let config = json!({
        "version": "otel_dataflow/v1",
        "engine": {
            "http_admin": {"bind_address": admin_address.to_string()},
            "telemetry": {"reporting_interval":"100ms"}
        },
        "policies": {"resources": {"core_allocation": {"type":"core_count","count":1}}},
        "groups": {"default": {"pipelines": {"retry": pipeline}}}
    });
    let path = dir.path().join("engine.json");
    fs::write(&path, serde_json::to_vec(&config)?)?;
    drop((admin, input));
    let session = EngineSession::start(
        engine,
        &path,
        &[],
        format!("http://{admin_address}"),
        &[("default", "retry", 1)],
    )
    .await?;
    let client = session.client();
    wait_for("retry pipeline ready", async || {
        Ok(client.pipelines().readyz("default", "retry").await?.status == ProbeStatus::Ok)
    })
    .await?;
    let before = client
        .telemetry()
        .metrics(&MetricsOptions::default())
        .await?;
    let run_id = dir
        .path()
        .file_name()
        .context("missing run ID")?
        .to_string_lossy();
    let ids = send_logs(input_address, recipe.records, &run_id).await?;
    let evidence = increases(&session, &before, &recipe.counters).await?;
    let shutdown = client
        .pipelines()
        .shutdown(
            "default",
            "retry",
            &OperationOptions {
                wait: true,
                timeout_secs: 15,
            },
        )
        .await?;
    ensure!(
        matches!(shutdown, ShutdownOutcome::Completed(_)),
        "retry shutdown: {shutdown:?}"
    );
    Ok((ids, evidence))
}

/// Send each ID exactly once. The next log waits for this log's downstream acknowledgement.
async fn send_logs(
    input_address: std::net::SocketAddr,
    records: u8,
    run_id: &str,
) -> Result<Vec<String>> {
    let sender = reqwest::Client::builder()
        .no_proxy()
        .retry(reqwest::retry::never())
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut ids = Vec::new();
    for n in 0..records {
        let id = format!("retry-{run_id}-{n}");
        let (_, bytes) = otlp_payload(&id, "retry", false);
        let response = sender
            .post(format!("http://{input_address}/v1/logs"))
            .header("content-type", "application/x-protobuf")
            .body(bytes)
            .send()
            .await?;
        ensure!(
            response.status() == 200,
            "input returned {} for {id}",
            response.status()
        );
        let ack = ExportLogsServiceResponse::decode(response.bytes().await?)?;
        ensure!(
            ack.partial_success
                .is_none_or(|p| p.rejected_log_records == 0),
            "input rejected {id}"
        );
        ids.push(id);
    }
    Ok(ids)
}
