// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Clickhouse Exporter for OTAP records
//!
//! This exporter sends OTAP records to ClickHouse instances using the official
//! ClickHouse Rust client.
//! It implements the `Exporter<OtapPdata>` trait
//! for integration with the OTAP dataflow engine.
//!
//! ## Usage
//!
//! This exporter is automatically discovered by the `data-plane` binary via `linkme`.
//! Users configure it in YAML:
//!
//! ```yaml
//! nodes:
//!   - id: clickhouse-exporter
//!     urn: "urn:otel:exporter:clickhouse"
//!     config:
//!       # `endpoint` is an HTTP(S) URL pointing at the ClickHouse HTTP interface (default port 8123).
//!       endpoint: "http://clickhouse.example.db:8123"
//!       database: "otap"
//!       username: "default"
//!       # Secrets can be sourced from the environment, e.g. "${env:CLICKHOUSE_PASSWORD}".
//!       password: ""
//!       # ... additional config
//! ```

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = CLICKHOUSE_EXPORTER_URN,
    target = "otel.exporter.clickhouse",
);

use arrow::array::RecordBatch;
use async_trait::async_trait;
use futures::future::LocalBoxFuture;
use linkme::distributed_slice;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::validation::deserialize_typed_config;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{AckMsg, NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::{Error, ExporterErrorKind, format_error_sources};
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::pdata::{OtapPdata, PdataEffectHandlerExtension};
use otel_arrow_dfe_pdata::OtapArrowRecords;
#[cfg(test)]
use otel_arrow_dfe_pdata::OtlpProtoBytes;
use otel_arrow_dfe_pdata::error::Error as PdataError;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata_codec::{OtapPayload, PdataEncoding, PdataFormat};
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::exporters::clickhouse_exporter::config::{Config, ConfigPatch};
use crate::exporters::clickhouse_exporter::in_flight::{CompletedWrite, InFlightWrites};
use crate::exporters::clickhouse_exporter::metrics::ClickhouseExporterMetrics;
use crate::exporters::clickhouse_exporter::transform::logs_fast::{
    LogsFastTransform, LogsFastTransformer,
};
use crate::exporters::clickhouse_exporter::transform::logs_otlp::OtlpLogsTransformer;
use crate::exporters::clickhouse_exporter::transform::transform_batch::BatchTransformer;
use crate::exporters::clickhouse_exporter::writer::ClickHouseWriter;

mod arrays;
#[cfg(feature = "clickhouse-bench")]
#[doc(hidden)]
pub mod bench_support;
mod config;
mod consts;
mod error;
mod in_flight;
mod metrics;
mod schema;
mod tables;
mod transform;
mod writer;

/// The URN for the Clickhouse exporter
pub const CLICKHOUSE_EXPORTER_URN: &str = "urn:otel:exporter:clickhouse";

/// The list of all payloads that we intend to handle. There seems to be no way to iterate the enum
/// during module setup (we need to generate a static transform plan for all payloads bassed on configs)
const SUPPORTED_ARROW_PAYLOAD_TYPES: &[ArrowPayloadType] = &[
    ArrowPayloadType::ResourceAttrs,
    ArrowPayloadType::ScopeAttrs,
    ArrowPayloadType::Logs,
    ArrowPayloadType::LogAttrs,
    ArrowPayloadType::Spans,
    ArrowPayloadType::SpanAttrs,
    ArrowPayloadType::SpanEventAttrs,
    ArrowPayloadType::SpanEvents,
    ArrowPayloadType::SpanLinkAttrs,
    ArrowPayloadType::SpanLinks,
    // TODO: [support_new_signal] add payload names here
];

/// Clickhouse exporter that sends OTAP data to Clickhouse backend
pub struct ClickhouseExporter {
    config: Config,
    ch_metrics: ClickhouseExporterMetrics,
}

impl ClickhouseExporter {
    /// Create a new Clickhouse exporter from configuration
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &serde_json::Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config = parse_config(config)?;
        let ch_metrics = ClickhouseExporterMetrics::new(&pipeline_ctx);

        Ok(Self { config, ch_metrics })
    }

    /// Get exporter configuration
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    fn terminal_state(
        deadline: Instant,
        mut ch_metrics: ClickhouseExporterMetrics,
    ) -> TerminalState {
        TerminalState::new(deadline, ch_metrics.terminal_snapshots())
    }

    async fn finalize_write(
        &mut self,
        completed: CompletedWrite,
        effect_handler: &EffectHandler<OtapPdata>,
    ) -> Result<(), Error> {
        let CompletedWrite {
            pdata,
            attempt,
            result,
        } = completed;
        let signal_type = pdata.signal_type();

        match result {
            Ok(written_rows) => {
                for (payload_type, rows) in written_rows {
                    self.ch_metrics.add(rows, payload_type);
                }
                self.ch_metrics.record_attempt(attempt, Ok(())).await;
                effect_handler.notify_ack(AckMsg::new(pdata)).await?;
            }
            Err(error) => {
                // Insert errors arrive as strings without a usable cause, so
                // they stay unclassified.
                self.ch_metrics.record_attempt(attempt, Err(None)).await;
                otel_warn!(
                    "clickhouse.exporter.write.error",
                    message = format!("Error writing batch to clickhouse: {error}"),
                    signal_type = format!("{signal_type:?}"),
                );
                effect_handler
                    .notify_nack(NackMsg::new(error.to_string(), pdata))
                    .await?;
            }
        }
        Ok(())
    }
}

fn transform_raw_otlp_logs(
    payload: &OtapPayload,
    transformer: &mut OtlpLogsTransformer,
) -> Option<Result<Option<RecordBatch>, error::ClickhouseExporterError>> {
    let view = payload.encoded_view()?;
    if view.signal_type() != SignalType::Logs || view.encoding() != &PdataEncoding::OTLP {
        return None;
    }
    Some(transformer.transform(view.bytes()))
}

fn is_invalid_protobuf(error: &error::ClickhouseExporterError) -> bool {
    matches!(
        error,
        error::ClickhouseExporterError::Child(PdataError::InvalidProtobufWireFormat)
    )
}

/// Returns true when a non-empty signal cannot currently be persisted by this exporter.
fn is_unsupported_non_empty_signal(pdata: &OtapPdata) -> bool {
    pdata.signal_type() == SignalType::Metrics && !pdata.is_empty()
}

/// Returns a deterministic data rejection to the nearest interested upstream node.
async fn notify_permanent_rejection(
    effect_handler: &EffectHandler<OtapPdata>,
    reason: String,
    pdata: OtapPdata,
) -> Result<(), Error> {
    effect_handler
        .notify_nack(NackMsg::new_permanent(reason, pdata))
        .await
}

/// Transforms arrow records into ClickHouse-shaped record batches according to signal type
/// and logs transform paths.
///
/// Records transform telemetry only after a transformation succeeds. When a raw OTLP batch
/// falls back to the generic arrow transform, only the legacy fallback bucket is recorded.
fn transform_arrow_records(
    arrow_records: OtapArrowRecords,
    signal_type: SignalType,
    input_was_native: bool,
    is_otlp_fallback: bool,
    batch_transformer: &mut BatchTransformer,
    logs_fast_transformer: &mut LogsFastTransformer,
    ch_metrics: &mut ClickhouseExporterMetrics,
) -> Result<HashMap<ArrowPayloadType, RecordBatch>, error::ClickhouseExporterError> {
    if signal_type == SignalType::Logs && input_was_native {
        match logs_fast_transformer.try_apply(&arrow_records) {
            Ok(LogsFastTransform::Applied(batch)) => {
                ch_metrics.record_log_fast_path();
                Ok(HashMap::from([(ArrowPayloadType::Logs, batch)]))
            }
            Ok(LogsFastTransform::NotApplicable(_)) => {
                let batches = batch_transformer.apply_plan(arrow_records)?;
                ch_metrics.record_log_transform_fallback();
                Ok(batches)
            }
            Err(error) => Err(error),
        }
    } else {
        let batches = batch_transformer.apply_plan(arrow_records)?;
        if signal_type == SignalType::Logs {
            if is_otlp_fallback {
                ch_metrics.record_log_otlp_transform_fallback();
            } else {
                ch_metrics.record_log_transform_fallback();
            }
        }
        Ok(batches)
    }
}

/// Deserializes, normalizes, and validates the exporter configuration.
///
/// Shared by the factory's static `validate_config` hook and exporter
/// construction so both reject the same invalid configurations.
fn parse_config(raw: &serde_json::Value) -> Result<Config, otel_arrow_dfe_config::error::Error> {
    let patch = deserialize_typed_config::<ConfigPatch>(raw)?;
    Config::from_patch(patch)
        .map_err(|error| otel_arrow_dfe_config::error::Error::InvalidUserConfig { error })
}

/// Register Clickhouse exporter with the OTAP exporter factory
///
/// Unsafe code is temporarily used here to allow the use of `distributed_slice` macro
/// This macro is part of the `linkme` crate which is considered safe and well maintained.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static CLICKHOUSE_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: CLICKHOUSE_EXPORTER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<NodeUserConfig>,
         exporter_config: &ExporterConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            Ok(ExporterWrapper::local(
                ClickhouseExporter::from_config(pipeline, &node_config.config)?,
                node,
                node_config,
                exporter_config,
            ))
        },
    validate_config: |raw| parse_config(raw).map(|_| ()),
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
};

#[async_trait(?Send)]
impl Exporter<OtapPdata> for ClickhouseExporter {
    async fn start(
        mut self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let exporter_id = effect_handler.exporter_id();
        otel_info!(
            "clickhouse.exporter.start",
            message = "Clickhouse exporter starting",
            endpoint = self.config.endpoint,
            database = self.config.database,
            username = self.config.username,
            max_in_flight = self.config.max_in_flight.get()
        );

        let mut batch_transformer = BatchTransformer::new();
        let mut logs_fast_transformer = LogsFastTransformer::default();
        let mut otlp_logs_transformer = OtlpLogsTransformer::default();
        let clickhouse_writer =
            Rc::new(ClickHouseWriter::new(&self.config).await.map_err(|e| {
                Error::ExporterError {
                    exporter: exporter_id.clone(),
                    kind: ExporterErrorKind::Connect,
                    error: format!("clickhouse writer initialization error: {e}"),
                    source_detail: format_error_sources(&e),
                }
            })?);
        let mut in_flight_writes = InFlightWrites::new(self.config.max_in_flight);

        // Start periodic telemetry collection (internal metrics)
        let telemetry_cancel_handle = effect_handler
            .start_periodic_telemetry(Duration::from_secs(1))
            .await?;

        // Message loop
        loop {
            let accepting_pdata = !in_flight_writes.is_at_capacity();
            let message = tokio::select! {
                biased;

                completed = in_flight_writes.next_completion(), if !in_flight_writes.is_empty() => {
                    if let Some(completed) = completed {
                        self.finalize_write(completed, &effect_handler).await?;
                    }
                    continue;
                }
                message = inbox.recv_when(accepting_pdata) => message?,
            };

            match message {
                Message::Control(NodeControlMsg::Shutdown { deadline, .. }) => {
                    otel_info!(
                        "clickhouse.exporter.shutdown",
                        message = "Clickhouse exporter shutting down",
                    );
                    let shutdown_deadline = tokio::time::Instant::from_std(deadline);
                    let abandoned = loop {
                        match in_flight_writes
                            .next_completion_until(shutdown_deadline)
                            .await
                        {
                            Ok(Some(completed)) => {
                                self.finalize_write(completed, &effect_handler).await?;
                            }
                            Ok(None) => break 0,
                            Err(abandoned) => break abandoned,
                        }
                    };
                    if abandoned > 0 {
                        otel_warn!(
                            "clickhouse.exporter.shutdown.deadline_exceeded",
                            message = "ClickHouse writes abandoned at the shutdown deadline",
                            abandoned_writes = abandoned,
                        );
                    }
                    let _ = telemetry_cancel_handle.cancel().await;
                    return Ok(Self::terminal_state(deadline, self.ch_metrics));
                }
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => {
                    _ = self.ch_metrics.report(&mut metrics_reporter);
                }
                Message::PData(mut pdata) => {
                    let signal_type = pdata.signal_type();
                    let mut attempt = self.ch_metrics.boundary.attempt(signal_type);
                    attempt.set_item_count_with(|| pdata.num_items() as u64);
                    let input_was_native = pdata.payload_ref().format() == PdataFormat::OTAP;

                    if is_unsupported_non_empty_signal(&pdata) {
                        let reason =
                            "ClickHouse exporter does not support non-empty metrics payloads"
                                .to_owned();
                        self.ch_metrics
                            .record_attempt(attempt, Err(Some(ErrorType::Configuration)))
                            .await;
                        otel_warn!(
                            "clickhouse.exporter.signal.unsupported",
                            message = reason.clone(),
                            signal_type = format!("{signal_type:?}"),
                        );
                        notify_permanent_rejection(&effect_handler, reason, pdata).await?;
                        continue;
                    }

                    let payload = pdata.payload_ref().clone();

                    let mut is_otlp_fallback = false;
                    let direct_otlp_batches =
                        match transform_raw_otlp_logs(&payload, &mut otlp_logs_transformer) {
                            Some(result) => match result {
                                Ok(batch) => {
                                    self.ch_metrics.record_log_otlp_direct_path();
                                    Some(
                                        batch
                                            .map(|batch| {
                                                HashMap::from([(ArrowPayloadType::Logs, batch)])
                                            })
                                            .unwrap_or_default(),
                                    )
                                }
                                Err(error) if is_invalid_protobuf(&error) => {
                                    let reason = error.to_string();
                                    self.ch_metrics
                                        .record_attempt(attempt, Err(Some(ErrorType::Decoding)))
                                        .await;
                                    otel_warn!(
                                        "clickhouse.exporter.otlp.invalid_protobuf",
                                        message = "Rejecting malformed raw OTLP logs.",
                                        error = reason.clone(),
                                    );
                                    notify_permanent_rejection(&effect_handler, reason, pdata)
                                        .await?;
                                    continue;
                                }
                                Err(error) => {
                                    otel_debug!(
                                        "clickhouse.exporter.otlp.transform.fallback",
                                        message =
                                            "Using the legacy ClickHouse transform for OTLP logs.",
                                        reason = error.to_string(),
                                    );
                                    is_otlp_fallback = true;
                                    None
                                }
                            },
                            _ => None,
                        };

                    let write_batches = if let Some(batches) = direct_otlp_batches {
                        batches
                    } else {
                        let mut arrow_records = match effect_handler
                            .materialize_otap_payload(payload)
                            .await
                        {
                            Ok(arrow_records) => arrow_records,
                            Err(e) => {
                                let reason =
                                    format!("Failed to convert payload to OtapArrowRecords: {e}");
                                self.ch_metrics
                                    .record_attempt(attempt, Err(Some(ErrorType::Decoding)))
                                    .await;
                                otel_warn!(
                                    "clickhouse.exporter.convert.error",
                                    message = reason.clone(),
                                    signal_type = format!("{:?}", signal_type),
                                );
                                notify_permanent_rejection(&effect_handler, reason, pdata).await?;
                                continue;
                            }
                        };

                        // Decode transport-optimized IDs before joining payloads against them.
                        if let Err(e) = arrow_records.decode_transport_optimized_ids() {
                            let reason = format!("Failed to decode transport optimized IDs: {e}");
                            self.ch_metrics
                                .record_attempt(attempt, Err(Some(ErrorType::Decoding)))
                                .await;
                            otel_warn!(
                                "clickhouse.exporter.decode.error",
                                message = reason.clone(),
                                source_detail = format_error_sources(&e),
                                signal_type = format!("{:?}", signal_type),
                            );
                            notify_permanent_rejection(&effect_handler, reason, pdata).await?;
                            continue;
                        }

                        match transform_arrow_records(
                            arrow_records,
                            signal_type,
                            input_was_native,
                            is_otlp_fallback,
                            &mut batch_transformer,
                            &mut logs_fast_transformer,
                            &mut self.ch_metrics,
                        ) {
                            Ok(batches) => batches,
                            Err(e) => {
                                let reason = format!("Error transforming batch for export: {e}");
                                self.ch_metrics
                                    .record_attempt(attempt, Err(Some(ErrorType::Encoding)))
                                    .await;
                                otel_warn!(
                                    "clickhouse.exporter.transform.error",
                                    message = "Error transforming batch for export.",
                                    error = e.to_string(),
                                    signal_type = format!("{:?}", signal_type),
                                );
                                notify_permanent_rejection(&effect_handler, reason, pdata).await?;
                                continue;
                            }
                        }
                    };
                    let writer = Rc::clone(&clickhouse_writer);
                    let write_future: LocalBoxFuture<'static, CompletedWrite> =
                        Box::pin(async move {
                            CompletedWrite {
                                pdata,
                                attempt,
                                result: writer.write_batches(&write_batches).await,
                            }
                        });
                    in_flight_writes.push(write_future);
                }
                _ => {
                    // Ignore other messages
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exporters::clickhouse_exporter::metrics::ClickhouseTransformPath;
    use bytes::Bytes;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::{PipelineCompletionMsg, pipeline_completion_msg_channel};
    use otel_arrow_dfe_engine::testing::test_node;
    use otel_arrow_dfe_otap::testing::{TestCallData, create_test_pdata};
    use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        Metric, ResourceMetrics, ScopeMetrics,
    };
    use otel_arrow_dfe_pdata_codec::CodecRegistry;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use prost::Message as _;
    use serde_json::json;

    fn test_exporter() -> ClickhouseExporter {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 0, 1, 0);
        ClickhouseExporter::from_config(
            pipeline,
            &json!({
                "endpoint": "http://localhost:8123",
                "database": "otel",
                "username": "default",
                "password": ""
            }),
        )
        .expect("create test exporter")
    }

    /// Scenario: a config selects `auth: ssl_certificate` but has no tls client
    /// identity, and is passed both to the factory's static validation hook
    /// and to exporter construction.
    /// Guarantees: the cross-field auth constraint is enforced during static
    /// config validation (not only at first insert) and both entry points
    /// reject the same config.
    #[test]
    fn factory_validation_rejects_ssl_certificate_auth_without_client_identity() {
        let raw = json!({
            "endpoint": "https://clickhouse:8443",
            "database": "otel",
            "username": "telemetry_ingest",
            "auth": "ssl_certificate"
        });

        let err = (CLICKHOUSE_EXPORTER.validate_config)(&raw).unwrap_err();
        assert!(
            err.to_string().contains("client certificate and key"),
            "{err}"
        );

        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 0, 1, 0);
        let Err(err) = ClickhouseExporter::from_config(pipeline, &raw) else {
            panic!("exporter construction must reject the config");
        };
        assert!(
            matches!(
                &err,
                otel_arrow_dfe_config::error::Error::InvalidUserConfig { error }
                    if error.contains("client certificate and key")
            ),
            "{err}"
        );
    }

    fn completion_harness() -> (
        EffectHandler<OtapPdata>,
        otel_arrow_dfe_engine::control::PipelineCompletionMsgReceiver<OtapPdata>,
    ) {
        let (_metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut effect_handler = EffectHandler::new(
            test_node("clickhouse-completion-test"),
            metrics_reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let (completion_tx, completion_rx) = pipeline_completion_msg_channel(4);
        effect_handler.set_pipeline_completion_msg_sender(completion_tx);
        (effect_handler, completion_rx)
    }

    fn subscribed_logs_pdata() -> OtapPdata {
        create_test_pdata().test_subscribe_to(
            Interests::ACKS | Interests::NACKS,
            TestCallData::default().into(),
            42,
        )
    }

    fn metrics_pdata(request: ExportMetricsServiceRequest) -> OtapPdata {
        let mut bytes = Vec::new();
        request.encode(&mut bytes).expect("encode metrics request");
        OtapPdata::new_default(OtlpProtoBytes::ExportMetricsRequest(Bytes::from(bytes)).into())
    }

    fn non_empty_metrics_pdata() -> OtapPdata {
        metrics_pdata(ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        name: "requests".to_owned(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
    }

    /// Scenario: the ClickHouse exporter is registered with its public component URN.
    /// Guarantees: configuration references continue to resolve to the exporter factory.
    #[test]
    fn test_urn_constant() {
        assert_eq!(CLICKHOUSE_EXPORTER_URN, "urn:otel:exporter:clickhouse");
    }

    /// Scenario: the exporter receives legacy or generalized OTLP of each signal, or native logs.
    /// Guarantees: only encoded OTLP logs select direct transformation; native and other signals
    /// remain fallback candidates.
    #[test]
    fn raw_otlp_log_routing_is_signal_and_format_specific() {
        let codec = CodecRegistry::global()
            .unwrap()
            .resolve(&PdataEncoding::OTLP)
            .unwrap();
        let mut transformer = OtlpLogsTransformer::default();
        for signal in [SignalType::Logs, SignalType::Metrics, SignalType::Traces] {
            for payload in [
                OtapPayload::from(OtlpProtoBytes::new_from_bytes(signal, Bytes::new())),
                OtapPayload::from(codec.admit(signal, Bytes::new()).unwrap()),
            ] {
                assert_eq!(
                    transform_raw_otlp_logs(&payload, &mut transformer).is_some(),
                    signal == SignalType::Logs,
                );
            }
        }
        let native = OtapPayload::from(OtapArrowRecords::Logs(Default::default()));
        assert!(transform_raw_otlp_logs(&native, &mut transformer).is_none());
    }

    /// Scenario: legacy and generalized OTLP logs have malformed top-level protobuf framing.
    /// Guarantees: the routing layer classifies it as invalid instead of using legacy fallback.
    #[test]
    fn malformed_raw_otlp_logs_are_not_fallback_candidates() {
        let codec = CodecRegistry::global()
            .unwrap()
            .resolve(&PdataEncoding::OTLP)
            .unwrap();
        let bytes = Bytes::from_static(b"\xff");
        let mut transformer = OtlpLogsTransformer::default();
        for logs in [
            OtapPayload::from(OtlpProtoBytes::ExportLogsRequest(bytes.clone())),
            OtapPayload::from(codec.admit(SignalType::Logs, bytes).unwrap()),
        ] {
            let error = transform_raw_otlp_logs(&logs, &mut transformer)
                .expect("raw logs should select direct transformation")
                .expect_err("malformed top-level protobuf must fail");
            assert!(is_invalid_protobuf(&error));
        }
    }

    /// Scenario: the exporter classifies non-empty metrics, empty metrics, and logs before
    /// transformation.
    /// Guarantees: only non-empty metrics are rejected as an unsupported signal.
    #[test]
    fn only_non_empty_metrics_are_unsupported() {
        let non_empty_metrics = non_empty_metrics_pdata();
        let empty_metrics = metrics_pdata(ExportMetricsServiceRequest::default());
        let logs = create_test_pdata();

        assert!(is_unsupported_non_empty_signal(&non_empty_metrics));
        assert!(!is_unsupported_non_empty_signal(&empty_metrics));
        assert!(!is_unsupported_non_empty_signal(&logs));
    }

    /// Scenario: a deterministic ClickHouse payload rejection is returned to an interested
    /// upstream node.
    /// Guarantees: the emitted NACK is permanent and preserves the rejection reason.
    #[tokio::test]
    async fn deterministic_rejection_emits_permanent_nack() {
        let (effect_handler, mut completion_rx) = completion_harness();
        let pdata = non_empty_metrics_pdata().test_subscribe_to(
            Interests::NACKS,
            TestCallData::default().into(),
            42,
        );

        notify_permanent_rejection(&effect_handler, "unsupported metrics".to_owned(), pdata)
            .await
            .expect("emit permanent NACK");

        match completion_rx.recv().await.expect("receive completion") {
            PipelineCompletionMsg::DeliverNack { nack } => {
                assert!(nack.permanent);
                assert_eq!(nack.reason, "unsupported metrics");
            }
            PipelineCompletionMsg::DeliverAck { .. } => panic!("expected permanent NACK"),
        }
    }

    /// Scenario: a completed ClickHouse insertion succeeds for a subscribed logs batch.
    /// Guarantees: finalization emits an ACK after recording the written rows.
    #[tokio::test]
    async fn successful_write_emits_ack() {
        let mut exporter = test_exporter();
        let (effect_handler, mut completion_rx) = completion_harness();
        let attempt = exporter.ch_metrics.boundary.attempt(SignalType::Logs);

        exporter
            .finalize_write(
                CompletedWrite {
                    pdata: subscribed_logs_pdata(),
                    attempt,
                    result: Ok(vec![(ArrowPayloadType::Logs, 1)]),
                },
                &effect_handler,
            )
            .await
            .expect("finalize successful write");

        assert!(matches!(
            completion_rx.recv().await.expect("receive completion"),
            PipelineCompletionMsg::DeliverAck { .. }
        ));
    }

    /// Scenario: a ClickHouse insertion request fails after transformation completed.
    /// Guarantees: finalization emits a retryable NACK because insertion failures may be
    /// transient.
    #[tokio::test]
    async fn insertion_failure_emits_retryable_nack() {
        let mut exporter = test_exporter();
        let (effect_handler, mut completion_rx) = completion_harness();
        let attempt = exporter.ch_metrics.boundary.attempt(SignalType::Logs);

        exporter
            .finalize_write(
                CompletedWrite {
                    pdata: subscribed_logs_pdata(),
                    attempt,
                    result: Err(error::ClickhouseExporterError::InsertResponseError {
                        error: "temporary failure".to_owned(),
                    }),
                },
                &effect_handler,
            )
            .await
            .expect("finalize failed write");

        match completion_rx.recv().await.expect("receive completion") {
            PipelineCompletionMsg::DeliverNack { nack } => assert!(!nack.permanent),
            PipelineCompletionMsg::DeliverAck { .. } => panic!("expected retryable NACK"),
        }
    }

    fn valid_logs_arrow_records() -> OtapArrowRecords {
        use otel_arrow_dfe_pdata::TryIntoWithOptions;
        use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest;
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
            AnyValue, InstrumentationScope, KeyValue,
        };
        use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
            LogRecord, ResourceLogs, ScopeLogs,
        };
        use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;

        let request = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".to_string(),
                        value: Some(AnyValue {
                            value: Some(
                                otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(
                                    "test-service".to_string(),
                                ),
                            ),
                        }),
                    }],
                    ..Default::default()
                }),
                schema_url: String::new(),
                scope_logs: vec![ScopeLogs {
                    scope: Some(InstrumentationScope {
                        name: "test-scope".to_string(),
                        ..Default::default()
                    }),
                    schema_url: String::new(),
                    log_records: vec![LogRecord {
                        time_unix_nano: 1_000_000_000,
                        severity_number: 9,
                        severity_text: "INFO".to_string(),
                        body: Some(AnyValue {
                            value: Some(
                                otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(
                                    "test-log".to_string(),
                                ),
                            ),
                        }),
                        ..Default::default()
                    }],
                }],
            }],
        };
        let mut buf = Vec::new();
        request.encode(&mut buf).expect("encode OTLP logs request");
        let payload: OtapPayload = OtlpProtoBytes::ExportLogsRequest(Bytes::from(buf)).into();
        let mut records: OtapArrowRecords = payload
            .try_into_with_default()
            .expect("convert OTLP logs to OTAP Arrow");
        records
            .decode_transport_optimized_ids()
            .expect("decode transport optimized IDs");
        records
    }

    fn invalid_logs_arrow_records() -> OtapArrowRecords {
        use arrow::array::{ArrayRef, StringArray};
        use arrow::datatypes::{DataType, Field, Schema};
        use otel_arrow_dfe_pdata::otap::testing::make_test_batch;
        use otel_arrow_dfe_pdata::otap::{Logs, OtapBatchStore};

        let schema = Arc::new(Schema::new(vec![Field::new(
            "resource",
            DataType::Utf8,
            true,
        )]));
        let bad_batch = RecordBatch::try_new(
            schema,
            vec![Arc::new(StringArray::from(vec!["not-a-struct"])) as ArrayRef],
        )
        .expect("create bad batch");

        let logs =
            make_test_batch::<Logs, { Logs::COUNT }>(vec![(ArrowPayloadType::Logs, bad_batch)]);
        OtapArrowRecords::Logs(logs)
    }

    /// Scenario: a raw OTLP log batch takes the legacy fallback path and succeeds.
    /// Guarantees: only the `otlp_legacy_fallback` metric is incremented by 1, with no double-counting
    /// into generic_fallback, fast_path, or otlp_direct.
    #[test]
    fn successful_raw_otlp_fallback_increments_only_legacy_fallback_metric() {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 0, 1, 0);
        let mut ch_metrics = ClickhouseExporterMetrics::new(&pipeline);
        let mut batch_transformer = BatchTransformer::new();
        let mut logs_fast_transformer = LogsFastTransformer::default();

        let records = valid_logs_arrow_records();
        let result = transform_arrow_records(
            records,
            SignalType::Logs,
            false,
            true,
            &mut batch_transformer,
            &mut logs_fast_transformer,
            &mut ch_metrics,
        );
        assert!(result.is_ok());

        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::OtlpLegacyFallback),
            1
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::GenericFallback),
            0
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::FastPath),
            0
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::OtlpDirect),
            0
        );
    }

    /// Scenario: a raw OTLP log batch takes the legacy fallback path but transformation fails.
    /// Guarantees: no transform metric buckets are incremented when transformation fails.
    #[test]
    fn failed_fallback_transformation_increments_no_metric_buckets() {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline =
            controller.pipeline_context_with("test-group".into(), "test-pipeline".into(), 0, 1, 0);
        let mut ch_metrics = ClickhouseExporterMetrics::new(&pipeline);
        let mut batch_transformer = BatchTransformer::new();
        let mut logs_fast_transformer = LogsFastTransformer::default();

        let records = invalid_logs_arrow_records();
        let result = transform_arrow_records(
            records,
            SignalType::Logs,
            false,
            true,
            &mut batch_transformer,
            &mut logs_fast_transformer,
            &mut ch_metrics,
        );
        assert!(result.is_err());

        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::OtlpLegacyFallback),
            0
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::GenericFallback),
            0
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::FastPath),
            0
        );
        assert_eq!(
            ch_metrics.transform_count(ClickhouseTransformPath::OtlpDirect),
            0
        );
    }
}
