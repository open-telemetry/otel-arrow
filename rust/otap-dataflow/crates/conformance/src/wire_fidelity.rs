// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Round-trip structured logs through a real OTAP exporter and receiver.
//! Compare decoded OTLP values, independent of transport batching and map order.

use crate::scenario::{
    Delivery, Diagnostic, Experiment,
    Phase::{Delivered, Ready},
    Pipeline, Rule, Service, Services, Trace, Traffic,
};
use anyhow::{Context, Result, bail, ensure};
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::ExportLogsServiceRequest as Batch,
    common::v1::{
        AnyValue, ArrayValue, InstrumentationScope, KeyValue, KeyValueList,
        any_value::Value as Field,
    },
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    resource::v1::Resource,
};
use otel_arrow_dfe_validation::deployment::Engine;
use prost::Message;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[cfg(test)]
const YAML: &str = include_str!("../scenarios/wire-fidelity.yaml");
const ID: &str = "conformance.id";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    id: String,
    body: Value,
}

type Recipe = Experiment<Services, Traffic<Vec<Record>>>;

fn fidelity() -> Rule {
    Rule::RecordFidelity {
        match_by: "id".into(),
        preserve: ["attributes", "body", "resource", "scope"]
            .map(String::from)
            .into(),
        preserve_types: true,
        preserve_array_order: true,
        ignore_record_order: true,
    }
}

/// Reject a shortcut around the wire, an ambiguous identity or a weakened corpus.
fn parse(yaml: &str, trace: &mut Trace) -> Result<Recipe> {
    let recipe: Recipe = Experiment::parse(yaml)?;
    recipe.traffic.validate()?;
    ensure!(
        recipe.services.backend == Service::Accept,
        "expected an accepting OTLP backend"
    );
    let nodes = &recipe.pipeline["nodes"];
    let edges = recipe.pipeline["connections"]
        .as_array()
        .context("missing wire connections")?;
    ensure!(
        nodes["writer"]["type"] == "exporter:otap"
            && nodes["reader"]["type"] == "receiver:otap"
            && nodes["writer"]["config"]["grpc_endpoint"] == "http://{{ otap_address }}"
            && nodes["reader"]["config"]["listening_addr"] == "{{ otap_address }}"
            && nodes["reader"]["config"]["wait_for_result"] == true
            && nodes["input"]["config"]["protocols"]["http"]["wait_for_result"] == true
            && nodes["out"]["type"] == "exporter:otlp_http"
            && nodes["out"]["config"]["endpoint"] == "{{ backend.url }}"
            && edges.len() == 2
            && edges.contains(&json!({"from":"input","to":"writer"}))
            && edges.contains(&json!({"from":"reader","to":"out"})),
        "expected input -> OTAP writer and OTAP reader -> out"
    );
    let mut ids = BTreeSet::new();
    let records = &recipe.traffic.records;
    ensure!(
        records.len() <= 128
            && records
                .iter()
                .all(|r| !r.id.trim().is_empty() && ids.insert(&r.id))
            && records
                .iter()
                .any(|r| r.body.as_object().is_some_and(|m| !m.is_empty()))
            && records
                .iter()
                .any(|r| r.body.as_array().is_some_and(|a| a.len() >= 2)),
        "wire workload requires distinct IDs, a map and an ordered array (128 records max)"
    );
    *trace = recipe.validate(
        [(Ready, Rule::PipelineReady {})],
        [
            (Delivered, Rule::AllInputsAcknowledged {}),
            (Delivered, fidelity()),
            (Delivered, Rule::delivery("backend", Delivery::ExactlyOnce)),
        ],
        &[(
            Delivered,
            Diagnostic::ExportRequests {
                service: "backend".into(),
            },
        )],
    )?;
    Ok(recipe)
}

/// Translate YAML scalar types without stringifying numbers or nested bodies.
fn otlp(value: &Value) -> Result<AnyValue> {
    let field = match value {
        Value::String(s) => Field::StringValue(s.clone()),
        Value::Bool(b) => Field::BoolValue(*b),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Field::IntValue(i),
            None if n.is_u64() => anyhow::bail!("integer outside OTLP i64 range"),
            None => Field::DoubleValue(n.as_f64().context("invalid double")?),
        },
        Value::Array(values) => Field::ArrayValue(ArrayValue {
            values: values.iter().map(otlp).collect::<Result<_>>()?,
        }),
        Value::Object(fields) => Field::KvlistValue(KeyValueList {
            values: fields
                .iter()
                .map(|(key, v)| {
                    Ok(KeyValue {
                        key: key.clone(),
                        value: Some(otlp(v)?),
                    })
                })
                .collect::<Result<_>>()?,
        }),
        Value::Null => bail!("null is not a supported log field"),
    };
    Ok(AnyValue { value: Some(field) })
}

fn workload(records: &[Record], marker: &str) -> Result<Batch> {
    let logs = records
        .iter()
        .map(|record| {
            Ok(LogRecord {
                body: Some(otlp(&record.body)?),
                attributes: vec![
                    KeyValue {
                        key: ID.into(),
                        value: Some(otlp(&json!(record.id))?),
                    },
                    KeyValue {
                        key: "test.run".into(),
                        value: Some(otlp(&json!(marker))?),
                    },
                ],
                ..Default::default()
            })
        })
        .collect::<Result<_>>()?;
    Ok(Batch {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(otlp(&json!("wire-test"))?),
                }],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "conformance".into(),
                    version: "1".into(),
                    ..Default::default()
                }),
                log_records: logs,
                ..Default::default()
            }],
            ..Default::default()
        }],
    })
}

/// Map order is immaterial at every nesting level. Arrays keep their original order.
fn normalize(value: &mut AnyValue) {
    match &mut value.value {
        Some(Field::KvlistValue(map)) => normalize_keys(&mut map.values),
        Some(Field::ArrayValue(array)) => array.values.iter_mut().for_each(normalize),
        _ => {}
    }
}

fn normalize_keys(entries: &mut [KeyValue]) {
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    entries
        .iter_mut()
        .filter_map(|e| e.value.as_mut())
        .for_each(normalize);
}

#[derive(PartialEq)]
struct Fields {
    body: Option<AnyValue>,
    attributes: Vec<KeyValue>,
    resource: Option<Resource>,
    scope: Option<InstrumentationScope>,
}

/// Flatten only OTLP grouping boundaries. A repeated ID must never overwrite a lost one.
fn index(batches: Vec<Batch>) -> Result<BTreeMap<String, Fields>> {
    let mut indexed = BTreeMap::new();
    for mut resource in batches.into_iter().flat_map(|b| b.resource_logs) {
        if let Some(r) = &mut resource.resource {
            normalize_keys(&mut r.attributes);
        }
        for mut scope in resource.scope_logs {
            if let Some(s) = &mut scope.scope {
                normalize_keys(&mut s.attributes);
            }
            for mut log in scope.log_records {
                normalize_keys(&mut log.attributes);
                if let Some(body) = &mut log.body {
                    normalize(body);
                }
                let id = log
                    .attributes
                    .iter()
                    .find(|a| a.key == ID)
                    .and_then(|a| a.value.as_ref())
                    .and_then(|v| v.value.as_ref());
                let Some(Field::StringValue(id)) = id else {
                    bail!("log missing {ID}")
                };
                let id = id.clone();
                let fields = Fields {
                    body: log.body,
                    attributes: log.attributes,
                    resource: resource.resource.clone(),
                    scope: scope.scope.clone(),
                };
                ensure!(
                    indexed.insert(id.clone(), fields).is_none(),
                    "duplicate log {id}"
                );
            }
        }
    }
    Ok(indexed)
}

fn verify(sent: Batch, received: Result<Vec<Batch>>, trace: &mut Trace) -> Result<()> {
    let expected = index(vec![sent])?;
    let actual = trace.assertion(
        Delivered,
        Rule::delivery("backend", Delivery::ExactlyOnce),
        received.and_then(index).and_then(|actual| {
            ensure!(
                expected.keys().eq(actual.keys()),
                "expected log IDs {:?}, received {:?}",
                expected.keys(),
                actual.keys()
            );
            Ok(actual)
        }),
    )?;
    trace.assertion(Delivered, fidelity(), compare_fields(expected, actual))
}

/// Compare only after proving an exact, duplicate-free match of the ID sets.
fn compare_fields(
    expected: BTreeMap<String, Fields>,
    actual: BTreeMap<String, Fields>,
) -> Result<()> {
    for (id, expected) in expected {
        let record = &actual[&id];
        ensure!(
            record.body == expected.body,
            "log {id}: changed body, value type or array order"
        );
        ensure!(
            record.attributes == expected.attributes,
            "log {id}: changed attributes"
        );
        ensure!(
            record.resource == expected.resource,
            "log {id}: changed resource"
        );
        ensure!(record.scope == expected.scope, "log {id}: changed scope");
    }
    Ok(())
}

/// Inject one mixed batch and compare the entire captured stream after shutdown.
pub(super) async fn run(engine: &Engine, yaml: &str, trace: &mut Trace) -> Result<String> {
    let recipe = parse(yaml, trace)?;
    let records = recipe.traffic.records;
    let count = records.len();
    let backend = recipe.services.backend.start(count).await?;
    let pipeline = Pipeline::start(
        engine,
        "wire",
        &recipe.pipeline,
        json!({"backend":{"url":backend.url}}),
    )
    .await;
    trace.condition(Ready, Rule::PipelineReady {}, pipeline.is_ok())?;
    let pipeline = pipeline?;
    let batch = workload(&records, &pipeline.marker(0))?;
    trace.acknowledgement(
        Delivered,
        pipeline
            .send("structured logs", batch.encode_to_vec())
            .await,
    )?;
    pipeline.shutdown().await?;
    trace.sample(
        Delivered,
        Diagnostic::ExportRequests {
            service: "backend".into(),
        },
        Some(backend.requests() as u64),
    );
    verify(batch, backend.batches().await, trace)?;
    Ok(format!(
        "{count} structured logs crossed OTAP once each. Typed bodies, array order, attributes, resource and scope matched."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: an edited recipe removes the OTAP hop, identity or type checks.
    /// Guarantees: the shortcut is refused before starting the engine.
    #[test]
    fn protects_the_wire_boundary() -> Result<()> {
        let _ = parse(YAML, &mut Trace::default())?;
        for (from, to) in [
            ("to: writer", "to: out"),
            ("id: array", "id: map"),
            ("preserve_types: true", "preserve_types: false"),
            ("body: [a, 1, true]", "body: 1"),
            ("delivery: exactly-once", "delivery: any"),
        ] {
            assert!(
                parse(&YAML.replace(from, to), &mut Trace::default()).is_err(),
                "{from}"
            );
        }
        Ok(())
    }

    /// Scenario: a structured body includes signed integers, doubles and an out-of-range value.
    /// Guarantees: the workload preserves each numeric type and rejects lossy conversions.
    #[test]
    fn preserves_number_types() -> Result<()> {
        assert_eq!(otlp(&json!(-3))?.value, Some(Field::IntValue(-3)));
        assert_eq!(otlp(&json!(0.25))?.value, Some(Field::DoubleValue(0.25)));
        assert!(otlp(&json!(u64::MAX)).is_err());
        Ok(())
    }

    /// Scenario: transport reorders records or map keys, loses IDs or changes fields.
    /// Guarantees: only semantically equivalent records pass, including array order and integer types.
    #[test]
    fn compares_by_id_and_preserves_typed_values() -> Result<()> {
        let mut trace = Trace::default();
        let original = workload(&parse(YAML, &mut trace)?.traffic.records, "run")?;
        let mut observed = original.clone();
        let scope = &mut observed.resource_logs[0].scope_logs[0];
        let Some(Field::KvlistValue(map)) = &mut scope.log_records[0].body.as_mut().unwrap().value
        else {
            panic!()
        };
        map.values.reverse();
        scope.log_records.reverse();
        verify(original.clone(), Ok(vec![observed]), &mut trace)?;
        for mutation in [
            "missing",
            "duplicate",
            "order",
            "type",
            "attribute",
            "resource",
            "scope",
        ] {
            let mut observed = original.clone();
            let resource = &mut observed.resource_logs[0];
            let scope = &mut resource.scope_logs[0];
            let logs = &mut scope.log_records;
            match mutation {
                "missing" => {
                    let _ = logs.pop();
                }
                "duplicate" => logs.push(logs[0].clone()),
                "order" => logs[1].body = Some(otlp(&json!([1, "a", true]))?),
                "type" => logs[1].body = Some(otlp(&json!(["a", "1", true]))?),
                "attribute" => logs[0].attributes.truncate(1),
                "resource" => resource.resource = None,
                _ => scope.scope = None,
            }
            assert!(
                verify(original.clone(), Ok(vec![observed]), &mut trace).is_err(),
                "{mutation}"
            );
        }
        Ok(())
    }
}
