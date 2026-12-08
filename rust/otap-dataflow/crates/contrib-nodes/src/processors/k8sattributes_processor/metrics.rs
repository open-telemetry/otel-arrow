// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Telemetry metrics for the Kubernetes Attributes Processor (`k8sattributes`).

use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::error::Error;
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::{MetricSet, MetricSetRegistrar};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::metric_set;

/// Cache lookup and kubelet refresh metrics for `processor.k8sattributes`.
#[metric_set(name = "processor.k8sattributes")]
#[derive(Debug, Default, Clone)]
pub struct K8sAttributesMetricSet {
    /// Number of resource pod lookups satisfied from the in-memory kubelet cache.
    #[metric(unit = "{resource}")]
    pub cache_hits: Counter<u64>,

    /// Number of resource pod lookups that missed the in-memory kubelet cache.
    #[metric(unit = "{resource}")]
    pub cache_misses: Counter<u64>,

    /// Number of successful kubelet `/pods` cache refreshes.
    #[metric(unit = "{refresh}")]
    pub refresh_successes: Counter<u64>,

    /// Number of failed kubelet `/pods` cache refreshes.
    #[metric(unit = "{refresh}")]
    pub refresh_failures: Counter<u64>,
}

/// Metrics wrapper owned by `K8sAttributesProcessor`.
pub(super) struct K8sAttributesMetrics {
    metrics: MetricSet<K8sAttributesMetricSet>,
}

impl K8sAttributesMetrics {
    /// Registers processor metrics with the pipeline telemetry registry.
    #[must_use]
    pub(super) fn new(pipeline_ctx: &PipelineContext) -> Self {
        Self {
            metrics: pipeline_ctx.register_metric_set::<K8sAttributesMetricSet>(),
        }
    }

    /// Records cache hits for enriched resources.
    pub(super) fn add_cache_hits(&mut self, count: u64) {
        if count > 0 {
            self.metrics.cache_hits.add(count);
        }
    }

    /// Records cache misses for uncached pods.
    pub(super) fn add_cache_misses(&mut self, count: u64) {
        if count > 0 {
            self.metrics.cache_misses.add(count);
        }
    }

    /// Records successful kubelet `/pods` refresh operations.
    pub(super) fn add_refresh_successes(&mut self, count: u64) {
        if count > 0 {
            self.metrics.refresh_successes.add(count);
        }
    }

    /// Records failed kubelet `/pods` refresh operations.
    pub(super) fn add_refresh_failures(&mut self, count: u64) {
        if count > 0 {
            self.metrics.refresh_failures.add(count);
        }
    }

    /// Reports the metric set to the telemetry reporter.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), Error> {
        reporter.report(&mut self.metrics)
    }
}
