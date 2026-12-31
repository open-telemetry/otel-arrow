// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded-cardinality terminal metrics for the OTAP exporter.

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_otap::metrics::{CompletedExporterAttempt, ExporterAttempt, ExporterMetrics};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::StatusCode;
use otel_arrow_dfe_telemetry::common_attributes::ErrorType;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};
use tonic::{Code, Status};

/// Actionable category for a failed OTAP export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub(super) enum OtapExporterErrorType {
    /// The incoming PData payload could not be converted to OTAP Arrow records.
    PayloadConversion,
    /// OTAP Arrow records could not be encoded into outbound batch records.
    Encoding,
    /// Authentication credentials were rejected by the destination.
    Authentication,
    /// The destination denied the authenticated principal.
    Authorization,
    /// The stream or batch exceeded its deadline or was cancelled.
    Timeout,
    /// The destination refused the batch because capacity was exhausted.
    Throttled,
    /// The destination or stream operation was temporarily unavailable.
    Unavailable,
    /// The destination permanently rejected the batch.
    Rejected,
    /// The destination reported an internal failure or data loss.
    ServerError,
    /// The streaming transport ended without a more specific status.
    Transport,
    /// An internal stream-coordination channel failed.
    Internal,
    /// The export was abandoned during exporter shutdown.
    Shutdown,
    /// The failure did not fit another bounded category.
    Other,
}

impl OtapExporterErrorType {
    /// Classifies a terminal gRPC status by the operator action it suggests.
    #[must_use]
    pub(super) fn from_grpc_status(status: &Status) -> Self {
        match status.code() {
            Code::Unauthenticated => Self::Authentication,
            Code::PermissionDenied => Self::Authorization,
            Code::Cancelled | Code::DeadlineExceeded => Self::Timeout,
            Code::ResourceExhausted => Self::Throttled,
            Code::Aborted | Code::OutOfRange | Code::Unavailable => Self::Unavailable,
            Code::InvalidArgument
            | Code::NotFound
            | Code::AlreadyExists
            | Code::FailedPrecondition
            | Code::Unimplemented => Self::Rejected,
            Code::Internal | Code::DataLoss => Self::ServerError,
            Code::Unknown => Self::Transport,
            Code::Ok => Self::Other,
        }
    }

    /// Classifies a non-OK OTAP batch status by the operator action it suggests.
    #[must_use]
    pub(super) fn from_batch_status(status_code: i32) -> Self {
        match StatusCode::try_from(status_code) {
            Ok(StatusCode::Canceled | StatusCode::DeadlineExceeded) => Self::Timeout,
            Ok(StatusCode::PermissionDenied) => Self::Authorization,
            Ok(StatusCode::ResourceExhausted) => Self::Throttled,
            Ok(StatusCode::Aborted | StatusCode::Unavailable) => Self::Unavailable,
            Ok(StatusCode::InvalidArgument) => Self::Rejected,
            Ok(StatusCode::Internal) => Self::ServerError,
            Ok(StatusCode::Unauthenticated) => Self::Authentication,
            Ok(StatusCode::Ok) | Err(_) => Self::Other,
        }
    }

    /// Whether retrying the same export cannot succeed, so the failure is permanent.
    #[must_use]
    pub(super) const fn is_permanent(self) -> bool {
        matches!(
            self,
            Self::Rejected
                | Self::PayloadConversion
                | Self::Encoding
                | Self::Authentication
                | Self::Authorization
        )
    }

    /// Maps this node-specific category to the shared `error.type` taxonomy.
    ///
    /// Returns `None` for shutdown because the shared taxonomy does not define
    /// a shutdown category; those attempts remain unclassified failures on
    /// `exporter.attempted.*` while `exporter.otap.failures` retains `shutdown`.
    #[must_use]
    pub(super) const fn shared_error_type(self) -> Option<ErrorType> {
        match self {
            // `prepare_otap_work` decodes incoming encoded payloads into OTAP records.
            Self::PayloadConversion => Some(ErrorType::Decoding),
            Self::Encoding => Some(ErrorType::Encoding),
            Self::Authentication => Some(ErrorType::Authentication),
            Self::Authorization => Some(ErrorType::Authorization),
            Self::Timeout => Some(ErrorType::Timeout),
            Self::Throttled => Some(ErrorType::ResourceExhausted),
            Self::Unavailable => Some(ErrorType::Unavailable),
            Self::Rejected => Some(ErrorType::Rejected),
            Self::ServerError => Some(ErrorType::ServerError),
            Self::Transport => Some(ErrorType::Transport),
            Self::Internal => Some(ErrorType::Internal),
            Self::Shutdown => None,
            Self::Other => Some(ErrorType::Other),
        }
    }
}

/// Signal and error dimensions for failed OTAP exports.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct OtapFailureAttributes {
    /// Pipeline signal associated with the PData message.
    signal: SignalType,
    /// Bounded category describing the terminal export failure.
    #[attribute_key = "error.type"]
    error_type: OtapExporterErrorType,
}

/// Failed OTAP exports grouped by signal and actionable error type.
#[metric_set(
    name = "exporter.otap.failures",
    measurement_attributes = OtapFailureAttributes
)]
#[derive(Debug, Default, Clone)]
struct OtapExporterFailureMetrics {
    /// Number of PData messages that failed for the classified error type.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

/// Terminal outcome and failure metrics emitted by an OTAP exporter.
pub(super) struct OtapExporterMetrics {
    pub(super) boundary: ExporterMetrics,
    failures: MeasurementMetricSet<OtapExporterFailureMetrics>,
}

impl OtapExporterMetrics {
    /// Registers all OTAP exporter terminal metric sets.
    #[must_use]
    pub(super) fn register(pipeline_ctx: &PipelineContext) -> Self {
        Self {
            boundary: ExporterMetrics::register(pipeline_ctx),
            failures: OtapExporterFailureMetrics::register(pipeline_ctx),
        }
    }

    /// Completes an attempt with its shared `error.type` and derived outcome.
    pub(super) fn complete_error_attempt(
        attempt: ExporterAttempt,
        error_type: OtapExporterErrorType,
    ) -> CompletedExporterAttempt<(), OtapExporterErrorType> {
        let err = match error_type.shared_error_type() {
            Some(shared) => attempt.error(shared, error_type),
            None => attempt.failed(error_type),
        };
        attempt.complete(Err(err))
    }

    /// Records a pre-completed failed/refused attempt and its diagnostic category.
    pub(super) fn record_completed_failure(
        &mut self,
        signal: SignalType,
        completed: CompletedExporterAttempt<(), OtapExporterErrorType>,
        error_type: OtapExporterErrorType,
    ) {
        _ = self.boundary.record(completed);
        self.record_failure(signal, error_type);
    }

    /// Completes and records a failed/refused attempt and its diagnostic category.
    pub(super) fn record_failed_attempt(
        &mut self,
        signal: SignalType,
        attempt: ExporterAttempt,
        error_type: OtapExporterErrorType,
    ) {
        let completed = Self::complete_error_attempt(attempt, error_type);
        self.record_completed_failure(signal, completed, error_type);
    }

    /// Records one failed terminal export diagnostic category.
    pub(super) fn record_failure(&mut self, signal: SignalType, error_type: OtapExporterErrorType) {
        self.failures
            .with(OtapFailureAttributes { signal, error_type })
            .messages
            .inc();
    }

    /// Reports all touched OTAP exporter terminal metric buckets.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.boundary
            .report(reporter)
            .and_then(|()| reporter.report_measurement(&mut self.failures))
    }

    /// Takes terminal snapshots of all touched terminal metric buckets.
    #[must_use]
    pub(super) fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = self.boundary.terminal_snapshots();
        snapshots.extend(self.failures.terminal_snapshots());
        snapshots
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_config::policy::DistributionTier;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::testing::{
        test_pipeline_ctx_with_interests,
        test_pipeline_ctx_with_interests_and_duration_distribution,
    };
    use otel_arrow_dfe_telemetry::descriptor::Instrument;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;

    fn metric_snapshot<'a>(
        snapshots: &'a [MetricSetSnapshot],
        set_name: &str,
        metric_name: &str,
        attributes: &[(&str, &str)],
    ) -> Option<&'a MetricSetSnapshot> {
        snapshots.iter().find(|snapshot| {
            snapshot.descriptor().name == set_name
                && attributes
                    .iter()
                    .all(|(key, value)| snapshot.measurement_attribute_value(key) == Some(*value))
                && snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .any(|metric| metric.name == metric_name)
        })
    }

    fn metric_u64(
        snapshots: &[MetricSetSnapshot],
        set_name: &str,
        metric_name: &str,
        attributes: &[(&str, &str)],
    ) -> u64 {
        let snapshot = metric_snapshot(snapshots, set_name, metric_name, attributes)
            .expect("matching metric snapshot");
        let metric = snapshot
            .descriptor()
            .metrics
            .iter()
            .position(|metric| metric.name == metric_name)
            .expect("metric exists");
        snapshot.get_metrics()[metric].to_u64_lossy()
    }

    /// Scenario: OTAP gRPC and batch statuses represent equivalent backend failures.
    /// Guarantees: Both protocols map equivalent statuses to the same actionable categories.
    #[test]
    fn grpc_and_batch_statuses_share_actionable_categories() {
        let cases = [
            (StatusCode::Canceled, OtapExporterErrorType::Timeout),
            (StatusCode::DeadlineExceeded, OtapExporterErrorType::Timeout),
            (
                StatusCode::PermissionDenied,
                OtapExporterErrorType::Authorization,
            ),
            (
                StatusCode::ResourceExhausted,
                OtapExporterErrorType::Throttled,
            ),
            (StatusCode::Aborted, OtapExporterErrorType::Unavailable),
            (StatusCode::Unavailable, OtapExporterErrorType::Unavailable),
            (StatusCode::InvalidArgument, OtapExporterErrorType::Rejected),
            (StatusCode::Internal, OtapExporterErrorType::ServerError),
            (
                StatusCode::Unauthenticated,
                OtapExporterErrorType::Authentication,
            ),
            (StatusCode::Ok, OtapExporterErrorType::Other),
        ];

        for (status, expected) in cases {
            assert_eq!(
                OtapExporterErrorType::from_batch_status(status as i32),
                expected
            );
        }
        assert_eq!(
            OtapExporterErrorType::from_grpc_status(&Status::resource_exhausted("busy")),
            OtapExporterErrorType::Throttled
        );
        assert_eq!(
            OtapExporterErrorType::from_grpc_status(&Status::out_of_range("range")),
            OtapExporterErrorType::Unavailable
        );
        assert_eq!(
            OtapExporterErrorType::from_batch_status(i32::MAX),
            OtapExporterErrorType::Other
        );
    }

    /// Scenario: a classified export failure is turned into a NACK for the pipeline.
    /// Guarantees: only failures where resending the same payload cannot succeed are permanent.
    #[test]
    fn permanent_failures_are_only_the_unretryable_ones() {
        for error_type in [
            OtapExporterErrorType::Rejected,
            OtapExporterErrorType::PayloadConversion,
            OtapExporterErrorType::Encoding,
            OtapExporterErrorType::Authentication,
            OtapExporterErrorType::Authorization,
        ] {
            assert!(
                error_type.is_permanent(),
                "{error_type:?} must be permanent"
            );
        }
        for error_type in [
            OtapExporterErrorType::Timeout,
            OtapExporterErrorType::Throttled,
            OtapExporterErrorType::Unavailable,
            OtapExporterErrorType::ServerError,
            OtapExporterErrorType::Transport,
            OtapExporterErrorType::Internal,
            OtapExporterErrorType::Shutdown,
            OtapExporterErrorType::Other,
        ] {
            assert!(
                !error_type.is_permanent(),
                "{error_type:?} must be retryable"
            );
        }
    }

    /// Scenario: a classified export failure is mapped to the shared boundary taxonomy.
    /// Guarantees: every category maps to the expected `error.type` and derived `Outcome`,
    /// and shutdown stays an unclassified failure on `exporter.attempted.*`.
    #[test]
    fn shared_error_type_mapping_matches_taxonomy_and_outcomes() {
        use otel_arrow_dfe_telemetry::common_attributes::Outcome;

        let cases = [
            (
                OtapExporterErrorType::PayloadConversion,
                Some((ErrorType::Decoding, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Encoding,
                Some((ErrorType::Encoding, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Authentication,
                Some((ErrorType::Authentication, Outcome::Refused)),
            ),
            (
                OtapExporterErrorType::Authorization,
                Some((ErrorType::Authorization, Outcome::Refused)),
            ),
            (
                OtapExporterErrorType::Timeout,
                Some((ErrorType::Timeout, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Throttled,
                Some((ErrorType::ResourceExhausted, Outcome::Refused)),
            ),
            (
                OtapExporterErrorType::Unavailable,
                Some((ErrorType::Unavailable, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Rejected,
                Some((ErrorType::Rejected, Outcome::Refused)),
            ),
            (
                OtapExporterErrorType::ServerError,
                Some((ErrorType::ServerError, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Transport,
                Some((ErrorType::Transport, Outcome::Failure)),
            ),
            (
                OtapExporterErrorType::Internal,
                Some((ErrorType::Internal, Outcome::Failure)),
            ),
            (OtapExporterErrorType::Shutdown, None),
            (
                OtapExporterErrorType::Other,
                Some((ErrorType::Other, Outcome::Failure)),
            ),
        ];

        for (error_type, expected) in cases {
            let actual = error_type
                .shared_error_type()
                .map(|shared| (shared, shared.outcome()));
            assert_eq!(actual, expected, "unexpected mapping for {error_type:?}");
        }
    }

    /// Scenario: Successful, classified failed/refused, shutdown, and other OTAP exports are recorded.
    /// Guarantees: Shared outcomes align with `error.type` (absent on success and shutdown, `_OTHER` for other)
    /// while `exporter.otap.failures` retains node-specific categories.
    #[test]
    fn failure_and_refusal_classifications_pair_with_shared_outcomes() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = OtapExporterMetrics::register(&pipeline_ctx);

        let success = metrics
            .boundary
            .attempt(SignalType::Traces)
            .complete::<(), OtapExporterErrorType>(Ok(()));
        metrics
            .boundary
            .record(success)
            .expect("success attempt records");

        for error_type in [
            OtapExporterErrorType::Encoding,
            OtapExporterErrorType::Rejected,
            OtapExporterErrorType::Shutdown,
            OtapExporterErrorType::Other,
        ] {
            let attempt = metrics.boundary.attempt(SignalType::Traces);
            metrics.record_failed_attempt(SignalType::Traces, attempt, error_type);
        }

        let snapshots = metrics.terminal_snapshots();
        let success_snapshot = metric_snapshot(
            &snapshots,
            "exporter.attempted",
            "messages",
            &[("signal", "traces"), ("outcome", "success")],
        )
        .expect("success snapshot");
        assert_eq!(
            success_snapshot.measurement_attribute_value("error.type"),
            None
        );
        assert_eq!(
            metric_u64(
                &snapshots,
                "exporter.attempted",
                "messages",
                &[("signal", "traces"), ("outcome", "success")],
            ),
            1
        );
        assert_eq!(
            metric_u64(
                &snapshots,
                "exporter.attempted",
                "messages",
                &[
                    ("signal", "traces"),
                    ("outcome", "failure"),
                    ("error.type", "encoding"),
                ],
            ),
            1
        );
        assert_eq!(
            metric_u64(
                &snapshots,
                "exporter.attempted",
                "messages",
                &[
                    ("signal", "traces"),
                    ("outcome", "refused"),
                    ("error.type", "rejected"),
                ],
            ),
            1
        );
        assert_eq!(
            metric_u64(
                &snapshots,
                "exporter.attempted",
                "messages",
                &[
                    ("signal", "traces"),
                    ("outcome", "failure"),
                    ("error.type", "_OTHER"),
                ],
            ),
            1
        );
        let shutdown_snapshot = snapshots
            .iter()
            .find(|snapshot| {
                snapshot.descriptor().name == "exporter.attempted"
                    && snapshot.measurement_attribute_value("signal") == Some("traces")
                    && snapshot.measurement_attribute_value("outcome") == Some("failure")
                    && snapshot.measurement_attribute_value("error.type").is_none()
            })
            .expect("unclassified shutdown failure snapshot");
        assert_eq!(shutdown_snapshot.get_metrics()[0].to_u64_lossy(), 1);
        for error_type in ["encoding", "rejected", "shutdown", "other"] {
            assert_eq!(
                metric_u64(
                    &snapshots,
                    "exporter.otap.failures",
                    "messages",
                    &[("signal", "traces"), ("error.type", error_type)],
                ),
                1
            );
        }
    }

    /// Scenario: OTAP exporter boundary metrics run under empty, input-only, and full-detail policies.
    /// Guarantees: Optional duration, items, and payload.size respect Interests and DistributionTier.
    #[test]
    fn boundary_policy_controls_duration_items_and_payload_size() {
        let (empty_ctx, _) = test_pipeline_ctx_with_interests(Interests::empty());
        let mut empty_metrics = OtapExporterMetrics::register(&empty_ctx);
        let mut attempt = empty_metrics.boundary.attempt(SignalType::Logs);
        attempt.set_item_count_with(|| 5);
        attempt.set_payload_size_with(|| 128);
        empty_metrics
            .boundary
            .record(attempt.complete::<(), OtapExporterErrorType>(Ok(())))
            .expect("empty-interest attempt succeeds");
        assert!(empty_metrics.terminal_snapshots().is_empty());

        for (tier, expected_instrument) in [
            (DistributionTier::Basic, Instrument::Mmsc),
            (DistributionTier::Normal, Instrument::ExponentialHistogram),
            (DistributionTier::Detailed, Instrument::ExponentialHistogram),
        ] {
            let interests = Interests::NODE_INPUT_METRICS
                | Interests::NODE_LOCAL_DURATION
                | Interests::NODE_ITEM_COUNTS
                | Interests::NODE_SIZE;
            let (ctx, _) =
                test_pipeline_ctx_with_interests_and_duration_distribution(interests, tier);
            let mut metrics = OtapExporterMetrics::register(&ctx);
            let mut attempt = metrics.boundary.attempt(SignalType::Logs);
            attempt.set_item_count_with(|| 7);
            attempt.set_payload_size_with(|| 256);
            metrics
                .boundary
                .record(attempt.complete::<(), OtapExporterErrorType>(Ok(())))
                .expect("full-interest attempt succeeds");

            let snapshots = metrics.terminal_snapshots();
            assert_eq!(
                metric_u64(
                    &snapshots,
                    "exporter.attempted",
                    "messages",
                    &[("signal", "logs"), ("outcome", "success")],
                ),
                1
            );
            assert_eq!(
                metric_u64(
                    &snapshots,
                    "exporter.attempted",
                    "items",
                    &[("signal", "logs"), ("outcome", "success")],
                ),
                7
            );
            assert_eq!(
                metric_u64(
                    &snapshots,
                    "exporter.attempted",
                    "payload.size",
                    &[("signal", "logs"), ("outcome", "success")],
                ),
                256
            );

            let duration_snapshot = metric_snapshot(
                &snapshots,
                "exporter.attempted",
                "duration",
                &[("signal", "logs"), ("outcome", "success")],
            )
            .expect("duration snapshot must be emitted");
            assert_eq!(
                duration_snapshot.descriptor().metrics[0].instrument,
                expected_instrument
            );
            let MetricValue::Distribution(dist) = &duration_snapshot.get_metrics()[0] else {
                panic!("duration metric must be a distribution");
            };
            assert_eq!(dist.count(), 1);
        }
    }
}
