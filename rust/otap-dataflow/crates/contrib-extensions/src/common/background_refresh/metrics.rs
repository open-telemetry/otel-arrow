// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry shared by every background provider extension.

use std::borrow::Cow;

use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_engine::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes};
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, Mmsc};
#[cfg(test)]
use otel_arrow_dfe_telemetry::metrics::MetricValue;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
#[cfg(test)]
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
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
    /// Acquisition duration in seconds.
    #[metric(unit = "s")]
    pub duration: Mmsc,
}

/// Shared metric set registered by every background auth extension.
pub type AuthExtensionMetrics = MeasurementMetricSet<AuthExtensionAcquisitionMetrics>;

/// Registers [`AuthExtensionAcquisitionMetrics`] with a test registry handle and `extension.type`.
#[cfg(test)]
#[must_use]
pub fn new_test_auth_extension_metrics(
    registry: &TelemetryRegistryHandle,
    extension_type: &'static str,
) -> AuthExtensionMetrics {
    registry.register_metric_set_with_registration_and_measurement_attributes_for_entity::<AuthExtensionAcquisitionMetrics>(
        otel_arrow_dfe_telemetry::testing::register_test_entity(registry, &[]),
        &AuthExtensionRegistrationAttributes {
            extension_type: Cow::Borrowed(extension_type),
        },
    )
}

/// Exercises recording, terminal snapshots, and reporting for [`BackgroundProviderMetrics`],
/// asserting that datapoints carry `extension.type` and `outcome` without double reporting.
#[cfg(test)]
fn assert_auth_extension_metrics<M: BackgroundProviderMetrics>(
    mut metrics: M,
    registry: &TelemetryRegistryHandle,
    expected_type: &str,
) {
    metrics.record_acquisition(Outcome::Success, 0.015);
    metrics.record_acquisition(Outcome::Failure, 0.005);

    assert_eq!(metrics.terminal_snapshots().len(), 2);
    assert!(metrics.terminal_snapshots().is_empty());

    let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(4);
    metrics.record_acquisition(Outcome::Success, 0.01);
    metrics.record_acquisition(Outcome::Failure, 0.005);
    metrics.report(&mut reporter).expect("report succeeds");

    let reported: Vec<_> = rx.try_iter().collect();
    assert_eq!(reported.len(), 2);
    assert_reported_auth_metrics(registry, reported, expected_type);
}

/// Invokes a factory's production `create` hook and wires the result as the engine does.
/// Verifies that the factory registers `extension.auth` under `expected_extension_type` on the
/// entity that the engine wires, and that both are removed with the pipeline instance.
#[cfg(test)]
pub fn assert_factory_registers_extension_auth_metrics(
    factory: &otel_arrow_dfe_engine::ExtensionFactory,
    config: serde_json::Value,
    expected_extension_type: &str,
) {
    let registry = TelemetryRegistryHandle::new();
    let mut pipeline_ctx = otel_arrow_dfe_engine::context::ControllerContext::new(registry.clone())
        .pipeline_context_with("test_group".into(), "test_pipeline".into(), 0, 1, 0);
    let instance = otel_arrow_dfe_engine::testing::register_test_instance(&mut pipeline_ctx);
    let mut ext_ctx = pipeline_ctx.extension_context("test_extension".into());
    let entities_before = registry.entity_count();
    let metrics_before = registry.metric_set_count();

    let name: otel_arrow_dfe_config::ExtensionId = "metrics-factory-test".into();
    let user_config = std::sync::Arc::new(
        otel_arrow_dfe_config::extension::ExtensionUserConfig::new(factory.name.into(), config),
    );
    let extension_config = otel_arrow_dfe_engine::config::ExtensionConfig::new(name.clone());
    let mut bundle = (factory.create)(&ext_ctx, name, user_config, &extension_config)
        .expect("factory.create succeeds");
    assert_eq!(
        (registry.entity_count(), registry.metric_set_count()),
        (entities_before + 1, metrics_before + 1),
        "the factory registers the extension and its metric set"
    );

    let wrapper = bundle.take_shared().expect("the extension is shared");
    let registered = ext_ctx.telemetry(ExtensionVariant::Shared).entity_key();
    let (wrapper, entity) =
        otel_arrow_dfe_engine::testing::wire_test_extension(wrapper, &mut ext_ctx);
    assert_eq!(entity, registered);
    assert_eq!(
        registry
            .entity(entity)
            .expect("the extension is registered")
            .entity_type(),
        "pipeline_extension"
    );
    assert_eq!(registry.metric_set_count(), metrics_before + 1);

    let mut observed_types = Vec::new();
    registry.visit_current_metrics_with_item_attrs(
        |desc, _scope, item_attrs, _iter| {
            if desc.name == "extension.auth"
                && let Some((_, ext_type)) = item_attrs.iter().find(|(k, _)| *k == "extension.type")
            {
                observed_types.push((*ext_type).to_string());
            }
        },
        true,
    );
    assert!(
        !observed_types.is_empty() && observed_types.iter().all(|t| t == expected_extension_type),
        "expected extension.type={expected_extension_type}, got {observed_types:?}"
    );

    drop(wrapper);
    assert!(registry.entity(entity).is_some());
    drop(instance);
    assert!(registry.entity(entity).is_none());
    assert_eq!(registry.metric_set_count(), 0);
}

#[cfg(test)]
fn assert_reported_auth_metrics(
    registry: &TelemetryRegistryHandle,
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
                .any(|(n, v)| n == "acquisitions" && matches!(v, MetricValue::U64(1)))
            && values.iter().any(|(n, v)| {
                n == "duration"
                    && matches!(v, MetricValue::Distribution(d) if {
                        let (count, sum, _, _) = d.summary();
                        count == 1 && (sum - 0.01).abs() < 1e-12
                    })
            })
    }));
    assert!(seen.iter().any(|(attrs, values)| {
        attrs.contains(&("extension.type".to_string(), expected_type.to_string()))
            && attrs.contains(&("outcome".to_string(), "failure".to_string()))
            && values
                .iter()
                .any(|(n, v)| n == "acquisitions" && matches!(v, MetricValue::U64(1)))
            && values.iter().any(|(n, v)| {
                n == "duration"
                    && matches!(v, MetricValue::Distribution(d) if {
                        let (count, sum, _, _) = d.summary();
                        count == 1 && (sum - 0.005).abs() < 1e-12
                    })
            })
    }));
}

/// The metrics operations a background provider metric set must expose.
pub trait BackgroundProviderMetrics: Send + 'static {
    /// Records an acquisition outcome with its elapsed duration in seconds.
    fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64);
    /// Flushes metric sets to the telemetry reporter.
    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError>;
    /// Takes terminal snapshots of all metric sets.
    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot>;
}

impl BackgroundProviderMetrics for AuthExtensionMetrics {
    fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64) {
        let metrics = self.with(OutcomeAttributes { outcome });
        metrics.acquisitions.inc();
        metrics.duration.record(duration_secs);
    }

    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        reporter.report_measurement(self)
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        MeasurementMetricSet::terminal_snapshots(self)
    }
}

impl BackgroundProviderMetricsTracker<AuthExtensionMetrics> {
    /// Registers `extension.auth` on the shared variant of the extension that is being created.
    /// The set is removed with the pipeline instance, or while the pipeline is built if no node
    /// uses the extension.
    #[must_use]
    pub fn register(ext_ctx: &ExtensionContext, extension_type: &'static str) -> Self {
        Self::new(
            ext_ctx
                .telemetry(ExtensionVariant::Shared)
                .register_registration_and_measurement_metric_set(
                    &AuthExtensionRegistrationAttributes {
                        extension_type: Cow::Borrowed(extension_type),
                    },
                ),
        )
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_auth_metrics_partitioned_by_outcome() {
        let registry = TelemetryRegistryHandle::new();
        let mut metrics =
            new_test_auth_extension_metrics(&registry, "urn:otel:extension:test_auth");

        metrics.record_acquisition(Outcome::Success, 0.0125);
        metrics.record_acquisition(Outcome::Failure, 0.005);

        let success = metrics.get(OutcomeAttributes {
            outcome: Outcome::Success,
        });
        assert_eq!(success.acquisitions.get(), 1);
        assert_eq!(success.duration.count, 1);
        assert_eq!(success.duration.sum, 0.0125);

        let failure = metrics.get(OutcomeAttributes {
            outcome: Outcome::Failure,
        });
        assert_eq!(failure.acquisitions.get(), 1);
        assert_eq!(failure.duration.count, 1);
        assert_eq!(failure.duration.sum, 0.005);

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);
        assert!(metrics.terminal_snapshots().is_empty());
    }

    #[test]
    fn tracker_lifecycle_and_snapshots() {
        let registry = TelemetryRegistryHandle::new();
        let metrics = new_test_auth_extension_metrics(&registry, "urn:otel:extension:test_auth");
        let mut tracker = BackgroundProviderMetricsTracker::new(metrics);

        tracker.record_success(0.025);
        tracker.record_failure(0.01);

        let snapshots = tracker.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);
        assert!(tracker.terminal_snapshots().is_empty());

        let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(4);
        tracker.record_success(0.01);
        tracker.record_failure(0.005);
        tracker.report(&mut reporter).expect("report succeeds");
        let reported: Vec<_> = rx.try_iter().collect();
        assert_eq!(reported.len(), 2);
        assert_reported_auth_metrics(&registry, reported, "urn:otel:extension:test_auth");
    }

    #[test]
    fn shared_auth_metrics_contract_and_non_duplicating_handoff() {
        let registry = TelemetryRegistryHandle::new();
        let metrics = new_test_auth_extension_metrics(&registry, "urn:otel:extension:contract");
        assert_auth_extension_metrics(metrics, &registry, "urn:otel:extension:contract");
    }
}
