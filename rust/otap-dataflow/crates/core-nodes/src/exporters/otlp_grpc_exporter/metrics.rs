// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded-cardinality metrics for the OTLP gRPC exporter.

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_otap::http_client_auth::HttpClientAuthProvider;
use otel_arrow_dfe_otap::metrics::ExporterMetrics;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, UpDownCounter};
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};
use std::borrow::Cow;
use tonic::{Code, Status};

/// Actionable category for a failed OTLP gRPC export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub(super) enum OtlpGrpcExporterErrorType {
    /// An OTAP Arrow payload could not be encoded as OTLP protobuf.
    Encoding,
    /// The request context does not match the exporter's compiled propagation.
    Context,
    /// Authentication credentials were absent, unusable, or rejected.
    Authentication,
    /// The destination denied the authenticated principal.
    Authorization,
    /// The request was cancelled or exceeded its deadline.
    Timeout,
    /// The destination refused the request because capacity was exhausted.
    Throttled,
    /// The destination or operation was temporarily unavailable.
    Unavailable,
    /// The destination permanently rejected the request.
    Rejected,
    /// The destination reported an internal failure or data loss.
    ServerError,
    /// The gRPC transport failed without a more specific status.
    Transport,
    /// The failure did not fit another bounded category.
    Other,
}

impl OtlpGrpcExporterErrorType {
    /// Classifies a terminal gRPC status by the operator action it suggests.
    #[must_use]
    pub(super) fn from_status(status: &Status) -> Self {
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

    /// Returns whether the destination refused the attempt without an exporter failure.
    #[must_use]
    pub(super) const fn is_refusal(self) -> bool {
        matches!(
            self,
            Self::Authentication | Self::Authorization | Self::Throttled | Self::Rejected
        )
    }
}

/// Signal and error dimensions for failed OTLP gRPC exports.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct OtlpGrpcFailureAttributes {
    /// Pipeline signal associated with the PData message.
    signal: SignalType,
    /// Bounded category describing the terminal export failure.
    #[attribute_key = "error.type"]
    error_type: OtlpGrpcExporterErrorType,
}

/// Failed OTLP gRPC exports grouped by signal and actionable error type.
#[metric_set(
    name = "exporter.otlp_grpc.failures",
    measurement_attributes = OtlpGrpcFailureAttributes
)]
#[derive(Debug, Default, Clone)]
struct OtlpGrpcExporterFailureMetrics {
    /// Number of PData messages that failed for the classified error type.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
struct OtlpGrpcAuthSourceAttributes {
    source: Cow<'static, str>,
}

/// Current authentication readiness for a bound provider.
#[metric_set(
    name = "exporter.otlp_grpc.authentication",
    registration_attributes = OtlpGrpcAuthSourceAttributes,
)]
#[derive(Debug, Default, Clone)]
struct OtlpGrpcExporterAuthMetrics {
    /// Whether authenticated progress is currently possible (0=false, 1=true).
    #[metric(unit = "{1}")]
    ready: UpDownCounter<u64>,
}

/// Terminal outcome and failure metrics emitted by an OTLP gRPC exporter.
pub(super) struct OtlpGrpcExporterMetrics {
    pub(super) boundary: ExporterMetrics,
    failures: MeasurementMetricSet<OtlpGrpcExporterFailureMetrics>,
    auth: Option<MetricSet<OtlpGrpcExporterAuthMetrics>>,
}

impl OtlpGrpcExporterMetrics {
    /// Registers all OTLP gRPC exporter metric sets.
    #[must_use]
    pub(super) fn register(
        pipeline_ctx: &PipelineContext,
        auth: Option<&dyn HttpClientAuthProvider>,
    ) -> Self {
        Self {
            boundary: ExporterMetrics::register(pipeline_ctx),
            failures: OtlpGrpcExporterFailureMetrics::register(pipeline_ctx),
            auth: auth.map(|a| {
                let mut metrics = OtlpGrpcExporterAuthMetrics::register(
                    pipeline_ctx,
                    &OtlpGrpcAuthSourceAttributes { source: a.name() },
                );
                if a.is_ready() {
                    metrics.ready.inc();
                }
                metrics
            }),
        }
    }

    /// Records one failed terminal export diagnostic category.
    pub(super) fn record_failure(
        &mut self,
        signal: SignalType,
        error_type: OtlpGrpcExporterErrorType,
    ) {
        self.failures
            .with(OtlpGrpcFailureAttributes { signal, error_type })
            .messages
            .inc();
    }

    /// Records whether authenticated progress is currently possible.
    pub(super) fn record_auth_readiness(&mut self, ready: bool) {
        if let Some(auth) = self.auth.as_mut() {
            match (auth.ready.get(), ready) {
                (0, true) => auth.ready.inc(),
                (1, false) => auth.ready.dec(),
                _ => {}
            }
        }
    }

    /// Reports all touched OTLP gRPC exporter metric buckets.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.boundary.report(reporter)?;
        reporter
            .report_measurement(&mut self.failures)
            .and_then(|()| {
                if let Some(auth) = self.auth.as_mut() {
                    reporter.report(auth)
                } else {
                    Ok(())
                }
            })
    }

    /// Takes terminal snapshots after synchronizing authentication readiness.
    #[must_use]
    pub(super) fn terminal_snapshots(
        &mut self,
        auth: Option<&dyn HttpClientAuthProvider>,
    ) -> Vec<MetricSetSnapshot> {
        self.record_auth_readiness(auth.is_none_or(HttpClientAuthProvider::is_ready));
        let mut snapshots = self.boundary.terminal_snapshots();
        snapshots.extend(self.failures.terminal_snapshots());
        if let Some(auth) = self.auth.as_mut() {
            snapshots.extend(auth.terminal_snapshots());
        }
        snapshots
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::future::poll_fn;
    use otel_arrow_dfe_config::policy::DistributionTier;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::testing::{
        test_pipeline_ctx_with_interests,
        test_pipeline_ctx_with_interests_and_duration_distribution, with_test_node_scope,
    };
    use otel_arrow_dfe_otap::http_client_auth::test_support::MockHttpClientAuthProvider;
    use otel_arrow_dfe_otap::metrics::ErrorWithOutcome;

    fn new_metrics() -> OtlpGrpcExporterMetrics {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        OtlpGrpcExporterMetrics::register(&pipeline_ctx, None)
    }

    /// Scenario: an OTLP gRPC exporter with an auth provider registers every optional metric set,
    /// at each duration level.
    /// Guarantees: no two of its metric sets have a metric in common, because registering a
    /// duplicate panics.
    #[test]
    fn optional_metric_sets_are_not_duplicates() {
        for tier in [
            DistributionTier::Basic,
            DistributionTier::Normal,
            DistributionTier::Detailed,
        ] {
            let (pipeline_ctx, _) =
                test_pipeline_ctx_with_interests_and_duration_distribution(Interests::all(), tier);
            let auth = MockHttpClientAuthProvider::new(http::header::AUTHORIZATION, Vec::new());
            let metrics = with_test_node_scope(&pipeline_ctx, || {
                OtlpGrpcExporterMetrics::register(&pipeline_ctx, Some(&auth))
            });
            assert!(metrics.auth.is_some());
        }
    }

    /// Scenario: a bound auth provider becomes ready and is then invalidated
    /// before the gRPC exporter's terminal snapshot.
    /// Guarantees: terminal snapshots resample the provider and report its
    /// current readiness rather than the last value observed by the main loop.
    #[test]
    fn terminal_snapshot_resamples_authentication_readiness() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut auth = MockHttpClientAuthProvider::new(
            http::header::AUTHORIZATION,
            vec![("Bearer token".into(), None)],
        );
        let mut metrics = OtlpGrpcExporterMetrics::register(&pipeline_ctx, Some(&auth));

        futures::executor::block_on(poll_fn(|cx| {
            auth.poll_refresh(cx, &super::super::GRPC_AUTH_EVENTS)
        }));
        let snapshots = metrics.terminal_snapshots(Some(&auth));
        let auth_snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "exporter.otlp_grpc.authentication")
            .expect("bound auth must register its authentication metric set");
        assert_eq!(auth_snapshot.get_metrics()[0].to_u64_lossy(), 1);

        auth.invalidate(1);

        let snapshots = metrics.terminal_snapshots(Some(&auth));
        let auth_snapshot = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "exporter.otlp_grpc.authentication")
            .expect("bound auth must register its authentication metric set");
        assert_eq!(auth_snapshot.get_metrics()[0].to_u64_lossy(), 0);
    }

    /// Scenario: Every gRPC status is classified into a bounded actionable category.
    /// Guarantees: Status classification is exhaustive and stable for exporter failure telemetry.
    #[test]
    fn grpc_statuses_map_to_actionable_error_types() {
        let cases = [
            (
                Code::Unauthenticated,
                OtlpGrpcExporterErrorType::Authentication,
            ),
            (
                Code::PermissionDenied,
                OtlpGrpcExporterErrorType::Authorization,
            ),
            (Code::Cancelled, OtlpGrpcExporterErrorType::Timeout),
            (Code::DeadlineExceeded, OtlpGrpcExporterErrorType::Timeout),
            (
                Code::ResourceExhausted,
                OtlpGrpcExporterErrorType::Throttled,
            ),
            (Code::Aborted, OtlpGrpcExporterErrorType::Unavailable),
            (Code::OutOfRange, OtlpGrpcExporterErrorType::Unavailable),
            (Code::Unavailable, OtlpGrpcExporterErrorType::Unavailable),
            (Code::InvalidArgument, OtlpGrpcExporterErrorType::Rejected),
            (Code::NotFound, OtlpGrpcExporterErrorType::Rejected),
            (Code::AlreadyExists, OtlpGrpcExporterErrorType::Rejected),
            (
                Code::FailedPrecondition,
                OtlpGrpcExporterErrorType::Rejected,
            ),
            (Code::Unimplemented, OtlpGrpcExporterErrorType::Rejected),
            (Code::Internal, OtlpGrpcExporterErrorType::ServerError),
            (Code::DataLoss, OtlpGrpcExporterErrorType::ServerError),
            (Code::Unknown, OtlpGrpcExporterErrorType::Transport),
            (Code::Ok, OtlpGrpcExporterErrorType::Other),
        ];

        for (code, expected) in cases {
            assert_eq!(
                OtlpGrpcExporterErrorType::from_status(&Status::new(code, "test")),
                expected
            );
        }
    }

    /// Scenario: One successful and one failed OTLP gRPC export are recorded.
    /// Guarantees: The failure has one matching error bucket while success has none.
    #[test]
    fn failure_classification_is_paired_with_the_terminal_outcome() {
        let mut metrics = new_metrics();
        let completed = futures::executor::block_on(
            metrics
                .boundary
                .attempt(SignalType::Logs)
                .run(async |_| Ok::<_, ErrorWithOutcome<OtlpGrpcExporterErrorType>>(())),
        );
        metrics.boundary.record(completed).unwrap();
        let completed =
            futures::executor::block_on(metrics.boundary.attempt(SignalType::Logs).run(
                async |attempt| {
                    Err::<(), _>(attempt.failed(OtlpGrpcExporterErrorType::Unavailable))
                },
            ));
        let error_type = metrics.boundary.record(completed).unwrap_err();
        metrics.record_failure(SignalType::Logs, error_type);

        let snapshots = metrics.boundary.terminal_snapshots();
        for outcome in ["success", "failure"] {
            assert!(snapshots.iter().any(|snapshot| {
                snapshot.descriptor().name == "exporter.attempted"
                    && snapshot.measurement_attribute_value("signal") == Some("logs")
                    && snapshot.measurement_attribute_value("outcome") == Some(outcome)
                    && snapshot
                        .descriptor()
                        .metrics
                        .iter()
                        .position(|metric| metric.name == "messages")
                        .is_some_and(|index| snapshot.get_metrics()[index].to_u64_lossy() == 1)
            }));
        }
        assert_eq!(
            metrics
                .failures
                .get(OtlpGrpcFailureAttributes {
                    signal: SignalType::Logs,
                    error_type: OtlpGrpcExporterErrorType::Unavailable,
                })
                .messages
                .get(),
            1
        );
    }
}
