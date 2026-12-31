// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metrics for the Console Exporter node.

use super::ConsoleOutputFormat;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::PipelineContext;
#[cfg(test)]
use otel_arrow_dfe_otap::metrics::ErrorWithOutcome;
use otel_arrow_dfe_otap::metrics::ExporterMetrics;
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;
#[cfg(test)]
use otel_arrow_dfe_telemetry::common_attributes::Outcome;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

/// Actionable category for a failed console export operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub(super) enum ConsoleExportErrorType {
    /// An OTLP byte payload could not be exposed as a signal view.
    OtlpViewCreation,
    /// An OTAP Arrow payload could not be exposed as a signal view.
    OtapViewCreation,
    /// The exporter received a signal that it cannot render.
    UnsupportedSignal,
    /// The selected output formatter could not encode the payload.
    Formatting,
    /// The rendered output could not be written to stdout.
    Write,
}

impl From<ConsoleExportErrorType> for ErrorType {
    fn from(error_type: ConsoleExportErrorType) -> Self {
        match error_type {
            ConsoleExportErrorType::OtlpViewCreation | ConsoleExportErrorType::OtapViewCreation => {
                Self::Decoding
            }
            ConsoleExportErrorType::UnsupportedSignal => Self::Configuration,
            ConsoleExportErrorType::Formatting => Self::Encoding,
            ConsoleExportErrorType::Write => Self::Io,
        }
    }
}

/// Fixed output-format context for console exporter failure metrics.
#[attribute_set(item, registration)]
#[derive(Debug, Clone, Copy)]
struct ConsoleFormatAttributes {
    format: ConsoleOutputFormat,
}

/// Signal and error dimensions for failed console export operations.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct ConsoleFailureAttributes {
    signal: SignalType,
    #[attribute_key = "error.type"]
    error_type: ConsoleExportErrorType,
}

/// Failed console exports grouped by signal and actionable error type.
#[metric_set(
    name = "exporter.console.failures",
    registration_attributes = ConsoleFormatAttributes,
    measurement_attributes = ConsoleFailureAttributes
)]
#[derive(Debug, Default, Clone)]
struct ConsoleExporterFailureMetrics {
    /// Number of PData messages that failed for the classified reason.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

/// Metric sets emitted directly by a console exporter.
pub(super) struct ConsoleExporterMetrics {
    pub(super) boundary: ExporterMetrics,
    failure_metrics: MeasurementMetricSet<ConsoleExporterFailureMetrics>,
}

impl ConsoleExporterMetrics {
    /// Registers console exporter metrics with the selected output format.
    pub(super) fn register(pipeline_ctx: &PipelineContext, format: ConsoleOutputFormat) -> Self {
        Self {
            boundary: ExporterMetrics::register(pipeline_ctx),
            failure_metrics: ConsoleExporterFailureMetrics::register(
                pipeline_ctx,
                &ConsoleFormatAttributes { format },
            ),
        }
    }

    /// Reports shared boundary and console-specific metric sets.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.boundary
            .report(reporter)
            .and_then(|()| reporter.report_measurement(&mut self.failure_metrics))
    }

    /// Takes terminal snapshots of every touched metric bucket.
    #[must_use]
    pub(super) fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = self.boundary.terminal_snapshots();
        snapshots.extend(self.failure_metrics.terminal_snapshots());
        snapshots
    }

    /// Records one bounded console-specific export error category.
    #[inline]
    pub(super) fn record_error(&mut self, signal: SignalType, error_type: ConsoleExportErrorType) {
        self.failure_metrics
            .with(ConsoleFailureAttributes { signal, error_type })
            .messages
            .inc();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;

    fn new_test_metrics(format: ConsoleOutputFormat) -> ConsoleExporterMetrics {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        ConsoleExporterMetrics::register(&pipeline_ctx, format)
    }

    fn new_test_metrics_with_registry(
        format: ConsoleOutputFormat,
    ) -> (TelemetryRegistryHandle, ConsoleExporterMetrics) {
        let (pipeline_ctx, registry) =
            test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        (
            registry,
            ConsoleExporterMetrics::register(&pipeline_ctx, format),
        )
    }

    fn attempted_messages(snapshots: &[MetricSetSnapshot], signal: &str, outcome: Outcome) -> u64 {
        let outcome = match outcome {
            Outcome::Success => "success",
            Outcome::Failure => "failure",
            Outcome::Refused => "refused",
        };
        let snapshot = snapshots
            .iter()
            .find(|snapshot| {
                snapshot.descriptor().name == "exporter.attempted"
                    && snapshot.measurement_attribute_value("signal") == Some(signal)
                    && snapshot.measurement_attribute_value("outcome") == Some(outcome)
            })
            .expect("exporter attempt snapshot");
        let messages = snapshot
            .descriptor()
            .metrics
            .iter()
            .position(|metric| metric.name == "messages")
            .expect("messages metric");
        snapshot.get_metrics()[messages].to_u64_lossy()
    }

    /// Scenario: Console exports succeed and fail for different telemetry signals.
    /// Guarantees: Outcome counts and durations stay paired while failure types use isolated buckets.
    #[tokio::test]
    async fn export_outcomes_and_failures_are_bucketed_consistently() {
        let mut metrics = new_test_metrics(ConsoleOutputFormat::RecordJson);
        let completed = metrics
            .boundary
            .attempt(SignalType::Logs)
            .run(async |attempt| {
                attempt.set_item_count_with(|| 0);
                Ok::<(), ErrorWithOutcome<ConsoleExportErrorType>>(())
            })
            .await;
        metrics.boundary.record(completed).expect("export succeeds");
        let completed = metrics
            .boundary
            .attempt(SignalType::Logs)
            .run(async |attempt| {
                attempt.set_item_count_with(|| 0);
                Ok::<(), ErrorWithOutcome<ConsoleExportErrorType>>(())
            })
            .await;
        metrics.boundary.record(completed).expect("export succeeds");
        let completed = metrics
            .boundary
            .attempt(SignalType::Logs)
            .run(async |attempt| {
                attempt.set_item_count_with(|| 0);
                Err::<(), _>(attempt.error(
                    ConsoleExportErrorType::OtlpViewCreation.into(),
                    ConsoleExportErrorType::OtlpViewCreation,
                ))
            })
            .await;
        let result = metrics.boundary.record(completed);
        assert_eq!(result, Err(ConsoleExportErrorType::OtlpViewCreation));
        metrics.record_error(SignalType::Logs, ConsoleExportErrorType::OtlpViewCreation);
        let completed = metrics
            .boundary
            .attempt(SignalType::Metrics)
            .run(async |attempt| {
                attempt.set_item_count_with(|| 0);
                Err::<(), _>(attempt.error(
                    ConsoleExportErrorType::UnsupportedSignal.into(),
                    ConsoleExportErrorType::UnsupportedSignal,
                ))
            })
            .await;
        let result = metrics.boundary.record(completed);
        assert_eq!(result, Err(ConsoleExportErrorType::UnsupportedSignal));
        metrics.record_error(
            SignalType::Metrics,
            ConsoleExportErrorType::UnsupportedSignal,
        );

        let snapshots = metrics.boundary.terminal_snapshots();
        assert_eq!(attempted_messages(&snapshots, "logs", Outcome::Success), 2);
        assert_eq!(attempted_messages(&snapshots, "logs", Outcome::Failure), 1);
        assert_eq!(
            metrics
                .failure_metrics
                .get(ConsoleFailureAttributes {
                    signal: SignalType::Logs,
                    error_type: ConsoleExportErrorType::OtlpViewCreation,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .failure_metrics
                .get(ConsoleFailureAttributes {
                    signal: SignalType::Metrics,
                    error_type: ConsoleExportErrorType::UnsupportedSignal,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .failure_metrics
                .get(ConsoleFailureAttributes {
                    signal: SignalType::Logs,
                    error_type: ConsoleExportErrorType::Write,
                })
                .messages
                .get(),
            0
        );
    }

    /// Scenario: A failed console export is handed off during terminal shutdown twice.
    /// Guarantees: Outcome and diagnostic buckets have stable attributes, emit once, and drain.
    #[tokio::test]
    async fn terminal_snapshots_emit_touched_buckets_once() {
        let (registry, mut metrics) = new_test_metrics_with_registry(ConsoleOutputFormat::Pretty);
        let completed = metrics
            .boundary
            .attempt(SignalType::Traces)
            .run(async |attempt| {
                attempt.set_item_count_with(|| 0);
                Err::<(), _>(attempt.error(
                    ConsoleExportErrorType::UnsupportedSignal.into(),
                    ConsoleExportErrorType::UnsupportedSignal,
                ))
            })
            .await;
        let result = metrics.boundary.record(completed);
        metrics.record_error(
            SignalType::Traces,
            ConsoleExportErrorType::UnsupportedSignal,
        );
        assert!(result.is_err());

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.attempted"
                && snapshot.measurement_attribute_value("signal") == Some("traces")
                && snapshot.measurement_attribute_value("outcome") == Some("failure")
        }));
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.console.failures"
                && snapshot.measurement_attribute_value("signal") == Some("traces")
                && snapshot.measurement_attribute_value("error.type") == Some("unsupported_signal")
        }));

        for snapshot in &snapshots {
            registry.accumulate_metric_set_snapshot(
                snapshot.key(),
                snapshot.bucket(),
                snapshot.get_metrics(),
            );
        }
        let export_batch = registry.drain_metric_export_batch();
        let failure_export = export_batch
            .metric_sets
            .iter()
            .find(|metric_set| metric_set.descriptor.name == "exporter.console.failures")
            .expect("console failure metric set");
        assert_eq!(
            failure_export.item_attributes,
            [
                ("format".to_owned(), "pretty".to_owned()),
                ("signal".to_owned(), "traces".to_owned()),
                ("error.type".to_owned(), "unsupported_signal".to_owned()),
            ]
        );
        assert!(metrics.terminal_snapshots().is_empty());
    }
}
