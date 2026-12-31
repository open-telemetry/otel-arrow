// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metrics for the fan-out processor.

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::{PipelineContext, PortAttributes};
use otel_arrow_dfe_telemetry::common_attributes::SignalAttributes;
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, Gauge};
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSet};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::metric_set;

#[metric_set(name = "processor.fanout")]
#[derive(Debug, Default, Clone)]
struct FanoutOperationalMetrics {
    /// Current number of active pipeline messages tracked by the processor.
    #[metric(unit = "{message}")]
    active: Gauge<u64>,
    /// Configured max_inflight value (0 means unlimited).
    #[metric(unit = "{message}")]
    max_inflight_config: Gauge<u64>,
    /// 1 when fanout is currently refusing new pdata via accept_pdata(), else 0.
    #[metric(unit = "1")]
    throttled: Gauge<u64>,
    /// Increments on transition from not-throttled to throttled.
    #[metric(unit = "{episode}")]
    throttle_episodes: Counter<u64>,
}

#[metric_set(
    name = "processor.fanout",
    registration_attributes = PortAttributes,
    measurement_attributes = SignalAttributes
)]
#[derive(Debug, Default, Clone)]
struct FanoutTimeoutMetrics {
    /// Destination message attempts that timed out.
    #[metric(unit = "{message}")]
    timed_out: Counter<u64>,
}

/// Metric sets emitted directly by a fan-out processor.
pub(super) struct FanoutMetrics {
    operational: MetricSet<FanoutOperationalMetrics>,
    timeouts: Vec<MeasurementMetricSet<FanoutTimeoutMetrics>>,
}

impl FanoutMetrics {
    /// Registers fan-out metrics.
    pub(super) fn register(
        pipeline_ctx: &PipelineContext,
        max_inflight: usize,
        destinations: impl IntoIterator<Item = String>,
    ) -> Self {
        let mut operational = FanoutOperationalMetrics::register(pipeline_ctx);
        operational.max_inflight_config.set(max_inflight as u64);
        let timeouts = destinations
            .into_iter()
            .map(|port_id| {
                FanoutTimeoutMetrics::register(pipeline_ctx, &PortAttributes { port_id })
            })
            .collect();
        Self {
            operational,
            timeouts,
        }
    }

    /// Updates the current active pipeline message count.
    pub(super) fn set_active(&mut self, active: usize) {
        self.operational.active.set(active as u64);
    }

    /// Updates the current throttling state.
    pub(super) fn set_throttled(&mut self, throttled: bool) {
        self.operational.throttled.set(u64::from(throttled));
    }

    /// Records a transition into the throttled state.
    pub(super) fn record_throttle_episode(&mut self) {
        self.operational.throttle_episodes.inc();
    }

    /// Records a destination timeout for a signal.
    pub(super) fn record_timeout(&mut self, destination_index: usize, signal: SignalType) {
        self.timeouts[destination_index]
            .with(SignalAttributes { signal })
            .timed_out
            .inc();
    }

    /// Reports all fan-out metric sets.
    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        reporter.report(&mut self.operational)?;
        for timeouts in &mut self.timeouts {
            reporter.report_measurement(timeouts)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: a fan-out processor with two destinations registers its metric sets on one node.
    /// Guarantees: no two of its metric sets have a metric in common, because registering a
    /// duplicate panics.
    #[test]
    fn metric_sets_are_not_duplicates() {
        let (pipeline_ctx, _) = otel_arrow_dfe_engine::testing::test_pipeline_ctx();
        let _metrics = otel_arrow_dfe_engine::testing::with_test_node_scope(&pipeline_ctx, || {
            FanoutMetrics::register(&pipeline_ctx, 0, ["primary".into(), "backup".into()])
        });
    }

    /// Scenario: a fan-out processor with two destinations registers its metric sets.
    /// Guarantees: timeouts are reported once per destination, under its output port id.
    #[test]
    fn timeouts_are_reported_per_output_port() {
        let (pipeline_ctx, registry) = otel_arrow_dfe_engine::testing::test_pipeline_ctx();
        let _metrics =
            FanoutMetrics::register(&pipeline_ctx, 0, ["primary".into(), "backup".into()]);

        let mut ports = Vec::new();
        registry.visit_current_metrics_with_item_attrs(
            |_, _, attributes, _| {
                ports.extend(
                    attributes
                        .iter()
                        .filter(|(key, _)| *key == "port.id")
                        .map(|(_, port)| port.to_string()),
                );
            },
            true,
        );
        ports.sort();
        ports.dedup();
        assert_eq!(ports, ["backup", "primary"]);
    }
}
