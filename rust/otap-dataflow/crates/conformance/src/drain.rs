// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Account for a finite, admitted partial batch after graceful pipeline shutdown.

use super::{fixture_session::FixtureSession, pipeline_node};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::{
    operations::OperationOptions,
    pipelines::ShutdownOutcome,
    telemetry::{AttributeValue, MetricValue, MetricsOptions},
};
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::{ExportLogsServiceRequest, ExportLogsServiceResponse},
    common::v1::any_value,
};
use otel_arrow_dfe_validation::deployment::Engine;
use prost::Message;
use serde_json::json;

use wiremock::MockServer;

/// Decode every OTLP log in arrival order, preserving duplicates across requests.
async fn captured_ids(server: &MockServer) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for request in server
        .received_requests()
        .await
        .context("capture disabled")?
    {
        if request.url.path() != "/v1/logs" {
            continue;
        }
        ensure!(request.method == "POST", "expected an OTLP log export");
        let batch = ExportLogsServiceRequest::decode(&request.body[..])?;
        for record in batch
            .resource_logs
            .into_iter()
            .flat_map(|r| r.scope_logs)
            .flat_map(|s| s.log_records)
        {
            let Some(any_value::Value::StringValue(id)) = record.body.and_then(|b| b.value) else {
                anyhow::bail!("drained log has no string ID");
            };
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Dequeue precedes batch processing. Wait for a later control observation
/// before asserting that no log has crossed the batch -> buffer boundary.
async fn retained_batch(
    engine: &otel_arrow_dfe_validation::deployment::EngineSession,
    pipeline: &str,
    count: u64,
) -> Result<()> {
    let mut before = None;
    otel_arrow_dfe_validation::deployment::wait_for("batch control progress after admission", async || {
        let snapshot = engine.client().telemetry().metrics(&MetricsOptions{
            keep_all_zeroes: true, reset: false
        }).await?;
        let mut admitted = None;
        let mut control = None;
        let mut forwarded = None;
        for set in &snapshot.metric_sets {
            let attr = |key: &str| match set.attributes.get(key) {
                Some(AttributeValue::String(s)) => s.as_str(),
                _ => "",
            };
            if attr("pipeline.id") != pipeline { continue; }
            for point in &set.metrics {
                if point.metadata.name != "messages" { continue; }
                let MetricValue::U64(n) = point.value else { continue; };
                let kind = attr("channel.kind");
                if kind == "pdata" && !matches!(point.attributes.get("signal"), Some(AttributeValue::String(s)) if s=="logs") {
                    continue;
                }
                match (set.name.as_str(),attr("node.id"),kind) {
                    ("channel.receiver","batch","pdata") => admitted = Some(n),
                    ("channel.receiver","batch","control") => control = Some(n),
                    ("channel.sender","batch","pdata") if matches!(point.attributes.get("outcome"), Some(AttributeValue::String(s)) if s=="success") => forwarded = Some(n),
                    _ => (),
                }
            }
        }
        ensure!(forwarded.unwrap_or_default() == 0, "batch forwarded logs to the durable buffer before shutdown");
        let Some(tick) = control else { return Ok(false) };
        Ok(admitted == Some(count) && forwarded == Some(0) && tick > *before.get_or_insert(tick))
    }).await
}

/// Check graceful shutdown with a batch too small to flush on its own. Require
/// every admitted ID to reach the OTLP sink exactly once and the observer to keep serving.
pub async fn finite_id_drain(engine: &Engine) -> Result<()> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(45);
    let sink = pipeline_node::services().await;
    let mut session = FixtureSession::start(engine, None, &sink, |config, _| {
        config["engine"]["telemetry"] = json!({"reporting_interval":"100ms"});
        config["policies"]["telemetry"] = json!({"runtime_metrics":"detailed"});
    })
    .await?;
    let result = tokio::time::timeout_at(deadline, exercise(&mut session, &sink))
        .await
        .context("finite-ID drain timed out")
        .and_then(|r| r);
    session.finish(result).await
}

/// Keep the observer serving until the main pipeline's drain has been verified.
async fn exercise(session: &mut FixtureSession, sink: &MockServer) -> Result<()> {
    // Replace main so the observer and the workload fit on a two-core host.
    let port = session.add_listener.port;
    let dir = session.directory.path();
    let pipeline = json!({
        "nodes":{
            "input":{"type":"receiver:otlp","config":{"protocols":{"http":{
                "listening_addr":format!("127.0.0.1:{port}"),"wait_for_result":false}}}},
            "batch":{"type":"processor:batch","config":{"format":"otap","max_batch_duration":"1h",
                "otap":{"sizer":"items","min_size":64,"max_size":64}}},
            "buffer":{"type":"processor:durable_buffer","config":{
                "path":dir.join("durable"),"retention_size_cap":"256 MiB"}},
            "out":{"type":"exporter:otlp_http","config":{"endpoint":sink.uri(),"client_pool_size":1,"http":{}}}
        },
        "connections":[{"from":"input","to":"batch"},{"from":"batch","to":"buffer"},{"from":"buffer","to":"out"}]
    });
    session.add_listener.release();
    let _ = session.rollout(&pipeline, "prepare-drain").await?;
    let mut admitted = Vec::new();
    for i in 0..7 {
        let id = session.marker(&format!("drain-{i}"));
        let response = pipeline_node::post_otlp(port, &id, "drain", false, None)
            .await?
            .error_for_status()?;
        let reply = ExportLogsServiceResponse::decode(response.bytes().await?)?;
        ensure!(
            reply
                .partial_success
                .is_none_or(|p| p.rejected_log_records == 0),
            "receiver rejected {id}"
        );
        admitted.push(id);
    }

    retained_batch(&session.engine, "main", admitted.len() as u64).await?;
    ensure!(
        captured_ids(sink).await?.is_empty(),
        "partial batch escaped before shutdown"
    );
    let shutdown = session
        .engine
        .client()
        .pipelines()
        .shutdown(
            "default",
            "main",
            &OperationOptions {
                wait: true,
                timeout_secs: 15,
            },
        )
        .await?;
    ensure!(
        matches!(shutdown, ShutdownOutcome::Completed(_)),
        "drain did not complete: {shutdown:?}"
    );
    verify_delivery(admitted, captured_ids(sink).await?)?;
    session.observer("after-finite-id-drain").await
}

/// Compare IDs with multiplicity. Reordering is allowed, while a duplicate cannot stand in for a lost record.
fn verify_delivery(mut admitted: Vec<String>, mut delivered: Vec<String>) -> Result<()> {
    delivered.sort_unstable();
    admitted.sort_unstable();
    ensure!(
        delivered == admitted,
        "admitted {admitted:?}, delivered {delivered:?}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: The sink captures an unrelated request, duplicate exports and a malformed export.
    /// Guarantees: Capture preserves duplicates, ignores other routes and rejects invalid requests.
    #[tokio::test]
    async fn capture_keeps_log_multiplicity() -> Result<()> {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
        let server = pipeline_node::services().await;
        let http = reqwest::Client::new();
        let _ = http.get(format!("{}/other", server.uri())).send().await?;
        for _ in 0..2 {
            let _ = pipeline_node::post_otlp(server.address().port(), "same", "drain", false, None)
                .await?;
        }
        assert_eq!(captured_ids(&server).await?, ["same", "same"]);
        let _ = http.get(format!("{}/v1/logs", server.uri())).send().await?;
        assert!(captured_ids(&server).await.is_err());
        Ok(())
    }

    /// Scenario: a sink loses, duplicates, reorders or substitutes a record during shutdown.
    /// Guarantees: only an exact match of the admitted IDs passes, regardless of delivery order.
    #[test]
    fn drain_preserves_every_id_exactly_once() {
        let expected = vec!["first".to_owned(), "last".to_owned()];
        for received in [
            vec![],
            vec!["first"],
            vec!["first", "first"],
            vec!["first", "last", "last"],
            vec!["first", "other-run"],
        ] {
            let actual = received.iter().copied().map(str::to_owned).collect();
            assert!(
                verify_delivery(expected.clone(), actual).is_err(),
                "{received:?}"
            );
        }
        let mut reversed = expected.clone();
        reversed.reverse();
        verify_delivery(expected, reversed).unwrap();
    }
}
