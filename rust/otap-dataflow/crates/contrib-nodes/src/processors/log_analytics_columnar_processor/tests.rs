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
    arrow::arrow_reader::ParquetRecordBatchReaderBuilder,
    basic::{Compression, Encoding, LogicalType, TimeUnit, Type},
    column::page::Page,
    file::reader::{FileReader, SerializedFileReader},
};

fn phase() -> TestPhase<OtapPdata> {
    let rt = TestRuntime::new();
    let ctx = ControllerContext::new(rt.metrics_registry()).pipeline_context_with(
        "g".into(),
        "p".into(),
        0,
        1,
        0,
    );
    let config = NodeUserConfig::new_processor_config(URN);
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
                attributes: vec![attr("region", Some(Value::StringValue("resource".into())))],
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
    phase()
        .run_test(|mut ctx| async move {
            let (tx, mut rx) = pipeline_completion_msg_channel(8);
            ctx.set_pipeline_completion_sender(tx);
            ctx.process(input(
                vec![record(vec![attr("status", Some(Value::IntValue(200)))])],
                true,
                1,
            ))
            .await
            .unwrap();
            let deadline = ctx.next_local_control_deadline().unwrap();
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
            let _ = trace_id(&output);
            let payload = output.payload_ref();
            assert_eq!(payload.known_item_count(), Some(2));
            assert_eq!(payload.signal_type(), SignalType::Logs);
            assert_eq!(payload.encoding(), Some(&codec::ENCODING));
            let bytes = payload.encoded_bytes().unwrap().clone();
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
                assert!(matches!(
                    rg.metadata().column(i).compression(),
                    Compression::ZSTD(_)
                ));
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
/// Guarantees: Invalid input doesn't pollute or flush the batch; oversize files are never sent and every contributor is Nacked.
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
            let mut invalid = record(vec![]);
            invalid.time_unix_nano = 0;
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
            assert!(nack.permanent && nack.reason.contains("timestamp"));
            let text = Alphanumeric.sample_string(&mut StdRng::seed_from_u64(42), 2 << 20);
            ctx.process(input(
                vec![record(vec![attr("large", Some(Value::StringValue(text)))])],
                false,
                3,
            ))
            .await
            .unwrap();
            for id in [1, 3] {
                let PipelineCompletionMsg::DeliverNack { nack } = rx.try_recv().unwrap() else {
                    panic!("expected oversize Nack")
                };
                let (_, nack) = next_nack(nack).unwrap();
                assert_eq!(
                    nack.unwind.route.calldata,
                    CallData::from(TestCallData::new_with(id, 0))
                );
                assert!(nack.permanent && nack.reason.contains("exceeds limit"));
            }
            assert!(ctx.drain_pdata().await.is_empty());
            assert!(ctx.next_local_control_deadline().is_none());
        })
        .validate(|_| async {});
}
