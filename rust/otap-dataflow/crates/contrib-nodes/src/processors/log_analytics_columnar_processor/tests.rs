// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use arrow::array::{AsArray, Int64Array, StringArray, TimestampMicrosecondArray};
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::{
    capability::registry::Capabilities,
    context::ControllerContext,
    control::{PipelineCompletionMsg, pipeline_completion_msg_channel},
    testing::{
        processor::{TestPhase, TestRuntime},
        single_node_test_context, test_node,
    },
};
use otel_arrow_dfe_otap::{
    OTAP_PIPELINE_FACTORY,
    testing::{TestCallData, next_ack, next_nack},
};
use otel_arrow_dfe_pdata::{
    OtlpProtoBytes,
    encode::encode_logs_otap_batch,
    proto::opentelemetry::{
        common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
        resource::v1::Resource,
    },
};
use otel_arrow_dfe_pdata_codec::{CodecError, CodecService};
use parquet::{
    arrow::arrow_reader::{ArrowReaderOptions, ParquetRecordBatchReaderBuilder},
    basic::{Compression, Encoding, LogicalType, TimeUnit, Type},
    column::page::Page,
    file::{
        metadata::PageIndexPolicy,
        reader::{FileReader, SerializedFileReader},
    },
};

fn phase() -> TestPhase<OtapPdata> {
    phase_with_config(serde_json::Value::Null)
}

fn phase_with_config(settings: serde_json::Value) -> TestPhase<OtapPdata> {
    let rt = TestRuntime::new();
    let ctx = ControllerContext::new(rt.metrics_registry()).pipeline_context_with(
        "g".into(),
        "p".into(),
        0,
        1,
        0,
    );
    let mut config = NodeUserConfig::new_processor_config(URN);
    config.config = settings;
    let ctx = single_node_test_context(ctx, &OTAP_PIPELINE_FACTORY, "columnar", &config).unwrap();
    let node = (LOG_ANALYTICS_COLUMNAR_FACTORY.create)(
        ctx,
        test_node("columnar"),
        config.into(),
        rt.config(),
        &Capabilities::empty(),
    )
    .unwrap();
    rt.set_processor(node)
}

fn attr(key: &str, value: Option<Value>) -> KeyValue {
    KeyValue {
        key: key.into(),
        value: value.map(|v| AnyValue { value: Some(v) }),
    }
}

fn record(attributes: Vec<KeyValue>) -> LogRecord {
    LogRecord {
        time_unix_nano: 123_456_789,
        observed_time_unix_nano: 987_654_321,
        attributes,
        ..Default::default()
    }
}

fn logs(records: Vec<LogRecord>) -> LogsData {
    LogsData {
        resource_logs: vec![ResourceLogs {
            resource: Some(Resource {
                attributes: vec![
                    attr("region", Some(Value::StringValue("resource".into()))),
                    attr(
                        "service.name",
                        Some(Value::StringValue("load-generator".into())),
                    ),
                ],
                ..Default::default()
            }),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    attributes: vec![attr("region", Some(Value::StringValue("scope".into())))],
                    ..Default::default()
                }),
                log_records: records,
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

fn input(records: Vec<LogRecord>, native: bool, id: u64) -> Message<OtapPdata> {
    let logs = logs(records);
    let payload = if native {
        encode_logs_otap_batch(&logs).unwrap().into()
    } else {
        OtlpProtoBytes::ExportLogsRequest(logs.encode_to_vec().into()).into()
    };
    Message::PData(OtapPdata::new_default(payload).test_subscribe_to(
        Interests::ACKS | Interests::NACKS,
        TestCallData::new_with(id, 0).into(),
        1,
    ))
}

fn trace_id(output: &OtapPdata) -> &[u8] {
    let id = output
        .metadata()
        .transport_headers()
        .unwrap()
        .find_by_name(TRACE_ENTRY)
        .next()
        .unwrap()
        .value
        .bytes;
    assert_eq!(id.len(), 32);
    assert!(
        id.iter()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert!(id.iter().any(|b| *b != b'0'));
    id
}

fn assert_ack(completion: PipelineCompletionMsg<OtapPdata>, id: u64) {
    let PipelineCompletionMsg::DeliverAck { ack } = completion else {
        panic!("expected Ack")
    };
    let (_, ack) = next_ack(ack).unwrap();
    assert_eq!(
        ack.unwind.route.calldata,
        CallData::from(TestCallData::new_with(id, 0))
    );
}

/// Scenario: Native and OTLP inputs share a batch, with a conflict between two compatible rows.
/// Guarantees: Only the conflicting input completes early; the timer, schema, values and on-disk page profile are preserved.
#[test]
fn merges_across_inputs_and_emits_admitted_parquet() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("capture");
    phase_with_config(serde_json::json!({"capture_dir": dir, "max_batch_age": "30s"}))
        .run_test(move |mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            let mut first = record(vec![attr("status", Some(Value::IntValue(200)))]);
            first.body = Some(AnyValue {
                value: Some(Value::StringValue("request complete".into())),
            });
            first.severity_text = "INFO".into();
            first.severity_number = 9;
            let before = clock::now();
            ctx.process(input(vec![first], true, 1)).await.unwrap();
            let deadline = ctx.next_local_control_deadline().unwrap();
            let age = Duration::from_secs(30);
            assert!((before + age..=clock::now() + age).contains(&deadline));
            let conflict = || {
                record(vec![
                    attr("ghost", Some(Value::BoolValue(true))),
                    attr("status", Some(Value::StringValue("unknown".into()))),
                ])
            };
            ctx.process(input(vec![conflict()], false, 2))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 2);
            ctx.process(input(
                vec![record(vec![
                    attr("region", None),
                    attr("status", Some(Value::IntValue(201))),
                    attr("detail", Some(Value::BoolValue(true))),
                    attr("Body", Some(Value::StringValue("not the log body".into()))),
                ])],
                false,
                3,
            ))
            .await
            .unwrap();
            assert_eq!(ctx.next_local_control_deadline(), Some(deadline));
            assert!(ctx.drain_pdata().await.is_empty());
            assert!(rx.try_recv().is_err());
            assert!(ctx.fire_wakeup().await.unwrap());
            let [output] = ctx.drain_pdata().await.try_into().unwrap();
            let id = std::str::from_utf8(trace_id(&output)).unwrap();
            let payload = output.payload_ref();
            assert_eq!(payload.known_item_count(), Some(2));
            assert_eq!(payload.signal_type(), SignalType::Logs);
            assert_eq!(payload.encoding(), Some(&codec::ENCODING));
            let bytes = payload.encoded_bytes().unwrap().clone();
            assert_eq!(
                std::fs::read(dir.join(format!("{id}.parquet"))).unwrap(),
                bytes
            );
            assert!(bytes.len() <= codec::BYTE_LIMIT);
            let service = CodecService::new().unwrap();
            let error = service
                .decode_parts(
                    service.registry().resolve(&codec::ENCODING).unwrap(),
                    SignalType::Logs,
                    &bytes,
                )
                .unwrap_err();
            assert!(
                matches!(error.operation_cause(), CodecError::Unsupported { .. }),
                "{error}"
            );
            let file = SerializedFileReader::new(bytes.clone()).unwrap();
            let rg = file.get_row_group(0).unwrap();
            let columns = rg.metadata().schema_descr();
            assert_eq!(columns.column(0).name(), "TimeGenerated");
            assert_eq!(columns.column(0).physical_type(), Type::INT64);
            assert_eq!(columns.column(0).max_def_level(), 0);
            assert_eq!(
                columns.column(0).logical_type_ref(),
                Some(&LogicalType::timestamp(true, TimeUnit::MICROS))
            );
            for i in 0..columns.num_columns() {
                let chunk = rg.metadata().column(i);
                assert!(matches!(chunk.compression(), Compression::ZSTD(_)));
                let is_string = columns.column(i).logical_type_ref() == Some(&LogicalType::String);
                assert_eq!(chunk.statistics().is_none(), is_string);
                assert_eq!(chunk.column_index_offset().is_none(), is_string);
                let mut pages = rg.get_column_page_reader(i).unwrap();
                assert!(matches!(
                    pages.get_next_page().unwrap(),
                    Some(Page::DataPage {
                        encoding: Encoding::PLAIN,
                        ..
                    })
                ));
                assert!(pages.get_next_page().unwrap().is_none());
            }
            let batch = ParquetRecordBatchReaderBuilder::try_new(bytes)
                .unwrap()
                .build()
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert!(batch.column_by_name("ghost").is_none());
            assert!(batch.column_by_name("service.name").is_none());
            for (name, value) in [("Body", "request complete"), ("SeverityText", "INFO")] {
                assert_eq!(
                    batch
                        .column_by_name(name)
                        .unwrap()
                        .as_string::<i32>()
                        .iter()
                        .collect::<Vec<_>>(),
                    [Some(value), None]
                );
            }
            assert_eq!(
                batch
                    .column_by_name("SeverityNumber")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                [Some(9), None]
            );
            assert_eq!(
                batch
                    .column_by_name("service_name")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                vec![Some("load-generator"); 2]
            );
            assert_eq!(
                batch
                    .column(0)
                    .as_any()
                    .downcast_ref::<TimestampMicrosecondArray>()
                    .unwrap()
                    .values()
                    .as_ref(),
                &[123456, 123456]
            );
            assert_eq!(
                batch
                    .column_by_name("status")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<Int64Array>()
                    .unwrap()
                    .values()
                    .as_ref(),
                &[200, 201]
            );
            assert_eq!(
                batch
                    .column_by_name("region")
                    .unwrap()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                vec![Some("scope"), None]
            );
            assert_eq!(
                batch
                    .column_by_name("detail")
                    .unwrap()
                    .as_boolean()
                    .iter()
                    .collect::<Vec<_>>(),
                vec![None, Some(true)]
            );
            let (_, ack) = next_ack(AckMsg::new(output)).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 1);
            assert_ack(rx.try_recv().unwrap(), 3);
            ctx.process(input(vec![conflict()], false, 4))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 4);
            assert!(ctx.next_local_control_deadline().is_none());
            let (snapshots, metrics_reporter) =
                otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(8);
            ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                metrics_reporter,
            }))
            .await
            .unwrap();
            let snapshot = snapshots
                .try_iter()
                .find(|s| s.descriptor().name == "processor.log_analytics_columnar")
                .unwrap();
            let index = snapshot
                .descriptor()
                .metrics
                .iter()
                .position(|f| f.name == "schema.conflicts")
                .unwrap();
            assert_eq!(snapshot.get_metrics()[index].to_u64_lossy(), 2);
        })
        .validate(|_| async {});
}

/// Scenario: Different source keys map to the same output name within a row or across inputs.
/// Guarantees: Neither cross-layer precedence nor an established schema silently merges the keys.
#[tokio::test]
async fn rejects_collisions_after_dot_normalization() {
    let mut schema = Columns::default();
    let row = |key| logs(vec![record(vec![attr(key, Some(Value::IntValue(1)))])]);
    // The fixture already contains the resource key "service.name".
    assert!(matches!(
        projection::project(&row("service_name"), &schema).await,
        Err("column name collision after normalization")
    ));
    let (rows, _) = projection::project(&row("thread.id"), &schema)
        .await
        .unwrap();
    schema.learn(&rows[0]);
    assert!(matches!(
        projection::project(&row("thread_id"), &schema).await,
        Err("column name collision after normalization")
    ));
}

/// Scenario: Geneva attribute keys that aren't valid Log Analytics column names, a map value and no event time.
/// Guarantees: Keys are renamed rather than rejected (invalid characters become `_`; reserved, `_`-prefixed and
/// record-field names are wrapped as `geneva__<name>__`), the map is written as JSON text, and the observed time
/// stands in for the missing event time.
#[tokio::test]
async fn renames_geneva_columns_for_log_analytics() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::KeyValueList;
    let mut schema = Columns::default();
    let mut rec = record(vec![
        attr("Tenant-Id", Some(Value::IntValue(1))),
        attr("TenantId", Some(Value::StringValue("tenant".into()))),
        attr("_internal", Some(Value::BoolValue(true))),
        attr("body", Some(Value::StringValue("lowercase".into()))),
        attr(
            "Payload",
            Some(Value::KvlistValue(KeyValueList {
                values: vec![attr("a", Some(Value::IntValue(1)))],
            })),
        ),
    ]);
    rec.time_unix_nano = 0;
    let (rows, skipped) = projection::project(&logs(vec![rec]), &schema)
        .await
        .unwrap();
    assert_eq!(skipped, 0);
    schema.learn(&rows[0]);
    let batch = schema.batch(&rows).unwrap();
    let names: Vec<_> = batch
        .schema()
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect();
    for expected in [
        "Tenant_Id",
        "geneva__TenantId__",
        "geneva___internal__",
        "geneva__body__",
        "Payload",
        "service_name",
    ] {
        assert!(names.iter().any(|name| name == expected), "{names:?}");
    }
    let payload = batch.column_by_name("Payload").unwrap().as_string::<i32>();
    assert_eq!(payload.value(0), r#"{"a":1}"#);
    let time = batch
        .column(0)
        .as_any()
        .downcast_ref::<TimestampMicrosecondArray>()
        .unwrap();
    assert_eq!(time.value(0), 987_654);
}

/// Scenario: Compressible groups stay below the encoded target until a late column appears.
/// Guarantees: Groups keep their original deadline and owners, and schema rollover preserves all rows.
#[test]
fn keeps_compressed_groups_until_schema_change_or_deadline() {
    phase_with_config(serde_json::json!({"target_file_bytes": 262144}))
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            let group = || vec![record(vec![]); MAX_ROWS];
            ctx.process(input(group(), false, 1)).await.unwrap();
            let deadline = ctx.next_local_control_deadline().unwrap();
            ctx.process(input(group(), false, 2)).await.unwrap();
            assert_eq!(ctx.next_local_control_deadline(), Some(deadline));
            assert!(ctx.drain_pdata().await.is_empty());
            assert!(rx.try_recv().is_err());

            ctx.process(input(
                vec![record(vec![attr("late", Some(Value::BoolValue(true)))])],
                false,
                3,
            ))
            .await
            .unwrap();
            let [first] = ctx.drain_pdata().await.try_into().unwrap();
            let payload = first.payload_ref();
            assert_eq!(payload.known_item_count(), Some(2 * MAX_ROWS));
            let reader = ParquetRecordBatchReaderBuilder::try_new_with_options(
                payload.encoded_bytes().unwrap().clone(),
                ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Required),
            )
            .unwrap();
            assert_eq!(reader.metadata().num_row_groups(), 2);
            assert!(reader.schema().field_with_name("late").is_err());
            assert_eq!(
                reader
                    .build()
                    .unwrap()
                    .map(|b| b.unwrap().num_rows())
                    .sum::<usize>(),
                2 * MAX_ROWS
            );
            let (_, ack) = next_ack(AckMsg::new(first)).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 1);
            assert_ack(rx.try_recv().unwrap(), 2);
            assert!(rx.try_recv().is_err());
            assert!(ctx.fire_wakeup().await.unwrap());
            let [tail] = ctx.drain_pdata().await.try_into().unwrap();
            let batch = ParquetRecordBatchReaderBuilder::try_new(
                tail.payload_ref().encoded_bytes().unwrap().clone(),
            )
            .unwrap()
            .build()
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
            assert_eq!(batch.num_rows(), 1);
            assert!(batch.column_by_name("late").unwrap().as_boolean().value(0));
        })
        .validate(|_| async {});
}

/// Scenario: A compressible group reaches the target only when indexes and footer are included.
/// Guarantees: The complete file is emitted immediately, even though its data pages alone are below target.
#[test]
fn emits_on_encoded_target() {
    const TARGET: usize = 512;
    phase_with_config(serde_json::json!({"target_file_bytes": TARGET}))
        .run_test(|mut ctx| async move {
            let records = vec![record(vec![]); MAX_ROWS];
            ctx.process(input(records, false, 1)).await.unwrap();
            let [output] = ctx.drain_pdata().await.try_into().unwrap();
            let bytes = output.payload_ref().encoded_bytes().unwrap().clone();
            assert!((TARGET..=codec::BYTE_LIMIT).contains(&bytes.len()));
            let file = SerializedFileReader::new(bytes).unwrap();
            let group = file.metadata().row_group(0);
            assert_eq!(group.num_rows(), MAX_ROWS as i64);
            assert!(group.columns().iter().all(|c| {
                let (offset, length) = c.byte_range();
                offset + length < TARGET as u64
            }));
            assert!(ctx.next_local_control_deadline().is_none());
        })
        .validate(|_| async {});
}

/// Scenario: A second group crosses the target; an input has rows on both sides of the rollover.
/// Guarantees: Both files fit, retain every value in order, and only acknowledge their actual contributors.
#[test]
fn rolls_the_uncommitted_group_into_the_next_file() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    const TARGET: usize = 25 * 1024;
    phase_with_config(serde_json::json!({"target_file_bytes": TARGET, "max_batch_age": "30s"}))
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            let mut rng = StdRng::seed_from_u64(7);
            let values: Vec<i64> = (0..2 * MAX_ROWS).map(|_| rng.random()).collect();
            let input_rows = |slice: &[i64]| {
                slice
                    .iter()
                    .map(|&v| record(vec![attr("value", Some(Value::IntValue(v)))]))
                    .collect()
            };
            ctx.process(input(input_rows(&values[..MAX_ROWS - 1]), false, 1))
                .await
                .unwrap();
            ctx.process(input(
                input_rows(&values[MAX_ROWS - 1..2 * MAX_ROWS - 1]),
                false,
                2,
            ))
            .await
            .unwrap();
            assert!(ctx.drain_pdata().await.is_empty());
            ctx.process(input(input_rows(&values[2 * MAX_ROWS - 1..]), false, 3))
                .await
                .unwrap();
            let [first] = ctx.drain_pdata().await.try_into().unwrap();
            assert!(ctx.fire_wakeup().await.unwrap());
            let [second] = ctx.drain_pdata().await.try_into().unwrap();
            for (index, file) in [first, second].into_iter().enumerate() {
                let bytes = file.payload_ref().encoded_bytes().unwrap().clone();
                assert!(bytes.len() <= TARGET);
                let reader = ParquetRecordBatchReaderBuilder::try_new_with_options(
                    bytes,
                    ArrowReaderOptions::new().with_page_index_policy(PageIndexPolicy::Required),
                )
                .unwrap();
                let actual: Vec<i64> = reader
                    .build()
                    .unwrap()
                    .flat_map(|batch| {
                        batch
                            .unwrap()
                            .column_by_name("value")
                            .unwrap()
                            .as_any()
                            .downcast_ref::<Int64Array>()
                            .unwrap()
                            .values()
                            .to_vec()
                    })
                    .collect();
                assert_eq!(actual, &values[index * MAX_ROWS..(index + 1) * MAX_ROWS]);
                let (_, ack) = next_ack(AckMsg::new(file)).unwrap();
                ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                    .await
                    .unwrap();
                if index == 0 {
                    assert_ack(rx.try_recv().unwrap(), 1);
                    assert!(rx.try_recv().is_err());
                }
            }
            assert_ack(rx.try_recv().unwrap(), 2);
            assert_ack(rx.try_recv().unwrap(), 3);
        })
        .validate(|_| async {});
}

/// Scenario: The old file's deadline is the first opportunity to size a partial second group.
/// Guarantees: Only the prefix flushes on rollover; the carried partial group has its own wakeup.
#[test]
fn rollover_during_deadline_rearms_the_carried_group() {
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    phase_with_config(serde_json::json!({"target_file_bytes": 25 * 1024, "max_batch_age": "30s"}))
        .run_test(|mut ctx| async move {
            let mut rng = StdRng::seed_from_u64(7);
            let mut records = |n| {
                (0..n)
                    .map(|_| record(vec![attr("value", Some(Value::IntValue(rng.random())))]))
                    .collect()
            };
            ctx.process(input(records(MAX_ROWS), false, 1))
                .await
                .unwrap();
            ctx.process(input(records(MAX_ROWS - 1), false, 2))
                .await
                .unwrap();
            assert!(ctx.drain_pdata().await.is_empty());
            for n in [MAX_ROWS, MAX_ROWS - 1] {
                assert!(ctx.fire_wakeup().await.unwrap());
                let [file] = ctx.drain_pdata().await.try_into().unwrap();
                assert_eq!(file.payload_ref().known_item_count(), Some(n));
            }
            assert!(ctx.next_local_control_deadline().is_none());
        })
        .validate(|_| async {});
}

/// Scenario: A standalone group exceeds the hard limit, but each of its two rows fits.
/// Guarantees: Splitting preserves the values and the input completes only after both downstream Acks.
#[test]
fn splits_an_oversized_group_at_row_boundaries() {
    use rand::{
        SeedableRng,
        distr::{Alphanumeric, SampleString},
        rngs::StdRng,
    };
    phase()
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(4);
            ctx.set_pipeline_completion_sender(tx);
            let mut rng = StdRng::seed_from_u64(17);
            let values = [
                Alphanumeric.sample_string(&mut rng, 800_000),
                Alphanumeric.sample_string(&mut rng, 800_000),
            ];
            ctx.process(input(
                values
                    .iter()
                    .map(|v| record(vec![attr("large", Some(Value::StringValue(v.clone())))]))
                    .collect(),
                false,
                1,
            ))
            .await
            .unwrap();
            let files = ctx.drain_pdata().await;
            assert_eq!(files.len(), 2);
            for (file, expected) in files.into_iter().zip(values) {
                assert!(rx.try_recv().is_err());
                let bytes = file.payload_ref().encoded_bytes().unwrap().clone();
                assert!(bytes.len() <= codec::BYTE_LIMIT);
                let batch = ParquetRecordBatchReaderBuilder::try_new(bytes)
                    .unwrap()
                    .build()
                    .unwrap()
                    .next()
                    .unwrap()
                    .unwrap();
                assert_eq!(batch.num_rows(), 1);
                assert_eq!(
                    batch
                        .column_by_name("large")
                        .unwrap()
                        .as_string::<i32>()
                        .value(0),
                    expected
                );
                let (_, ack) = next_ack(AckMsg::new(file)).unwrap();
                ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                    .await
                    .unwrap();
            }
            assert_ack(rx.try_recv().unwrap(), 1);
        })
        .validate(|_| async {});
}

/// Scenario: The capture path is an existing regular file, not a directory.
/// Guarantees: Capture failure leaves it untouched, sends no output, and Nacks the input.
#[test]
fn capture_failure_nacks_before_forwarding() {
    let existing = tempfile::NamedTempFile::new().unwrap();
    phase_with_config(serde_json::json!({"capture_dir": existing.path()}))
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(1);
            ctx.set_pipeline_completion_sender(tx);
            ctx.process(input(vec![record(vec![])], false, 1))
                .await
                .unwrap();
            assert!(ctx.fire_wakeup().await.unwrap());
            assert!(ctx.drain_pdata().await.is_empty());
            let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                panic!("expected capture failure Nack")
            };
            assert!(!nack.permanent && nack.reason.contains("capture failed"));
        })
        .validate(|_| async {});
    assert_eq!(existing.as_file().metadata().unwrap().len(), 0);
}

/// Scenario: Downstream withholds completions until the processor closes admission; shutdown then ends the reply path.
/// Guarantees: Capacity reopens on Ack, and terminal shutdown Nacks unconfirmed inputs rather than losing or acknowledging them.
#[test]
fn backpressure_and_terminal_shutdown() {
    phase()
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(128);
            ctx.set_pipeline_completion_sender(tx);
            let mut outputs = Vec::new();
            while ctx.accept_pdata() {
                assert!(outputs.len() < 64);
                ctx.process(input(vec![record(vec![])], false, outputs.len() as u64))
                    .await
                    .unwrap();
                if ctx.next_local_control_deadline().is_some() {
                    assert!(ctx.fire_wakeup().await.unwrap());
                }
                outputs.extend(ctx.drain_pdata().await);
            }
            assert!(rx.try_recv().is_err());
            let (_, ack) = next_ack(AckMsg::new(outputs.remove(0))).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 0);
            assert!(ctx.accept_pdata());
            ctx.process(input(vec![record(vec![])], false, 99))
                .await
                .unwrap();
            ctx.process(Message::Control(NodeControlMsg::Shutdown {
                deadline: Instant::now() + MAX_AGE,
                reason: "test".into(),
            }))
            .await
            .unwrap();
            assert_eq!(ctx.drain_pdata().await.len(), 1);
            for _ in 0..=outputs.len() {
                let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                    panic!("expected unconfirmed delivery Nack")
                };
                assert!(!nack.permanent);
                assert_eq!(nack.cause, NackCause::NodeShutdown);
            }
            assert!(rx.try_recv().is_err());
        })
        .validate(|_| async {});
}

/// Scenario: One output is shared by A and B; B also has a buffered tail when the first output succeeds.
/// Guarantees: Only A completes on that Ack; draining emits B's tail with a new ID and a downstream Nack reaches only B.
#[test]
fn tracks_inputs_across_outputs() {
    phase()
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            ctx.process(input(vec![record(vec![])], false, 1))
                .await
                .unwrap();
            ctx.process(input(vec![record(vec![]); MAX_ROWS], false, 2))
                .await
                .unwrap();
            let [first] = ctx.drain_pdata().await.try_into().unwrap();
            assert_eq!(first.payload_ref().known_item_count(), Some(MAX_ROWS));
            let first_id = trace_id(&first).to_vec();
            let (_, ack) = next_ack(AckMsg::new(first)).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 1);
            assert!(rx.try_recv().is_err());
            ctx.process(Message::Control(NodeControlMsg::DrainIngress {
                deadline: Instant::now() + MAX_AGE,
                reason: "test".into(),
            }))
            .await
            .unwrap();
            let [tail] = ctx.drain_pdata().await.try_into().unwrap();
            assert_eq!(tail.payload_ref().known_item_count(), Some(1));
            assert_ne!(trace_id(&tail), first_id);
            let (_, nack) = next_nack(NackMsg::new_permanent("refused tail", tail)).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Nack(nack)))
                .await
                .unwrap();
            let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                panic!("expected Nack")
            };
            let (_, nack) = next_nack(nack).unwrap();
            assert_eq!(
                nack.unwind.route.calldata,
                CallData::from(TestCallData::new_with(2, 0))
            );
            assert!(nack.permanent);
            assert_eq!(nack.reason, "refused tail");
            assert!(rx.try_recv().is_err());
        })
        .validate(|_| async {});
}

/// Scenario: An invalid input arrives while a valid row is buffered; later a large incompressible value exceeds the finished-file limit.
/// Guarantees: Malformed and irreducibly oversized inputs are Nacked without losing the unrelated valid row.
#[test]
fn invalid_input_and_oversize_are_not_schema_skips() {
    use rand::{
        SeedableRng,
        distr::{Alphanumeric, SampleString},
        rngs::StdRng,
    };
    phase()
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            ctx.process(input(vec![record(vec![])], false, 1))
                .await
                .unwrap();
            // A missing timestamp now falls back to the observed time, so use a name too long for a column.
            let invalid = record(vec![attr(&"k".repeat(300), Some(Value::IntValue(1)))]);
            ctx.process(input(
                vec![
                    record(vec![attr("newcol", Some(Value::IntValue(1)))]),
                    invalid,
                ],
                false,
                2,
            ))
            .await
            .unwrap();
            let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                panic!("expected invalid input Nack")
            };
            assert!(nack.permanent && nack.reason.contains("column name"));
            let text = Alphanumeric.sample_string(&mut StdRng::seed_from_u64(42), 2 << 20);
            ctx.process(input(
                vec![record(vec![attr("large", Some(Value::StringValue(text)))])],
                false,
                3,
            ))
            .await
            .unwrap();
            let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                panic!("expected oversize Nack")
            };
            let (_, nack) = next_nack(nack).unwrap();
            assert_eq!(
                nack.unwind.route.calldata,
                CallData::from(TestCallData::new_with(3, 0))
            );
            assert!(nack.permanent && nack.reason.contains("exceeds limit"));
            let [valid] = ctx.drain_pdata().await.try_into().unwrap();
            assert_eq!(valid.payload_ref().known_item_count(), Some(1));
            let (_, ack) = next_ack(AckMsg::new(valid)).unwrap();
            ctx.process(Message::Control(NodeControlMsg::Ack(ack)))
                .await
                .unwrap();
            assert_ack(rx.try_recv().unwrap(), 1);
            assert!(ctx.next_local_control_deadline().is_none());
        })
        .validate(|_| async {});
}
