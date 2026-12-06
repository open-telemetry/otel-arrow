// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry for flat file Basic Auth username/password authentication.

use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_telemetry::common_attributes::Outcome;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::registry::EntityKey;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

use crate::common::background_refresh::{
    AuthExtensionAcquisitionMetrics, BackgroundProviderMetrics, register_auth_extension_metrics,
};
#[cfg(test)]
use crate::common::background_refresh::{
    assert_auth_extension_metrics, new_test_auth_extension_metrics,
};

/// Telemetry metrics for the flat file Basic Auth extension.
pub struct FlatFileUserPassAuthMetrics {
    acquisition_metrics: MeasurementMetricSet<AuthExtensionAcquisitionMetrics>,
}

impl std::fmt::Debug for FlatFileUserPassAuthMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlatFileUserPassAuthMetrics").finish()
    }
}

impl FlatFileUserPassAuthMetrics {
    /// Registers the extension's metric sets with the engine extension context.
    #[must_use]
    pub fn register(ext_ctx: &ExtensionContext, entity_key: EntityKey) -> Self {
        Self {
            acquisition_metrics: register_auth_extension_metrics(
                ext_ctx,
                entity_key,
                super::FLAT_FILE_USER_PASS_AUTH_URN,
            ),
        }
    }

    /// Registers the extension's metric sets with a test registry handle.
    #[cfg(test)]
    #[must_use]
    pub fn new_test(
        registry: &otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle,
    ) -> Self {
        Self {
            acquisition_metrics: new_test_auth_extension_metrics(
                registry,
                super::FLAT_FILE_USER_PASS_AUTH_URN,
            ),
        }
    }
}

impl BackgroundProviderMetrics for FlatFileUserPassAuthMetrics {
    fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64) {
        self.acquisition_metrics
            .record_acquisition(outcome, duration_secs);
    }

    fn record_publish(&mut self) {
        self.acquisition_metrics.record_publish();
    }

    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.acquisition_metrics.report(reporter)
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.acquisition_metrics.terminal_snapshots()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;

    #[test]
    fn records_extension_type_and_outcomes() {
        let registry = TelemetryRegistryHandle::new();
        let metrics = FlatFileUserPassAuthMetrics::new_test(&registry);
        assert_auth_extension_metrics(
            metrics,
            &registry,
            super::super::FLAT_FILE_USER_PASS_AUTH_URN,
        );
    }
}
