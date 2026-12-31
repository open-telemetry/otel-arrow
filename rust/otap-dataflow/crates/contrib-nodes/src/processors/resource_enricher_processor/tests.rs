// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Tests for the resource enricher processor, run against the test-only
//! `metadata_lookup` provider.

use super::*;
use bytes::BytesMut;
use otel_arrow_dfe_engine::capability::metadata::metadata_lookup::IndexSpec;
use otel_arrow_dfe_engine::capability::metadata::{
    EnrichmentRecord, EnrichmentValue, KeyScalar, Scalar,
};
use otel_arrow_dfe_engine::context::ControllerContext;
use otel_arrow_dfe_engine::testing::capability::metadata_lookup::TestMetadataProvider;
use otel_arrow_dfe_engine::testing::{node::test_node, processor::TestRuntime};
use otel_arrow_dfe_pdata::TryIntoWithOptions;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::ExportLogsServiceRequest,
    common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value},
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
    resource::v1::Resource,
};
use otel_arrow_dfe_pdata::{OtapArrowRecords, OtlpProtoBytes, TryFromWithOptions};
use otel_arrow_dfe_pdata_codec::OtapPayload;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use prost::Message as _;
use serde_json::json;
use std::collections::HashMap;

const TEST_ID: &str = "test.id";
const POD_UID: &str = "k8s.pod.uid";
const POD_NAME: &str = "k8s.pod.name";
const PID: &str = "process.pid";
const RESTARTS: &str = "k8s.container.restart_count";

type Attrs = HashMap<String, any_value::Value>;

fn provider() -> TestMetadataProvider {
    TestMetadataProvider::new(&[POD_UID, POD_NAME, PID, RESTARTS], &["k8s.pod.label."])
}

fn str_value(s: &str) -> EnrichmentValue {
    EnrichmentValue::Scalar(Scalar::Str(s.to_owned()))
}

fn pod_record(name: &str) -> EnrichmentRecord {
    HashMap::from([(POD_NAME.to_owned(), str_value(name))])
}

fn kv_str(key: &str, value: &str) -> KeyValue {
    KeyValue::new(key, AnyValue::new_string(value))
}

/// One resource per entry, each with a `test.id` attribute and two log
/// records, so resource IDs repeat in the root batch.
fn logs_request(resources: Vec<(&str, Vec<KeyValue>)>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest::new(
        resources
            .into_iter()
            .map(|(id, mut attrs)| {
                attrs.push(kv_str(TEST_ID, id));
                ResourceLogs::new(
                    Resource {
                        attributes: attrs,
                        ..Default::default()
                    },
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        (0..2)
                            .map(|i| {
                                LogRecord::build()
                                    .time_unix_nano(1u64 + i)
                                    .severity_number(SeverityNumber::Info)
                                    .event_name("")
                                    .finish()
                            })
                            .collect::<Vec<_>>(),
                    )],
                )
            })
            .collect::<Vec<_>>(),
    )
}

fn encode(request: &ExportLogsServiceRequest) -> OtlpProtoBytes {
    let mut bytes = BytesMut::new();
    request.encode(&mut bytes).expect("encode");
    OtlpProtoBytes::ExportLogsRequest(bytes.freeze())
}

fn to_records(request: &ExportLogsServiceRequest) -> OtapArrowRecords {
    let payload: OtapPayload = encode(request).into();
    payload.try_into_with_default().expect("convert to records")
}

/// Resource attributes per resource, keyed by the `test.id` attribute.
fn resource_attrs_of_request(request: &ExportLogsServiceRequest) -> HashMap<String, Attrs> {
    request
        .resource_logs
        .iter()
        .map(|rl| {
            let attrs: Attrs = rl
                .resource
                .as_ref()
                .expect("resource")
                .attributes
                .iter()
                .filter_map(|kv| Some((kv.key.clone(), kv.value.as_ref()?.value.clone()?)))
                .collect();
            let Some(any_value::Value::StringValue(id)) = attrs.get(TEST_ID).cloned() else {
                panic!("resource without {TEST_ID}");
            };
            (id, attrs)
        })
        .collect()
}

fn resource_attrs(records: OtapArrowRecords) -> HashMap<String, Attrs> {
    let OtlpProtoBytes::ExportLogsRequest(bytes) =
        OtlpProtoBytes::try_from_with_default(records).expect("convert to otlp")
    else {
        panic!("unexpected otlp variant");
    };
    resource_attrs_of_request(&ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode"))
}

fn plan(config: Value) -> Plan {
    Config::parse(&config).expect("valid config").compile()
}

fn run(
    records: &mut OtapArrowRecords,
    plan: &Plan,
    provider: &TestMetadataProvider,
) -> EnrichStats {
    let lookup = provider
        .capabilities()
        .require_shared::<MetadataLookupCap>()
        .expect("metadata_lookup binding");
    enrich::enrich(records, plan, lookup.as_ref()).expect("enrich")
}

fn s(value: &str) -> any_value::Value {
    any_value::Value::StringValue(value.to_owned())
}

/// Scenario: Three resources: one has no source attribute, and two carry
/// different `k8s.pod.uid` values that map to different records. Run on a
/// plain batch and on the same batch after transport-optimized (delta)
/// encoding.
/// Guarantees: Each matched resource gets its own record's value, the
/// unmatched resource is unchanged, counts are 2 hits, 1 no_rule, and 2
/// writes, and the result is the same with or without delta-encoded IDs.
#[test]
fn writes_per_resource_values_on_plain_and_delta_encoded_batches() {
    let provider = provider();
    provider.insert(&[(POD_UID, KeyScalar::Str("uid-1"))], pod_record("pod-1"));
    provider.insert(&[(POD_UID, KeyScalar::Str("uid-2"))], pod_record("pod-2"));
    let plan = plan(json!({
        "associations": [{"sources": [{"from": "resource_attribute", "name": POD_UID}]}],
        "attributes": [POD_NAME]
    }));
    let request = logs_request(vec![
        ("r0", vec![]),
        ("r1", vec![kv_str(POD_UID, "uid-1")]),
        ("r2", vec![kv_str(POD_UID, "uid-2")]),
    ]);

    for delta_encoded in [false, true] {
        let mut records = to_records(&request);
        if delta_encoded {
            records
                .encode_transport_optimized()
                .expect("transport encode");
        }
        let stats = run(&mut records, &plan, &provider);
        assert_eq!(
            stats,
            EnrichStats {
                hit: 2,
                no_rule: 1,
                written: 2,
                ..EnrichStats::default()
            },
            "delta_encoded={delta_encoded}"
        );
        let out = resource_attrs(records);
        assert_eq!(out["r0"].get(POD_NAME), None);
        assert_eq!(out["r1"].get(POD_NAME), Some(&s("pod-1")));
        assert_eq!(out["r2"].get(POD_NAME), Some(&s("pod-2")));
        assert_eq!(out["r1"].get(POD_UID), Some(&s("uid-1")));
    }
}

/// Scenario: A matched resource already has the destination attribute
/// `k8s.pod.name = "old"`, under each conflict policy.
/// Guarantees: `keep_existing` keeps "old" and counts `kept`; `overwrite`
/// replaces it with the record value and counts `overwritten`; neither
/// produces a duplicate attribute.
#[test]
fn conflict_policy_keeps_or_overwrites_existing_attribute() {
    let provider = provider();
    provider.insert(&[(POD_UID, KeyScalar::Str("uid-1"))], pod_record("pod-1"));
    let request = logs_request(vec![(
        "r0",
        vec![kv_str(POD_UID, "uid-1"), kv_str(POD_NAME, "old")],
    )]);

    for (policy, expected_name, expected_stats) in [
        (
            "keep_existing",
            "old",
            EnrichStats {
                hit: 1,
                kept: 1,
                ..EnrichStats::default()
            },
        ),
        (
            "overwrite",
            "pod-1",
            EnrichStats {
                hit: 1,
                overwritten: 1,
                ..EnrichStats::default()
            },
        ),
    ] {
        let plan = plan(json!({
            "associations": [{"sources": [{"from": "resource_attribute", "name": POD_UID}]}],
            "attributes": [POD_NAME],
            "conflict_policy": policy
        }));
        let mut records = to_records(&request);
        let stats = run(&mut records, &plan, &provider);
        assert_eq!(stats, expected_stats, "{policy}");

        let OtlpProtoBytes::ExportLogsRequest(bytes) =
            OtlpProtoBytes::try_from_with_default(records).expect("convert to otlp")
        else {
            panic!("unexpected otlp variant");
        };
        let decoded = ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode");
        let names: Vec<_> = decoded.resource_logs[0]
            .resource
            .as_ref()
            .expect("resource")
            .attributes
            .iter()
            .filter(|kv| kv.key == POD_NAME)
            .collect();
        assert_eq!(names.len(), 1, "{policy}");
        assert_eq!(
            names[0].value.as_ref().and_then(|v| v.value.clone()),
            Some(s(expected_name)),
            "{policy}"
        );
    }
}

/// Scenario: The first rule (`k8s.pod.uid`) has its source present but the
/// provider has no record for it, while the second rule (`k8s.pod.name`)
/// would hit.
/// Guarantees: First match wins even on a miss: the lookup counts as `miss`,
/// no fallback to the second rule happens, and the resource attributes batch
/// is left exactly as it was.
#[test]
fn first_matching_rule_wins_even_on_miss() {
    let provider = provider();
    provider.insert(&[(POD_NAME, KeyScalar::Str("pod-1"))], pod_record("pod-1"));
    let plan = plan(json!({
        "associations": [
            {"sources": [{"from": "resource_attribute", "name": POD_UID}]},
            {"sources": [{"from": "resource_attribute", "name": POD_NAME}]}
        ],
        "attributes": [{"from": POD_NAME, "to": "service.name"}]
    }));
    let mut records = to_records(&logs_request(vec![(
        "r0",
        vec![kv_str(POD_UID, "unknown"), kv_str(POD_NAME, "pod-1")],
    )]));
    let before = records
        .get(ArrowPayloadType::ResourceAttrs)
        .expect("resource attrs")
        .clone();

    let stats = run(&mut records, &plan, &provider);

    assert_eq!(
        stats,
        EnrichStats {
            miss: 1,
            ..EnrichStats::default()
        }
    );
    assert_eq!(records.get(ArrowPayloadType::ResourceAttrs), Some(&before));
}

/// Scenario: Resources are keyed by the integer attribute `process.pid`. One
/// has pid 42 (Int), one has pid "42" (Str), one has a double pid. The record
/// has a string field written under a new name, an int field, an array field,
/// and lacks one configured field.
/// Guarantees: Only the Int 42 resource matches (a Str "42" key misses and a
/// double source counts as `no_rule`); the renamed string and the int are
/// written with their types; the array and the absent field are skipped.
#[test]
fn typed_keys_and_values_rename_and_skips() {
    let provider = provider();
    provider.insert(
        &[(PID, KeyScalar::Int(42))],
        HashMap::from([
            ("k8s.pod.label.app".to_owned(), str_value("checkout")),
            (RESTARTS.to_owned(), EnrichmentValue::Scalar(Scalar::Int(3))),
            (
                "k8s.pod.label.tier".to_owned(),
                EnrichmentValue::Array(vec![Scalar::Str("a".to_owned())]),
            ),
        ]),
    );
    let plan = plan(json!({
        "associations": [{"sources": [{"from": "resource_attribute", "name": PID}]}],
        "attributes": [
            {"from": "k8s.pod.label.app", "to": "service.name"},
            RESTARTS,
            "k8s.pod.label.tier",
            POD_NAME
        ]
    }));
    let mut records = to_records(&logs_request(vec![
        ("int", vec![KeyValue::new(PID, AnyValue::new_int(42))]),
        ("str", vec![kv_str(PID, "42")]),
        (
            "double",
            vec![KeyValue::new(PID, AnyValue::new_double(42.0))],
        ),
    ]));

    let stats = run(&mut records, &plan, &provider);

    assert_eq!(
        stats,
        EnrichStats {
            hit: 1,
            miss: 1,
            no_rule: 1,
            written: 2,
            ..EnrichStats::default()
        }
    );
    let out = resource_attrs(records);
    assert_eq!(out["int"].get("service.name"), Some(&s("checkout")));
    assert_eq!(
        out["int"].get(RESTARTS),
        Some(&any_value::Value::IntValue(3))
    );
    assert_eq!(out["int"].get("k8s.pod.label.app"), None);
    assert_eq!(out["int"].get("k8s.pod.label.tier"), None);
    assert_eq!(out["int"].get(POD_NAME), None);
    for id in ["str", "double"] {
        assert_eq!(out[id].len(), 2, "{id} should only keep its own attributes");
    }
}

fn node_config(config: Value) -> Arc<NodeUserConfig> {
    let mut node_config = NodeUserConfig::new_processor_config(RESOURCE_ENRICHER_PROCESSOR_URN);
    node_config.config = config;
    Arc::new(node_config)
}

fn pipeline_ctx() -> PipelineContext {
    ControllerContext::new(TelemetryRegistryHandle::new()).pipeline_context_with(
        "grp".into(),
        "pipeline".into(),
        0,
        1,
        0,
    )
}

fn uid_config(attribute: &str) -> Value {
    json!({
        "associations": [{"sources": [{"from": "resource_attribute", "name": POD_UID}]}],
        "attributes": [attribute]
    })
}

/// Scenario: The processor is built with a config naming an attribute the
/// provider does not know, and with no `metadata_lookup` binding.
/// Guarantees: Both fail node construction with a config error that names the
/// cause, and no spec is left registered with the provider.
#[test]
fn construction_fails_on_unknown_name_or_missing_binding() {
    let provider = provider();
    let rt: TestRuntime<OtapPdata> = TestRuntime::new();

    let unknown = create_resource_enricher_processor(
        pipeline_ctx(),
        test_node("resource-enricher"),
        node_config(uid_config("k8s.deployment.name")),
        rt.config(),
        &provider.capabilities(),
    );
    let Err(ConfigError::InvalidUserConfig { error }) = unknown else {
        panic!("expected a config error for an unknown record field");
    };
    assert!(error.contains("k8s.deployment.name"), "{error}");

    let unbound = create_resource_enricher_processor(
        pipeline_ctx(),
        test_node("resource-enricher"),
        node_config(uid_config(POD_NAME)),
        rt.config(),
        &Capabilities::empty(),
    );
    let Err(ConfigError::InvalidUserConfig { error }) = unbound else {
        panic!("expected a config error without a binding");
    };
    assert!(error.contains("metadata_lookup"), "{error}");
    assert_eq!(provider.registrant_count(), 0);
}

/// Scenario: A processor registers its spec at build, then gets a valid
/// reload that writes a different field, then an invalid reload naming an
/// unknown field, processing a batch after each; then it is dropped.
/// Guarantees: The spec is registered under the node's registrant at build;
/// a valid reload replaces the spec and the next batch uses the new plan; an
/// invalid reload keeps the previous spec and plan without stopping the
/// node; dropping the processor removes its spec.
#[test]
fn registers_spec_and_applies_only_valid_reloads() {
    let provider = provider();
    provider.insert(
        &[(POD_UID, KeyScalar::Str("uid-1"))],
        HashMap::from([
            (POD_NAME.to_owned(), str_value("pod-1")),
            ("k8s.pod.label.app".to_owned(), str_value("checkout")),
        ]),
    );
    let ctx = pipeline_ctx();
    let registrant = RegistrantId::from_context(&ctx);
    let rt: TestRuntime<OtapPdata> = TestRuntime::new();
    let processor = create_resource_enricher_processor(
        ctx,
        test_node("resource-enricher"),
        node_config(uid_config(POD_NAME)),
        rt.config(),
        &provider.capabilities(),
    )
    .expect("create processor");
    let spec = |field: &str| IndexSpec {
        key_shapes: vec![
            otel_arrow_dfe_engine::capability::metadata::metadata_lookup::KeyShape::Composite(
                vec![POD_UID.to_owned()],
            ),
        ],
        record_fields: vec![field.to_owned()],
    };
    assert_eq!(provider.spec(&registrant), Some(spec(POD_NAME)));

    let request = logs_request(vec![("r0", vec![kv_str(POD_UID, "uid-1")])]);
    let observer = provider.clone();
    let reg = registrant.clone();
    rt.set_processor(processor)
        .run_test(move |mut ctx| async move {
            let mut outputs = Vec::new();
            for config in [uid_config("k8s.pod.label.app"), uid_config("k8s.unknown")] {
                ctx.process(Message::Control(NodeControlMsg::Config { config }))
                    .await
                    .expect("reload must not stop the node");
                assert_eq!(observer.spec(&reg), Some(spec("k8s.pod.label.app")));

                ctx.process(Message::PData(OtapPdata::new_default(
                    encode(&request).into(),
                )))
                .await
                .expect("process");
                let out = ctx.drain_pdata().await;
                let (_, payload) = out.into_iter().next().expect("one output").into_parts();
                let otlp: OtlpProtoBytes = payload.try_into_with_default().expect("to otlp");
                let OtlpProtoBytes::ExportLogsRequest(bytes) = otlp else {
                    panic!("unexpected otlp variant");
                };
                outputs.push(resource_attrs_of_request(
                    &ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode"),
                ));
            }
            for out in outputs {
                assert_eq!(out["r0"].get("k8s.pod.label.app"), Some(&s("checkout")));
                assert_eq!(out["r0"].get(POD_NAME), None);
            }
        })
        .validate(|_| async move {});

    assert_eq!(provider.registrant_count(), 0);
}
