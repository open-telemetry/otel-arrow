// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Account for a finite, admitted partial batch after graceful pipeline shutdown.

use crate::scenario::{
    Delivery, Expect, Experiment, Pipeline, Rules, Service, Services, Traffic, verify_delivery,
};
use anyhow::{Result, ensure};
use otel_arrow_dfe_admin_api::telemetry::{AttributeValue, MetricValue, MetricsOptions};
use otel_arrow_dfe_validation::deployment::{Engine, wait_for as until};
use serde::Deserialize;
use serde_json::json;

#[cfg(test)]
const YAML: &str = include_str!("../scenarios/finite-id-drain.yaml");
type Recipe = Experiment<Services, Traffic<u8>, Phases>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phases {
    before_shutdown: Rules,
    after_shutdown: Rules,
}

fn parse(yaml: &str) -> Result<Recipe> {
    let recipe: Recipe = serde_yaml::from_str(yaml)?;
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
    recipe.expect.before_shutdown.require(
        "before shutdown",
        [
            Expect::AdmittedRecords {
                node: "batch".into(),
                count: "all".into(),
            },
            Expect::delivery("backend", Delivery::None),
        ],
    )?;
    recipe.expect.after_shutdown.require(
        "after shutdown",
        [
            Expect::delivery("backend", Delivery::ExactlyOnce),
            Expect::ObserverContinuity {},
        ],
    )?;
    Ok(recipe)
}

/// Count every admitted ID after shutdown. A partial batch must remain buffered until then.
pub async fn finite_id_drain(engine: &Engine, yaml: &str) -> Result<String> {
    let recipe = parse(yaml)?;
    let count = recipe.traffic.records;
    let sink = recipe.services.backend.start(usize::from(count)).await?;
    let pipeline = Pipeline::start_observed(
        engine,
        "drain",
        &recipe.pipeline,
        json!({"backend":{"url":sink.url}}),
    )
    .await?;
    let admitted = pipeline.send_ids(count).await?;
    // A successful HTTP response acknowledges ingress. Also wait for the batch
    // processor to consume every request so the test actually drains buffered work.
    until(
        "batch processor to consume every admitted log",
        async || {
            let metrics = pipeline
                .session
                .client()
                .telemetry()
                .metrics(&MetricsOptions::default())
                .await?;
            Ok(metrics.metric_sets.iter().any(|set| {
                let attr = |key: &str| match set.attributes.get(key) {
                    Some(AttributeValue::String(s)) => Some(s.as_str()),
                    _ => None,
                };
                set.name == "channel.receiver"
                    && attr("pipeline.id") == Some("drain")
                    && attr("node.id") == Some("batch")
                    && attr("channel.kind") == Some("pdata")
                    && set.metrics.iter().any(|m| {
                        m.metadata.name == "messages"
                            && matches!(m.attributes.get("signal"), Some(AttributeValue::String(s)) if s == "logs")
                            && m.value == MetricValue::U64(admitted.len() as u64)
                    })
            }))
        },
    )
    .await?;
    ensure!(
        sink.requests() == 0,
        "partial batch escaped before shutdown"
    );
    pipeline.shutdown().await?;
    verify_delivery(admitted, sink.ids().await?)?;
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
        let _ = parse(YAML)?;
        for (from, to) in [
            ("records: 7", "records: 64"),
            ("to: buffer", "to: out"),
            ("wait_for_result: false", "wait_for_result: true"),
            ("delivery: none", "delivery: exactly-once"),
            ("kind: observer-continuity", "kind: ignored"),
        ] {
            assert!(parse(&YAML.replace(from, to)).is_err(), "{from}");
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
