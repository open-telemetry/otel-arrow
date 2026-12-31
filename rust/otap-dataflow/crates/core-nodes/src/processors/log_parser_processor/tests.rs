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
        if let Some(nodes) = node.get("nodes").and_then(Value::as_object) {
            for (name, def) in nodes {
                match def["type"].as_str() {
                    Some("processor:log_parser") => {
                        (LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&def["config"]).unwrap();
                        assert!(
                            try_create_with_config(def["config"].clone(), &runtime).is_ok(),
                            "node {name}"
                        );
                    }
                    Some("processor:transform") => {
                        #[cfg(feature = "transform")]
                        {
                            use crate::processors::transform_processor::TRANSFORM_PROCESSOR_FACTORY;
                            (TRANSFORM_PROCESSOR_FACTORY.validate_config)(&def["config"]).unwrap();
                        }
                    }
                    other => panic!("unexpected documented node {name} type {other:?}"),
                }
            }
            composition_examples += 1;
        }
        if node["config"].get("format").is_some() {
            (LOG_PARSER_PROCESSOR_FACTORY.validate_config)(&node["config"]).unwrap();
            assert!(try_create_with_config(node["config"].clone(), &runtime).is_ok());
            examples += 1;
        }
    }
    assert_eq!(examples, 4);
    assert_eq!(composition_examples, 2);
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

fn run_parser_with_metrics(
    config: Value,
    records: Vec<LogRecord>,
) -> (OtapArrowRecords, Vec<LogRecord>, Vec<ParserMetricPoint>) {
    use std::{cell::RefCell, rc::Rc};

    let runtime = TestRuntime::<OtapPdata>::new();
    let (registry, reporter) = (runtime.metrics_registry(), runtime.metrics_reporter());
    let processor = try_create_with_config(config, &runtime).unwrap();
    let captured = Rc::new(RefCell::new(None));
    let metrics = Rc::new(RefCell::new(Vec::new()));
    let (captured_out, metrics_out) = (captured.clone(), metrics.clone());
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
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_| async move {
            registry.flush_pending_metrics().await.unwrap();
            *metrics_out.borrow_mut() = parsing_metric_points(&registry);
        });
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
    let points = metrics.borrow_mut().drain(..).collect();
    (otap, out_records, points)
}

fn run_parser_batch(config: Value, records: Vec<LogRecord>) -> (OtapArrowRecords, Vec<LogRecord>) {
    let (otap, out, _) = run_parser_with_metrics(config, records);
    (otap, out)
}

fn log_rec(body: &str, attrs: Vec<KeyValue>) -> LogRecord {
    let mut r = LogRecord::build().body(AnyValue::new_string(body)).finish();
    r.attributes = attrs;
    r
}

fn kv_str(k: &str, v: &str) -> KeyValue {
    KeyValue::new(k, AnyValue::new_string(v))
}

fn json_msg_config(attrs: Value) -> Value {
    let mut config = parsing_config("json");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    let _ = config.as_object_mut().unwrap().remove("severity");
    config["body"] = json!({"source": "/msg"});
    config["attributes"] = attrs;
    config
}

fn attrs_map_opt(record: &LogRecord) -> BTreeMap<String, Option<AnyValue>> {
    let mut map = BTreeMap::new();
    for kv in &record.attributes {
        let prev = map.insert(kv.key.clone(), kv.value.clone());
        assert!(prev.is_none(), "duplicate attribute key {}", kv.key);
    }
    map
}

fn attrs_map(record: &LogRecord) -> BTreeMap<String, AnyValue> {
    attrs_map_opt(record)
        .into_iter()
        .map(|(k, v)| (k, v.expect("attribute value")))
        .collect()
}

/// Scenario: JSON log records unpack top-level scalar and nested fields into OTAP log attributes.
/// Guarantees: Native scalar/Map/Slice types are preserved, nulls/consumed/excluded keys are skipped, `unpack_all` preserves existing attributes on collision, and explicit `mapping` overwrites them.
#[test]
fn test_json_attributes_unpack_all_types_and_preserve_existing() {
    let mut config = parsing_config("json");
    config["body"] = json!({"source": "/message"});
    config["attributes"] = json!({
        "unpack_all": true,
        "exclude": ["/secret"],
        "mapping": {
            "/nested/req_id": "request.id",
            "/mapped_src": "explicit_existing"
        }
    });
    let record = log_rec(
        r#"{"message":"handled request","ts":"1970-01-01T00:00:02Z","sev":"INFO","http_status":200,"delta":-5,"latency_ms":12.5,"ok":true,"empty":null,"secret":"drop-me","log.file.path":"/spoofed/path.log","existing":"unpacked-should-not-overwrite","mapped_src":"overwritten-by-mapping","nested":{"req_id":"abc-123","k":1},"tags":["a","b"]}"#,
        vec![
            kv_str("log.file.path", "/var/log/app.log"),
            kv_str("log.file.name", "app.log"),
            kv_str("existing", "old-value"),
            kv_str("explicit_existing", "old-mapped"),
            KeyValue::new("kept_int", AnyValue::new_int(7)),
        ],
    );
    let (_otap, records) = run_parser_batch(config.clone(), vec![record]);
    assert_eq!(records.len(), 1);
    let out = &records[0];
    assert_eq!(out.body, Some(AnyValue::new_string("handled request")));
    assert_eq!(out.time_unix_nano, 2_000_000_000);
    assert_eq!(
        (out.severity_number, out.severity_text.as_str()),
        (9, "INFO")
    );
    assert_eq!(
        attrs_map(out),
        BTreeMap::from([
            (
                "log.file.path".into(),
                AnyValue::new_string("/var/log/app.log")
            ),
            ("log.file.name".into(), AnyValue::new_string("app.log")),
            ("kept_int".into(), AnyValue::new_int(7)),
            ("existing".into(), AnyValue::new_string("old-value")),
            (
                "explicit_existing".into(),
                AnyValue::new_string("overwritten-by-mapping")
            ),
            ("http_status".into(), AnyValue::new_int(200)),
            ("delta".into(), AnyValue::new_int(-5)),
            ("latency_ms".into(), AnyValue::new_double(12.5)),
            ("ok".into(), AnyValue::new_bool(true)),
            ("request.id".into(), AnyValue::new_string("abc-123")),
            (
                "nested".into(),
                AnyValue::new_kvlist(vec![
                    kv_str("req_id", "abc-123"),
                    KeyValue::new("k", AnyValue::new_int(1)),
                ])
            ),
            (
                "tags".into(),
                AnyValue::new_array(vec![AnyValue::new_string("a"), AnyValue::new_string("b")])
            ),
        ])
    );

    // Setting skip_consumed=false emits consumed top-level fields as attributes too.
    config["attributes"] = json!({"unpack_all": true, "skip_consumed": false});
    let rec = log_rec(
        r#"{"message":"hi","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":1}"#,
        vec![],
    );
    let (_otap, records) = run_parser_batch(config, vec![rec]);
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            ("message".into(), AnyValue::new_string("hi")),
            ("ts".into(), AnyValue::new_string("1970-01-01T00:00:02Z")),
            ("sev".into(), AnyValue::new_string("INFO")),
            ("extra".into(), AnyValue::new_int(1)),
        ])
    );
}

/// Scenario: A JSON record exceeds `limits.max_entries` while unpacking attributes.
/// Guarantees: Oversized records hit the limit and preserve original body and attributes; valid neighbors unpack.
#[test]
fn test_json_attributes_respects_max_entries_limit() {
    let mut config = json_msg_config(json!({"unpack_all": true}));
    config["limits"]["max_entries"] = 4.into();
    let oversized = r#"{"msg":"too-wide","k1":1,"k2":2,"k3":3,"k4":4}"#;
    let (_otap, records) = run_parser_batch(
        config,
        vec![
            log_rec(
                r#"{"msg":"ok","a":1,"b":true}"#,
                vec![kv_str("log.file.path", "a.log")],
            ),
            log_rec(oversized, vec![kv_str("log.file.path", "b.log")]),
        ],
    );
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].body, Some(AnyValue::new_string("ok")));
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            ("log.file.path".into(), AnyValue::new_string("a.log")),
            ("a".into(), AnyValue::new_int(1)),
            ("b".into(), AnyValue::new_bool(true)),
        ])
    );
    assert_eq!(records[1].body, Some(AnyValue::new_string(oversized)));
    assert_eq!(
        attrs_map(&records[1]),
        BTreeMap::from([("log.file.path".into(), AnyValue::new_string("b.log"))])
    );
}

/// Scenario: GKE glog lines are parsed with regex named captures mapped or unpacked into log attributes.
/// Guarantees: Severity, body, source_file, source_line, and pid extract cleanly while optional captures omit when absent.
#[test]
fn test_regex_glog_named_captures_to_attributes() {
    let mut config = parsing_config("regex");
    let _ = config.as_object_mut().unwrap().remove("timestamp");
    config["pattern"] = r"(?s)(?P<sev>[IWEF])(?P<glog_ts>\d{4} \d{2}:\d{2}:\d{2}\.\d+)\s+(?P<pid>\d+)\s+(?P<source_file>[^:\s]+):(?P<source_line>\d+)\]\s+(?:(?P<component>[a-z0-9_-]+):\s+)?(?P<message>.*)".into();
    config["body"] = json!({"source": "message"});
    config["severity"] = json!({"source": "sev", "mapping": {"I": 9, "W": 13, "E": 17, "F": 21}});
    config["attributes"] = json!({
        "mapping": {
            "source_file": "code.file.path",
            "source_line": "code.line.number",
            "pid": "process.pid",
            "component": "k8s.component"
        }
    });
    let line1 = log_rec(
        "E0415 12:34:56.789012    1234 kubelet.go:2345] sync: failed to sync pod",
        vec![kv_str("log.file.path", "/var/log/kubelet.log")],
    );
    let line2 = log_rec(
        "I0415 12:34:56.789013 42 pod_workers.go:1298] SyncPod completed",
        vec![],
    );

    let (_otap, records) = run_parser_batch(config.clone(), vec![line1.clone(), line2]);
    assert_eq!(records.len(), 2);
    assert_eq!(
        (
            records[0].severity_number,
            records[0].severity_text.as_str()
        ),
        (17, "E")
    );
    assert_eq!(
        records[0].body,
        Some(AnyValue::new_string("failed to sync pod"))
    );
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            (
                "log.file.path".into(),
                AnyValue::new_string("/var/log/kubelet.log")
            ),
            ("code.file.path".into(), AnyValue::new_string("kubelet.go")),
            ("code.line.number".into(), AnyValue::new_string("2345")),
            ("process.pid".into(), AnyValue::new_string("1234")),
            ("k8s.component".into(), AnyValue::new_string("sync")),
        ])
    );
    assert_eq!(
        (
            records[1].severity_number,
            records[1].severity_text.as_str()
        ),
        (9, "I")
    );
    assert_eq!(
        records[1].body,
        Some(AnyValue::new_string("SyncPod completed"))
    );
    assert_eq!(
        attrs_map(&records[1]),
        BTreeMap::from([
            (
                "code.file.path".into(),
                AnyValue::new_string("pod_workers.go")
            ),
            ("code.line.number".into(), AnyValue::new_string("1298")),
            ("process.pid".into(), AnyValue::new_string("42")),
        ])
    );

    // unpack_all preserves existing attributes on collision while explicit mapping overwrites them.
    config["attributes"] = json!({
        "unpack_all": true,
        "exclude": ["glog_ts"],
        "mapping": {"component": "component"}
    });
    let mut line1_with_existing = line1;
    line1_with_existing
        .attributes
        .push(kv_str("source_file", "preserved.go"));
    line1_with_existing
        .attributes
        .push(kv_str("component", "old-component"));
    let (_otap, records) = run_parser_batch(config, vec![line1_with_existing]);
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            (
                "log.file.path".into(),
                AnyValue::new_string("/var/log/kubelet.log")
            ),
            ("source_file".into(), AnyValue::new_string("preserved.go")),
            ("source_line".into(), AnyValue::new_string("2345")),
            ("pid".into(), AnyValue::new_string("1234")),
            ("component".into(), AnyValue::new_string("sync")),
        ])
    );
}

/// Scenario: A mixed batch combines valid and malformed rows with and without existing attributes.
/// Guarantees: Parent IDs stay aligned per row, valid rows unpack without overwriting existing attributes unless mapped, and failed rows preserve everything.
#[test]
fn test_attributes_mixed_batch_preserves_parent_ids_and_failed_rows() {
    let config = json_msg_config(json!({
        "unpack_all": true,
        "mapping": {"/mapped_override": "mapped_override"}
    }));
    let (_otap, records) = run_parser_batch(
        config,
        vec![
            log_rec(r#"{"msg":"row0","user":"alice"}"#, vec![]),
            log_rec(
                "not-json-row1",
                vec![
                    kv_str("log.file.path", "/var/log/row1.log"),
                    KeyValue::new("keep", AnyValue::new_bool(true)),
                ],
            ),
            log_rec(
                r#"{"msg":"row2","status":503,"override":"new","mapped_override":"mapped-new"}"#,
                vec![
                    kv_str("log.file.path", "/var/log/row2.log"),
                    kv_str("override", "old"),
                    kv_str("mapped_override", "mapped-old"),
                ],
            ),
            log_rec("not-json-row3", vec![]),
        ],
    );
    let expected = [
        (
            "row0",
            BTreeMap::from([("user".into(), AnyValue::new_string("alice"))]),
        ),
        (
            "not-json-row1",
            BTreeMap::from([
                (
                    "log.file.path".into(),
                    AnyValue::new_string("/var/log/row1.log"),
                ),
                ("keep".into(), AnyValue::new_bool(true)),
            ]),
        ),
        (
            "row2",
            BTreeMap::from([
                (
                    "log.file.path".into(),
                    AnyValue::new_string("/var/log/row2.log"),
                ),
                ("override".into(), AnyValue::new_string("old")),
                ("mapped_override".into(), AnyValue::new_string("mapped-new")),
                ("status".into(), AnyValue::new_int(503)),
            ]),
        ),
        ("not-json-row3", BTreeMap::new()),
    ];
    assert_eq!(records.len(), expected.len());
    for (rec, (body, attrs)) in records.iter().zip(expected) {
        assert_eq!(rec.body, Some(AnyValue::new_string(body)));
        assert_eq!(attrs_map(rec), attrs);
    }
}

/// Scenario: `attributes` is omitted from parser configuration.
/// Guarantees: Existing behavior is unchanged and no `LogAttrs` payload is created when none existed.
#[test]
fn test_attributes_omitted_backward_compatibility() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;

    let rec = log_rec(
        r#"{"raw-data":"hello","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":42}"#,
        vec![],
    );
    let (otap, records) = run_parser_batch(parsing_config("json"), vec![rec]);
    assert!(otap.get(ArrowPayloadType::LogAttrs).is_none());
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
    for (format, attrs, expected) in cases {
        let mut config = parsing_config(format);
        config["attributes"] = attrs.clone();
        let err = validate_log_parser_config(&config).unwrap_err();
        assert!(
            err.to_string().contains(expected),
            "{format} {attrs}: {err}"
        );
        let err = try_create_with_config(config, &runtime).err().unwrap();
        assert!(
            err.to_string().contains(expected),
            "{format} {attrs}: {err}"
        );
    }
}

/// Scenario: Existing LogAttrs hold default values (omitted columns) and all OTAP value types alongside cross-type overwrites.
/// Guarantees: Default scalar attributes (`""`, `0`, `0.0`, empty bytes) survive intact on valid and malformed rows, all 8 value types round-trip, and cross-type overwrites replace values without duplicates.
#[test]
fn test_attributes_preserves_all_existing_types_defaults_and_cross_type_overwrites() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        ArrayValue, KeyValueList, any_value::Value as Av,
    };

    let config = json_msg_config(json!({"unpack_all": true}));
    let empty_bytes = AnyValue {
        value: Some(Av::BytesValue(Vec::new())),
    };
    let defaults = vec![
        kv_str("def_str", ""),
        KeyValue::new("def_int", AnyValue::new_int(0)),
        KeyValue::new("def_double", AnyValue::new_double(0.0)),
        KeyValue::new("def_bytes", empty_bytes.clone()),
        KeyValue {
            key: "def_empty".into(),
            value: None,
        },
    ];
    let (_otap, records) = run_parser_batch(
        config.clone(),
        vec![
            log_rec(r#"{"msg":"ok","added":42}"#, defaults.clone()),
            log_rec("not-json", defaults),
        ],
    );
    assert_eq!(records.len(), 2);
    for (idx, rec) in records.iter().enumerate() {
        let mut map = attrs_map_opt(rec);
        assert!(matches!(
            map.remove("def_empty"),
            Some(None | Some(AnyValue { value: None }))
        ));
        let mut expected = BTreeMap::from([
            ("def_str".into(), Some(AnyValue::new_string(""))),
            ("def_int".into(), Some(AnyValue::new_int(0))),
            ("def_double".into(), Some(AnyValue::new_double(0.0))),
            ("def_bytes".into(), Some(empty_bytes.clone())),
        ]);
        if idx == 0 {
            let _ = expected.insert("added".into(), Some(AnyValue::new_int(42)));
        }
        assert_eq!(map, expected, "row {idx}");
    }

    let kvlist = AnyValue {
        value: Some(Av::KvlistValue(KeyValueList {
            values: vec![kv_str("nested_k", "nested_v")],
        })),
    };
    let slice_val = AnyValue {
        value: Some(Av::ArrayValue(ArrayValue {
            values: vec![AnyValue::new_int(1), AnyValue::new_int(2)],
        })),
    };
    let bytes_val = AnyValue {
        value: Some(Av::BytesValue(vec![0xde, 0xad])),
    };
    let overwrite_cfg = json_msg_config(json!({
        "unpack_all": true,
        "mapping": {
            "/str_to_int": "str_to_int",
            "/int_to_bool": "int_to_bool",
            "/map_to_str": "map_to_str"
        }
    }));
    let rich = log_rec(
        r#"{"msg":"rich","keep_double":"ignored","str_to_int":99,"int_to_bool":false,"map_to_str":"flat"}"#,
        vec![
            KeyValue::new("keep_double", AnyValue::new_double(3.5)),
            KeyValue::new("keep_bool", AnyValue::new_bool(false)),
            KeyValue::new("keep_bytes", bytes_val.clone()),
            KeyValue::new("keep_map", kvlist.clone()),
            KeyValue::new("keep_slice", slice_val.clone()),
            kv_str("str_to_int", "old"),
            KeyValue::new("int_to_bool", AnyValue::new_int(123)),
            KeyValue::new("map_to_str", kvlist.clone()),
        ],
    );
    let (_otap, records) = run_parser_batch(overwrite_cfg, vec![rich]);
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            ("keep_double".into(), AnyValue::new_double(3.5)),
            ("keep_bool".into(), AnyValue::new_bool(false)),
            ("keep_bytes".into(), bytes_val),
            ("keep_map".into(), kvlist),
            ("keep_slice".into(), slice_val),
            ("str_to_int".into(), AnyValue::new_int(99)),
            ("int_to_bool".into(), AnyValue::new_bool(false)),
            ("map_to_str".into(), AnyValue::new_string("flat")),
        ])
    );
}

/// Scenario: Structurally valid JSON and regex logs with unpackable attributes fail body, timestamp, or severity mapping.
/// Guarantees: Failed rows preserve original body and existing attributes with zero leaked attributes, valid neighbors unpack, and record metrics match.
#[test]
fn test_attributes_on_error_preserve_for_body_timestamp_severity_failures() {
    let cases = [
        (
            "json",
            [
                r#"{"raw-data":"ok","ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":"yes"}"#,
                r#"{"raw-data":123,"ts":"1970-01-01T00:00:02Z","sev":"INFO","extra":"leak"}"#,
                r#"{"raw-data":"ok","ts":"not-a-ts","sev":"INFO","extra":"leak"}"#,
                r#"{"raw-data":"ok","ts":"1970-01-01T00:00:02Z","sev":"TRACE","extra":"leak"}"#,
            ],
        ),
        (
            "regex",
            [
                "ts=1970-01-01T00:00:02Z sev=INFO extra=yes msg=ok",
                "ts=1970-01-01T00:00:02Z sev=INFO extra=leak",
                "sev=INFO extra=leak msg=ok",
                "ts=1970-01-01T00:00:02Z sev=TRACE extra=leak msg=ok",
            ],
        ),
    ];
    for (format, bodies) in cases {
        let mut config = parsing_config(format);
        config["attributes"] = json!({"unpack_all": true});
        if format == "regex" {
            config["pattern"] = r"(?s)(?:ts=(?P<ts>\S+) )?sev=(?P<sev>\S+) extra=(?P<extra>\w+)(?: msg=(?P<message>.*))?".into();
            config["body"] = json!({"source": "message"});
        }
        let records_in = vec![
            log_rec(bodies[0], vec![]),
            log_rec(bodies[1], vec![kv_str("keep", "body")]),
            log_rec(bodies[2], vec![kv_str("keep", "ts")]),
            log_rec(bodies[3], vec![kv_str("keep", "sev")]),
        ];
        let (_otap, out, points) = run_parser_with_metrics(config, records_in);
        for reason in ["body", "timestamp", "severity"] {
            assert_eq!(
                parser_metric_value(
                    &points,
                    "records",
                    &[("format", format), ("reason", reason)]
                ),
                Some(1),
                "{format} missing record metric for {reason}: {points:?}"
            );
        }
        assert_eq!(
            attrs_map(&out[0]),
            BTreeMap::from([("extra".into(), AnyValue::new_string("yes"))])
        );
        for (idx, keep) in [(1, "body"), (2, "ts"), (3, "sev")] {
            assert_eq!(
                attrs_map(&out[idx]),
                BTreeMap::from([("keep".into(), AnyValue::new_string(keep))]),
                "{format} row {idx}"
            );
        }
    }
}

/// Scenario: `attributes` is configured for JSON and regex, but no attributes are extracted for any row in the batch.
/// Guarantees: `update_log_attributes` is skipped, no empty `LogAttrs` payload is attached, and no synthetic `Logs.id` column is created.
#[test]
fn test_attributes_configured_no_extractions_skips_log_attrs() {
    use otel_arrow_dfe_pdata::{proto::opentelemetry::arrow::v1::ArrowPayloadType, schema::consts};

    let json_cfg = json_msg_config(json!({"unpack_all": true, "exclude": ["/secret"]}));
    let mut regex_cfg = parsing_config("regex");
    let _ = regex_cfg.as_object_mut().unwrap().remove("timestamp");
    let _ = regex_cfg.as_object_mut().unwrap().remove("severity");
    regex_cfg["pattern"] = r"(?:(?P<opt>\w+): )?(?P<msg>.*)".into();
    regex_cfg["body"] = json!({"source": "msg"});
    regex_cfg["attributes"] = json!({"mapping": {"opt": "optional.tag"}});

    for (cfg, input, expected_body) in [
        (
            json_cfg,
            r#"{"msg":"only-body","nil":null,"secret":"drop"}"#,
            "only-body",
        ),
        (regex_cfg, "no-prefix", "no-prefix"),
    ] {
        let (otap, records) = run_parser_batch(cfg, vec![log_rec(input, vec![])]);
        assert!(otap.get(ArrowPayloadType::LogAttrs).is_none());
        assert!(
            otap.root_record_batch()
                .unwrap()
                .column_by_name(consts::ID)
                .is_none()
        );
        assert_eq!(records[0].body, Some(AnyValue::new_string(expected_body)));
        assert!(records[0].attributes.is_empty());
    }
}

/// Scenario: An explicitly mapped JSON attribute overwrites a sensitive existing `LogAttrs` string value.
/// Guarantees: The overwritten sensitive string does not remain in output `LogAttrs` Arrow buffers under default sanitization.
#[test]
fn test_attributes_sanitization_removes_overwritten_sensitive_values() {
    use otel_arrow_dfe_pdata::{proto::opentelemetry::arrow::v1::ArrowPayloadType, schema::consts};

    let config = json_msg_config(json!({"mapping": {"/token": "token"}}));
    let rec = log_rec(
        r#"{"msg":"ok","token":"redacted"}"#,
        vec![kv_str("token", "super-secret-token")],
    );
    let (otap, records) = run_parser_batch(config, vec![rec]);
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([("token".into(), AnyValue::new_string("redacted"))])
    );
    let data = otap
        .get(ArrowPayloadType::LogAttrs)
        .unwrap()
        .column_by_name(consts::ATTRIBUTE_STR)
        .unwrap()
        .to_data();
    let secret = b"super-secret-token";
    let has_secret = data
        .buffers()
        .iter()
        .chain(data.child_data().iter().flat_map(|c| c.buffers()))
        .any(|buf| buf.as_slice().windows(secret.len()).any(|w| w == secret));
    assert!(
        !has_secret,
        "overwritten secret must not remain in LogAttrs buffers"
    );
}

/// Scenario: Nested JSON objects and arrays unpacked by `log_parser` flow into a downstream OPL `transform` processor.
/// Guarantees: Native OTAP `Map` and `Slice` attributes support structured nested path queries in OPL.
#[cfg(feature = "transform")]
#[test]
fn test_json_nested_map_slice_accessible_in_opl() {
    use crate::processors::transform_processor::TRANSFORM_PROCESSOR_FACTORY;
    use std::{cell::RefCell, rc::Rc};

    let parsed = Rc::new(RefCell::new(None));
    let result = parsed.clone();
    let runtime = TestRuntime::<OtapPdata>::new();
    let config = json_msg_config(json!({"unpack_all": true}));
    let processor = try_create_with_config(config, &runtime).unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let batch = to_otap_logs(vec![log_rec(
                r#"{"msg":"ok","http":{"method":"GET","status":200},"tags":["edge","prod"]}"#,
                vec![kv_str("log.file.path", "/var/log/app.log")],
            )]);
            ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                .await
                .unwrap();
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            *result.borrow_mut() = outputs.pop();
        })
        .validate(|_ctx| async {});

    let input = parsed.borrow_mut().take().unwrap();
    let runtime = TestRuntime::<OtapPdata>::new();
    let controller = ControllerContext::new(runtime.metrics_registry());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(TRANSFORM_PROCESSOR_FACTORY.name);
    node.config = json!({
        "opl_query": r#"logs | set attributes["method"] = attributes["http"]["method"] | set attributes["status"] = attributes["http"]["status"] | set attributes["first_tag"] = attributes["tags"][0]"#
    });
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
            ctx.process(Message::PData(input)).await.unwrap();
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            let batch = outputs
                .pop()
                .unwrap()
                .payload()
                .try_into_otap(&CodecService::new().unwrap())
                .unwrap();
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&batch) else {
                panic!("expected logs");
            };
            let map = attrs_map(&logs.resource_logs[0].scope_logs[0].log_records[0]);
            assert_eq!(map.get("method"), Some(&AnyValue::new_string("GET")));
            assert_eq!(map.get("status"), Some(&AnyValue::new_int(200)));
            assert_eq!(map.get("first_tag"), Some(&AnyValue::new_string("edge")));
            assert_eq!(
                map.get("log.file.path"),
                Some(&AnyValue::new_string("/var/log/app.log"))
            );
        })
        .validate(|_ctx| async {});
}

/// Scenario: The documented glog regex `log_parser` + OPL `transform` pipeline processes a valid glog line alongside a malformed line.
/// Guarantees: `code.file.path` stays a string, `code.line.number` and `process.pid` convert to integer attributes, and the malformed record stays unchanged with no empty attributes injected.
#[cfg(feature = "transform")]
#[test]
fn test_documented_glog_regex_to_opl_int_cast_pipeline() {
    use crate::processors::transform_processor::TRANSFORM_PROCESSOR_FACTORY;
    use std::{cell::RefCell, rc::Rc};

    let nodes = include_str!("README.md")
        .split("```yaml")
        .skip(1)
        .map(|block| serde_yaml::from_str::<Value>(block.split("```").next().unwrap()).unwrap())
        .find(|doc| doc["nodes"].get("cast_ints").is_some())
        .expect("documented glog pipeline block");

    let parsed = Rc::new(RefCell::new(None));
    let result = parsed.clone();
    let runtime = TestRuntime::<OtapPdata>::new();
    let processor = try_create_with_config(nodes["nodes"]["parse"]["config"].clone(), &runtime)
        .expect("documented glog parser config");
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let batch = to_otap_logs(vec![
                log_rec(
                    "E0415 12:34:56.789012    1234 kubelet.go:2345] failed to sync pod",
                    vec![kv_str("log.file.path", "/var/log/kubelet.log")],
                ),
                log_rec(
                    "not a glog line",
                    vec![kv_str("log.file.path", "/var/log/other.log")],
                ),
            ]);
            ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                .await
                .unwrap();
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            *result.borrow_mut() = outputs.pop();
        })
        .validate(|_ctx| async {});

    let input = parsed.borrow_mut().take().unwrap();
    let runtime = TestRuntime::<OtapPdata>::new();
    let controller = ControllerContext::new(runtime.metrics_registry());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(TRANSFORM_PROCESSOR_FACTORY.name);
    node.config = nodes["nodes"]["cast_ints"]["config"].clone();
    node.default_output = Some(TEST_OUT_PORT_NAME.into());
    let processor = (TRANSFORM_PROCESSOR_FACTORY.create)(
        pipeline,
        test_node("cast_ints"),
        Arc::new(node),
        runtime.config(),
        &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
    )
    .unwrap();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            ctx.process(Message::PData(input)).await.unwrap();
            let mut outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 1);
            let batch = outputs
                .pop()
                .unwrap()
                .payload()
                .try_into_otap(&CodecService::new().unwrap())
                .unwrap();
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&batch) else {
                panic!("expected logs");
            };
            let records = &logs.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].severity_number, 17);
            assert_eq!(
                records[0].body,
                Some(AnyValue::new_string("failed to sync pod"))
            );
            assert_eq!(
                attrs_map(&records[0]),
                BTreeMap::from([
                    (
                        "log.file.path".into(),
                        AnyValue::new_string("/var/log/kubelet.log")
                    ),
                    ("code.file.path".into(), AnyValue::new_string("kubelet.go")),
                    ("code.line.number".into(), AnyValue::new_int(2345)),
                    ("process.pid".into(), AnyValue::new_int(1234)),
                ])
            );
            assert_eq!(
                records[1].body,
                Some(AnyValue::new_string("not a glog line"))
            );
            assert_eq!(
                attrs_map(&records[1]),
                BTreeMap::from([(
                    "log.file.path".into(),
                    AnyValue::new_string("/var/log/other.log")
                )])
            );
        })
        .validate(|_ctx| async {});
}

fn str_attrs_batch(rows: &[(u16, &str, &str)]) -> arrow::array::RecordBatch {
    use arrow::{
        array::{RecordBatch, StringArray, UInt8Array, UInt16Array},
        datatypes::{DataType, Field, Schema},
    };
    use otel_arrow_dfe_pdata::{
        otlp::attributes::AttributeValueType,
        schema::{FieldExt, consts},
    };

    let parent_ids = UInt16Array::from(rows.iter().map(|(id, _, _)| *id).collect::<Vec<_>>());
    let keys = StringArray::from(rows.iter().map(|(_, k, _)| *k).collect::<Vec<_>>());
    let types = UInt8Array::from(vec![AttributeValueType::Str as u8; rows.len()]);
    let strs = StringArray::from(rows.iter().map(|(_, _, v)| *v).collect::<Vec<_>>());
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ])),
        vec![
            Arc::new(parent_ids),
            Arc::new(keys),
            Arc::new(types),
            Arc::new(strs),
        ],
    )
    .unwrap()
}

fn build_oversized_logs_batch(
    num_rows: usize,
    body_overrides: &[(usize, &str)],
    log_ids: Option<Vec<Option<u16>>>,
    existing_log_attrs: &[(u16, &str, &str)],
) -> OtapArrowRecords {
    use arrow::{
        array::{
            ArrayRef, RecordBatch, StringBuilder, StructArray, TimestampNanosecondArray,
            UInt8Array, UInt16Array,
        },
        datatypes::{DataType, Field, Fields, Schema, TimeUnit},
    };
    use otel_arrow_dfe_pdata::{
        otap::Logs,
        otlp::attributes::AttributeValueType,
        proto::opentelemetry::arrow::v1::ArrowPayloadType,
        schema::{FieldExt, consts},
    };

    let overrides: BTreeMap<usize, &str> = body_overrides.iter().copied().collect();
    let mut body_str = StringBuilder::with_capacity(num_rows, num_rows * 6);
    for row in 0..num_rows {
        body_str.append_value(overrides.get(&row).copied().unwrap_or("plain"));
    }
    let body_type: ArrayRef = Arc::new(UInt8Array::from(vec![
        AttributeValueType::Str as u8;
        num_rows
    ]));
    let body_fields = Fields::from(vec![
        Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
        Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
    ]);
    let body = StructArray::new(
        body_fields.clone(),
        vec![body_type, Arc::new(body_str.finish())],
        None,
    );

    let split_boundary = usize::from(u16::MAX) + 1;
    let parent_ids: Vec<u16> = (0..num_rows)
        .map(|row| u16::from(row >= split_boundary))
        .collect();
    let id_field = Fields::from(vec![
        Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding(),
    ]);
    let resource = StructArray::new(
        id_field.clone(),
        vec![Arc::new(UInt16Array::from(parent_ids.clone())) as ArrayRef],
        None,
    );
    let scope = StructArray::new(
        id_field.clone(),
        vec![Arc::new(UInt16Array::from(parent_ids)) as ArrayRef],
        None,
    );
    let timestamps =
        TimestampNanosecondArray::from((0..num_rows).map(|row| row as i64 + 1).collect::<Vec<_>>());

    let mut fields = Vec::new();
    let mut columns: Vec<ArrayRef> = Vec::new();
    if let Some(ids) = log_ids {
        fields.push(Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding());
        columns.push(Arc::new(UInt16Array::from(ids)));
    }
    fields.push(Field::new(
        consts::RESOURCE,
        DataType::Struct(id_field.clone()),
        true,
    ));
    columns.push(Arc::new(resource));
    fields.push(Field::new(consts::SCOPE, DataType::Struct(id_field), true));
    columns.push(Arc::new(scope));
    fields.push(Field::new(
        consts::TIME_UNIX_NANO,
        DataType::Timestamp(TimeUnit::Nanosecond, None),
        false,
    ));
    columns.push(Arc::new(timestamps));
    fields.push(Field::new(
        consts::BODY,
        DataType::Struct(body_fields),
        true,
    ));
    columns.push(Arc::new(body));

    let logs_rb = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap();
    let mut batch = OtapArrowRecords::Logs(Logs::default());
    batch.set(ArrowPayloadType::Logs, logs_rb).unwrap();
    batch
        .set(
            ArrowPayloadType::ResourceAttrs,
            str_attrs_batch(&[(0, "service.name", "svc-0"), (1, "service.name", "svc-1")]),
        )
        .unwrap();
    batch
        .set(
            ArrowPayloadType::ScopeAttrs,
            str_attrs_batch(&[(0, "scope.tag", "sc-0"), (1, "scope.tag", "sc-1")]),
        )
        .unwrap();
    if !existing_log_attrs.is_empty() {
        batch
            .set(
                ArrowPayloadType::LogAttrs,
                str_attrs_batch(existing_log_attrs),
            )
            .unwrap();
    }
    batch
}

/// Scenario: Batches exceeding 65,536 rows perform sparse attribute extraction, mix existing partial-null IDs across chunks, or extract no attributes.
/// Guarantees: Oversized batches needing u16 log IDs split in exact row order with scoped ResourceAttrs/ScopeAttrs/LogAttrs; batches without attribute extraction stay unsplit.
#[test]
fn test_oversized_batch_sparse_extraction_splits_with_order_and_attrs() {
    use arrow::array::{StringArray, StructArray, TimestampNanosecondArray, UInt16Array};
    use otel_arrow_dfe_pdata::{proto::opentelemetry::arrow::v1::ArrowPayloadType, schema::consts};

    let split_boundary = usize::from(u16::MAX) + 1;
    let run_batch = |batch: OtapArrowRecords| -> Vec<OtapArrowRecords> {
        let runtime = TestRuntime::<OtapPdata>::new();
        let config = json_msg_config(json!({"unpack_all": true}));
        let processor = try_create_with_config(config, &runtime).unwrap();
        let out_batches = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let captured = std::rc::Rc::clone(&out_batches);
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                ctx.process(Message::PData(OtapPdata::new_default(batch.into())))
                    .await
                    .unwrap();
                let codec = CodecService::new().unwrap();
                let mut results = Vec::new();
                for pdata in ctx.drain_pdata().await {
                    results.push(pdata.payload().try_into_otap(&codec).unwrap());
                }
                *captured.borrow_mut() = results;
            })
            .validate(|_ctx| async {});
        out_batches.take()
    };

    // Case 1: 65,537 rows with no Logs.id column and sparse extraction on only the last row.
    let sparse = build_oversized_logs_batch(
        split_boundary + 1,
        &[
            (0, r#"{"msg":"first"}"#),
            (split_boundary - 1, r#"{"msg":"boundary"}"#),
            (split_boundary, r#"{"msg":"tail","sparse":"hit"}"#),
        ],
        None,
        &[],
    );
    let chunks = run_batch(sparse);
    assert_eq!(chunks.len(), 2);

    let root0 = chunks[0].get(ArrowPayloadType::Logs).unwrap();
    assert_eq!(root0.num_rows(), split_boundary);
    assert!(root0.column_by_name(consts::ID).is_none());
    assert!(chunks[0].get(ArrowPayloadType::LogAttrs).is_none());
    let ts0 = root0
        .column_by_name(consts::TIME_UNIX_NANO)
        .unwrap()
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .unwrap();
    assert_eq!(ts0.value(0), 1);
    assert_eq!(ts0.value(split_boundary - 1), split_boundary as i64);
    let body0 = root0
        .column_by_name(consts::BODY)
        .unwrap()
        .as_any()
        .downcast_ref::<StructArray>()
        .unwrap()
        .column_by_name(consts::ATTRIBUTE_STR)
        .unwrap()
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap();
    assert_eq!(body0.value(0), "first");
    assert_eq!(body0.value(1), "plain");
    assert_eq!(body0.value(split_boundary - 1), "boundary");
    assert_eq!(
        chunks[0]
            .get(ArrowPayloadType::ResourceAttrs)
            .unwrap()
            .num_rows(),
        1
    );
    assert_eq!(
        chunks[0]
            .get(ArrowPayloadType::ScopeAttrs)
            .unwrap()
            .num_rows(),
        1
    );

    let OtlpProtoMessage::Logs(chunk1_otlp) = otap_to_otlp(&chunks[1]) else {
        panic!("expected logs");
    };
    assert_eq!(chunk1_otlp.resource_logs.len(), 1);
    assert_eq!(
        chunk1_otlp.resource_logs[0]
            .resource
            .as_ref()
            .unwrap()
            .attributes,
        vec![kv_str("service.name", "svc-1")]
    );
    assert_eq!(
        chunk1_otlp.resource_logs[0].scope_logs[0]
            .scope
            .as_ref()
            .unwrap()
            .attributes,
        vec![kv_str("scope.tag", "sc-1")]
    );
    let tail_records = &chunk1_otlp.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(tail_records.len(), 1);
    assert_eq!(tail_records[0].time_unix_nano, (split_boundary + 1) as u64);
    assert_eq!(tail_records[0].body, Some(AnyValue::new_string("tail")));
    assert_eq!(
        attrs_map(&tail_records[0]),
        BTreeMap::from([("sparse".into(), AnyValue::new_string("hit"))])
    );

    // Case 2: 65,538 rows with partial-null Logs.id and existing LogAttrs owned by both chunks.
    let mut ids = vec![None; split_boundary + 2];
    ids[10] = Some(42);
    ids[split_boundary] = Some(99);
    let mixed = build_oversized_logs_batch(
        split_boundary + 2,
        &[
            (split_boundary, r#"{"msg":"c1-first","extra":"c"}"#),
            (split_boundary + 1, r#"{"msg":"c1-second","tail":"d"}"#),
        ],
        Some(ids),
        &[(42, "existing.0", "kept0"), (99, "existing.1", "kept1")],
    );
    let chunks = run_batch(mixed);
    assert_eq!(chunks.len(), 2);
    let la0 = chunks[0].get(ArrowPayloadType::LogAttrs).unwrap();
    assert_eq!(la0.num_rows(), 1);
    let pid0 = la0
        .column_by_name(consts::PARENT_ID)
        .unwrap()
        .as_any()
        .downcast_ref::<UInt16Array>()
        .unwrap();
    assert_eq!(pid0.value(0), 42);

    let OtlpProtoMessage::Logs(chunk1_otlp) = otap_to_otlp(&chunks[1]) else {
        panic!("expected logs");
    };
    let records = &chunk1_otlp.resource_logs[0].scope_logs[0].log_records;
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].time_unix_nano, (split_boundary + 1) as u64);
    assert_eq!(records[0].body, Some(AnyValue::new_string("c1-first")));
    assert_eq!(
        attrs_map(&records[0]),
        BTreeMap::from([
            ("existing.1".into(), AnyValue::new_string("kept1")),
            ("extra".into(), AnyValue::new_string("c")),
        ])
    );
    assert_eq!(records[1].time_unix_nano, (split_boundary + 2) as u64);
    assert_eq!(records[1].body, Some(AnyValue::new_string("c1-second")));
    assert_eq!(
        attrs_map(&records[1]),
        BTreeMap::from([("tail".into(), AnyValue::new_string("d"))])
    );

    // Case 3: 65,537 rows with no extracted attributes remain a single batch without splitting.
    let no_extract = build_oversized_logs_batch(
        split_boundary + 1,
        &[(split_boundary, r#"{"msg":"only-body"}"#)],
        None,
        &[],
    );
    let chunks = run_batch(no_extract);
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        chunks[0].get(ArrowPayloadType::Logs).unwrap().num_rows(),
        split_boundary + 1
    );
}

/// Scenario: An oversized batch splits into two ordered chunks while carrying upstream Ack/Nack/RETURN_DATA and flow compute context.
/// Guarantees: Upstream completion fires exactly once after both chunks settle, preserving flow compute, permanent vs transient Nack semantics, and retained payload.
#[test]
fn test_oversized_batch_split_preserves_delivery_ownership() {
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;

    #[derive(Clone, Copy)]
    enum Outcome {
        AllAck,
        AckThenTransientNack,
        BothTransientNack,
    }

    let split_boundary = usize::from(u16::MAX) + 1;
    for outcome in [
        Outcome::AllAck,
        Outcome::AckThenTransientNack,
        Outcome::BothTransientNack,
    ] {
        let runtime = TestRuntime::<OtapPdata>::new();
        let config = json_msg_config(json!({"unpack_all": true}));
        let processor = try_create_with_config(config, &runtime).unwrap();
        runtime
            .set_processor(processor)
            .run_test(move |mut ctx| async move {
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(2);
                ctx.set_pipeline_completion_sender(completion_tx);
                let batch = build_oversized_logs_batch(
                    split_boundary + 1,
                    &[(split_boundary, r#"{"msg":"tail","sparse":"hit"}"#)],
                    None,
                    &[],
                );
                let mut pdata = create_pdata_with_subscriber(
                    batch,
                    Interests::ACKS | Interests::NACKS | Interests::RETURN_DATA,
                    77,
                    999,
                );
                pdata.start_flow_metric();
                pdata.add_flow_compute(11);
                ctx.process(Message::PData(pdata)).await.unwrap();
                assert!(completion_rx.try_recv().is_err());

                let mut outputs = ctx.drain_pdata().await;
                assert_eq!(outputs.len(), 2);
                let flow_sum: u64 = outputs
                    .iter_mut()
                    .map(|out| out.take_flow_compute().unwrap())
                    .sum();
                assert_eq!(flow_sum, 11);

                let out0 = outputs.remove(0);
                let out1 = outputs.remove(0);
                match outcome {
                    Outcome::AllAck => {
                        let (_, ack0) = next_ack(AckMsg::new(out0)).unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Ack(ack0)))
                            .await
                            .unwrap();
                        assert!(completion_rx.try_recv().is_err());
                        let (_, ack1) = next_ack(AckMsg::new(out1)).unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Ack(ack1)))
                            .await
                            .unwrap();
                        match completion_rx.try_recv().unwrap() {
                            PipelineCompletionMsg::DeliverAck { ack } => {
                                let (node_id, ack) = next_ack(ack).unwrap();
                                assert_eq!(node_id, 999);
                                let calldata: TestCallData =
                                    ack.unwind.route.calldata.try_into().unwrap();
                                assert_eq!(calldata, TestCallData::new_with(77, 0));
                            }
                            other => panic!("expected DeliverAck, got {other:?}"),
                        }
                    }
                    Outcome::AckThenTransientNack => {
                        let (_, ack0) = next_ack(AckMsg::new(out0)).unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Ack(ack0)))
                            .await
                            .unwrap();
                        assert!(completion_rx.try_recv().is_err());
                        let (_, nack1) = next_nack(NackMsg::new_with_cause(
                            "chunk1 refused",
                            out1,
                            NackCause::Refused,
                        ))
                        .unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Nack(nack1)))
                            .await
                            .unwrap();
                        match completion_rx.try_recv().unwrap() {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                let (node_id, mut nack) = next_nack(nack).unwrap();
                                assert_eq!(node_id, 999);
                                assert!(nack.permanent);
                                assert_eq!(nack.cause, NackCause::Refused);
                                assert_eq!(nack.reason, "chunk1 refused");
                                assert_eq!(nack.refused.num_items(), split_boundary + 1);
                            }
                            other => panic!("expected DeliverNack, got {other:?}"),
                        }
                    }
                    Outcome::BothTransientNack => {
                        let (_, nack0) = next_nack(NackMsg::new_with_cause(
                            "first transient",
                            out0,
                            NackCause::Refused,
                        ))
                        .unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Nack(nack0)))
                            .await
                            .unwrap();
                        assert!(completion_rx.try_recv().is_err());
                        let (_, nack1) = next_nack(NackMsg::new_with_cause(
                            "second transient",
                            out1,
                            NackCause::RouteFull,
                        ))
                        .unwrap();
                        ctx.process(Message::Control(NodeControlMsg::Nack(nack1)))
                            .await
                            .unwrap();
                        match completion_rx.try_recv().unwrap() {
                            PipelineCompletionMsg::DeliverNack { nack } => {
                                let (node_id, mut nack) = next_nack(nack).unwrap();
                                assert_eq!(node_id, 999);
                                assert!(!nack.permanent);
                                assert_eq!(nack.cause, NackCause::Refused);
                                assert_eq!(nack.reason, "first transient");
                                assert_eq!(nack.refused.num_items(), split_boundary + 1);
                            }
                            other => panic!("expected DeliverNack, got {other:?}"),
                        }
                    }
                }
                assert!(completion_rx.try_recv().is_err());
            })
            .validate(|_ctx| async {});
    }
}

/// Scenario: Sending the first chunk of a split oversized batch fails because the output channel is closed.
/// Guarantees: Because no chunk was delivered downstream, the processor emits a transient Nack allowing upstream retry.
#[test]
fn test_oversized_batch_split_first_chunk_send_failure_is_transient() {
    use otel_arrow_dfe_engine::control::PipelineCompletionMsg;

    let runtime = TestRuntime::<OtapPdata>::new();
    let controller = ControllerContext::new(runtime.metrics_registry());
    let pipeline = controller.pipeline_context_with("group".into(), "pipeline".into(), 0, 1, 0);
    let mut node = NodeUserConfig::new_processor_config(LOG_PARSER_PROCESSOR_URN);
    node.config = json_msg_config(json!({"unpack_all": true}));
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

    let split_boundary = usize::from(u16::MAX) + 1;
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(2);
            ctx.set_pipeline_completion_sender(completion_tx);
            let batch = build_oversized_logs_batch(
                split_boundary + 1,
                &[(split_boundary, r#"{"msg":"tail","sparse":"hit"}"#)],
                None,
                &[],
            );
            let pdata = create_pdata_with_subscriber(
                batch,
                Interests::ACKS | Interests::NACKS | Interests::RETURN_DATA,
                88,
                999,
            );
            assert!(ctx.process(Message::PData(pdata)).await.is_err());
            match completion_rx.try_recv().unwrap() {
                PipelineCompletionMsg::DeliverNack { nack } => {
                    let (node_id, mut nack) = next_nack(nack).unwrap();
                    assert_eq!(node_id, 999);
                    assert!(
                        !nack.permanent,
                        "first-chunk send failure must remain transient so upstream can retry"
                    );
                    assert_eq!(nack.refused.num_items(), split_boundary + 1);
                }
                other => panic!("expected DeliverNack, got {other:?}"),
            }
            assert!(completion_rx.try_recv().is_err());
        })
        .validate(|_ctx| async {});
}

/// Scenario: A batch exceeds `limits.max_batch_attribute_bytes` mid-batch, followed by a second valid batch on the same processor.
/// Guarantees: Exceeding records stay atomically preserved under `on_error: preserve` with `limit` metrics while fitting records transform and the processor keeps running for subsequent batches.
#[test]
fn test_max_batch_attribute_bytes_preserves_exceeding_records_and_keeps_processor_running() {
    let runtime = TestRuntime::<OtapPdata>::new();
    let registry = runtime.metrics_registry();
    let reporter = runtime.metrics_reporter();
    let mut config = json_msg_config(json!({"unpack_all": true}));
    config["severity"] = json!({"source": "/sev", "mapping": {"INFO": 9}});
    config["limits"]["max_batch_attribute_bytes"] = json!(512);
    let processor = try_create_with_config(config, &runtime).unwrap();

    let raw_fit = format!(
        r#"{{"msg":"parsed-0","sev":"INFO","payload":"{}"}}"#,
        "a".repeat(120)
    );
    let raw_over = format!(
        r#"{{"msg":"preserved-1","sev":"INFO","payload":"{}"}}"#,
        "b".repeat(400)
    );
    let raw_next_batch = r#"{"msg":"batch-2","sev":"INFO","ok":"yes"}"#;

    let make_record = |raw: &str| {
        let mut record = LogRecord::build().body(AnyValue::new_string(raw)).finish();
        record.attributes = vec![KeyValue::new(
            "log.file.path",
            AnyValue::new_string("/var/log/app.log"),
        )];
        record
    };

    let raw_fit_expected = raw_fit.clone();
    let raw_over_expected = raw_over.clone();
    runtime
        .set_processor(processor)
        .run_test(move |mut ctx| async move {
            let batch1 = to_otap_logs(vec![make_record(&raw_fit), make_record(&raw_over)]);
            ctx.process(Message::PData(OtapPdata::new_default(batch1.into())))
                .await
                .unwrap();

            let batch2 = to_otap_logs(vec![make_record(raw_next_batch)]);
            ctx.process(Message::PData(OtapPdata::new_default(batch2.into())))
                .await
                .unwrap();

            let outputs = ctx.drain_pdata().await;
            assert_eq!(outputs.len(), 2);

            let codec = CodecService::new().unwrap();
            let OtlpProtoMessage::Logs(out1) =
                otap_to_otlp(&outputs[0].clone().payload().try_into_otap(&codec).unwrap())
            else {
                panic!("expected logs output 1");
            };
            let records1 = &out1.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(records1.len(), 2);
            assert_eq!(records1[0].body, Some(AnyValue::new_string("parsed-0")));
            assert_eq!(records1[0].severity_number, 9);
            let attrs0: BTreeMap<_, _> = records1[0]
                .attributes
                .iter()
                .map(|kv| (kv.key.as_str(), kv.value.as_ref()))
                .collect();
            assert_eq!(
                attrs0.get("log.file.path").copied(),
                Some(Some(&AnyValue::new_string("/var/log/app.log")))
            );
            assert_eq!(
                attrs0.get("payload").copied(),
                Some(Some(&AnyValue::new_string("a".repeat(120))))
            );

            // Second record exceeded max_batch_attribute_bytes and must remain untouched.
            assert_ne!(raw_fit_expected, raw_over_expected);
            assert_eq!(
                records1[1].body,
                Some(AnyValue::new_string(raw_over_expected))
            );
            assert_eq!(records1[1].severity_number, 0);
            assert_eq!(
                records1[1].attributes,
                vec![KeyValue::new(
                    "log.file.path",
                    AnyValue::new_string("/var/log/app.log"),
                )]
            );

            // Second batch must still parse normally on the same processor.
            let OtlpProtoMessage::Logs(out2) =
                otap_to_otlp(&outputs[1].clone().payload().try_into_otap(&codec).unwrap())
            else {
                panic!("expected logs output 2");
            };
            let records2 = &out2.resource_logs[0].scope_logs[0].log_records;
            assert_eq!(records2.len(), 1);
            assert_eq!(records2[0].body, Some(AnyValue::new_string("batch-2")));
            assert_eq!(records2[0].severity_number, 9);
            assert!(
                records2[0]
                    .attributes
                    .iter()
                    .any(|kv| kv.key == "ok" && kv.value == Some(AnyValue::new_string("yes")))
            );

            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            }))
            .await
            .unwrap();
        })
        .validate(move |_ctx| async move {
            registry.flush_pending_metrics().await.unwrap();
            let points = parsing_metric_points(&registry);
            assert_eq!(
                parser_metric_value(
                    &points,
                    "records",
                    &[("format", "json"), ("reason", "limit")]
                ),
                Some(1)
            );
            let operations = parser_metric_points(&registry);
            assert_eq!(
                parser_metric_value(
                    &operations,
                    "operations",
                    &[("signal", "logs"), ("outcome", "success")],
                ),
                Some(2)
            );
            assert!(
                operations.iter().all(|p| p.field != "failures"),
                "exceeding max_batch_attribute_bytes must not record processor failures"
            );
        });
}
