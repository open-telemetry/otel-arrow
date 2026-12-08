// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry metrics for the Kubernetes Attributes Processor (`k8sattributes`).

use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes};
use otel_arrow_dfe_telemetry::error::Error;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::MeasurementMetricSet;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

/// Result of a pod metadata lookup against the in-memory kubelet cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum CacheLookupResult {
    /// Pod metadata was found in the in-memory cache.
    Hit,
    /// Pod metadata was not present in the in-memory cache.
    Miss,
}

/// Bounded lookup result dimension for pod cache metrics.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct CacheLookupAttributes {
    /// Whether the pod lookup hit or missed the cache.
    pub result: CacheLookupResult,
}

/// Cache lookup metrics for `processor.k8sattributes.cache`.
#[metric_set(
    name = "processor.k8sattributes.cache",
    measurement_attributes = CacheLookupAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct K8sAttributesCacheMetricSet {
    /// Number of resource pod lookups evaluated against the in-memory kubelet cache.
    #[metric(unit = "{resource}")]
    pub lookups: Counter<u64>,
}

/// Kubelet refresh metrics for `processor.k8sattributes`.
#[metric_set(
    name = "processor.k8sattributes",
    measurement_attributes = OutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct K8sAttributesMetricSet {
    /// Number of kubelet `/pods` cache refresh attempts.
    #[metric(unit = "{refresh}")]
    pub refreshes: Counter<u64>,
}

/// Metrics wrapper owned by `K8sAttributesProcessor`.
pub(super) struct K8sAttributesMetrics {
    cache: MeasurementMetricSet<K8sAttributesCacheMetricSet>,
    refreshes: MeasurementMetricSet<K8sAttributesMetricSet>,
}

impl K8sAttributesMetrics {
    /// Registers processor metrics with the pipeline telemetry registry.
    #[must_use]
    pub(super) fn new(pipeline_ctx: &PipelineContext) -> Self {
        Self {
            cache: K8sAttributesCacheMetricSet::register(pipeline_ctx),
            refreshes: K8sAttributesMetricSet::register(pipeline_ctx),
        }
    }

    /// Records cache hits for enriched resources.
    pub(super) fn add_cache_hits(&mut self, count: u64) {
        if count > 0 {
            self.cache
                .with(CacheLookupAttributes {
                    result: CacheLookupResult::Hit,
                })
                .lookups
                .add(count);
        }
    }

    /// Records cache misses for uncached pods.
    pub(super) fn add_cache_misses(&mut self, count: u64) {
        if count > 0 {
            self.cache
                .with(CacheLookupAttributes {
                    result: CacheLookupResult::Miss,
                })
                .lookups
                .add(count);
        }
    }

    /// Records successful kubelet `/pods` refresh operations.
    pub(super) fn add_refresh_successes(&mut self, count: u64) {
        if count > 0 {
            self.refreshes
                .with(OutcomeAttributes {
                    outcome: Outcome::Success,
                })
                .refreshes
                .add(count);
        }
    }

    /// Records failed kubelet `/pods` refresh operations.
    pub(super) fn add_refresh_failures(&mut self, count: u64) {
        if count > 0 {
            self.refreshes
                .with(OutcomeAttributes {
                    outcome: Outcome::Failure,
                })
                .refreshes
                .add(count);
        }
    }

    /// Reports both metric sets to the telemetry reporter.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), Error> {
        reporter
            .report_measurement(&mut self.cache)
            .and_then(|()| reporter.report_measurement(&mut self.refreshes))
    }
}
