// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry shared by every background provider extension.

use std::borrow::Cow;

use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes};
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, Mmsc};
#[cfg(test)]
use otel_arrow_dfe_telemetry::metrics::MetricValue;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::registry::EntityKey;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{attribute_set, metric_set};

/// Extension type registration attribute shared by auth extension metrics.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct AuthExtensionRegistrationAttributes {
    /// Registered extension type URN (for example, `urn:otel:extension:gcp_auth`).
    #[attribute_key = "extension.type"]
    pub extension_type: Cow<'static, str>,
}

/// Shared credential or token acquisition metrics partitioned by extension type and outcome.
#[metric_set(
    name = "extension.auth",
    registration_attributes = AuthExtensionRegistrationAttributes,
    measurement_attributes = OutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct AuthExtensionAcquisitionMetrics {
    /// Number of credential or token acquisitions partitioned by outcome.
    #[metric(unit = "{acquisition}")]
    pub acquisitions: Counter<u64>,
    /// Number of credentials or tokens published to consumers via the watch channel.
    #[metric(unit = "{publication}")]
    pub publishes: Counter<u64>,
    /// Acquisition duration in seconds.
    #[metric(unit = "s")]
    pub duration: Mmsc,
}

/// Registers [`AuthExtensionAcquisitionMetrics`] for an extension entity with its `extension.type`.
#[must_use]
pub fn register_auth_extension_metrics(
    ext_ctx: &ExtensionContext,
    entity_key: EntityKey,
    extension_type: &'static str,
) -> MeasurementMetricSet<AuthExtensionAcquisitionMetrics> {
    ext_ctx.register_registration_and_measurement_metric_set_for_entity::<AuthExtensionAcquisitionMetrics>(
        entity_key,
        &AuthExtensionRegistrationAttributes {
            extension_type: Cow::Borrowed(extension_type),
        },
    )
}

/// Registers [`AuthExtensionAcquisitionMetrics`] with a test registry handle and `extension.type`.
#[cfg(test)]
#[must_use]
pub fn new_test_auth_extension_metrics(
    registry: &otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle,
    extension_type: &'static str,
) -> MeasurementMetricSet<AuthExtensionAcquisitionMetrics> {
    registry.register_metric_set_with_registration_and_measurement_attributes::<AuthExtensionAcquisitionMetrics>(
        otel_arrow_dfe_telemetry::testing::EmptyAttributes(),
        &AuthExtensionRegistrationAttributes {
            extension_type: Cow::Borrowed(extension_type),
        },
    )
}

/// Exercises recording, terminal snapshots, and reporting for an extension metrics wrapper,
/// asserting that datapoints carry `extension.type` and `outcome`.
#[cfg(test)]
pub fn assert_auth_extension_metrics<M: BackgroundProviderMetrics>(
    mut metrics: M,
    registry: &otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle,
    expected_type: &str,
) {
    metrics.record_acquisition(Outcome::Success, 0.015);
    metrics.record_publish();
    metrics.record_acquisition(Outcome::Failure, 0.005);

    assert_eq!(metrics.terminal_snapshots().len(), 2);
    assert!(metrics.terminal_snapshots().is_empty());

    let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(4);
    metrics.record_acquisition(Outcome::Success, 0.01);
    metrics.record_publish();
    metrics.record_acquisition(Outcome::Failure, 0.005);
    metrics.report(&mut reporter).expect("report succeeds");

    let reported: Vec<_> = rx.try_iter().collect();
    assert_eq!(reported.len(), 2);
    assert_reported_auth_metrics(registry, reported, expected_type);
}

#[cfg(test)]
fn assert_reported_auth_metrics(
    registry: &otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle,
    reported: Vec<MetricSetSnapshot>,
    expected_type: &str,
) {
    for snapshot in reported {
        registry.accumulate_metric_set_snapshot(
            snapshot.key(),
            snapshot.bucket(),
            snapshot.get_metrics(),
        );
    }

    let mut seen = Vec::new();
    registry.visit_metrics_and_reset_with_item_attrs(
        |_desc, _scope, dp_attrs, iter| {
            let attrs = dp_attrs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<Vec<_>>();
            let values = iter
                .map(|(field, value)| (field.name.to_string(), value.clone()))
                .collect::<Vec<_>>();
            seen.push((attrs, values));
        },
        false,
    );
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().any(|(attrs, values)| {
        attrs.contains(&("extension.type".to_string(), expected_type.to_string()))
            && attrs.contains(&("outcome".to_string(), "success".to_string()))
            && values
                .iter()
                .any(|(n, v)| n == "acquisitions" && matches!(v, MetricValue::U64(c) if *c >= 1))
            && values
                .iter()
                .any(|(n, v)| n == "publishes" && matches!(v, MetricValue::U64(c) if *c >= 1))
            && values.iter().any(|(n, v)| n == "duration" && !v.is_zero())
    }));
    assert!(seen.iter().any(|(attrs, values)| {
        attrs.contains(&("extension.type".to_string(), expected_type.to_string()))
            && attrs.contains(&("outcome".to_string(), "failure".to_string()))
            && values
                .iter()
                .any(|(n, v)| n == "acquisitions" && matches!(v, MetricValue::U64(c) if *c >= 1))
            && values
                .iter()
                .any(|(n, v)| n == "publishes" && matches!(v, MetricValue::U64(0)))
            && values.iter().any(|(n, v)| n == "duration" && !v.is_zero())
    }));
}

/// The metrics operations a background provider metric set must expose.
pub trait BackgroundProviderMetrics: Send + 'static {
    /// Records an acquisition outcome with its elapsed duration in seconds.
    fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64);
    /// Records a credential or token publication to consumers.
    fn record_publish(&mut self);
    /// Flushes metric sets to the telemetry reporter.
    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError>;
    /// Takes terminal snapshots of all metric sets.
    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot>;
}

impl BackgroundProviderMetrics for MeasurementMetricSet<AuthExtensionAcquisitionMetrics> {
    fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64) {
        let metrics = self.with(OutcomeAttributes { outcome });
        metrics.acquisitions.inc();
        metrics.duration.record(duration_secs);
    }

    fn record_publish(&mut self) {
        self.with(OutcomeAttributes {
            outcome: Outcome::Success,
        })
        .publishes
        .inc();
    }

    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        reporter.report_measurement(self)
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        MeasurementMetricSet::terminal_snapshots(self)
    }
}

/// Tracks and flushes a background provider's metric set.
pub struct BackgroundProviderMetricsTracker<M: BackgroundProviderMetrics> {
    metrics: M,
}

impl<M: BackgroundProviderMetrics> std::fmt::Debug for BackgroundProviderMetricsTracker<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackgroundProviderMetricsTracker").finish()
    }
}

impl<M: BackgroundProviderMetrics> BackgroundProviderMetricsTracker<M> {
    /// Creates a new tracker wrapping a registered metric set.
    #[must_use]
    pub fn new(metrics: M) -> Self {
        Self { metrics }
    }

    /// Flushes the metric set to the telemetry reporter.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.metrics.report(reporter)
    }

    /// Returns point-in-time snapshots of the metric sets, e.g. to attach to
    /// the terminal state on shutdown.
    #[must_use]
    pub fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.metrics.terminal_snapshots()
    }

    /// Records an acquisition outcome with its elapsed duration in seconds.
    pub fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64) {
        self.metrics.record_acquisition(outcome, duration_secs);
    }

    /// Records a successful acquisition with its elapsed duration in seconds.
    pub fn record_success(&mut self, duration_secs: f64) {
        self.metrics
            .record_acquisition(Outcome::Success, duration_secs);
    }

    /// Records a failed acquisition with its elapsed duration in seconds.
    pub fn record_failure(&mut self, duration_secs: f64) {
        self.metrics
            .record_acquisition(Outcome::Failure, duration_secs);
    }

    /// Records a token publication to consumers.
    pub fn record_publish(&mut self) {
        self.metrics.record_publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;

    #[test]
    fn shared_auth_metrics_partitioned_by_outcome() {
        let registry = TelemetryRegistryHandle::new();
        let mut metrics =
            new_test_auth_extension_metrics(&registry, "urn:otel:extension:test_auth");

        metrics.record_acquisition(Outcome::Success, 0.0125);
        metrics.record_publish();
        metrics.record_acquisition(Outcome::Failure, 0.005);

        let success = metrics.get(OutcomeAttributes {
            outcome: Outcome::Success,
        });
        assert_eq!(success.acquisitions.get(), 1);
        assert_eq!(success.publishes.get(), 1);
        assert_eq!(success.duration.count, 1);
        assert_eq!(success.duration.sum, 0.0125);

        let failure = metrics.get(OutcomeAttributes {
            outcome: Outcome::Failure,
        });
        assert_eq!(failure.acquisitions.get(), 1);
        assert_eq!(failure.publishes.get(), 0);
        assert_eq!(failure.duration.count, 1);
        assert_eq!(failure.duration.sum, 0.005);

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);
    }

    #[test]
    fn tracker_lifecycle_and_snapshots() {
        let registry = TelemetryRegistryHandle::new();
        let metrics = new_test_auth_extension_metrics(&registry, "urn:otel:extension:test_auth");
        let mut tracker = BackgroundProviderMetricsTracker::new(metrics);

        tracker.record_success(0.025);
        tracker.record_publish();
        tracker.record_failure(0.01);

        let snapshots = tracker.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);

        let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(4);
        tracker.record_success(0.01);
        tracker.record_failure(0.005);
        tracker.record_publish();
        tracker.report(&mut reporter).expect("report succeeds");
        let reported: Vec<_> = rx.try_iter().collect();
        assert_eq!(reported.len(), 2);
        assert_reported_auth_metrics(&registry, reported, "urn:otel:extension:test_auth");
    }
}
