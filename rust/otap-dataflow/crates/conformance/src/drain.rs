// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Account for a finite, admitted partial batch after graceful pipeline shutdown.

use crate::scenario::{
    Delivery, Deployment, Diagnostic, Experiment,
    Phase::{AfterShutdown, BeforeShutdown},
    Rule, Service, Services, Trace, Traffic, verify_delivery,
};
use anyhow::{Result, ensure};
use otel_arrow_dfe_admin_api::telemetry::{AttributeValue, MetricValue, MetricsOptions};
use otel_arrow_dfe_validation::deployment::wait_for as until;
use serde_json::json;
use std::time::Instant;

#[cfg(test)]
const YAML: &str = include_str!("../scenarios/finite-id-drain.yaml");
type Recipe = Experiment<Services, Traffic<u8>>;

fn admission() -> Rule {
    Rule::AdmittedRecords {
        node: "batch".into(),
        count: "all".into(),
    }
}

fn parse(yaml: &str, trace: &mut Trace) -> Result<Recipe> {
    let recipe: Recipe = Experiment::parse(yaml)?;
    recipe.traffic.validate()?;
    ensure!(
        recipe.services.backend == Service::Accept,
        "expected an accepting OTLP backend"
    );
    let count = u64::from(recipe.traffic.records);
    let nodes = &recipe.pipeline["nodes"];
    let batch = &nodes["batch"]["config"];
    ensure!(
        count > 0
            && batch["otap"]["min_size"]
                .as_u64()
                .is_some_and(|n| n > count)
            && batch["format"] == "otap"
            && batch["max_batch_duration"] == "1h"
            && batch["otap"]["sizer"] == "items"
            && nodes["batch"]["type"] == "processor:batch"
            && nodes["buffer"]["type"] == "processor:durable_buffer"
            && nodes["buffer"]["config"]["path"] == "{{ dir }}/durable"
            && nodes["input"]["config"]["protocols"]["http"]["wait_for_result"] == false
            && nodes["out"]["type"] == "exporter:otlp_http"
            && nodes["out"]["config"]["endpoint"] == "{{ backend.url }}"
            && recipe.pipeline["connections"]
                == json!([{"from":"input","to":"batch"},{"from":"batch","to":"buffer"},{"from":"buffer","to":"out"}]),
        "expected a nonempty partial batch through the durable buffer with ingress acknowledgements"
    );
    *trace = recipe.validate(
        [(BeforeShutdown, admission())],
        [
            (BeforeShutdown, Rule::delivery("backend", Delivery::None)),
            (AfterShutdown, Rule::ShutdownCompleted {}),
            (
                AfterShutdown,
                Rule::delivery("backend", Delivery::ExactlyOnce),
            ),
            (AfterShutdown, Rule::ObserverContinuity {}),
        ],
        &[
            (
                BeforeShutdown,
                Diagnostic::AdmittedRecords {
                    node: "batch".into(),
                },
            ),
            (AfterShutdown, Diagnostic::ShutdownDuration {}),
            (
                AfterShutdown,
                Diagnostic::ExportRequests {
                    service: "backend".into(),
                },
            ),
        ],
    )?;
    Ok(recipe)
}

/// Dequeue precedes batch processing. Wait for a later control observation
/// before asserting that no log has crossed the batch -> buffer boundary.
async fn retained_batch(
    engine: &otel_arrow_dfe_validation::deployment::EngineSession,
    pipeline: &str,
    count: u64,
    consumed: &mut Option<u64>,
) -> Result<bool> {
    let mut before = None;
    let mut held = false;
    until("batch control progress after admission", async || {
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
        *consumed = admitted;
        held = forwarded == Some(0);
        let Some(tick) = control else { return Ok(false) };
        Ok(admitted == Some(count) && forwarded.is_some() && tick > *before.get_or_insert(tick))
    }).await?;
    Ok(held)
}

/// Count every admitted ID after shutdown. A partial batch must remain buffered until then.
pub async fn finite_id_drain(
    deployment: &mut Deployment<'_>,
    yaml: &str,
    trace: &mut Trace,
) -> Result<String> {
    let recipe = parse(yaml, trace)?;
    let count = recipe.traffic.records;
    let sink = recipe.services.backend.start(usize::from(count)).await?;
    let pipeline = deployment
        .start_observed(
            "drain",
            &recipe.pipeline,
            json!({"backend":{"url":sink.url}}),
        )
        .await?;
    let admitted = pipeline.send_ids(count).await?;
    let mut consumed = None;
    let ready = retained_batch(
        &pipeline.session,
        "drain",
        admitted.len() as u64,
        &mut consumed,
    )
    .await;
    trace.sample(
        BeforeShutdown,
        Diagnostic::AdmittedRecords {
            node: "batch".into(),
        },
        consumed,
    );
    trace.condition(BeforeShutdown, admission(), ready.is_ok())?;
    let retained = ready?;
    trace.assertion(
        BeforeShutdown,
        Rule::delivery("backend", Delivery::None),
        if retained && sink.requests() == 0 {
            Ok(())
        } else {
            Err(anyhow::anyhow!("partial batch escaped before shutdown"))
        },
    )?;
    let start = Instant::now();
    let shutdown = pipeline.shutdown().await;
    trace.sample(
        AfterShutdown,
        Diagnostic::ShutdownDuration {},
        Some(start.elapsed().as_millis() as u64),
    );
    trace.assertion(AfterShutdown, Rule::ShutdownCompleted {}, shutdown)?;
    let observer = trace.assertion(
        AfterShutdown,
        Rule::ObserverContinuity {},
        pipeline.verify_observer().await,
    );
    trace.sample(
        AfterShutdown,
        Diagnostic::ExportRequests {
            service: "backend".into(),
        },
        Some(sink.requests() as u64),
    );
    let ids = sink.ids().await;
    trace.assertion(
        AfterShutdown,
        Rule::delivery("backend", Delivery::ExactlyOnce),
        ids.and_then(|ids| verify_delivery(admitted, ids)),
    )?;
    observer?;
    Ok(format!(
        "{count} admitted logs stayed buffered until shutdown. Each arrived once and the observer kept its generation."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: an edit bypasses the durable buffer or lets the batch flush at the workload size.
    /// Guarantees: the drain check cannot run on a full batch or skip a required observation.
    #[test]
    fn drain_requires_a_partial_batch_and_both_phases() -> Result<()> {
        let _ = parse(YAML, &mut Trace::default())?;
        for (from, to) in [
            ("records: 7", "records: 64"),
            ("format: otap", "format: preserve"),
            ("max_batch_duration: 1h", "max_batch_duration: 200ms"),
            ("to: buffer", "to: out"),
            ("wait_for_result: false", "wait_for_result: true"),
            ("delivery: none", "delivery: exactly-once"),
            ("kind: observer-continuity", "kind: ignored"),
        ] {
            assert!(
                parse(&YAML.replace(from, to), &mut Trace::default()).is_err(),
                "{from}"
            );
        }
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
