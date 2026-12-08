// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_engine::{
    Interests,
    context::ControllerContext,
    control::{NackCause, NackMsg, pipeline_completion_msg_channel},
    testing::{
        processor::{TEST_OUT_PORT_NAME, TestRuntime},
        test_node,
    },
};
use otel_arrow_dfe_otap::testing::{TestCallData, next_ack, next_nack};
use otel_arrow_dfe_pdata::{
    proto::{
        OtlpProtoMessage,
        opentelemetry::{
            common::v1::{AnyValue, InstrumentationScope, KeyValue},
            logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
            resource::v1::Resource,
            trace::v1::{ResourceSpans, ScopeSpans, Span, TracesData},
        },
    },
    testing::round_trip::{otap_to_otlp, otlp_to_otap, to_otap_logs},
};
use otel_arrow_dfe_pdata_codec::CodecService;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use serde_json::json;
use std::collections::BTreeMap;

fn parsing_metric_points(registry: &TelemetryRegistryHandle) -> Vec<ParserMetricPoint> {
    metric_points_for(registry, "processor.log_parser")
        .into_iter()
        .filter(|point| point.field == "records")
        .collect()
}

/// Scenario: A parsed record has an unused sensitive value in an unrelated dictionary column.
/// Guarantees: Default sanitization removes the unused value; opting out retains the original buffer.
#[test]
fn test_sanitization_removes_unused_dictionary_values() {
    use arrow::{
        array::{Array, DictionaryArray, RecordBatch, StringArray, UInt8Array},
        datatypes::{Field, Schema, UInt8Type},
    };
    use otel_arrow_dfe_pdata::{proto::opentelemetry::arrow::v1::ArrowPayloadType, schema::consts};
    for skip in [false, true] {
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut config = parsing_config("json");
        let _ = config.as_object_mut().unwrap().remove("severity");
        config["skip_sanitize_result"] = skip.into();
        let processor = try_create_with_config(config, &runtime).unwrap();
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let mut batch = to_otap_logs(vec![
                    LogRecord::build()
                        .body(AnyValue::new_string(
                            r#"{"raw-data":"body","ts":"1970-01-01T00:00:02Z"}"#,
                        ))
                        .severity_text("INFO")
                        .finish(),
                ]);
                let root = batch.get(ArrowPayloadType::Logs).unwrap();
                let index = root.schema().index_of(consts::SEVERITY_TEXT).unwrap();
                let dictionary = DictionaryArray::<UInt8Type>::try_new(
                    UInt8Array::from(vec![0]),
                    Arc::new(StringArray::from(vec!["INFO", "secret-unused-value"])),
                )
                .unwrap();
                let mut fields = root.schema().fields().to_vec();
                fields[index] = Arc::new(Field::new(
                    consts::SEVERITY_TEXT,
                    dictionary.data_type().clone(),
                    true,
                ));
                let mut columns = root.columns().to_vec();
                columns[index] = Arc::new(dictionary);
                let root = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
                batch.set(ArrowPayloadType::Logs, root).unwrap();
                ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                    .await
                    .unwrap();
                let mut outputs = ctx.drain_pdata().await;
                assert_eq!(outputs.len(), 1);
                let batch = outputs
                    .pop()
                    .unwrap()
                    .payload()
                    .try_into_otap(&CodecService::new().unwrap())
                    .unwrap();
                let root = batch.get(ArrowPayloadType::Logs).unwrap();
                let dictionary = root
                    .column_by_name(consts::SEVERITY_TEXT)
                    .unwrap()
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .unwrap();
                let values = dictionary
                    .values()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap();
                assert_eq!(
                    values
                        .iter()
                        .flatten()
                        .any(|value| value == "secret-unused-value"),
                    skip
                );
            })
            .validate(|_ctx| async {});
    }
}

/// Scenario: Processor-only settings, old wrappers and query settings reach both config paths.
/// Guarantees: Sanitization is enabled by default and unsupported or mistyped settings fail early.
#[test]
fn test_strict_processor_configuration() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let config = parsing_config("json");
    assert!(parse_config(&config).unwrap().1);
    for skip in [false, true] {
        let mut config = config.clone();
        config["skip_sanitize_result"] = skip.into();
        assert_eq!(parse_config(&config).unwrap().1, !skip);
        assert!(validate_log_parser_config(&config).is_ok());
        assert!(try_create_with_config(config, &runtime).is_ok());
    }
    for key in [
        "inbound_request_limit",
        "outbound_request_limit",
        "filter_attribute_keys_case_sensitive",
        "opl_query",
        "parse_logs",
        "unknown",
    ] {
        let mut invalid = config.clone();
        invalid[key] = json!(1);
        assert!(validate_log_parser_config(&invalid).is_err(), "{key}");
        assert!(try_create_with_config(invalid, &runtime).is_err(), "{key}");
    }
    for invalid in [Value::Null, json!([]), json!({"parse_logs": config}), {
        let mut config = parsing_config("json");
        config["skip_sanitize_result"] = json!("false");
        config
    }] {
        assert!(validate_log_parser_config(&invalid).is_err());
        assert!(try_create_with_config(invalid, &runtime).is_err());
    }
}

/// Scenario: An empty logs payload arrives with an upstream delivery subscriber.
/// Guarantees: It completes locally exactly once without forwarding empty data or requesting drop decisions.
#[test]
fn test_empty_batch_completes_locally() {
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;
    let runtime = TestRuntime::<OtapPdata>::new();
    let processor = try_create_with_config(parsing_config("json"), &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(|mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(2);
            ctx.set_pipeline_completion_sender(completion_tx);
            let pdata = create_pdata_with_subscriber(
                to_otap_logs(Vec::new()),
                Interests::ACKS | Interests::NACKS,
                7,
                999,
            );
            ctx.process(Message::PData(pdata)).await.unwrap();
            assert!(ctx.drain_pdata().await.is_empty());
            match completion_rx.try_recv().unwrap() {
                PipelineCompletionMsg::DeliverAck { mut ack } => {
                    assert_eq!(ack.accepted.num_items(), 0);
                    assert_eq!(ack.accepted.signal_type(), SignalType::Logs);
                }
                other => panic!("unexpected completion {other:?}"),
            }
            assert!(completion_rx.try_recv().is_err());
        })
        .validate(|_ctx| async {});
    let registry = TelemetryRegistryHandle::new();
    let controller = ControllerContext::new(registry);
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let parser = LogParserProcessor::from_config(&pipeline, &parsing_config("json")).unwrap();
    assert!(!parser.runtime_requirements().makes_drop_decisions);
}

/// Scenario: Real parser and OPL factories process valid and malformed records in sequence.
/// Guarantees: OPL filters the mapped body, malformed input survives, and delivery subscribers remain downstream-owned.
#[cfg(feature = "transform")]
#[test]
fn test_parser_to_opl_pipeline() {
    use crate::processors::transform_processor::TRANSFORM_PROCESSOR_FACTORY;
    use std::{cell::RefCell, rc::Rc};
    let parsed = Rc::new(RefCell::new(None));
    let result = parsed.clone();
    let runtime = TestRuntime::<OtapPdata>::new();
    let processor = try_create_with_config(parsing_config("json"), &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (sender, mut completion) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(sender);
            let records = [
                r#"{"raw-data":"keep","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
                r#"{"raw-data":"drop","ts":"1970-01-01T00:00:02Z","sev":"INFO"}"#,
                "malformed",
            ]
            .into_iter()
            .map(|body| LogRecord::build().body(AnyValue::new_string(body)).finish())
            .collect();
            ctx.process(Message::PData(create_pdata_with_subscriber(
                to_otap_logs(records),
                Interests::ACKS | Interests::NACKS,
                7,
                999,
            )))
            .await
            .unwrap();
            assert!(completion.try_recv().is_err());
            let mut output = ctx.drain_pdata().await;
            assert_eq!(output.len(), 1);
            *result.borrow_mut() = output.pop();
        })
        .validate(|_ctx| async {});
    let input = parsed.borrow_mut().take().unwrap();
    let runtime = TestRuntime::<OtapPdata>::new();
    let controller = ControllerContext::new(runtime.metrics_registry());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(TRANSFORM_PROCESSOR_FACTORY.name);
    node.config = json!({"opl_query": "logs | where body != \"drop\""});
    node.default_output = Some(TEST_OUT_PORT_NAME.into());
    let processor = (TRANSFORM_PROCESSOR_FACTORY.create)(
        pipeline,
        test_node("transform"),
        Arc::new(node),
        runtime.config(),
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
    .unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (sender, mut completion) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(sender);
            ctx.process(Message::PData(input)).await.unwrap();
            assert!(completion.try_recv().is_err());
            let mut output = ctx.drain_pdata().await;
            assert_eq!(output.len(), 1);
            let output = output.pop().unwrap();
            let batch = output
                .clone()
                .payload()
                .try_into_otap(&CodecService::new().unwrap())
                .unwrap();
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&batch) else {
                panic!("expected logs")
            };
            let records = &logs.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].body, Some(AnyValue::new_string("keep")));
            assert_eq!(records[1].body, Some(AnyValue::new_string("malformed")));
            assert_eq!(next_ack(AckMsg::new(output.clone())).unwrap().0, 999);
            for permanent in [false, true] {
                let nack = if permanent {
                    NackMsg::new_permanent_with_cause(
                        "downstream",
                        output.clone(),
                        NackCause::Refused,
                    )
                } else {
                    NackMsg::new_with_cause("downstream", output.clone(), NackCause::Refused)
                };
                let (node, nack) = next_nack(nack).unwrap();
                assert_eq!(node, 999);
                assert_eq!(nack.permanent, permanent);
            }
        })
        .validate(|_ctx| async {});
}

fn set_pdata_sender(
    port_name: &'static str,
    processor: &mut ProcessorWrapper<OtapPdata>,
) -> otel_arrow_dfe_channel::mpsc::Receiver<OtapPdata> {
    use otel_arrow_dfe_engine::{
        local::message::LocalSender, message::Sender, node::NodeWithPDataSender,
    };
    let (sender, receiver) = otel_arrow_dfe_channel::mpsc::Channel::new(1);
    processor
        .set_pdata_sender(
            test_node("downstream"),
            port_name.into(),
            Sender::Local(LocalSender::mpsc(sender)),
        )
        .unwrap();
    receiver
}
#[derive(Debug, PartialEq, Eq)]
struct ParserMetricPoint {
    field: String,
    attributes: BTreeMap<String, String>,
    value: u64,
}

fn parser_metric_points(telemetry_registry: &TelemetryRegistryHandle) -> Vec<ParserMetricPoint> {
    metric_points_for(telemetry_registry, "processor.log_parser")
}

fn metric_points_for(
    telemetry_registry: &TelemetryRegistryHandle,
    metric_set: &str,
) -> Vec<ParserMetricPoint> {
    let mut points = Vec::new();
    telemetry_registry.visit_current_metrics_with_item_attrs(
        |descriptor, _entity_attributes, item_attributes, metrics| {
            if descriptor.name != metric_set {
                return;
            }

            let attributes = item_attributes
                .iter()
                .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
                .collect::<BTreeMap<_, _>>();
            for (field, value) in metrics {
                points.push(ParserMetricPoint {
                    field: field.name.to_string(),
                    attributes: attributes.clone(),
                    value: value.to_u64_lossy(),
                });
            }
        },
        false,
    );
    points
}

fn parser_metric_value(
    points: &[ParserMetricPoint],
    field: &str,
    expected_attributes: &[(&str, &str)],
) -> Option<u64> {
    points
        .iter()
        .find(|point| {
            point.field == field
                && expected_attributes.iter().all(|(key, value)| {
                    point.attributes.get(*key).map(String::as_str) == Some(*value)
                })
        })
        .map(|point| point.value)
}

/// Helper to create pdata with subscribers for testing Ack/Nack
fn create_pdata_with_subscriber(
    otap_batch: OtapArrowRecords,
    interests: Interests,
    call_data_id: u64,
    node_id: usize,
) -> OtapPdata {
    OtapPdata::new_default(otap_batch.into()).test_subscribe_to(
        interests,
        TestCallData::new_with(call_data_id, 0).into(),
        node_id,
    )
}

fn try_create_with_config(
    config: Value,
    runtime: &TestRuntime<OtapPdata>,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let mut node_config = NodeUserConfig::new_processor_config(LOG_PARSER_PROCESSOR_URN);
    node_config.config = config;
    node_config.default_output = Some(TEST_OUT_PORT_NAME.into());

    let telemetry_registry_handle = runtime.metrics_registry();
    let controller_context = ControllerContext::new(telemetry_registry_handle);
    let pipeline_context =
        controller_context.pipeline_context_with("group_id".into(), "pipeline_id".into(), 0, 1, 0);
    let node_id = test_node("log-parser-processor");
    create_log_parser_processor(
        pipeline_context,
        node_id,
        Arc::new(node_config),
        runtime.config(),
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
}

fn parsing_config(format: &str) -> Value {
    let prefix = if format == "json" { "/" } else { "" };
    let mut parsing = json!({
        "format": format, "on_error": "preserve",
        "timestamp": {"source": format!("{prefix}ts"), "format": "rfc3339", "on_missing": "observed"},
        "severity": {"source": format!("{prefix}sev"), "mapping": {"ERROR":17,"INFO":9}},
        "limits": {"max_input_bytes":1048576,"max_scratch_bytes":8388608,
            "max_pattern_bytes":4096,"max_compiled_regex_bytes":1048576,"max_json_depth":32,"max_entries":4096}
    });
    match format {
        "regex" => {
            parsing["pattern"] = r"(?s)^START: (?P<ts>\S+) (?P<sev>\S+) (?P<message>.*)$".into()
        }
        "csv" => {
            parsing["columns"] = json!(["ts", "sev", "raw-data"]);
            parsing["delimiter"] = ",".into();
            parsing["header"] = "none".into();
            parsing["body"] = json!({"source":"raw-data"});
        }
        _ => parsing["body"] = json!({"source":"/raw-data"}),
    }
    parsing
}

/// Scenario: A large batch contains accepted near-limit records and malformed neighbors.
/// Guarantees: Another same-core task progresses while one atomic output preserves order and delivery context.
#[test]
fn test_parse_logs_cooperative_progress_and_atomic_output() {
    use std::{cell::Cell, rc::Rc};
    let runtime = TestRuntime::<OtapPdata>::new();
    let text = "x".repeat(64 * 1024);
    let input = json!({"raw-data":text,"sev":"INFO"}).to_string();
    let mut config = parsing_config("json");
    config["limits"]["max_input_bytes"] = input.len().into();
    config["limits"]["max_entries"] = 8.into();
    let processor = try_create_with_config(config, &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            let records: Vec<_> = (0..128)
                .map(|row| {
                    let mut record = LogRecord::build()
                        .body(AnyValue::new_string(if row % 17 == 0 {
                            "malformed"
                        } else {
                            input.as_str()
                        }))
                        .finish();
                    record.observed_time_unix_nano = row + 1;
                    record
                })
                .collect();
            let mut expected = records.clone();
            for (row, record) in expected.iter_mut().enumerate() {
                if row % 17 != 0 {
                    record.body = Some(AnyValue::new_string(text.as_str()));
                    record.time_unix_nano = record.observed_time_unix_nano;
                    record.severity_text = "INFO".into();
                    record.severity_number = 9;
                }
            }
            let pdata = create_pdata_with_subscriber(
                to_otap_logs(records),
                Interests::ACKS | Interests::NACKS,
                7,
                999,
            );
            let done = Rc::new(Cell::new(false));
            let progress = Rc::new(Cell::new(0));
            let result = tokio::task::LocalSet::new()
                .run_until(async {
                    let observer = tokio::task::spawn_local({
                        let done = Rc::clone(&done);
                        let progress = Rc::clone(&progress);
                        async move {
                            while !done.get() {
                                progress.set(progress.get() + 1);
                                tokio::task::yield_now().await;
                            }
                        }
                    });
                    let result = ctx.process(Message::PData(pdata)).await;
                    done.set(true);
                    observer.await.unwrap();
                    result
                })
                .await;
            result.unwrap();
            assert!(
                progress.get() > 4,
                "near-limit records must leave scheduling opportunities"
            );
            assert!(completion_rx.try_recv().is_err());
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            let output = outputs.pop().unwrap();
            assert_eq!(next_ack(AckMsg::new(output.clone())).unwrap().0, 999);
            let batch = output
                .payload()
                .try_into_otap(&CodecService::new().unwrap())
                .unwrap();
            let OtlpProtoMessage::Logs(actual) = otap_to_otlp(&batch) else {
                panic!("expected logs")
            };
            assert_eq!(actual.resource_logs[0].scope_logs[0].log_records, expected);
        })
        .validate(|_ctx| async {});
}

/// Scenario: The caller cancels a large parser operation after several cooperative yields.
/// Guarantees: No partial output, early ACK or record counter escapes, and retained input remains unchanged.
#[test]
fn test_parse_logs_cooperative_cancellation_is_atomic() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let registry = runtime.metrics_registry();
    let reporter = runtime.metrics_reporter();
    let processor = try_create_with_config(parsing_config("json"), &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            let mut record = LogRecord::build()
                .body(AnyValue::new_string(r#"{"raw-data":"body","sev":"INFO"}"#))
                .finish();
            record.observed_time_unix_nano = 123;
            let batch = to_otap_logs(vec![record; 4096]);
            let retained = batch.clone();
            let original = retained.clone();
            let pdata =
                create_pdata_with_subscriber(batch, Interests::ACKS | Interests::NACKS, 1, 999);
            {
                let mut operation = Box::pin(ctx.process(Message::PData(pdata)));
                for _ in 0..4 {
                    assert!(futures::poll!(operation.as_mut()).is_pending());
                }
            }
            assert_eq!(retained, original);
            assert!(ctx.drain_pdata().await.is_empty());
            assert!(completion_rx.try_recv().is_err());
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_ctx| async move {
            registry.flush_pending_metrics().await.unwrap();
            assert!(parsing_metric_points(&registry).is_empty());
        });
}

/// Scenario: Each parsing format receives a good/bad/good batch with provenance and an ACK subscriber.
/// Guarantees: Only valid records change, full logical metadata and order survive, and no early ACK is sent.
#[test]
fn test_parse_logs_framed_batches() {
    for (format, input, body, text, number) in [
        (
            "regex",
            "START: 1970-01-01T00:00:02Z ERROR failure\n detail",
            "START: 1970-01-01T00:00:02Z ERROR failure\n detail",
            "ERROR",
            17,
        ),
        (
            "json",
            r#"{"raw-data":"failure","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
            "failure",
            "ERROR",
            17,
        ),
        (
            "csv",
            "1970-01-01T00:00:02Z,INFO,\"hello, \"\"world\"\"\"",
            "hello, \"world\"",
            "INFO",
            9,
        ),
    ] {
        let runtime = TestRuntime::<OtapPdata>::new();
        let node = include_str!("README.md")
            .split("```yaml")
            .skip(1)
            .map(|block| serde_yaml::from_str::<Value>(block.split("```").next().unwrap()).unwrap())
            .find(|node| node["config"]["format"] == format)
            .unwrap();
        let processor = try_create_with_config(node["config"].clone(), &runtime).unwrap();
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_pipeline_completion_sender(completion_tx);
                let mut records = Vec::new();
                for value in [input, "malformed", input] {
                    let mut record = LogRecord::build()
                        .body(AnyValue::new_string(value))
                        .finish();
                    record.observed_time_unix_nano = 3_000_000_000;
                    record.attributes = vec![
                        KeyValue::new("log.file.path", AnyValue::new_string("fixture.log")),
                        KeyValue::new("unrelated", AnyValue::new_string("retained")),
                    ];
                    records.push(record);
                }
                let mut expected = LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource {
                            attributes: vec![KeyValue::new(
                                "service.name",
                                AnyValue::new_string("fixture"),
                            )],
                            ..Default::default()
                        },
                        vec![ScopeLogs::new(
                            InstrumentationScope {
                                name: "fixture-scope".into(),
                                ..Default::default()
                            },
                            records,
                        )],
                    )],
                };
                let input_batch = otlp_to_otap(&OtlpProtoMessage::Logs(expected.clone()));
                let pdata = create_pdata_with_subscriber(
                    input_batch,
                    Interests::ACKS | Interests::NACKS,
                    1,
                    999,
                );
                let (expected_context, payload) = pdata.into_parts();
                let pdata = OtapPdata::new(expected_context.clone(), payload);
                ctx.process(Message::PData(pdata)).await.unwrap();
                assert!(
                    completion_rx.try_recv().is_err(),
                    "parsing must not complete upstream"
                );
                let output = ctx.drain_pdata().await;
                assert_eq!(output.len(), 1);
                let (actual_context, _) = output[0].clone().into_parts();
                assert_eq!(actual_context, expected_context);
                let (upstream, _) = next_ack(AckMsg::new(output[0].clone())).unwrap();
                assert_eq!(upstream, 999);
                for permanent in [false, true] {
                    let nack = if permanent {
                        NackMsg::new_permanent_with_cause(
                            "downstream",
                            output[0].clone(),
                            NackCause::Refused,
                        )
                    } else {
                        NackMsg::new_with_cause("downstream", output[0].clone(), NackCause::Refused)
                    };
                    let (upstream, nack) = next_nack(nack).unwrap();
                    assert_eq!(upstream, 999);
                    assert_eq!(nack.permanent, permanent);
                    assert_eq!(nack.cause, NackCause::Refused);
                }
                for index in [0, 2] {
                    let record = &mut expected.resource_logs[0].scope_logs[0].log_records[index];
                    record.body = Some(AnyValue::new_string(body));
                    record.time_unix_nano = 2_000_000_000;
                    record.severity_text = text.into();
                    record.severity_number = number;
                }
                let batch = output
                    .into_iter()
                    .next()
                    .unwrap()
                    .payload()
                    .try_into_otap(&CodecService::new().unwrap())
                    .unwrap();
                match otap_to_otlp(&batch) {
                    OtlpProtoMessage::Logs(actual) => assert_eq!(actual, expected),
                    other => panic!("unexpected output {other:?}"),
                }
            })
            .validate(|_ctx| async {});
    }
}

/// Scenario: Parsing is combined with a query or has unknown mappings and invalid limits.
/// Guarantees: Invalid modes fail at construction and query configuration is rejected by the parser.
#[test]
fn test_parse_logs_configuration_gate() {
    let runtime = TestRuntime::<OtapPdata>::new();
    assert!(try_create_with_config(json!({"opl_query":"logs | where true"}), &runtime).is_err());
    let mut config = parsing_config("json");
    config["opl_query"] = "logs".into();
    assert!(try_create_with_config(config, &runtime).is_err());
    let mut config = parsing_config("json");
    config["unknown"] = true.into();
    assert!(try_create_with_config(config, &runtime).is_err());
    let mut config = parsing_config("regex");
    config["limits"]["max_pattern_bytes"] = 1.into();
    assert!((LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&config).is_err());
    assert!(try_create_with_config(config, &runtime).is_err());
}

/// Scenario: Every documented YAML parsing node is deserialized through the real configuration path.
/// Guarantees: Documentation examples compile, select one format, and remain constructible processor configs.
#[test]
fn test_documented_parsing_yaml() {
    let documentation = include_str!("README.md");
    let runtime = TestRuntime::<OtapPdata>::new();
    let mut examples = 0;
    let mut composition_examples = 0;
    for block in documentation.split("```yaml").skip(1) {
        let yaml = block.split("```").next().unwrap();
        let node: Value = serde_yaml::from_str(yaml).unwrap();
        if let Some(nodes) = node.get("nodes") {
            (LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&nodes["parse"]["config"]).unwrap();
            #[cfg(feature = "transform")]
            {
                use crate::processors::transform_processor::TRANSFORM_PROCESSOR_FACTORY;
                (TRANSFORM_PROCESSOR_FACTORY.validate_config)(&nodes["filter"]["config"]).unwrap();
            }
            assert!(try_create_with_config(nodes["parse"]["config"].clone(), &runtime).is_ok());
            composition_examples += 1;
        }
        if node["config"].get("format").is_some() {
            (LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&node["config"]).unwrap();
            assert!(try_create_with_config(node["config"].clone(), &runtime).is_ok());
            examples += 1;
        }
    }
    assert_eq!(examples, 5);
    assert_eq!(composition_examples, 1);
}

/// Scenario: Framed JSON records exercise missing-time fallback and errors in later mappings.
/// Guarantees: Full records and context survive, and only committed fallbacks emit a fallback count.
#[test]
fn test_parse_logs_fallback_records_and_counters() {
    for (timestamp, event, observed, policy, severity, expected_time, reason) in [
        (
            None,
            0,
            3_000_000_000,
            "observed",
            "ERROR",
            Some(3_000_000_000),
            Some("observed_fallback"),
        ),
        (
            Some(Value::Null),
            0,
            3_000_000_000,
            "observed",
            "ERROR",
            Some(3_000_000_000),
            Some("observed_fallback"),
        ),
        (
            None,
            2_000_000_000,
            3_000_000_000,
            "observed",
            "ERROR",
            Some(2_000_000_000),
            None,
        ),
        (
            Some(Value::Null),
            2_000_000_000,
            3_000_000_000,
            "observed",
            "ERROR",
            Some(2_000_000_000),
            None,
        ),
        (None, 0, 0, "observed", "ERROR", None, Some("timestamp")),
        (None, 0, 0, "preserve", "ERROR", Some(0), None),
        (Some(Value::Null), 0, 0, "preserve", "ERROR", Some(0), None),
        (
            Some(json!("")),
            2_000_000_000,
            3_000_000_000,
            "observed",
            "ERROR",
            None,
            Some("timestamp"),
        ),
        (
            Some(json!("malformed")),
            0,
            3_000_000_000,
            "observed",
            "ERROR",
            None,
            Some("timestamp"),
        ),
        (
            Some(json!("1970-01-01T00:00:02")),
            0,
            3_000_000_000,
            "observed",
            "ERROR",
            None,
            Some("timestamp"),
        ),
        (
            None,
            0,
            3_000_000_000,
            "observed",
            "unknown",
            None,
            Some("severity"),
        ),
    ] {
        let runtime = TestRuntime::<OtapPdata>::new();
        let registry = runtime.metrics_registry();
        let reporter = runtime.metrics_reporter();
        let mut config = parsing_config("json");
        config["timestamp"]["on_missing"] = policy.into();
        let processor = try_create_with_config(config, &runtime).unwrap();
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
                ctx.set_pipeline_completion_sender(completion_tx);
                let mut body = json!({"raw-data":"failure", "sev":severity});
                if let Some(timestamp) = timestamp {
                    body["ts"] = timestamp;
                }
                let mut record = LogRecord::build()
                    .body(AnyValue::new_string(body.to_string()))
                    .finish();
                record.time_unix_nano = event;
                record.observed_time_unix_nano = observed;
                record.severity_text = "INFO".into();
                record.severity_number = 9;
                record.attributes = vec![
                    KeyValue::new("log.file.path", AnyValue::new_string("fixture.log")),
                    KeyValue::new("unrelated", AnyValue::new_string("retained")),
                ];
                let mut expected = LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource {
                            attributes: vec![KeyValue::new(
                                "service.name",
                                AnyValue::new_string("fixture"),
                            )],
                            ..Default::default()
                        },
                        vec![ScopeLogs::new(
                            InstrumentationScope {
                                name: "fixture-scope".into(),
                                ..Default::default()
                            },
                            vec![record],
                        )],
                    )],
                };
                let batch = otlp_to_otap(&OtlpProtoMessage::Logs(expected.clone()));
                let (context, payload) =
                    create_pdata_with_subscriber(batch, Interests::ACKS | Interests::NACKS, 1, 999)
                        .into_parts();
                ctx.process(Message::PData(OtapPdata::new(context.clone(), payload)))
                    .await
                    .unwrap();
                assert!(completion_rx.try_recv().is_err());
                let mut outputs = ctx.drain_pdata().await;
                assert_eq!(outputs.len(), 1);
                let (output_context, output) = outputs.pop().unwrap().into_parts();
                assert_eq!(output_context, context);
                if let Some(timestamp) = expected_time {
                    let record = &mut expected.resource_logs[0].scope_logs[0].log_records[0];
                    record.body = Some(AnyValue::new_string("failure"));
                    record.time_unix_nano = timestamp;
                    record.severity_text = "ERROR".into();
                    record.severity_number = 17;
                }
                let batch = output.try_into_otap(&CodecService::new().unwrap()).unwrap();
                match otap_to_otlp(&batch) {
                    OtlpProtoMessage::Logs(actual) => assert_eq!(actual, expected),
                    other => panic!("unexpected output {other:?}"),
                }
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter,
                }))
                .await
                .unwrap();
            })
            .validate(move |_ctx| async move {
                registry.flush_pending_metrics().await.unwrap();
                let points = parsing_metric_points(&registry);
                match reason {
                    Some(reason) => {
                        assert_eq!(
                            points.len(),
                            1,
                            "exactly one reason, without a discarded fallback"
                        );
                        assert_eq!(
                            parser_metric_value(
                                &points,
                                "records",
                                &[("format", "json"), ("reason", reason)]
                            ),
                            Some(1)
                        );
                        assert_eq!(points[0].attributes.len(), 2);
                    }
                    None => assert!(points.is_empty()),
                }
                let operations = parser_metric_points(&registry);
                assert_eq!(
                    parser_metric_value(
                        &operations,
                        "operations",
                        &[("signal", "logs"), ("outcome", "success")]
                    ),
                    Some(1)
                );
                assert!(operations.iter().all(|point| point.field != "failures"));
            });
    }
}

fn assert_parsing_fixture(
    config: Value,
    bodies: Vec<AnyValue>,
    mapped_body: Option<&str>,
    mapped_time: u64,
    reason: Option<&'static str>,
) {
    let runtime = TestRuntime::<OtapPdata>::new();
    let registry = runtime.metrics_registry();
    let reporter = runtime.metrics_reporter();
    let format = config["format"].as_str().unwrap().to_owned();
    let processor = try_create_with_config(config, &runtime).unwrap();
    let mapped_body = mapped_body.map(str::to_owned);
    let count = bodies.len() as u64;
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            for (index, body) in bodies.into_iter().enumerate() {
                let mut record = LogRecord::build().body(body).finish();
                record.observed_time_unix_nano = 3_000_000_000;
                record.attributes = vec![
                    KeyValue::new(
                        "log.file.path",
                        AnyValue::new_string(if index % 2 == 0 {
                            "first.log"
                        } else {
                            "second.log"
                        }),
                    ),
                    KeyValue::new("fragment.reason", AnyValue::new_string("size_limit")),
                    KeyValue::new("unrelated", AnyValue::new_string("retained")),
                ];
                let mut expected = LogsData {
                    resource_logs: vec![ResourceLogs::new(
                        Resource {
                            attributes: vec![KeyValue::new(
                                "service.name",
                                AnyValue::new_string("fixture"),
                            )],
                            ..Default::default()
                        },
                        vec![ScopeLogs::new(
                            InstrumentationScope {
                                name: "fixture-scope".into(),
                                ..Default::default()
                            },
                            vec![record],
                        )],
                    )],
                };
                let batch = otlp_to_otap(&OtlpProtoMessage::Logs(expected.clone()));
                let (context, payload) =
                    create_pdata_with_subscriber(batch, Interests::ACKS | Interests::NACKS, 1, 999)
                        .into_parts();
                ctx.process(Message::PData(OtapPdata::new(context.clone(), payload)))
                    .await
                    .unwrap();
                assert!(completion_rx.try_recv().is_err());
                let mut output = ctx.drain_pdata().await;
                assert_eq!(output.len(), 1);
                let (actual_context, payload) = output.pop().unwrap().into_parts();
                assert_eq!(actual_context, context);
                if let Some(body) = &mapped_body {
                    let record = &mut expected.resource_logs[0].scope_logs[0].log_records[0];
                    record.body = Some(AnyValue::new_string(body));
                    record.time_unix_nano = mapped_time;
                    record.severity_text = "ERROR".into();
                    record.severity_number = 17;
                }
                let batch = payload
                    .try_into_otap(&CodecService::new().unwrap())
                    .unwrap();
                match otap_to_otlp(&batch) {
                    OtlpProtoMessage::Logs(actual) => assert_eq!(actual, expected),
                    other => panic!("unexpected output {other:?}"),
                }
            }
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_ctx| async move {
            registry.flush_pending_metrics().await.unwrap();
            let points = parsing_metric_points(&registry);
            match reason {
                Some(reason) => {
                    assert_eq!(points.len(), 1);
                    assert_eq!(
                        parser_metric_value(
                            &points,
                            "records",
                            &[("format", &format), ("reason", reason)]
                        ),
                        Some(count)
                    );
                    assert_eq!(points[0].attributes.len(), 2);
                }
                None => assert!(points.is_empty()),
            }
        });
}

/// Scenario: CSV rejection, interleaved sources and fresh instances process complete framed rows.
/// Guarantees: Errors preserve full records and context; data rows map without header or source state.
#[test]
fn test_parse_logs_csv_acceptance_records() {
    for (input, reason) in [
        ("ts,sev,raw-data", "timestamp"),
        ("one,two", "extraction"),
        ("one,two,three,four", "extraction"),
        (",ERROR,body", "timestamp"),
        ("\"unterminated", "extraction"),
        ("one,two,\"bad\"tail", "extraction"),
        ("one,two,bad\"quote", "extraction"),
        ("one,two,\"embedded\nnewline\"", "extraction"),
        ("one,two,\"embedded\rnewline\"", "extraction"),
    ] {
        assert_parsing_fixture(
            parsing_config("csv"),
            vec![AnyValue::new_string(input)],
            None,
            0,
            Some(reason),
        );
    }
    for _restart in 0..2 {
        assert_parsing_fixture(
            parsing_config("csv"),
            vec![AnyValue::new_string("1970-01-01T00:00:02Z,ERROR,body"); 4],
            Some("body"),
            2_000_000_000,
            None,
        );
    }
}

/// Scenario: JSON shapes, escaped pointers, regex fragments and unsupported bodies enter the processor.
/// Guarantees: Full logical records, fragment metadata, source identity, context and error counters remain correct.
#[test]
fn test_parse_logs_shape_and_fragment_records() {
    for input in [
        r#"{"a":1,"a":2}"#,
        r#"{"a":1,"\u0061":2}"#,
        "{} {}",
        "[]",
        "null",
    ] {
        assert_parsing_fixture(
            parsing_config("json"),
            vec![AnyValue::new_string(input)],
            None,
            0,
            Some("extraction"),
        );
    }
    assert_parsing_fixture(
        parsing_config("json"),
        vec![AnyValue::new_string(
            r#"{"raw-data":42,"ts":"bad","sev":"unknown"}"#,
        )],
        None,
        0,
        Some("body"),
    );
    for (pointer, input) in [
        (
            "/a~1b",
            r#"{"a/b":"body","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
        ),
        (
            "/nested/0/value",
            r#"{"nested":[{"value":"body"}],"ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
        ),
    ] {
        let mut config = parsing_config("json");
        config["body"]["source"] = pointer.into();
        assert_parsing_fixture(
            config,
            vec![AnyValue::new_string(input)],
            Some("body"),
            2_000_000_000,
            None,
        );
    }
    assert_parsing_fixture(
        parsing_config("regex"),
        vec![AnyValue::new_string("fragment without header")],
        None,
        0,
        Some("extraction"),
    );
    let input = "START: 1970-01-01T00:00:02Z ERROR fragment\n detail";
    assert_parsing_fixture(
        parsing_config("regex"),
        vec![AnyValue::new_string(input)],
        Some(input),
        2_000_000_000,
        None,
    );
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{KeyValueList, any_value};
    assert_parsing_fixture(
        parsing_config("json"),
        vec![
            AnyValue {
                value: Some(any_value::Value::BytesValue(vec![0xff, 0])),
            },
            AnyValue {
                value: Some(any_value::Value::KvlistValue(KeyValueList {
                    values: vec![KeyValue::new("field", AnyValue::new_string("value"))],
                })),
            },
        ],
        None,
        0,
        Some("unsupported_body"),
    );
}

/// Scenario: Input, scratch, depth and entry limits are exact or exceeded for framed processor inputs.
/// Guarantees: At-limit records transform and over-limit records preserve all fields and context with one limit counter.
#[test]
fn test_parse_logs_limit_records() {
    for (format, input, body) in [
        (
            "regex",
            "START: 1970-01-01T00:00:02Z ERROR body",
            "START: 1970-01-01T00:00:02Z ERROR body",
        ),
        (
            "json",
            r#"{"raw-data":"body","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
            "body",
        ),
        ("csv", "1970-01-01T00:00:02Z,ERROR,body", "body"),
    ] {
        let config = parsing_config(format);
        let parser =
            parse_logs::Parser::new(serde_json::from_value(config.clone()).unwrap()).unwrap();
        for (limit, bound) in [
            ("max_input_bytes", input.len()),
            ("max_scratch_bytes", parser.scratch_bound(input).unwrap()),
        ] {
            for over in [false, true] {
                let mut config = config.clone();
                config["limits"][limit] = (bound - usize::from(over)).into();
                assert_parsing_fixture(
                    config,
                    vec![AnyValue::new_string(input)],
                    (!over).then_some(body),
                    2_000_000_000,
                    over.then_some("limit"),
                );
            }
        }
    }
    let input = r#"{"nested":{"body":"body"},"ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#;
    for (limit, bound) in [("max_json_depth", 2), ("max_entries", 4)] {
        for over in [false, true] {
            let mut config = parsing_config("json");
            config["body"]["source"] = "/nested/body".into();
            config["limits"][limit] = (bound - usize::from(over)).into();
            assert_parsing_fixture(
                config,
                vec![AnyValue::new_string(input)],
                (!over).then_some("body"),
                2_000_000_000,
                over.then_some("limit"),
            );
        }
    }
    let mut config = parsing_config("csv");
    config["limits"]["max_entries"] = 3.into();
    assert_parsing_fixture(
        config.clone(),
        vec![AnyValue::new_string("1970-01-01T00:00:02Z,ERROR,body")],
        Some("body"),
        2_000_000_000,
        None,
    );
    assert_parsing_fixture(
        config,
        vec![AnyValue::new_string(
            "1970-01-01T00:00:02Z,ERROR,body,extra",
        )],
        None,
        0,
        Some("limit"),
    );
}

/// Scenario: RFC 3339 offsets, nanoseconds and prohibited values flow through native OTAP updates.
/// Guarantees: Exact timestamps commit while invalid timestamps preserve the complete record and delivery context.
#[test]
fn test_parse_logs_timestamp_records() {
    for (timestamp, expected_time) in [
        ("1970-01-01T00:00:02Z", Some(2_000_000_000)),
        ("1970-01-01T01:00:02+01:00", Some(2_000_000_000)),
        ("1970-01-01T00:00:02.123456789Z", Some(2_123_456_789)),
        ("1969-12-31T23:59:59.999999999Z", None),
        ("2016-12-31T23:59:60Z", None),
        ("1970-01-01T00:00:02.1234567890Z", None),
        ("9999-12-31T23:59:59Z", None),
    ] {
        let input = json!({"raw-data":"body","sev":"ERROR","ts":timestamp}).to_string();
        assert_parsing_fixture(
            parsing_config("json"),
            vec![AnyValue::new_string(input)],
            expected_time.map(|_| "body"),
            expected_time.unwrap_or(0),
            expected_time.is_none().then_some("timestamp"),
        );
    }
}

/// Scenario: A nonempty trace batch passes through a log-parsing processor with delivery subscribers.
/// Guarantees: The native payload and context are identical and no log parsing counters are emitted.
#[test]
fn test_parse_logs_non_log_passthrough() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let registry = runtime.metrics_registry();
    let reporter = runtime.metrics_reporter();
    let processor = try_create_with_config(parsing_config("json"), &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            let batch = otlp_to_otap(&OtlpProtoMessage::Traces(TracesData {
                resource_spans: vec![ResourceSpans {
                    resource: Some(Resource {
                        attributes: vec![KeyValue::new(
                            "service.name",
                            AnyValue::new_string("fixture"),
                        )],
                        ..Default::default()
                    }),
                    scope_spans: vec![ScopeSpans {
                        scope: Some(InstrumentationScope {
                            name: "fixture-scope".into(),
                            ..Default::default()
                        }),
                        spans: vec![Span {
                            name: "untouched".into(),
                            trace_id: vec![1; 16],
                            span_id: vec![2; 8],
                            attributes: vec![KeyValue::new(
                                "unrelated",
                                AnyValue::new_string("retained"),
                            )],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }));
            let original = batch.clone();
            let (context, payload) =
                create_pdata_with_subscriber(batch, Interests::ACKS | Interests::NACKS, 1, 999)
                    .into_parts();
            ctx.process(Message::PData(OtapPdata::new(context.clone(), payload)))
                .await
                .unwrap();
            assert!(completion_rx.try_recv().is_err());
            let mut output = ctx.drain_pdata().await;
            assert_eq!(output.len(), 1);
            let (actual_context, payload) = output.pop().unwrap().into_parts();
            assert_eq!(actual_context, context);
            assert_eq!(payload.otap_ref(), Some(&original));
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_ctx| async move {
            registry.flush_pending_metrics().await.unwrap();
            assert!(parsing_metric_points(&registry).is_empty());
            assert!(parser_metric_points(&registry).is_empty());
        });
}

/// Scenario: Invalid parser references, severity values, columns and limits reach factory validation.
/// Guarantees: Every invalid configuration is rejected before a processor accepts input.
#[test]
fn test_parse_logs_factory_rejects_invalid_settings() {
    for (format, pointer, value) in [
        ("regex", "/severity/source", json!("absent")),
        ("regex", "/pattern", json!("(")),
        ("regex", "/limits/max_compiled_regex_bytes", json!(1)),
        ("csv", "/columns", json!(["ts", "sev", "sev"])),
        ("csv", "/body/source", json!("absent")),
        ("csv", "/header", json!("infer")),
        ("csv", "/delimiter", json!("||")),
        ("json", "/body/source", json!("/bad~2")),
        ("json", "/severity/mapping/ERROR", json!(0)),
        ("json", "/severity/mapping/ERROR", json!(25)),
        ("json", "/limits/max_input_bytes", json!(0)),
        ("json", "/limits/max_scratch_bytes", json!(0)),
        ("json", "/limits/max_json_depth", json!(0)),
        ("json", "/limits/max_entries", json!(0)),
    ] {
        let mut config = parsing_config(format);
        *config.pointer_mut(pointer).unwrap() = value;
        assert!(
            (LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&config).is_err(),
            "{pointer}"
        );
    }
}

/// Scenario: A parsing-mode processor's default downstream channel is closed before dispatch.
/// Guarantees: The send fails through the processor operation path and no successful ACK is emitted.
#[test]
fn test_parse_logs_failed_send() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let controller = ControllerContext::new(runtime.metrics_registry());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(LOG_PARSER_PROCESSOR_URN);
    node.config = parsing_config("json");
    node.default_output = Some("closed".into());
    let mut processor = create_log_parser_processor(
        pipeline,
        test_node("log-parser-processor"),
        Arc::new(node),
        runtime.config(),
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
    .unwrap();
    let receiver = set_pdata_sender("closed", &mut processor);
    drop(receiver);
    runtime
        .set_processor(processor)
        .run_test(|mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            let input = to_otap_logs(vec![
                LogRecord::build()
                    .body(AnyValue::new_string("malformed"))
                    .finish(),
            ]);
            let pdata =
                create_pdata_with_subscriber(input, Interests::ACKS | Interests::NACKS, 1, 999);
            assert!(ctx.process(Message::PData(pdata)).await.is_err());
            assert!(completion_rx.try_recv().is_err());
        })
        .validate(|_ctx| async {});
}

/// Scenario: An internal parser failure occurs after staging one valid record with a timestamp fallback.
/// Guarantees: The processor returns an internal failure without output, ACK, fallback or malformed-input counters.
#[test]
fn test_parse_logs_internal_failure_after_staging() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let registry = runtime.metrics_registry();
    let reporter = runtime.metrics_reporter();
    let controller = ControllerContext::new(registry.clone());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(LOG_PARSER_PROCESSOR_URN);
    node.config = parsing_config("json");
    node.default_output = Some(TEST_OUT_PORT_NAME.into());
    let mut processor = LogParserProcessor::from_config(&pipeline, &node.config).unwrap();
    processor.log_parser.fail_after = Some(1);
    let processor = ProcessorWrapper::local(
        processor,
        test_node("log-parser-processor"),
        Arc::new(node),
        runtime.config(),
    );
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(completion_tx);
            let mut record = LogRecord::build()
                .body(AnyValue::new_string(
                    r#"{"raw-data":"failure","sev":"ERROR"}"#,
                ))
                .finish();
            record.observed_time_unix_nano = 3_000_000_000;
            record.attributes = vec![
                KeyValue::new("log.file.path", AnyValue::new_string("fixture.log")),
                KeyValue::new("unrelated", AnyValue::new_string("retained")),
            ];
            let expected = LogsData {
                resource_logs: vec![ResourceLogs::new(
                    Resource {
                        attributes: vec![KeyValue::new(
                            "service.name",
                            AnyValue::new_string("fixture"),
                        )],
                        ..Default::default()
                    },
                    vec![ScopeLogs::new(
                        InstrumentationScope {
                            name: "fixture-scope".into(),
                            ..Default::default()
                        },
                        vec![record; 2],
                    )],
                )],
            };
            let batch = otlp_to_otap(&OtlpProtoMessage::Logs(expected.clone()));
            let original = batch.clone();
            let pdata =
                create_pdata_with_subscriber(batch, Interests::ACKS | Interests::NACKS, 1, 999);
            let error = ctx
                .process(Message::PData(pdata))
                .await
                .expect_err("injected internal failure");
            assert!(error.to_string().contains("injected staging failure"));
            assert!(ctx.drain_pdata().await.is_empty());
            assert!(completion_rx.try_recv().is_err());
            match otap_to_otlp(&original) {
                OtlpProtoMessage::Logs(actual) => assert_eq!(actual, expected),
                other => panic!("unexpected retained input {other:?}"),
            }
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_ctx| async move {
            registry.flush_pending_metrics().await.unwrap();
            assert!(parsing_metric_points(&registry).is_empty());
            let points = parser_metric_points(&registry);
            assert_eq!(
                parser_metric_value(
                    &points,
                    "operations",
                    &[("signal", "logs"), ("outcome", "failure")]
                ),
                Some(1)
            );
            assert_eq!(
                parser_metric_value(
                    &points,
                    "failures",
                    &[("signal", "logs"), ("error.type", "internal")]
                ),
                Some(1)
            );
            assert_eq!(points.len(), 2);
        });
}

/// Scenario: Malformed encoded OTLP logs reach the log parser before a valid batch.
/// Guarantees: A permanent Nack preserves bytes and delivery context, and the next batch succeeds.
#[test]
fn malformed_encoded_input_is_recoverable() {
    use bytes::Bytes;
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;
    use otel_arrow_dfe_pdata_codec::{CodecRegistry, PdataEncoding};

    let runtime = TestRuntime::<OtapPdata>::new();
    let processor = try_create_with_config(parsing_config("json"), &runtime).unwrap();
    let bytes = Bytes::from_static(&[0x0a, 0x05, 0x01]);
    let pointer = bytes.as_ptr();
    let codec = CodecRegistry::global()
        .unwrap()
        .resolve(&PdataEncoding::OTLP)
        .unwrap();
    let peer = "127.0.0.1:4317".parse().unwrap();
    let pdata =
        OtapPdata::new_default(codec.admit(SignalType::Logs, bytes.clone()).unwrap().into())
            .with_metadata(otel_arrow_dfe_engine::testing::context::peer_metadata(peer))
            .test_subscribe_to(
                Interests::NACKS | Interests::RETURN_DATA,
                TestCallData::new_with(7, 0).into(),
                999,
            );
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (sender, mut completion) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(sender);
            ctx.process(Message::PData(pdata)).await.unwrap();
            assert!(ctx.drain_pdata().await.is_empty());
            match completion.recv().await.unwrap() {
                PipelineCompletionMsg::DeliverNack { nack } => {
                    assert!(nack.permanent);
                    assert_eq!(
                        otel_arrow_dfe_engine::testing::context::peer(nack.refused.metadata()),
                        Some(peer)
                    );
                    let recovered = nack.refused.payload_ref().encoded_bytes().unwrap();
                    assert_eq!(recovered.as_ptr(), pointer);
                    assert_eq!(recovered, &bytes);
                }
                other => panic!("expected permanent codec Nack, got {other:?}"),
            }
            let batch = to_otap_logs(vec![
                LogRecord::build()
                    .body(AnyValue::new_string(
                        r#"{"raw-data":"keep","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
                    ))
                    .finish(),
            ]);
            ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                .await
                .unwrap();
            assert_eq!(ctx.drain_pdata().await.len(), 1);
        })
        .validate(|_| async {});
}

fn run_parser_batch(config: Value, records: Vec<LogRecord>) -> (OtapArrowRecords, Vec<LogRecord>) {
    use std::{cell::RefCell, rc::Rc};

    let runtime = TestRuntime::<OtapPdata>::new();
    let processor = try_create_with_config(config, &runtime).unwrap();
    let captured: Rc<RefCell<Option<OtapArrowRecords>>> = Rc::new(RefCell::new(None));
    let captured_out = captured.clone();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let batch = to_otap_logs(records);
            ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                .await
                .unwrap();
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            let otap = outputs
                .pop()
                .unwrap()
                .payload()
                .try_into_otap(&CodecService::new().unwrap())
                .unwrap();
            *captured_out.borrow_mut() = Some(otap);
        })
        .validate(|_| async {});
    let otap = captured.borrow_mut().take().unwrap();
    let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&otap) else {
        panic!("expected logs");
    };
    let out_records = logs
        .resource_logs
        .into_iter()
        .flat_map(|rl| rl.scope_logs)
        .flat_map(|sl| sl.log_records)
        .collect();
    (otap, out_records)
}

fn attrs_map(record: &LogRecord) -> BTreeMap<String, AnyValue> {
    let mut map = BTreeMap::new();
    for kv in &record.attributes {
        let prev = map.insert(kv.key.clone(), kv.value.clone().expect("attribute value"));
        assert!(prev.is_none(), "duplicate attribute key {}", kv.key);
    }
    map
}

/// Scenario: JSON log records unpack top-level scalar and nested fields into OTAP log attributes.
/// Guarantees: Native types are preserved, nulls/consumed/excluded keys are skipped, and existing attributes survive.
#[test]
fn test_json_attributes_unpack_all_types_and_preserve_existing() {
    let mut config = parsing_config("json");
    config["body"] = json!({"source": "/message"});
    config["attributes"] = json!({
        "unpack_all": true,
        "exclude": ["/secret"],
        "mapping": {
            "/nested/req_id": "request.id"
        }
    });

    let mut record = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"message":"handled request","ts":"1970-01-01T00:00:02Z","sev":"INFO","http_status":200,"delta":-5,"latency_ms":12.5,"ok":true,"empty":null,"secret":"drop-me","existing":"overwritten","nested":{"req_id":"abc-123","k":1},"tags":["a","b"]}"#,
        ))
        .finish();
    record.attributes = vec![
        KeyValue::new("log.file.path", AnyValue::new_string("/var/log/app.log")),
        KeyValue::new("log.file.name", AnyValue::new_string("app.log")),
        KeyValue::new("existing", AnyValue::new_string("old-value")),
        KeyValue::new("kept_int", AnyValue::new_int(7)),
    ];

    let (_otap, records) = run_parser_batch(config, vec![record]);
    assert_eq!(records.len(), 1);
    let out = &records[0];
    assert_eq!(out.body, Some(AnyValue::new_string("handled request")));
    assert_eq!(out.time_unix_nano, 2_000_000_000);
    assert_eq!(out.severity_number, 9);
    assert_eq!(out.severity_text, "INFO");

    let attrs = attrs_map(out);
    assert_eq!(
        attrs.get("log.file.path"),
        Some(&AnyValue::new_string("/var/log/app.log"))
    );
    assert_eq!(
        attrs.get("log.file.name"),
        Some(&AnyValue::new_string("app.log"))
    );
    assert_eq!(attrs.get("kept_int"), Some(&AnyValue::new_int(7)));
    assert_eq!(
        attrs.get("existing"),
        Some(&AnyValue::new_string("overwritten"))
    );
    assert_eq!(attrs.get("http_status"), Some(&AnyValue::new_int(200)));
    assert_eq!(attrs.get("delta"), Some(&AnyValue::new_int(-5)));
    assert_eq!(attrs.get("latency_ms"), Some(&AnyValue::new_double(12.5)));
    assert_eq!(attrs.get("ok"), Some(&AnyValue::new_bool(true)));
    assert_eq!(
        attrs.get("request.id"),
        Some(&AnyValue::new_string("abc-123"))
    );
    assert_eq!(
        attrs.get("nested"),
        Some(&AnyValue::new_string(r#"{"req_id":"abc-123","k":1}"#))
    );
    assert_eq!(
        attrs.get("tags"),
        Some(&AnyValue::new_string(r#"["a","b"]"#))
    );
    // Consumed body/timestamp/severity keys, excluded keys, and JSON nulls are not emitted.
    for omitted in ["message", "ts", "sev", "secret", "empty"] {
        assert!(
            !attrs.contains_key(omitted),
            "expected {omitted} to be omitted"
        );
    }

    // Setting skip_consumed=false emits consumed top-level fields as attributes too.
    let mut keep_consumed = parsing_config("json");
    keep_consumed["body"] = json!({"source": "/message"});
    keep_consumed["attributes"] = json!({
        "unpack_all": true,
        "skip_consumed": false
    });
    let rec = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"message":"hi","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":1}"#,
        ))
        .finish();
    let (_otap, records) = run_parser_batch(keep_consumed, vec![rec]);
    let attrs = attrs_map(&records[0]);
    assert_eq!(attrs.get("message"), Some(&AnyValue::new_string("hi")));
    assert_eq!(attrs.get("sev"), Some(&AnyValue::new_string("INFO")));
    assert_eq!(attrs.get("extra"), Some(&AnyValue::new_int(1)));
}

/// Scenario: A JSON record exceeds `limits.max_entries` while unpacking attributes.
/// Guarantees: Oversized records hit the limit and preserve original body and attributes; valid neighbors unpack.
#[test]
fn test_json_attributes_respects_max_entries_limit() {
    let mut config = parsing_config("json");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    let _ = config.as_object_mut().unwrap().remove("severity");
    config["body"] = json!({"source": "/msg"});
    config["limits"]["max_entries"] = 4.into();
    config["attributes"] = json!({"unpack_all": true});

    let mut small = LogRecord::build()
        .body(AnyValue::new_string(r#"{"msg":"ok","a":1,"b":true}"#))
        .finish();
    small.attributes = vec![KeyValue::new(
        "log.file.path",
        AnyValue::new_string("a.log"),
    )];

    let oversized_body = r#"{"msg":"too-wide","k1":1,"k2":2,"k3":3,"k4":4}"#;
    let mut wide = LogRecord::build()
        .body(AnyValue::new_string(oversized_body))
        .finish();
    wide.attributes = vec![KeyValue::new(
        "log.file.path",
        AnyValue::new_string("b.log"),
    )];

    let (_otap, records) = run_parser_batch(config, vec![small, wide]);
    assert_eq!(records.len(), 2);

    assert_eq!(records[0].body, Some(AnyValue::new_string("ok")));
    let attrs0 = attrs_map(&records[0]);
    assert_eq!(
        attrs0.get("log.file.path"),
        Some(&AnyValue::new_string("a.log"))
    );
    assert_eq!(attrs0.get("a"), Some(&AnyValue::new_int(1)));
    assert_eq!(attrs0.get("b"), Some(&AnyValue::new_bool(true)));

    assert_eq!(records[1].body, Some(AnyValue::new_string(oversized_body)));
    let attrs1 = attrs_map(&records[1]);
    assert_eq!(attrs1.len(), 1);
    assert_eq!(
        attrs1.get("log.file.path"),
        Some(&AnyValue::new_string("b.log"))
    );
}

/// Scenario: GKE glog lines are parsed with regex named captures mapped or unpacked into log attributes.
/// Guarantees: Severity, body, source_file, source_line, and pid extract cleanly while optional captures omit when absent.
#[test]
fn test_regex_glog_named_captures_to_attributes() {
    let glog_pattern = r"(?s)(?P<sev>[IWEF])(?P<glog_ts>\d{4} \d{2}:\d{2}:\d{2}\.\d+)\s+(?P<pid>\d+)\s+(?P<source_file>[^:\s]+):(?P<source_line>\d+)\]\s+(?:(?P<component>[a-z0-9_-]+):\s+)?(?P<message>.*)";

    // Mode 1: Explicit capture mapping (e.g. OTel semantic convention attribute keys).
    let mut mapped_config = parsing_config("regex");
    let _ = mapped_config.as_object_mut().unwrap().remove("timestamp");
    mapped_config["pattern"] = glog_pattern.into();
    mapped_config["body"] = json!({"source": "message"});
    mapped_config["severity"] = json!({
        "source": "sev",
        "mapping": {"I": 9, "W": 13, "E": 17, "F": 21}
    });
    mapped_config["attributes"] = json!({
        "mapping": {
            "source_file": "code.filepath",
            "source_line": "code.lineno",
            "pid": "process.pid",
            "component": "k8s.component"
        }
    });

    let mut line1 = LogRecord::build()
        .body(AnyValue::new_string(
            "E0415 12:34:56.789012    1234 kubelet.go:2345] sync: failed to sync pod",
        ))
        .finish();
    line1.attributes = vec![KeyValue::new(
        "log.file.path",
        AnyValue::new_string("/var/log/kubelet.log"),
    )];
    let line2 = LogRecord::build()
        .body(AnyValue::new_string(
            "I0415 12:34:56.789013 42 pod_workers.go:1298] SyncPod completed",
        ))
        .finish();

    let (_otap, records) = run_parser_batch(mapped_config, vec![line1.clone(), line2.clone()]);
    assert_eq!(records.len(), 2);

    assert_eq!(records[0].severity_number, 17);
    assert_eq!(records[0].severity_text, "E");
    assert_eq!(
        records[0].body,
        Some(AnyValue::new_string("failed to sync pod"))
    );
    let attrs0 = attrs_map(&records[0]);
    assert_eq!(
        attrs0.get("log.file.path"),
        Some(&AnyValue::new_string("/var/log/kubelet.log"))
    );
    assert_eq!(
        attrs0.get("code.filepath"),
        Some(&AnyValue::new_string("kubelet.go"))
    );
    assert_eq!(
        attrs0.get("code.lineno"),
        Some(&AnyValue::new_string("2345"))
    );
    assert_eq!(
        attrs0.get("process.pid"),
        Some(&AnyValue::new_string("1234"))
    );
    assert_eq!(
        attrs0.get("k8s.component"),
        Some(&AnyValue::new_string("sync"))
    );

    assert_eq!(records[1].severity_number, 9);
    assert_eq!(records[1].severity_text, "I");
    assert_eq!(
        records[1].body,
        Some(AnyValue::new_string("SyncPod completed"))
    );
    let attrs1 = attrs_map(&records[1]);
    assert_eq!(
        attrs1.get("code.filepath"),
        Some(&AnyValue::new_string("pod_workers.go"))
    );
    assert_eq!(
        attrs1.get("code.lineno"),
        Some(&AnyValue::new_string("1298"))
    );
    assert_eq!(attrs1.get("process.pid"), Some(&AnyValue::new_string("42")));
    assert!(!attrs1.contains_key("k8s.component"));

    // Mode 2: unpack_all emits all non-consumed, non-excluded named captures.
    let mut unpack_config = parsing_config("regex");
    let _ = unpack_config.as_object_mut().unwrap().remove("timestamp");
    unpack_config["pattern"] = glog_pattern.into();
    unpack_config["body"] = json!({"source": "message"});
    unpack_config["severity"] = json!({
        "source": "sev",
        "mapping": {"I": 9, "W": 13, "E": 17, "F": 21}
    });
    unpack_config["attributes"] = json!({
        "unpack_all": true,
        "exclude": ["glog_ts"]
    });

    let (_otap, records) = run_parser_batch(unpack_config, vec![line1]);
    let attrs = attrs_map(&records[0]);
    assert_eq!(
        attrs.get("source_file"),
        Some(&AnyValue::new_string("kubelet.go"))
    );
    assert_eq!(
        attrs.get("source_line"),
        Some(&AnyValue::new_string("2345"))
    );
    assert_eq!(attrs.get("pid"), Some(&AnyValue::new_string("1234")));
    assert_eq!(attrs.get("component"), Some(&AnyValue::new_string("sync")));
    for omitted in ["sev", "message", "glog_ts"] {
        assert!(!attrs.contains_key(omitted), "{omitted} should be omitted");
    }
}

/// Scenario: A mixed batch combines valid and malformed rows with and without existing attributes.
/// Guarantees: Parent IDs stay aligned per row, valid rows unpack/merge attributes, and failed rows preserve everything.
#[test]
fn test_attributes_mixed_batch_preserves_parent_ids_and_failed_rows() {
    let mut config = parsing_config("json");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    let _ = config.as_object_mut().unwrap().remove("severity");
    config["body"] = json!({"source": "/msg"});
    config["attributes"] = json!({"unpack_all": true});

    let row0 = LogRecord::build()
        .body(AnyValue::new_string(r#"{"msg":"row0","user":"alice"}"#))
        .finish();
    let mut row1 = LogRecord::build()
        .body(AnyValue::new_string("not-json-row1"))
        .finish();
    row1.attributes = vec![
        KeyValue::new("log.file.path", AnyValue::new_string("/var/log/row1.log")),
        KeyValue::new("keep", AnyValue::new_bool(true)),
    ];
    let mut row2 = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"msg":"row2","status":503,"override":"new"}"#,
        ))
        .finish();
    row2.attributes = vec![
        KeyValue::new("log.file.path", AnyValue::new_string("/var/log/row2.log")),
        KeyValue::new("override", AnyValue::new_string("old")),
    ];
    let row3 = LogRecord::build()
        .body(AnyValue::new_string("not-json-row3"))
        .finish();

    let (_otap, records) = run_parser_batch(config, vec![row0, row1, row2, row3]);
    assert_eq!(records.len(), 4);

    assert_eq!(records[0].body, Some(AnyValue::new_string("row0")));
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([("user".into(), AnyValue::new_string("alice"))])
    );

    assert_eq!(records[1].body, Some(AnyValue::new_string("not-json-row1")));
    assert_eq!(
        attrs_map(&records[1]),
        BTreeMap::from([
            (
                "log.file.path".into(),
                AnyValue::new_string("/var/log/row1.log")
            ),
            ("keep".into(), AnyValue::new_bool(true)),
        ])
    );

    assert_eq!(records[2].body, Some(AnyValue::new_string("row2")));
    assert_eq!(
        attrs_map(&records[2]),
        BTreeMap::from([
            (
                "log.file.path".into(),
                AnyValue::new_string("/var/log/row2.log")
            ),
            ("override".into(), AnyValue::new_string("new")),
            ("status".into(), AnyValue::new_int(503)),
        ])
    );

    assert_eq!(records[3].body, Some(AnyValue::new_string("not-json-row3")));
    assert!(records[3].attributes.is_empty());
}

/// Scenario: `attributes` is omitted from parser configuration.
/// Guarantees: Existing behavior is unchanged and no `LogAttrs` payload is created when none existed.
#[test]
fn test_attributes_omitted_backward_compatibility() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;

    let config = parsing_config("json");
    let rec = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"raw-data":"hello","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":42}"#,
        ))
        .finish();
    let (otap, records) = run_parser_batch(config, vec![rec]);
    assert!(otap.get(ArrowPayloadType::LogAttrs).is_none());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body, Some(AnyValue::new_string("hello")));
    assert!(records[0].attributes.is_empty());
}

/// Scenario: Invalid `attributes` configurations reach validator and factory creation.
/// Guarantees: Unsupported formats, empty rules, duplicate targets, bad pointers, exclude/skip_consumed rules, and unknown captures fail with the expected diagnostic.
#[test]
fn test_attributes_config_validation() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let cases = [
        (
            "csv",
            json!({"unpack_all": true}),
            "only supported for json and regex",
        ),
        (
            "json",
            json!({}),
            "attributes requires unpack_all or a non-empty mapping",
        ),
        (
            "json",
            json!({"mapping": {"/a": "a"}, "exclude": ["/b"]}),
            "attributes.exclude requires unpack_all",
        ),
        (
            "regex",
            json!({"mapping": {"message": "msg"}, "exclude": ["ts"]}),
            "attributes.exclude requires unpack_all",
        ),
        (
            "json",
            json!({"mapping": {"/a": "a"}, "skip_consumed": false}),
            "attributes.skip_consumed requires unpack_all",
        ),
        (
            "regex",
            json!({"mapping": {"message": "msg"}, "skip_consumed": true}),
            "attributes.skip_consumed requires unpack_all",
        ),
        (
            "json",
            json!({"unpack_all": true, "exclude": ["secret"]}),
            "invalid JSON pointer",
        ),
        (
            "json",
            json!({"unpack_all": true, "exclude": ["/nested/secret"]}),
            "top-level JSON pointer",
        ),
        (
            "json",
            json!({"unpack_all": true, "exclude": ["/"]}),
            "top-level JSON pointer",
        ),
        (
            "json",
            json!({"unpack_all": true, "exclude": [""]}),
            "top-level JSON pointer",
        ),
        (
            "json",
            json!({"unpack_all": true, "exclude": ["/a", "/a"]}),
            "duplicate attributes.exclude entry",
        ),
        (
            "regex",
            json!({"unpack_all": true, "exclude": [""]}),
            "attributes.exclude entry cannot be empty",
        ),
        (
            "regex",
            json!({"unpack_all": true, "exclude": ["ts", "ts"]}),
            "duplicate attributes.exclude entry",
        ),
        (
            "json",
            json!({"mapping": {"/a": ""}}),
            "attribute target key cannot be empty",
        ),
        (
            "json",
            json!({"mapping": {"/a": "dup", "/b": "dup"}}),
            "duplicate attribute target key",
        ),
        (
            "json",
            json!({"mapping": {"no_slash": "key"}}),
            "invalid JSON pointer",
        ),
        (
            "json",
            json!({"mapping": {"/bad~2": "key"}}),
            "invalid JSON pointer",
        ),
        (
            "regex",
            json!({"mapping": {"absent": "key"}}),
            "unknown regex capture",
        ),
        (
            "regex",
            json!({"unpack_all": true, "exclude": ["absent"]}),
            "unknown regex capture",
        ),
        ("json", json!({"unknown_field": true}), "unknown field"),
    ];
    for (format, attrs, expected_err) in cases {
        let mut config = parsing_config(format);
        config["attributes"] = attrs.clone();
        let validate_err = validate_log_parser_config(&config)
            .expect_err(&format!("expected validate error for {format} {attrs}"));
        assert!(
            validate_err.to_string().contains(expected_err),
            "{format} {attrs}: expected error containing {expected_err:?}, got {validate_err}"
        );
        let create_err = match try_create_with_config(config, &runtime) {
            Ok(_) => panic!("expected create error for {format} {attrs}"),
            Err(err) => err,
        };
        assert!(
            create_err.to_string().contains(expected_err),
            "{format} {attrs}: expected create error containing {expected_err:?}, got {create_err}"
        );
    }
}

fn attrs_map_opt(record: &LogRecord) -> BTreeMap<String, Option<AnyValue>> {
    let mut map = BTreeMap::new();
    for kv in &record.attributes {
        let prev = map.insert(kv.key.clone(), kv.value.clone());
        assert!(prev.is_none(), "duplicate attribute key {}", kv.key);
    }
    map
}

/// Scenario: Existing LogAttrs hold default values (omitted columns) and all OTAP value types alongside cross-type overwrites.
/// Guarantees: Default scalar attributes (`""`, `0`, `0.0`, empty bytes) survive intact on valid and malformed rows, all 8 value types round-trip, and cross-type overwrites replace values without duplicates.
#[test]
fn test_attributes_preserves_all_existing_types_defaults_and_cross_type_overwrites() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        ArrayValue, KeyValueList, any_value,
    };

    let mut config = parsing_config("json");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    let _ = config.as_object_mut().unwrap().remove("severity");
    config["body"] = json!({"source": "/msg"});
    config["attributes"] = json!({"unpack_all": true});

    // Batch 1: Every existing Str/Int/Double/Bytes attribute holds its type's default value,
    // causing OTAP's encoder to omit those value columns via `default_values_optional: true`.
    let mut valid_defaults = LogRecord::build()
        .body(AnyValue::new_string(r#"{"msg":"ok","added":42}"#))
        .finish();
    valid_defaults.attributes = vec![
        KeyValue::new("def_str", AnyValue::new_string("")),
        KeyValue::new("def_int", AnyValue::new_int(0)),
        KeyValue::new("def_double", AnyValue::new_double(0.0)),
        KeyValue::new(
            "def_bytes",
            AnyValue {
                value: Some(any_value::Value::BytesValue(Vec::new())),
            },
        ),
        KeyValue {
            key: "def_empty".into(),
            value: None,
        },
    ];
    let mut malformed_defaults = LogRecord::build()
        .body(AnyValue::new_string("not-json"))
        .finish();
    malformed_defaults.attributes = valid_defaults.attributes.clone();

    let (_otap, records) =
        run_parser_batch(config.clone(), vec![valid_defaults, malformed_defaults]);
    assert_eq!(records.len(), 2);
    for (idx, rec) in records.iter().enumerate() {
        let map = attrs_map_opt(rec);
        assert_eq!(
            map.get("def_str"),
            Some(&Some(AnyValue::new_string(""))),
            "row {idx}"
        );
        assert_eq!(
            map.get("def_int"),
            Some(&Some(AnyValue::new_int(0))),
            "row {idx}"
        );
        assert_eq!(
            map.get("def_double"),
            Some(&Some(AnyValue::new_double(0.0))),
            "row {idx}"
        );
        assert_eq!(
            map.get("def_bytes"),
            Some(&Some(AnyValue {
                value: Some(any_value::Value::BytesValue(Vec::new())),
            })),
            "row {idx}"
        );
        assert!(
            matches!(
                map.get("def_empty"),
                Some(None | Some(AnyValue { value: None }))
            ),
            "row {idx}"
        );
    }
    assert_eq!(
        attrs_map_opt(&records[0]).get("added"),
        Some(&Some(AnyValue::new_int(42)))
    );
    assert!(!attrs_map_opt(&records[1]).contains_key("added"));

    // Batch 2: Non-default Double, Bool(false), Bytes, Map, Slice plus cross-type overwrites.
    let kvlist = AnyValue {
        value: Some(any_value::Value::KvlistValue(KeyValueList {
            values: vec![KeyValue::new("nested_k", AnyValue::new_string("nested_v"))],
        })),
    };
    let slice_val = AnyValue {
        value: Some(any_value::Value::ArrayValue(ArrayValue {
            values: vec![AnyValue::new_int(1), AnyValue::new_int(2)],
        })),
    };
    let bytes_val = AnyValue {
        value: Some(any_value::Value::BytesValue(vec![0xde, 0xad])),
    };
    let mut rich = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"msg":"rich","str_to_int":99,"int_to_bool":false,"map_to_str":"flat"}"#,
        ))
        .finish();
    rich.attributes = vec![
        KeyValue::new("keep_double", AnyValue::new_double(3.5)),
        KeyValue::new("keep_bool", AnyValue::new_bool(false)),
        KeyValue::new("keep_bytes", bytes_val.clone()),
        KeyValue::new("keep_map", kvlist.clone()),
        KeyValue::new("keep_slice", slice_val.clone()),
        KeyValue::new("str_to_int", AnyValue::new_string("old")),
        KeyValue::new("int_to_bool", AnyValue::new_int(123)),
        KeyValue::new("map_to_str", kvlist.clone()),
    ];

    let (_otap, records) = run_parser_batch(config, vec![rich]);
    let map = attrs_map(&records[0]);
    assert_eq!(map.get("keep_double"), Some(&AnyValue::new_double(3.5)));
    assert_eq!(map.get("keep_bool"), Some(&AnyValue::new_bool(false)));
    assert_eq!(map.get("keep_bytes"), Some(&bytes_val));
    assert_eq!(map.get("keep_map"), Some(&kvlist));
    assert_eq!(map.get("keep_slice"), Some(&slice_val));
    assert_eq!(map.get("str_to_int"), Some(&AnyValue::new_int(99)));
    assert_eq!(map.get("int_to_bool"), Some(&AnyValue::new_bool(false)));
    assert_eq!(map.get("map_to_str"), Some(&AnyValue::new_string("flat")));
}

/// Scenario: Structurally valid JSON and regex logs with unpackable attributes fail body, timestamp, or severity mapping.
/// Guarantees: Failed rows preserve original body and existing attributes with zero leaked attributes, valid neighbors unpack, and record metrics match.
#[test]
fn test_attributes_on_error_preserve_for_body_timestamp_severity_failures() {
    for format in ["json", "regex"] {
        let mut config = parsing_config(format);
        config["attributes"] = json!({"unpack_all": true});
        if format == "regex" {
            config["pattern"] =
                r"(?s)(?:ts=(?P<ts>\S+) )?sev=(?P<sev>\S+) extra=(?P<extra>\w+)(?: msg=(?P<message>.*))?"
                    .into();
            config["body"] = json!({"source": "message"});
        }
        let records_in = if format == "json" {
            vec![
                // Valid row
                LogRecord::build()
                    .body(AnyValue::new_string(
                        r#"{"raw-data":"ok","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":"yes"}"#,
                    ))
                    .finish(),
                // Body failure (non-string body)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string(
                            r#"{"raw-data":123,"ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":"leak"}"#,
                        ))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("body"))];
                    r
                },
                // Timestamp failure (bad rfc3339)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string(
                            r#"{"raw-data":"ok","ts":"not-a-ts","sev":"INFO","extra":"leak"}"#,
                        ))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("ts"))];
                    r
                },
                // Severity failure (unknown level)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string(
                            r#"{"raw-data":"ok","ts":"1970-01-01T00:00:02Z","sev":"TRACE","extra":"leak"}"#,
                        ))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("sev"))];
                    r
                },
            ]
        } else {
            vec![
                // Valid row
                LogRecord::build()
                    .body(AnyValue::new_string(
                        "ts=1970-01-01T00:00:02Z sev=INFO extra=yes msg=ok",
                    ))
                    .finish(),
                // Body failure (unmatched optional message capture)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string(
                            "ts=1970-01-01T00:00:02Z sev=INFO extra=leak",
                        ))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("body"))];
                    r
                },
                // Timestamp failure (missing ts and observed == 0)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string("sev=INFO extra=leak msg=ok"))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("ts"))];
                    r
                },
                // Severity failure (unknown level)
                {
                    let mut r = LogRecord::build()
                        .body(AnyValue::new_string(
                            "ts=1970-01-01T00:00:02Z sev=TRACE extra=leak msg=ok",
                        ))
                        .finish();
                    r.attributes = vec![KeyValue::new("keep", AnyValue::new_string("sev"))];
                    r
                },
            ]
        };

        let runtime = TestRuntime::<OtapPdata>::new();
        let registry = runtime.metrics_registry();
        let reporter = runtime.metrics_reporter();
        let processor = try_create_with_config(config, &runtime).unwrap();
        let captured = std::rc::Rc::new(std::cell::RefCell::new(None));
        let captured_out = captured.clone();
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let batch = to_otap_logs(records_in);
                ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                    .await
                    .unwrap();
                let mut outputs = ctx.drain_pdata().await;
                assert_eq!(outputs.len(), 1);
                let otap = outputs
                    .pop()
                    .unwrap()
                    .payload()
                    .try_into_otap(&CodecService::new().unwrap())
                    .unwrap();
                *captured_out.borrow_mut() = Some(otap);
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter,
                }))
                .await
                .unwrap();
            })
            .validate(move |_ctx| async move {
                registry.flush_pending_metrics().await.unwrap();
                let points = parsing_metric_points(&registry);
                for reason in ["body", "timestamp", "severity"] {
                    assert_eq!(
                        parser_metric_value(
                            &points,
                            "records",
                            &[("format", format), ("reason", reason)],
                        ),
                        Some(1),
                        "{format} missing record metric for {reason}: {points:?}"
                    );
                }
            });

        let otap = captured.borrow_mut().take().unwrap();
        let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&otap) else {
            panic!("expected logs");
        };
        let out: Vec<LogRecord> = logs
            .resource_logs
            .into_iter()
            .flat_map(|rl| rl.scope_logs)
            .flat_map(|sl| sl.log_records)
            .collect();
        assert_eq!(out.len(), 4);
        assert_eq!(
            attrs_map(&out[0]).get("extra"),
            Some(&AnyValue::new_string("yes"))
        );
        for (idx, expected_keep) in [(1, "body"), (2, "ts"), (3, "sev")] {
            let map = attrs_map(&out[idx]);
            assert_eq!(
                map.len(),
                1,
                "{format} row {idx} leaked attributes: {map:?}"
            );
            assert_eq!(map.get("keep"), Some(&AnyValue::new_string(expected_keep)));
        }
    }
}

/// Scenario: `attributes` is configured for JSON and regex, but no attributes are extracted for any row in the batch.
/// Guarantees: `update_log_attributes` is skipped, no empty `LogAttrs` payload is attached, and no synthetic `Logs.id` column is created.
#[test]
fn test_attributes_configured_no_extractions_skips_log_attrs() {
    use otel_arrow_dfe_pdata::{proto::opentelemetry::arrow::v1::ArrowPayloadType, schema::consts};

    let mut json_cfg = parsing_config("json");
    let _ = json_cfg.as_object_mut().unwrap().remove("timestamp");
    let _ = json_cfg.as_object_mut().unwrap().remove("severity");
    json_cfg["body"] = json!({"source": "/msg"});
    json_cfg["attributes"] = json!({"unpack_all": true, "exclude": ["/secret"]});
    let json_rec = LogRecord::build()
        .body(AnyValue::new_string(
            r#"{"msg":"only-body","nil":null,"secret":"drop"}"#,
        ))
        .finish();
    let (otap, records) = run_parser_batch(json_cfg, vec![json_rec]);
    assert!(otap.get(ArrowPayloadType::LogAttrs).is_none());
    assert!(
        otap.root_record_batch()
            .unwrap()
            .column_by_name(consts::ID)
            .is_none()
    );
    assert_eq!(records[0].body, Some(AnyValue::new_string("only-body")));
    assert!(records[0].attributes.is_empty());

    let mut regex_cfg = parsing_config("regex");
    let _ = regex_cfg.as_object_mut().unwrap().remove("timestamp");
    let _ = regex_cfg.as_object_mut().unwrap().remove("severity");
    regex_cfg["pattern"] = r"(?:(?P<opt>\w+): )?(?P<msg>.*)".into();
    regex_cfg["body"] = json!({"source": "msg"});
    regex_cfg["attributes"] = json!({"mapping": {"opt": "optional.tag"}});
    let regex_rec = LogRecord::build()
        .body(AnyValue::new_string("no-prefix"))
        .finish();
    let (otap, records) = run_parser_batch(regex_cfg, vec![regex_rec]);
    assert!(otap.get(ArrowPayloadType::LogAttrs).is_none());
    assert!(
        otap.root_record_batch()
            .unwrap()
            .column_by_name(consts::ID)
            .is_none()
    );
    assert_eq!(records[0].body, Some(AnyValue::new_string("no-prefix")));
    assert!(records[0].attributes.is_empty());
}

/// Scenario: An unpacked JSON attribute overwrites a sensitive existing `LogAttrs` string value.
/// Guarantees: The overwritten sensitive string does not remain in output `LogAttrs` Arrow buffers under default sanitization.
#[test]
fn test_attributes_sanitization_removes_overwritten_sensitive_values() {
    use arrow::array::BinaryArray;
    use otel_arrow_dfe_pdata::{
        arrays::ByteArrayAccessor, proto::opentelemetry::arrow::v1::ArrowPayloadType,
        schema::consts,
    };

    let mut config = parsing_config("json");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    let _ = config.as_object_mut().unwrap().remove("severity");
    config["body"] = json!({"source": "/msg"});
    config["attributes"] = json!({"unpack_all": true});

    let mut rec = LogRecord::build()
        .body(AnyValue::new_string(r#"{"msg":"ok","token":"redacted"}"#))
        .finish();
    rec.attributes = vec![KeyValue::new(
        "token",
        AnyValue::new_string("super-secret-token"),
    )];

    let (otap, records) = run_parser_batch(config, vec![rec]);
    assert_eq!(
        attrs_map(&records[0]).get("token"),
        Some(&AnyValue::new_string("redacted"))
    );
    let log_attrs = otap.get(ArrowPayloadType::LogAttrs).unwrap();
    let str_col = log_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap();
    let accessor = ByteArrayAccessor::try_new(str_col).ok();
    let mut found_secret = false;
    if let Some(accessor) = accessor {
        for row in 0..log_attrs.num_rows() {
            if accessor.slice_at(row) == Some(b"super-secret-token") {
                found_secret = true;
            }
        }
    }
    if let Some(dict) = str_col
        .as_any()
        .downcast_ref::<arrow::array::DictionaryArray<arrow::datatypes::UInt16Type>>()
    {
        if let Some(vals) = dict.values().as_any().downcast_ref::<BinaryArray>() {
            found_secret |= vals.iter().flatten().any(|v| v == b"super-secret-token");
        }
        if let Some(vals) = dict
            .values()
            .as_any()
            .downcast_ref::<arrow::array::StringArray>()
        {
            found_secret |= vals.iter().flatten().any(|v| v == "super-secret-token");
        }
    }
    assert!(
        !found_secret,
        "overwritten secret must not remain in LogAttrs buffers"
    );
}
