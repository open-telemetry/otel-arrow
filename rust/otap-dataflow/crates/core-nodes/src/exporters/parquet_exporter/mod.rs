// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(missing_docs)]

//! Parquet exporter for OTAP data
//!
//! This writes the parquet files in a denormalized star-schema, where each OTAP payload
//! type is it's own parquet "table" that can be joined by id -> parent_id relationship.
//!
//! It also handles minor transformations of the data, such as creating a unique ID
//! (normally, IDs are only unique within some OTAP batch) and removing certain encodings
//! such as the delta encoded parent IDs.
//!
//! This exporter is currently experimental and is not yet ready for production use. There
//! are several outstanding issues that need to be addressed including:
//! - support for metrics and traces
//! - proper error handling and retry logic
//! - support for acknowledgements and nack messages
//! - handle periodically flushing batches after some time threshold
//! - dynamic configuration updates
//!   See the [GitHub issue](https://github.com/open-telemetry/otel-arrow/issues/399) for more details.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = PARQUET_EXPORTER_URN,
    target = "otel.exporter.parquet",
);

pub mod config;
pub mod error;
#[cfg(test)]
mod fixtures;
pub mod idgen;
pub mod metrics;
pub mod partition;
pub mod records;
pub mod schema;
pub mod writer;

use self::idgen::PartitionSequenceIdGenerator;
use self::partition::{Partition, partition};
use self::schema::transform_to_known_schema;
use self::writer::WriteBatch;
use async_trait::async_trait;
use futures::{FutureExt, pin_mut};
use futures_timer::Delay;
use linkme::distributed_slice;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_engine::capability::auth::bearer_token_provider::BearerTokenProvider;
use otel_arrow_dfe_engine::config::ExporterConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::{Error, ExporterErrorKind, format_error_sources};
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
use otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES;
use otel_arrow_dfe_otap::pdata::{OtapPdata, PdataEffectHandlerExtension};
#[cfg(test)]
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;

use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[allow(dead_code)]
const PARQUET_EXPORTER_URN: &str = "urn:otel:exporter:parquet";

/// Parquet exporter for OTAP Data
pub struct ParquetExporter {
    config: config::Config,
    token_provider: Option<
        Box<dyn otel_arrow_dfe_engine::shared::capability::auth::bearer_token_provider::BearerTokenProvider>,
    >,
    io_metrics: Option<metrics::ParquetExporterMetrics>,
}

/// Declares the Parquet exporter as a local exporter factory
///
/// Unsafe code is temporarily used here to allow the use of `distributed_slice` macro
/// This macro is part of the `linkme` crate which is considered safe and well maintained.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Exporter)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
pub static PARQUET_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: PARQUET_EXPORTER_URN,
    create: |pipeline: PipelineContext,
             node: NodeId,
             node_config: Arc<NodeUserConfig>,
             exporter_config: &ExporterConfig,
             capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
        let mut exporter = ParquetExporter::from_config(pipeline, &node_config.config)?;
        if exporter.config.storage.requires_bearer_token_provider() {
            exporter.token_provider = Some(
                capabilities
                    .require_shared::<BearerTokenProvider>()
                    .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: e.to_string(),
                    })?,
            );
        }
        Ok(ExporterWrapper::local(
            exporter,
            node,
            node_config,
            exporter_config,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::validate_typed_config::<config::Config>,
};

impl ParquetExporter {
    /// construct a new instance of the `ParquetExporter`
    #[must_use]
    pub const fn new(config: config::Config) -> Self {
        // NOTE: This constructor does not register metrics because it lacks a PipelineContext.
        // Prefer using from_config in the factory path so metrics are properly wired.
        Self {
            config,
            token_provider: None,
            io_metrics: None,
        }
    }

    /// construct a new instance from the configuration object
    pub fn from_config(
        pipeline_ctx: PipelineContext,
        config: &serde_json::Value,
    ) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config: config::Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;

        let io_metrics = metrics::ParquetExporterMetrics::register(&pipeline_ctx);

        Ok(ParquetExporter {
            config,
            token_provider: None,
            io_metrics: Some(io_metrics),
        })
    }

    fn terminal_state(
        deadline: Instant,
        mut io_metrics: Option<metrics::ParquetExporterMetrics>,
    ) -> TerminalState {
        let mut snapshots = Vec::new();

        if let Some(metrics) = &mut io_metrics {
            snapshots.extend(metrics.terminal_snapshots());
        }

        TerminalState::new(deadline, snapshots)
    }

    #[cfg(test)]
    #[must_use]
    pub fn with_dummy_metrics(mut self) -> Self {
        let registry = otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle::new();
        let controller = otel_arrow_dfe_engine::context::ControllerContext::new(registry);
        let ctx = controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        self.io_metrics = Some(metrics::ParquetExporterMetrics::register(&ctx));
        self
    }
}

#[async_trait(?Send)]
impl Exporter<OtapPdata> for ParquetExporter {
    async fn start(
        mut self: Box<Self>,
        mut msg_chan: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let exporter_id = effect_handler.exporter_id();
        if self.config.retry.is_some()
            && matches!(
                &self.config.storage,
                otel_arrow_dfe_otap::object_store::StorageType::File { .. }
            )
        {
            otel_warn!(
                "parquet.exporter.retry_ignored_for_file_storage",
                message = "parquet exporter retry settings are not applied to local file storage (invalid values will still be rejected)"
            );
        }
        let object_store =
            otel_arrow_dfe_otap::object_store::from_storage_type_with_retry_and_token_provider(
                &self.config.storage,
                self.config.retry.as_ref(),
                self.token_provider.take(),
            )
            .map_err(|e| {
                let source_detail = format_error_sources(&e);
                Error::ExporterError {
                    exporter: exporter_id.clone(),
                    kind: ExporterErrorKind::Configuration,
                    error: format!("error initializing object store {e}"),
                    source_detail,
                }
            })?;

        let writer_options = self.config.writer_options.unwrap_or_default();

        // if threshold set to flush old messages, get the timer interval. If timer interval isn't
        // configured, we use a default period of 5s
        let flush_age_check_interval = writer_options
            .flush_when_older_than
            .map(calculate_flush_timeout_check_period);

        // start timer-tick to periodically flush batches older than threshold
        if let Some(flush_age_check_interval) = flush_age_check_interval {
            // ignoring timer cancel for now..
            // TODO when we have the ability to inject dynamic config we may need to cancel and
            // recreate the interval timer
            // https://github.com/open-telemetry/otel-arrow/issues/500
            let _timer_cancel = effect_handler
                .start_periodic_timer(flush_age_check_interval)
                .await?;
        }

        let mut writer = writer::WriterManager::new(object_store, writer_options);
        let mut batch_id = 0;
        let mut id_generator = PartitionSequenceIdGenerator::new();

        loop {
            match msg_chan.recv().await? {
                Message::Control(NodeControlMsg::TimerTick { .. }) => {
                    match writer.flush_aged_beyond_threshold().await {
                        Ok(stats) => {
                            if let Some(io) = self.io_metrics.as_mut() {
                                record_io_metrics(io, stats);
                            }
                        }
                        Err(e) => {
                            if let Some(io) = self.io_metrics.as_mut() {
                                record_io_metrics(io, e.stats);
                            }
                            // TODO - this is not the error handling we want long term.  eventually we
                            // should have the concept of retryable & non-retryable errors and use Nack
                            //  message + a Retry processor to handle this gracefully
                            // https://github.com/open-telemetry/otel-arrow/issues/504
                            let source_detail = format_error_sources(&e);
                            return Err(Error::ExporterError {
                                exporter: effect_handler.exporter_id(),
                                kind: ExporterErrorKind::Transport,
                                error: format!("Parquet write failed: {e}"),
                                source_detail,
                            });
                        }
                    }
                }
                Message::Control(NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                }) => {
                    if let Some(metrics) = self.io_metrics.as_mut() {
                        _ = metrics.report(&mut metrics_reporter);
                    }
                }
                Message::Control(NodeControlMsg::Config { .. }) => {
                    // TODO when we have the ability to inject dynamic config into the
                    // pipeline, we'll handle updating the exporter config here.
                    // https://github.com/open-telemetry/otel-arrow/issues/500
                }
                Message::Control(NodeControlMsg::Shutdown {
                    deadline,
                    reason: _,
                }) => {
                    // If the deadline has already passed, return immediately.
                    // `Delay::new(Duration::ZERO)` is not guaranteed to resolve
                    // on the first poll on all platforms (Windows timer
                    // granularity is ~15 ms), so an explicit check avoids a
                    // race between the timeout and the flush future.
                    if deadline.checked_duration_since(Instant::now()).is_none() {
                        return Err(Error::IoError {
                            node: exporter_id.clone(),
                            error: std::io::Error::from(ErrorKind::TimedOut),
                        });
                    }

                    let mut timeout = Delay::new(deadline.duration_since(Instant::now())).fuse();
                    let flush_all = writer.flush_all().fuse();
                    pin_mut!(flush_all);
                    // Stop telemetry loop concurrently with flushing; do not block shutdown on cancel
                    return futures::select_biased! {
                        _timeout = timeout => Err(Error::IoError {
                                node: exporter_id.clone(),
                                error: std::io::Error::from(ErrorKind::TimedOut)
                            }),
                        flush_result = flush_all => {
                            match flush_result {
                                Ok(stats) => {
                                    if let Some(io) = self.io_metrics.as_mut() {
                                        record_io_metrics(io, stats);
                                    }
                                    Ok(Self::terminal_state(deadline, self.io_metrics))
                                }
                                Err(e) => {
                                    if let Some(io) = self.io_metrics.as_mut() {
                                        record_io_metrics(io, e.stats);
                                    }
                                    let source_detail = format_error_sources(&e);
                                    Err(Error::ExporterError {
                                        exporter: exporter_id.clone(),
                                        kind: ExporterErrorKind::Transport,
                                        error: format!("Parquet write failed: {e}"),
                                        source_detail,
                                    })
                                }
                            }
                        },
                    };
                }

                Message::PData(pdata) => {
                    let signal_type = pdata.signal_type();
                    let attempt = self
                        .io_metrics
                        .as_ref()
                        .map(|io| io.boundary.attempt(signal_type));

                    let arrow_pdata = match effect_handler.materialize_otap(pdata).await {
                        Ok(arrow_pdata) => arrow_pdata,
                        Err(error) => {
                            if let (Some(io), Some(attempt)) = (self.io_metrics.as_mut(), attempt) {
                                let err = attempt.error(ErrorType::Decoding, error.to_string());
                                let completed = attempt.complete::<(), String>(Err(err));
                                _ = io.boundary.record(completed);
                            }
                            let (error, pdata) = error.into_parts();
                            effect_handler
                                .notify_nack(NackMsg::new_permanent(error.to_string(), pdata))
                                .await?;
                            continue;
                        }
                    };
                    // Note: context is not used by this terminal exporter.
                    let (_context, mut otap_batch) = arrow_pdata.into_parts();

                    // decode the transport optimized IDs before converting
                    // to unvalidated parquet records
                    if let Err(e) = otap_batch.decode_transport_optimized_ids() {
                        if let (Some(io), Some(attempt)) = (self.io_metrics.as_mut(), attempt) {
                            let err = attempt.error(ErrorType::Decoding, e.to_string());
                            let completed = attempt.complete::<(), String>(Err(err));
                            _ = io.boundary.record(completed);
                        }
                        let source_detail = format_error_sources(&e);
                        return Err(Error::ExporterError {
                            exporter: exporter_id.clone(),
                            kind: ExporterErrorKind::Other,
                            error: format!("Failed to decode transport optimized IDs: {e}"),
                            source_detail,
                        });
                    }

                    // convert to parquet-local records for unvalidated access
                    let mut otap_batch: records::OtapParquetRecords = otap_batch.into();

                    // generate unique IDs
                    let id_gen_result = id_generator.generate_unique_ids(&mut otap_batch);
                    if let Err(e) = id_gen_result {
                        if let (Some(io), Some(attempt)) = (self.io_metrics.as_mut(), attempt) {
                            let err = attempt.error(ErrorType::Internal, e.to_string());
                            let completed = attempt.complete::<(), String>(Err(err));
                            _ = io.boundary.record(completed);
                        }
                        // TODO - this is not the error handling we want long term.
                        // eventually we should have the concept of retryable & non-retryable errors and
                        // use Nack message + a Retry processor to handle this gracefully
                        // https://github.com/open-telemetry/otel-arrow/issues/504
                        let source_detail = format_error_sources(&e);
                        return Err(Error::ExporterError {
                            exporter: exporter_id.clone(),
                            kind: ExporterErrorKind::Other,
                            error: format!("ID Generation failed: {e}"),
                            source_detail,
                        });
                    }

                    // ensure the batches has the schema the parquet writer expects
                    if let Err(e) = transform_to_known_schema(&mut otap_batch) {
                        if let (Some(io), Some(attempt)) = (self.io_metrics.as_mut(), attempt) {
                            let err = attempt.error(ErrorType::Encoding, e.to_string());
                            let completed = attempt.complete::<(), String>(Err(err));
                            _ = io.boundary.record(completed);
                        }
                        // TODO - Ack/Nack instead of returning error
                        let source_detail = format_error_sources(&e);
                        return Err(Error::ExporterError {
                            exporter: exporter_id.clone(),
                            kind: ExporterErrorKind::Other,
                            error: format!("Schema transformation failed: {e}"),
                            source_detail,
                        });
                    }

                    // compute any partitions
                    let partitions = match self.config.partitioning_strategies.as_ref() {
                        Some(strategies) => partition(otap_batch, strategies),
                        None => vec![Partition {
                            otap_batch,
                            attributes: None,
                        }],
                    };

                    // write the data
                    let writes = partitions
                        .iter()
                        .map(|partition| {
                            WriteBatch::new(
                                batch_id,
                                &partition.otap_batch,
                                partition.attributes.as_deref(),
                            )
                        })
                        .collect::<Vec<_>>();
                    batch_id += 1;
                    match writer.write(&writes).await {
                        Ok(stats) => {
                            if let Some(io) = self.io_metrics.as_mut() {
                                record_io_metrics(io, stats);
                                if let Some(attempt) = attempt {
                                    let completed = attempt.complete::<(), String>(Ok(()));
                                    _ = io.boundary.record(completed);
                                }
                            }
                        }
                        Err(e) => {
                            if let Some(io) = self.io_metrics.as_mut() {
                                record_io_metrics(io, e.stats);
                                if let Some(attempt) = attempt {
                                    let err = attempt.error(ErrorType::Io, e.to_string());
                                    let completed = attempt.complete::<(), String>(Err(err));
                                    _ = io.boundary.record(completed);
                                }
                            }
                            // TODO - this is not the error handling we want long term.
                            // eventually we should have the concept of retryable & non-retryable errors and
                            // use Nack message + a Retry processor to handle this gracefully
                            // https://github.com/open-telemetry/otel-arrow/issues/504
                            let source_detail = format_error_sources(&e);
                            return Err(Error::ExporterError {
                                exporter: effect_handler.exporter_id(),
                                kind: ExporterErrorKind::Transport,
                                error: format!("Parquet write failed: {e}"),
                                source_detail,
                            });
                        }
                    }
                }

                _ => {
                    // ignore unexpected messages
                }
            }
        }
    }
}

fn record_io_metrics(io: &mut metrics::ParquetExporterMetrics, stats: writer::WriteStats) {
    if stats.files_created > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::Created,
            })
            .operations
            .add(stats.files_created);
    }
    if stats.files_closed > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::Closed,
            })
            .operations
            .add(stats.files_closed);
    }
    if stats.rows_written > 0 {
        io.rows.written.add(stats.rows_written);
    }
    if stats.flush_scheduled_max_rows > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::FlushScheduledMaxRows,
            })
            .operations
            .add(stats.flush_scheduled_max_rows);
    }
    if stats.flush_scheduled_max_age > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::FlushScheduledMaxAge,
            })
            .operations
            .add(stats.flush_scheduled_max_age);
    }
    if stats.flush_attempts > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::FlushAttempts,
            })
            .operations
            .add(stats.flush_attempts);
    }
    if stats.flush_successes > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::FlushSuccesses,
            })
            .operations
            .add(stats.flush_successes);
    }
    if stats.flush_failures > 0 {
        io.files
            .with(metrics::ParquetExporterFileAttributes {
                operation: metrics::FileOperation::FlushFailures,
            })
            .operations
            .add(stats.flush_failures);
    }
}

/// This calculates the period at which we instruct the [`WriterManager`] to flush any writers
/// older than the threshold.
fn calculate_flush_timeout_check_period(configured_threshold: Duration) -> Duration {
    // try to choose a period that is relatively close the configured threshold.
    // this avoids the check happening long after the file writer is beyond the threshold.
    let period = configured_threshold / 60;

    // we make the minimum period at which we'll check that a flush should happen 1 second.
    // this avoids a too short check interval causing a lot of overhead.
    period.max(Duration::from_secs(1))
}

#[cfg(test)]
mod test {
    use crate::exporters::parquet_exporter::config::WriterOptions;
    use std::ops::Add;

    use super::*;

    use std::pin::Pin;
    use std::sync::Arc;
    use std::time::Duration;

    use super::fixtures;
    use arrow::array::{DictionaryArray, RecordBatch, StringArray, UInt16Array};
    use arrow::compute::concat_batches;
    use arrow::datatypes::{DataType, Field, Schema, UInt16Type};
    use fixtures::SimpleDataGenOptions;
    use futures::StreamExt;
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::control::{
        Controllable, PipelineCompletionMsgSender, RuntimeControlMsg, RuntimeCtrlMsgReceiver,
        RuntimeCtrlMsgSender, pipeline_completion_msg_channel, runtime_ctrl_msg_channel,
    };
    use otel_arrow_dfe_engine::exporter::ExporterWrapper;
    use otel_arrow_dfe_engine::local::message::{LocalReceiver, LocalSender};
    use otel_arrow_dfe_engine::message::{Receiver, Sender};
    use otel_arrow_dfe_engine::node::NodeWithPDataReceiver;
    use otel_arrow_dfe_engine::testing::{create_not_send_channel, setup_test_runtime};
    use otel_arrow_dfe_engine::testing::{
        exporter::{TestContext, TestRuntime},
        test_node,
    };
    use otel_arrow_dfe_otap::object_store;
    use otel_arrow_dfe_pdata::Consumer;
    use otel_arrow_dfe_pdata::otap::from_record_messages;
    use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, KeyValue, any_value::Value,
    };
    use otel_arrow_dfe_pdata::schema::consts;
    use otel_arrow_dfe_pdata_codec::{CodecService, OtapPayload};
    use parquet::arrow::async_reader::ParquetRecordBatchStreamBuilder;
    use tokio::fs::File;
    use tokio::time::sleep;

    fn into_otap(payload: OtapPayload) -> OtapArrowRecords {
        payload
            .try_into_otap(&CodecService::new().expect("valid codec registry"))
            .expect("expected native OTAP payload")
    }

    fn logs_scenario(
        num_rows: usize,
        shutdown_timeout: Duration,
    ) -> impl FnOnce(TestContext<OtapPdata>) -> Pin<Box<dyn Future<Output = ()>>> {
        move |ctx| {
            Box::pin(async move {
                let mut consumer = Consumer::default();
                let otap_batch = consumer
                    .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                        SimpleDataGenOptions {
                            num_rows,
                            ..Default::default()
                        },
                    ))
                    .unwrap();

                ctx.send_pdata(OtapPdata::new_default(
                    OtapArrowRecords::Logs(from_record_messages(otap_batch).unwrap()).into(),
                ))
                .await
                .expect("Failed to send  logs message");

                ctx.send_shutdown(Instant::now().add(shutdown_timeout), "test completed")
                    .await
                    .unwrap();
            })
        }
    }

    /// Scenario: Legacy and generalized malformed OTLP batches precede valid Parquet input.
    /// Guarantees: Permanent Nacks retain the exact bytes and delivery context, and export continues.
    #[test]
    fn malformed_otlp_is_nacked_without_stopping_export() {
        use bytes::Bytes;
        use otel_arrow_dfe_config::SignalType;
        use otel_arrow_dfe_engine::control::PipelineCompletionMsg;
        use otel_arrow_dfe_otap::testing::{TestCallData, next_nack};
        use otel_arrow_dfe_pdata::OtlpProtoBytes;
        use otel_arrow_dfe_pdata_codec::{CodecRegistry, OtapPayload, PdataEncoding};

        let codec = CodecRegistry::global()
            .unwrap()
            .resolve(&PdataEncoding::OTLP)
            .unwrap();

        for generalized in [false, true] {
            let runtime = TestRuntime::<OtapPdata>::new();
            let dir = tempfile::tempdir().unwrap();
            let base_dir = dir.path().to_str().unwrap().to_owned();
            let exporter = ParquetExporter::new(config::Config {
                storage: object_store::StorageType::File {
                    base_uri: base_dir.clone(),
                },
                retry: None,
                partitioning_strategies: None,
                writer_options: None,
            });
            let exporter = ExporterWrapper::local(
                exporter,
                test_node(runtime.config().name.clone()),
                Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN)),
                runtime.config(),
            );
            let bytes = Bytes::from_static(&[0x0a, 0x05, 0x01]);
            let pointer = bytes.as_ptr();
            let payload: OtapPayload = if generalized {
                codec.admit(SignalType::Logs, bytes.clone()).unwrap().into()
            } else {
                OtlpProtoBytes::ExportLogsRequest(bytes.clone()).into()
            };
            let peer = "127.0.0.1:4317".parse().unwrap();
            let pdata = OtapPdata::new_default(payload)
                .with_metadata(otel_arrow_dfe_engine::testing::context::peer_metadata(peer))
                .test_subscribe_to(
                    Interests::NACKS | Interests::RETURN_DATA,
                    TestCallData::new_with(7, 0).into(),
                    999,
                );
            runtime
                .set_exporter(exporter)
                .run_test(move |ctx| async move {
                    ctx.send_pdata(pdata).await.unwrap();
                    ctx.send_pdata(fixtures::create_single_logs_pdata_with_attrs(vec![]))
                        .await
                        .unwrap();
                    ctx.send_shutdown(Instant::now() + Duration::from_secs(10), "test complete")
                        .await
                        .unwrap();
                })
                .run_validation(move |mut ctx, result| async move {
                    result.unwrap();
                    let mut completions = ctx.take_pipeline_completion_receiver().unwrap();
                    let completion =
                        tokio::time::timeout(Duration::from_secs(3), completions.recv())
                            .await
                            .expect("timed out waiting for Parquet codec Nack")
                            .expect("completion channel closed before Parquet codec Nack");
                    let PipelineCompletionMsg::DeliverNack { nack } = completion else {
                        panic!("expected a permanent Nack");
                    };
                    let (subscriber, nack) = next_nack(nack).expect("original Nack subscription");
                    assert_eq!(subscriber, 999);
                    assert_eq!(
                        TestCallData::try_from(nack.unwind.route.calldata.clone()).unwrap(),
                        TestCallData::new_with(7, 0)
                    );
                    assert!(nack.permanent);
                    assert_eq!(
                        otel_arrow_dfe_engine::testing::context::peer(nack.refused.metadata()),
                        Some(peer)
                    );
                    assert_eq!(nack.refused.signal_type(), SignalType::Logs);
                    let payload = nack.refused.payload_ref();
                    assert_eq!(payload.encoding(), Some(codec.encoding()));
                    let recovered = payload.encoded_bytes().unwrap();
                    assert_eq!(recovered.as_ptr(), pointer);
                    assert_eq!(recovered, &bytes);
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::Logs, 1).await;
                });
        }
    }

    #[test]
    fn test_adaptive_schema_dict_upgrade_write() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    // this should generate an attributes key & string_val column with type Dict<u16, String>
                    let mut attrs1 = vec![];
                    for i in 0..257 {
                        attrs1.push(KeyValue {
                            key: format!("attr{i}"),
                            value: Some(AnyValue {
                                value: Some(Value::StringValue(format!("val{i}"))),
                            }),
                        })
                    }

                    let pdata1 = fixtures::create_single_logs_pdata_with_attrs(attrs1);
                    ctx.send_pdata(pdata1).await.unwrap();

                    // this should generate an attributes column with type Dict<u8, String>
                    let pdata2 = fixtures::create_single_logs_pdata_with_attrs(vec![KeyValue {
                        key: "attr1".to_string(),
                        value: Some(AnyValue {
                            value: Some(Value::StringValue("val1".to_string())),
                        }),
                    }]);

                    ctx.send_pdata(pdata2).await.unwrap();

                    // this should create a record batch with the string_val column as native array
                    // manually switching the type b/c otherwise would need to create > u16::MAX
                    // attributes, and it could lead to unpredictable write times which could lead
                    // to some test flakiness.
                    let mut attrs3 = vec![];
                    for i in 0..20 {
                        attrs3.push(KeyValue {
                            key: format!("attr{i}"),
                            value: Some(AnyValue {
                                value: Some(Value::StringValue(format!("val{i}"))),
                            }),
                        })
                    }
                    let pdata3 = fixtures::create_single_logs_pdata_with_attrs(attrs3).payload();
                    let mut otap_batch = into_otap(pdata3);
                    let mut attrs_batch =
                        otap_batch.get(ArrowPayloadType::LogAttrs).unwrap().clone();
                    let old_column = attrs_batch.remove_column(
                        attrs_batch
                            .schema()
                            .index_of(consts::ATTRIBUTE_STR)
                            .unwrap(),
                    );
                    let tmp = old_column
                        .as_any()
                        .downcast_ref::<DictionaryArray<UInt16Type>>()
                        .unwrap();
                    let new_column =
                        StringArray::from_iter(tmp.downcast_dict::<StringArray>().unwrap());
                    let mut columns = attrs_batch.columns().to_vec();
                    columns.push(Arc::new(new_column));
                    let mut fields = attrs_batch.schema().fields().to_vec();
                    fields.push(Arc::new(Field::new(
                        consts::ATTRIBUTE_STR,
                        DataType::Utf8,
                        true,
                    )));
                    otap_batch
                        .set(
                            ArrowPayloadType::LogAttrs,
                            RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).unwrap(),
                        )
                        .unwrap();
                    ctx.send_pdata(OtapPdata::new_default(otap_batch.into()))
                        .await
                        .unwrap();

                    let deadline = Instant::now().add(Duration::from_secs(1));
                    ctx.send_shutdown(deadline, "test completed").await.unwrap();
                })
            })
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::Logs, 3).await;
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::LogAttrs, 278).await;
                })
            });
    }

    #[test]
    fn test_adaptive_schema_optional_columns() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    let batch1 = into_otap(
                        fixtures::create_single_logs_pdata_with_attrs(vec![KeyValue {
                            key: "strkey".to_string(),
                            value: Some(AnyValue::new_string("terry")),
                        }])
                        .payload(),
                    );

                    let batch2 = into_otap(
                        fixtures::create_single_logs_pdata_with_attrs(vec![KeyValue {
                            key: "intkey".to_string(),
                            value: Some(AnyValue::new_int(418)),
                        }])
                        .payload(),
                    );

                    // double check that these contain schemas that are not the same ...
                    let batch1_attrs = batch1.get(ArrowPayloadType::LogAttrs).unwrap();
                    let batch2_attrs = batch2.get(ArrowPayloadType::LogAttrs).unwrap();
                    assert_ne!(batch1_attrs.schema(), batch2_attrs.schema());

                    ctx.send_pdata(OtapPdata::new_default(batch1.into()))
                        .await
                        .unwrap();
                    ctx.send_pdata(OtapPdata::new_default(batch2.into()))
                        .await
                        .unwrap();

                    ctx.send_shutdown(Instant::now().add(Duration::from_secs(1)), "test completed")
                        .await
                        .unwrap();
                })
            })
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    // check no error
                    exporter_result.unwrap();
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::Logs, 2).await;
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::LogAttrs, 2).await;
                })
            });
    }

    async fn wait_table_exists(base_dir: &str, payload_type: ArrowPayloadType) {
        let table_name = payload_type.as_str_name().to_lowercase();
        loop {
            _ = sleep(Duration::from_millis(100)).await;

            // ensure the table exists
            let mut dir = match tokio::fs::read_dir(format!("{base_dir}/{table_name}")).await {
                Ok(dir) => dir,
                Err(_) => continue,
            };

            // ensure a parquet file exists
            let table_dir_entry = match dir.next_entry().await.unwrap() {
                Some(table_dir) => table_dir,
                None => continue,
            };

            // open the file and ensure a batch is written in it
            let file = match File::open(table_dir_entry.path()).await {
                Ok(file) => file,
                Err(_) => continue,
            };
            let reader_builder = match ParquetRecordBatchStreamBuilder::new(file).await {
                Ok(rb) => rb,
                Err(_) => continue,
            };
            let mut reader = match reader_builder.build() {
                Ok(r) => r,
                Err(_) => continue,
            };
            match reader.next().await {
                Some(_) => break,
                None => continue,
            }
        }
    }

    async fn try_wait_table_exists(
        base_dir: &str,
        payload_type: ArrowPayloadType,
        max_wait: Duration,
    ) -> Result<(), Error> {
        tokio::select! {
            _ = Delay::new(max_wait) => Err(Error::InternalError {
                message: "timed out waiting for table to exist".into()
            }),
            _ = wait_table_exists(base_dir, payload_type) => Ok(())
        }
    }

    async fn assert_parquet_file_has_rows(
        base_dir: &str,
        payload_type: ArrowPayloadType,
        num_rows: usize,
    ) {
        let table_name = payload_type.as_str_name().to_lowercase();
        let file_path = tokio::fs::read_dir(format!("{base_dir}/{table_name}"))
            .await
            .unwrap_or_else(|_| panic!("expect to have found table for {payload_type:?}"))
            .next_entry()
            .await
            .unwrap_or_else(|_| {
                panic!("expect at least one parquet file file for type {payload_type:?}")
            })
            .unwrap()
            .path();

        let file = File::open(file_path).await.unwrap();
        let reader_builder = ParquetRecordBatchStreamBuilder::new(file).await.unwrap();
        let mut reader = reader_builder.build().unwrap();
        let batch = reader.next().await.unwrap().unwrap();
        assert_eq!(batch.num_rows(), num_rows);
    }

    #[test]
    fn test_with_partitioning() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: Some(vec![config::PartitioningStrategy::SchemaMetadata(
                vec![idgen::PARTITION_METADATA_KEY.to_string()],
            )]),
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let num_rows = 100;
        test_runtime
            .set_exporter(exporter)
            .run_test(logs_scenario(num_rows, Duration::from_secs(1)))
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();

                    // simply ensure there is a parquet file for each type we should have
                    // written and that it has the expected number of rows
                    for payload_type in [
                        ArrowPayloadType::Logs,
                        ArrowPayloadType::LogAttrs,
                        ArrowPayloadType::ResourceAttrs,
                        ArrowPayloadType::ScopeAttrs,
                    ] {
                        let table_name = payload_type.as_str_name().to_lowercase();

                        // ensure we have files partitioned and that the partition starts
                        // with the expected key
                        let partition_path = tokio::fs::read_dir(format!(
                            "{base_dir}/{table_name}"
                        ))
                        .await
                        .unwrap_or_else(|_| {
                            panic!("expect to have found table for {payload_type:?}")
                        })
                        .next_entry()
                        .await
                        .unwrap_or_else(|_| {
                            panic!(
                                "expect at least one partition directory for type {payload_type:?}"
                            )
                        })
                        .unwrap()
                        .path();

                        let last_segment = partition_path.iter().next_back().unwrap();
                        assert!(
                            last_segment
                                .to_string_lossy()
                                .starts_with(idgen::PARTITION_METADATA_KEY)
                        );

                        let file_path = tokio::fs::read_dir(partition_path)
                            .await
                            .unwrap()
                            .next_entry()
                            .await
                            .unwrap_or_else(|_| {
                                panic!("expect at least one parquet file for type {payload_type:?}")
                            })
                            .unwrap()
                            .path();

                        let file = File::open(file_path).await.unwrap();
                        let reader_builder =
                            ParquetRecordBatchStreamBuilder::new(file).await.unwrap();
                        let mut reader = reader_builder.build().unwrap();
                        let batch = reader.next().await.unwrap().unwrap();
                        assert_eq!(batch.num_rows(), num_rows);
                    }
                })
            });
    }

    #[test]
    fn test_no_partitioning() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );
        let num_rows = 100;
        test_runtime
            .set_exporter(exporter)
            .run_test(logs_scenario(num_rows, Duration::from_secs(1)))
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();

                    // simply ensure there is a parquet file for each type we should have
                    // written and that it has the expected number of rows
                    for payload_type in [
                        ArrowPayloadType::Logs,
                        ArrowPayloadType::LogAttrs,
                        ArrowPayloadType::ResourceAttrs,
                        ArrowPayloadType::ScopeAttrs,
                    ] {
                        assert_parquet_file_has_rows(&base_dir, payload_type, num_rows).await;
                    }
                })
            });
    }

    /// Scenario: the parquet exporter's shutdown deadline expires.
    /// Guarantees: shutdown respects its deadline instead of waiting indefinitely for completion.
    #[test]
    fn test_shutdown_timeout() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let base_dir_url = base_dir.replace('\\', "/");
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: format!("testdelayed:///{base_dir_url}?delay=500ms"),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: Some(WriterOptions {
                target_rows_per_file: Some(50),
                ..Default::default()
            }),
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let mut exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let exporter_config = ExporterConfig::new("test_parquet_exporter");
        let rt = setup_test_runtime();
        let control_sender = exporter.control_sender();
        let (pdata_tx, pdata_rx) = create_not_send_channel::<OtapPdata>(1);
        let pdata_tx = Sender::Local(LocalSender::mpsc(pdata_tx));
        let pdata_rx = Receiver::Local(LocalReceiver::mpsc(pdata_rx));

        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
        let (pipeline_completion_msg_tx, _pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel::<OtapPdata>(10);
        // Keep the receiver alive so EffectHandler can send telemetry/timer requests without error.

        exporter
            .set_pdata_receiver(test_node(exporter_config.name.clone()), pdata_rx)
            .expect("Failed to set PData Receiver");

        async fn start_exporter(
            exporter: ExporterWrapper<OtapPdata>,
            runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<OtapPdata>,
            pipeline_completion_msg_tx: PipelineCompletionMsgSender<OtapPdata>,
        ) -> Result<(), Error> {
            let (_metrics_rx, metrics_reporter) =
                otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(1);
            exporter
                .start(
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                    Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                )
                .await
                .map(|_| ())
        }

        async fn send_messages(
            base_dir: &str,
            pdata_tx: Sender<OtapPdata>,
            ctrl_sender: Sender<NodeControlMsg<OtapPdata>>,
        ) -> () {
            // have the parquet writer queue a batch to be written. Since it's a bit difficult to
            // know for certain when the batches will actually be queued because we have no direct
            // way to investigate it, we can inspect it indirectly. Below, we'll write just enough
            // data to cause the log attributes table to flush, but not the logs, resource attrs or
            // scope attrs. Since we know the log attrs table has been written, we can guess the
            // writer has buffered files ..

            let logs_data = Consumer::default()
                .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                    SimpleDataGenOptions {
                        // a pretty big batch
                        num_rows: 48,
                        ..Default::default()
                    },
                ))
                .unwrap();

            let otap_batch =
                OtapArrowRecords::Logs(from_record_messages(logs_data).unwrap()).into();
            pdata_tx
                .send(OtapPdata::new_default(otap_batch))
                .await
                .unwrap();

            let logs_data = Consumer::default()
                .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                    SimpleDataGenOptions {
                        num_rows: 1,
                        ..Default::default()
                    },
                ))
                .unwrap();
            let mut otap_batch2 = OtapArrowRecords::Logs(from_record_messages(logs_data).unwrap());
            let log_attrs = otap_batch2.get(ArrowPayloadType::LogAttrs).unwrap();
            // adding extra attributes should just put us over the limit where this table will be
            // flushed on write
            otap_batch2
                .set(
                    ArrowPayloadType::LogAttrs,
                    concat_batches(log_attrs.schema_ref(), vec![&log_attrs.clone(), log_attrs])
                        .unwrap(),
                )
                .unwrap();

            pdata_tx
                .send(OtapPdata::new_default(otap_batch2.into()))
                .await
                .unwrap();

            // wait for the log_attrs table to exist
            try_wait_table_exists(base_dir, ArrowPayloadType::LogAttrs, Duration::from_secs(5))
                .await
                .unwrap();

            // double check that the other tables have not been written (this is a sanity check)
            for payload_type in &[
                ArrowPayloadType::Logs,
                ArrowPayloadType::ResourceAttrs,
                ArrowPayloadType::ScopeAttrs,
            ] {
                let table_name = payload_type.as_str_name().to_lowercase();
                assert!(
                    tokio::fs::read_dir(format!("{base_dir}/{table_name}"))
                        .await
                        .is_err()
                );
            }

            // Make timeout deterministic: deadline is already due when shutdown is handled.
            _ = ctrl_sender
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now(),
                    reason: "shutting down".into(),
                })
                .await;
        }

        // let the exporter's message handling loop and the message sending run concurrently
        let (exporter_result, _) = rt.block_on(async move {
            tokio::join!(
                start_exporter(exporter, runtime_ctrl_msg_tx, pipeline_completion_msg_tx),
                send_messages(base_dir.as_str(), pdata_tx, control_sender)
            )
        });

        // expect that we timed out before we could flush messages when the shutdown message was received
        match exporter_result {
            Ok(_) => panic!("expected exporter result to be error, received: Ok(())"),
            Err(Error::IoError { node, error }) => {
                assert_eq!(node.name, "test_exporter");
                assert_eq!(error.kind(), ErrorKind::TimedOut);
            }
            Err(e) => panic!(
                "{}",
                format!("received unexpected error: {e:?}. Expected IoError caused by timeout")
            ),
        }
    }

    /// Scenario: the parquet exporter holds buffered records until a periodic flush.
    /// Guarantees: the flush interval makes the buffered data available without requiring shutdown.
    #[test]
    fn test_can_flush_on_interval() {
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: Some(WriterOptions {
                target_rows_per_file: None,
                flush_when_older_than: Some(Duration::from_millis(200)),
            }),
        })
        .with_dummy_metrics();

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let node_id = test_node(test_runtime.config().name.clone());
        let mut exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            node_id.clone(),
            node_config,
            test_runtime.config(),
        );

        let rt = setup_test_runtime();
        let control_sender = exporter.control_sender();
        let (pdata_tx, pdata_rx) =
            create_not_send_channel::<OtapPdata>(test_runtime.config().control_channel.capacity);
        let pdata_tx = Sender::Local(LocalSender::mpsc(pdata_tx));
        let pdata_rx = Receiver::Local(LocalReceiver::mpsc(pdata_rx));

        let (runtime_ctrl_msg_tx, runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
        let (pipeline_completion_msg_tx, _pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel::<OtapPdata>(10);
        exporter
            .set_pdata_receiver(node_id.clone(), pdata_rx)
            .expect("Failed to set PData Receiver");

        async fn start_exporter(
            exporter: ExporterWrapper<OtapPdata>,
            runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<OtapPdata>,
            pipeline_completion_msg_tx: PipelineCompletionMsgSender<OtapPdata>,
        ) -> Result<(), Error> {
            let (_metrics_rx, metrics_reporter) =
                otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(1);
            exporter
                .start(
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                    Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                )
                .await
                .map(|_| ())
        }

        async fn run_test(
            base_dir: &str,
            pdata_tx: Sender<OtapPdata>,
            ctrl_tx: Sender<NodeControlMsg<OtapPdata>>,
            mut ctrl_rx: RuntimeCtrlMsgReceiver<OtapPdata>,
        ) -> Result<(), Error> {
            // try to receive the first timer start message
            let msg = tokio::select! {
                _ = Delay::new(Duration::from_secs(10)) => return Err(Error::InternalError {
                    message: "Timed out waiting for timer start signal".into(),
                }),
                msg = ctrl_rx.recv() => msg?
            };
            if let RuntimeControlMsg::StartTimer {
                node_id: _,
                duration,
            } = msg
            {
                assert_eq!(duration, Duration::from_secs(1));
            } else {
                return Err(Error::InternalError {
                    message: "wrong runtime-control message received. Expected StartTimer".into(),
                });
            }

            // have the parquet writer queue a batch to be written
            let num_rows = 5;

            let mut consumer = Consumer::default();
            let otap_batch = consumer
                .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                    SimpleDataGenOptions {
                        num_rows,
                        ..Default::default()
                    },
                ))
                .unwrap();
            let otap_batch = OtapArrowRecords::Logs(from_record_messages(otap_batch).unwrap());
            pdata_tx
                .send(OtapPdata::new_default(otap_batch.into()))
                .await
                .unwrap();

            // wait some time but not as long as the old age threshold, then send a timer tick
            _ = sleep(Duration::from_millis(50)).await;
            ctrl_tx.send(NodeControlMsg::TimerTick {}).await.unwrap();

            // wait a little bit, then ensure we haven't flushed anything
            _ = sleep(Duration::from_millis(200)).await;
            let any_table = tokio::fs::read_dir(base_dir.to_string())
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap();
            assert!(any_table.is_none());

            // by now we've waited longer than the old age threshold, so if we send the timer tick
            // now, the files should flush
            ctrl_tx.send(NodeControlMsg::TimerTick {}).await.unwrap();

            for payload_type in &[
                ArrowPayloadType::Logs,
                ArrowPayloadType::LogAttrs,
                ArrowPayloadType::ScopeAttrs,
                ArrowPayloadType::ResourceAttrs,
            ] {
                try_wait_table_exists(base_dir, *payload_type, Duration::from_secs(5))
                    .await
                    .unwrap();
                assert_parquet_file_has_rows(base_dir, *payload_type, num_rows).await
            }

            ctrl_tx
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now().add(Duration::from_millis(10)),
                    reason: "shutting down".into(),
                })
                .await
                .unwrap();

            Ok(())
        }

        let (exporter_result, test_run_result) = rt.block_on(async move {
            tokio::join!(
                start_exporter(exporter, runtime_ctrl_msg_tx, pipeline_completion_msg_tx),
                run_test(
                    base_dir.as_str(),
                    pdata_tx,
                    control_sender,
                    runtime_ctrl_msg_rx
                )
            )
        });

        // these shouldn't be Err, so unwrap to check
        test_run_result.unwrap();
        exporter_result.unwrap();
    }

    #[test]
    fn test_traces() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let num_rows = 100;

        let mut consumer = Consumer::default();
        let otap_batch = consumer
            .consume_bar(&mut fixtures::create_simple_trace_arrow_record_batches(
                SimpleDataGenOptions {
                    num_rows,
                    traces_options: Some(Default::default()),
                    ..Default::default()
                },
            ))
            .unwrap();
        let otap_batch = OtapArrowRecords::Traces(from_record_messages(otap_batch).unwrap());
        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    ctx.send_pdata(OtapPdata::new_default(otap_batch.into()))
                        .await
                        .expect("Failed to send  logs message");

                    ctx.send_shutdown(Instant::now().add(Duration::from_secs(5)), "test completed")
                        .await
                        .unwrap();
                })
            })
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();

                    // simply ensure there is a parquet file for each type we should have
                    // written and that it has the expected number of rows
                    for payload_type in [
                        ArrowPayloadType::Spans,
                        ArrowPayloadType::SpanAttrs,
                        ArrowPayloadType::ResourceAttrs,
                        ArrowPayloadType::ScopeAttrs,
                        ArrowPayloadType::SpanEvents,
                        ArrowPayloadType::SpanEventAttrs,
                        ArrowPayloadType::SpanLinks,
                        ArrowPayloadType::SpanLinkAttrs,
                    ] {
                        assert_parquet_file_has_rows(&base_dir, payload_type, num_rows).await;
                    }
                })
            });
    }

    #[test]
    fn test_metrics() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let num_rows = 100;
        let mut consumer = Consumer::default();
        let otap_batch = consumer
            .consume_bar(&mut fixtures::create_simple_metrics_arrow_record_batches(
                SimpleDataGenOptions {
                    num_rows,
                    metrics_options: Some(Default::default()),
                    ..Default::default()
                },
            ))
            .unwrap();
        let otap_batch = OtapArrowRecords::Metrics(from_record_messages(otap_batch).unwrap());
        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    ctx.send_pdata(OtapPdata::new_default(otap_batch.into()))
                        .await
                        .expect("Failed to send  logs message");

                    ctx.send_shutdown(Instant::now().add(Duration::from_secs(5)), "test completed")
                        .await
                        .unwrap();
                })
            })
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();

                    // simply ensure there is a parquet file for each type we should have
                    // written and that it has the expected number of rows
                    for payload_type in [
                        ArrowPayloadType::UnivariateMetrics,
                        ArrowPayloadType::ResourceAttrs,
                        ArrowPayloadType::ScopeAttrs,
                        ArrowPayloadType::SummaryDataPoints,
                        ArrowPayloadType::SummaryDpAttrs,
                        ArrowPayloadType::NumberDataPoints,
                        ArrowPayloadType::NumberDpAttrs,
                        ArrowPayloadType::NumberDpExemplars,
                        ArrowPayloadType::NumberDpExemplarAttrs,
                        ArrowPayloadType::HistogramDataPoints,
                        ArrowPayloadType::HistogramDpAttrs,
                        ArrowPayloadType::HistogramDpExemplars,
                        ArrowPayloadType::HistogramDpExemplarAttrs,
                        ArrowPayloadType::ExpHistogramDataPoints,
                        ArrowPayloadType::ExpHistogramDpAttrs,
                        ArrowPayloadType::ExpHistogramDpExemplars,
                        ArrowPayloadType::ExpHistogramDpExemplarAttrs,
                    ] {
                        assert_parquet_file_has_rows(&base_dir, payload_type, num_rows).await;
                    }
                })
            });
    }

    /// Scenario: The factory builds an exporter whose storage needs no bearer token capability.
    /// Guarantees: File-backed pipelines start without any capability binding declared on the node.
    #[test]
    fn factory_creates_file_storage_exporter_without_a_bound_capability() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_engine::testing::test_node;
        use serde_json::json;

        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();

        let metrics_system = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
        let controller_ctx = ControllerContext::new(metrics_system.registry());
        let pipeline_ctx = controller_ctx
            .pipeline_context_with("grp".into(), "pipe".into(), 0, 1, 0)
            .with_node_context(
                "parquet_exporter".into(),
                PARQUET_EXPORTER_URN.into(),
                otel_arrow_dfe_config::node::NodeKind::Exporter,
                std::collections::HashMap::new(),
            );

        let mut node_config = NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN);
        node_config.config = json!({ "storage": { "file": { "base_uri": base_dir } } });

        let created = (PARQUET_EXPORTER.create)(
            pipeline_ctx,
            test_node("parquet_exporter"),
            Arc::new(node_config),
            &ExporterConfig::new("parquet_exporter"),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        );

        assert!(
            created.is_ok(),
            "file storage must not require a capability binding"
        );
    }

    /// Scenario: The factory is given a config it cannot deserialize.
    /// Guarantees: The node fails at wiring time rather than starting with an unusable storage config.
    #[test]
    fn factory_rejects_an_invalid_storage_config() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_engine::testing::test_node;
        use serde_json::json;

        let metrics_system = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
        let controller_ctx = ControllerContext::new(metrics_system.registry());
        let pipeline_ctx = controller_ctx
            .pipeline_context_with("grp".into(), "pipe".into(), 0, 1, 0)
            .with_node_context(
                "parquet_exporter".into(),
                PARQUET_EXPORTER_URN.into(),
                otel_arrow_dfe_config::node::NodeKind::Exporter,
                std::collections::HashMap::new(),
            );

        let mut node_config = NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN);
        node_config.config = json!({ "storage": { "file": { "unexpected_key": "x" } } });

        let created = (PARQUET_EXPORTER.create)(
            pipeline_ctx,
            test_node("parquet_exporter"),
            Arc::new(node_config),
            &ExporterConfig::new("parquet_exporter"),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        );

        assert!(created.is_err(), "invalid storage config must be rejected");
    }

    /// Scenario: The factory builds an Azure-backed exporter with no capability bound to the node.
    /// Guarantees: Wiring fails up front instead of starting an exporter that cannot authenticate.
    #[test]
    #[cfg(feature = "azure")]
    fn factory_rejects_azure_storage_without_a_bound_capability() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_engine::testing::test_node;
        use serde_json::json;

        let metrics_system = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
        let controller_ctx = ControllerContext::new(metrics_system.registry());
        let pipeline_ctx = controller_ctx
            .pipeline_context_with("grp".into(), "pipe".into(), 0, 1, 0)
            .with_node_context(
                "parquet_exporter".into(),
                PARQUET_EXPORTER_URN.into(),
                otel_arrow_dfe_config::node::NodeKind::Exporter,
                std::collections::HashMap::new(),
            );

        let mut node_config = NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN);
        node_config.config = json!({
            "storage": {
                "azure": {
                    "base_uri": "https://mystorageaccount.blob.core.windows.net/container"
                }
            }
        });

        let created = (PARQUET_EXPORTER.create)(
            pipeline_ctx,
            test_node("parquet_exporter"),
            Arc::new(node_config),
            &ExporterConfig::new("parquet_exporter"),
            &otel_arrow_dfe_engine::capability::registry::Capabilities::empty(),
        );

        assert!(
            created.is_err(),
            "azure storage must require a bound bearer_token_provider"
        );
    }

    /// Scenario: The Parquet exporter successfully writes a PData message.
    /// Guarantees: The shared terminal export metric set is reported.
    #[test]
    fn test_collect_telemetry_reports_metrics() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_engine::testing::test_node;
        use serde_json::json;

        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();

        // Telemetry system: registry + reporter + background collector
        let metrics_system = otel_arrow_dfe_telemetry::InternalTelemetrySystem::default();
        let telemetry_registry = metrics_system.registry();
        let reporter = metrics_system.reporter();

        // Build exporter with metrics via from_config
        let controller_ctx = ControllerContext::new(telemetry_registry.clone());
        let pipeline_ctx = controller_ctx
            .pipeline_context_with("grp".into(), "pipe".into(), 0, 1, 0)
            .with_node_context(
                "parquet_exporter".into(),
                PARQUET_EXPORTER_URN.into(),
                otel_arrow_dfe_config::node::NodeKind::Exporter,
                std::collections::HashMap::new(),
            );

        let exporter_impl = ParquetExporter::from_config(
            pipeline_ctx,
            &json!({ "storage": { "file": { "base_uri": base_dir } } }),
        )
        .unwrap();

        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let mut exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter_impl,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let rt = setup_test_runtime();
        let control_sender = exporter.control_sender();

        // pdata channel
        let (pdata_tx_ch, pdata_rx_ch) = create_not_send_channel::<OtapPdata>(1);
        let pdata_tx = Sender::Local(LocalSender::mpsc(pdata_tx_ch));
        let pdata_rx = Receiver::Local(LocalReceiver::mpsc(pdata_rx_ch));
        exporter
            .set_pdata_receiver(test_node("exp"), pdata_rx)
            .expect("Failed to set PData Receiver");

        // Keep pipeline ctrl receiver alive
        let (runtime_ctrl_msg_tx, _runtime_ctrl_msg_rx) = runtime_ctrl_msg_channel(10);
        let (pipeline_completion_msg_tx, _pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel::<OtapPdata>(10);

        async fn start_exporter(
            exporter: ExporterWrapper<OtapPdata>,
            runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<OtapPdata>,
            pipeline_completion_msg_tx: PipelineCompletionMsgSender<OtapPdata>,
            metrics_reporter: otel_arrow_dfe_telemetry::reporter::MetricsReporter,
        ) -> Result<(), Error> {
            exporter
                .start(
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    metrics_reporter,
                    Interests::empty(),
                    otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
                )
                .await
                .map(|_| ())
        }

        async fn drive_test(
            control_sender: Sender<NodeControlMsg<OtapPdata>>,
            pdata_tx: Sender<OtapPdata>,
            reporter: otel_arrow_dfe_telemetry::reporter::MetricsReporter,
        ) {
            // Send minimal pdata to increment export outcome metrics.
            let logs = Consumer::default()
                .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                    SimpleDataGenOptions {
                        num_rows: 1,
                        ..Default::default()
                    },
                ))
                .unwrap();
            let otap_batch = OtapArrowRecords::Logs(from_record_messages(logs).unwrap()).into();
            pdata_tx
                .send(OtapPdata::new_default(otap_batch))
                .await
                .unwrap();

            // Allow exporter loop to process pdata before collecting telemetry
            // Control messages are prioritized over pdata; without this short delay, the
            // CollectTelemetry message could be handled first and report zeros.
            sleep(Duration::from_millis(50)).await;

            // Trigger telemetry collection
            control_sender
                .send(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter.clone(),
                })
                .await
                .unwrap();

            // Give collector a little time to process
            sleep(Duration::from_millis(50)).await;

            // Then shutdown
            let _ = control_sender
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now(),
                    reason: "done".into(),
                })
                .await;
        }

        // Run everything on the local task set, including the metrics collector
        let _ = rt.block_on(async move {
            // Start collector in background
            let collector = metrics_system.collector();
            let _handle = tokio::task::spawn_local(collector.run_collection_loop());

            tokio::join!(
                start_exporter(
                    exporter,
                    runtime_ctrl_msg_tx,
                    pipeline_completion_msg_tx,
                    reporter.clone(),
                ),
                drive_test(control_sender, pdata_tx, reporter.clone()),
            )
        });

        let mut saw_exports = false;
        telemetry_registry.visit_current_metrics(|desc, _attrs, iter| {
            let has_positive_value = iter.into_iter().any(|(_, value)| value.to_f64() > 0.0);
            if desc.name == "exporter.parquet.rows" && has_positive_value {
                saw_exports = true;
            }
        });
        assert!(
            saw_exports,
            "expected exporter.parquet.rows metrics to be reported"
        );
    }

    #[test]
    fn test_handles_null_ids() {
        let test_runtime = TestRuntime::<OtapPdata>::new();
        let temp_dir = tempfile::tempdir().unwrap();
        let base_dir: String = temp_dir.path().to_str().unwrap().into();
        let exporter = ParquetExporter::new(config::Config {
            storage: object_store::StorageType::File {
                base_uri: base_dir.clone(),
            },
            retry: None,
            partitioning_strategies: None,
            writer_options: None,
        })
        .with_dummy_metrics();
        let node_config = Arc::new(NodeUserConfig::new_exporter_config(PARQUET_EXPORTER_URN));
        let exporter = ExporterWrapper::<OtapPdata>::local::<ParquetExporter>(
            exporter,
            test_node(test_runtime.config().name.clone()),
            node_config,
            test_runtime.config(),
        );

        let num_rows = 100;
        let mut consumer = Consumer::default();
        let otap_batch = consumer
            .consume_bar(&mut fixtures::create_simple_logs_arrow_record_batches(
                SimpleDataGenOptions {
                    num_rows,
                    with_main_record_attrs: false,
                    with_resource_attrs: false,
                    with_scope_attrs: false,
                    ..Default::default()
                },
            ))
            .unwrap();
        let mut otap_batch = OtapArrowRecords::Logs(from_record_messages(otap_batch).unwrap());
        // replace the logs ID column with nulls
        let logs = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        let (schema, mut columns, _) = logs.clone().into_parts();
        columns[schema.index_of(consts::ID).unwrap()] = Arc::new(UInt16Array::new_null(num_rows));
        otap_batch
            .set(
                ArrowPayloadType::Logs,
                RecordBatch::try_new(schema, columns).unwrap(),
            )
            .unwrap();

        test_runtime
            .set_exporter(exporter)
            .run_test(move |ctx| {
                Box::pin(async move {
                    ctx.send_pdata(OtapPdata::new_default(otap_batch.into()))
                        .await
                        .unwrap();
                    ctx.send_shutdown(Instant::now().add(Duration::from_secs(5)), "test complete")
                        .await
                        .unwrap();
                })
            })
            .run_validation(move |_ctx, exporter_result| {
                Box::pin(async move {
                    exporter_result.unwrap();
                    assert_parquet_file_has_rows(&base_dir, ArrowPayloadType::Logs, num_rows).await;
                })
            });
    }

    /// Scenario: record_io_metrics maps every WriteStats field to the correct
    /// dimensioned metric bucket.
    /// Guarantees: Each non-zero stat increments exactly the right FileOperation
    /// or row counter.
    #[test]
    fn record_io_metrics_maps_all_write_stats_fields() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;

        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline = controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut io = metrics::ParquetExporterMetrics::register(&pipeline);

        let stats = writer::WriteStats {
            files_created: 2,
            files_closed: 1,
            rows_written: 100,
            flush_scheduled_max_rows: 3,
            flush_scheduled_max_age: 4,
            flush_attempts: 5,
            flush_successes: 4,
            flush_failures: 1,
        };

        record_io_metrics(&mut io, stats);

        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::Created,
                })
                .operations
                .get(),
            2
        );
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::Closed,
                })
                .operations
                .get(),
            1
        );
        assert_eq!(io.rows.written.get(), 100);
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::FlushScheduledMaxRows,
                })
                .operations
                .get(),
            3
        );
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::FlushScheduledMaxAge,
                })
                .operations
                .get(),
            4
        );
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::FlushAttempts,
                })
                .operations
                .get(),
            5
        );
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::FlushSuccesses,
                })
                .operations
                .get(),
            4
        );
        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::FlushFailures,
                })
                .operations
                .get(),
            1
        );
    }

    /// Scenario: record_io_metrics skips zero-valued stats.
    /// Guarantees: When all stats are zero, no metric counters are touched.
    #[test]
    fn record_io_metrics_skips_zero_stats() {
        use otel_arrow_dfe_engine::context::ControllerContext;
        use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;

        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline = controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);

        let mut io = metrics::ParquetExporterMetrics::register(&pipeline);

        let stats = writer::WriteStats::default();
        record_io_metrics(&mut io, stats);

        assert_eq!(
            io.files
                .get(metrics::ParquetExporterFileAttributes {
                    operation: metrics::FileOperation::Created,
                })
                .operations
                .get(),
            0
        );
        assert_eq!(io.rows.written.get(), 0);
    }
}
