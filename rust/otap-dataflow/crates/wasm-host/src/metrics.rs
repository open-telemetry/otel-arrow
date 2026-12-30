// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metrics for the WASM processor node.

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes, SignalAttributes};
use otel_arrow_dfe_telemetry::error::Error;
use otel_arrow_dfe_telemetry::instrument::{Counter, ObserveCounter};
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSet};
use otel_arrow_dfe_telemetry::reporter::{MetricsReporter, ReportOutcome};
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

/// Non-signal-partitioned operational metrics for the WASM processor node.
#[metric_set(name = "processor.wasm_processor")]
#[derive(Debug, Default, Clone)]
pub struct WasmProcessorMetrics {
    // ---- host kernel call tracking ----
    /// Total host kernel invocations dispatched by the guest.
    #[metric(unit = "{call}")]
    pub kernel_calls: Counter<u64>,

    // ---- host-services counter tracking ----
    /// Cumulative sum of values accepted through guest `counter-add` calls.
    /// Saturates at `u64::MAX` for the lifetime of the plugin instance.
    #[metric(unit = "{item}")]
    pub guest_counter_add_value: ObserveCounter<u64>,
    /// Number of guest `log` messages truncated to the host's maximum
    /// retained length before being forwarded to telemetry.
    #[metric(unit = "{item}")]
    pub guest_log_message_truncated: Counter<u64>,
}

/// Terminal outcomes of guest `process` calls.
#[metric_set(
    name = "processor.wasm_processor",
    measurement_attributes = OutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct WasmGuestProcessMetrics {
    /// Guest `process` calls by terminal outcome. A call fails when the guest
    /// errors, traps, or returns outputs that cannot be routed.
    #[metric(unit = "{call}")]
    pub guest_process_calls: Counter<u64>,
}

/// Rate-limited guest `host-services` import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum HostServiceOperation {
    /// `get-config`: returns the plugin configuration blob.
    GetConfig,
    /// `get-output-info`: returns connected output ports.
    GetOutputInfo,
    /// `log`: forwards a guest log message to host telemetry.
    Log,
    /// `counter-add`: adds to a named guest counter.
    CounterAdd,
}

impl HostServiceOperation {
    /// All operations, in declaration order.
    pub const ALL: [Self; 4] = [
        Self::GetConfig,
        Self::GetOutputInfo,
        Self::Log,
        Self::CounterAdd,
    ];
}

/// Reason for the outcome of a guest `host-services` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub enum HostServiceReason {
    /// The host served the call.
    Accepted,
    /// The shared token-bucket rate limiter was empty.
    RateLimit,
    /// The counter name exceeded the host's maximum name length.
    NameTooLong,
    /// Accepting the name would exceed the host's distinct-counter bound.
    CardinalityLimit,
    /// Output wiring is not available in the current guest phase.
    Unavailable,
}

impl HostServiceReason {
    /// All reasons, in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Accepted,
        Self::RateLimit,
        Self::NameTooLong,
        Self::CardinalityLimit,
        Self::Unavailable,
    ];

    /// `success` for served calls; every other reason is a host refusal.
    #[must_use]
    pub const fn outcome(self) -> Outcome {
        match self {
            Self::Accepted => Outcome::Success,
            Self::RateLimit | Self::NameTooLong | Self::CardinalityLimit | Self::Unavailable => {
                Outcome::Refused
            }
        }
    }
}

/// Operation, outcome, and reason dimensions for guest `host-services` calls.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub struct HostServiceCallAttributes {
    /// Host-services import invoked by the guest.
    pub operation: HostServiceOperation,
    /// `success` when served, `refused` when the host declined the call.
    pub outcome: Outcome,
    /// Specific reason for the outcome.
    pub reason: HostServiceReason,
}

/// Outcomes of rate-limited guest `host-services` calls.
#[metric_set(
    name = "processor.wasm_processor",
    measurement_attributes = HostServiceCallAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct WasmHostServiceMetrics {
    /// Guest `host-services` calls by operation, outcome, and reason.
    /// Refused calls are no-ops or throttled responses; `rate_limit` tells a
    /// throttled plugin apart from a quiet one. Calls that trap the guest are
    /// reported by `guest.process.calls` instead.
    #[metric(unit = "{call}")]
    pub guest_host_service_calls: Counter<u64>,
}

/// Items removed by the guest, partitioned by signal type.
#[metric_set(
    name = "processor.wasm_processor",
    measurement_attributes = SignalAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct WasmDroppedMetrics {
    /// Signal items (log records, spans, or metric data points) the guest
    /// dropped: input items minus items across all outputs. Duplicated rows
    /// in other outputs can mask filtering.
    #[metric(unit = "{item}")]
    pub dropped_items: Counter<u64>,
}

/// All metrics emitted by the WASM processor node.
pub struct WasmProcessorAllMetrics {
    /// Non-signal operational counters.
    pub pdata: MetricSet<WasmProcessorMetrics>,
    /// Outcome-partitioned guest `process` call counters.
    pub guest_process: MeasurementMetricSet<WasmGuestProcessMetrics>,
    /// Guest `host-services` call counters by operation, outcome, and reason.
    pub host_service: MeasurementMetricSet<WasmHostServiceMetrics>,
    /// Signal-partitioned dropped item counters.
    pub dropped: MeasurementMetricSet<WasmDroppedMetrics>,
    pub(crate) guest_counter_add_value_total: u64,
    next_report_set: usize,
}

impl WasmProcessorAllMetrics {
    /// Register all WASM processor metric sets against the pipeline context.
    #[must_use]
    pub fn new(pipeline_ctx: &PipelineContext) -> Self {
        Self {
            pdata: WasmProcessorMetrics::register(pipeline_ctx),
            guest_process: WasmGuestProcessMetrics::register(pipeline_ctx),
            host_service: WasmHostServiceMetrics::register(pipeline_ctx),
            dropped: WasmDroppedMetrics::register(pipeline_ctx),
            guest_counter_add_value_total: 0,
            next_report_set: 0,
        }
    }

    /// Report one round of metric sets, resuming from the first deferred set.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), Error> {
        const REPORT_SET_COUNT: usize = 4;
        for _ in 0..REPORT_SET_COUNT {
            let outcome = match self.next_report_set {
                0 => reporter.report_with_outcome(&mut self.pdata)?,
                1 => reporter.report_measurement_with_outcome(&mut self.guest_process)?,
                2 => reporter.report_measurement_with_outcome(&mut self.host_service)?,
                3 => reporter.report_measurement_with_outcome(&mut self.dropped)?,
                _ => unreachable!(),
            };
            if outcome == ReportOutcome::Deferred {
                break;
            }
            self.next_report_set = (self.next_report_set + 1) % REPORT_SET_COUNT;
        }
        Ok(())
    }

    /// Record `items` signal items dropped by one guest call. Zero is skipped.
    pub fn record_dropped_items(&mut self, signal: SignalType, items: u64) {
        if items != 0 {
            self.dropped
                .with(SignalAttributes { signal })
                .dropped_items
                .add(items);
        }
    }

    /// Record the terminal outcome of one guest `process` call.
    pub fn record_guest_process(&mut self, outcome: Outcome) {
        self.guest_process
            .with(OutcomeAttributes { outcome })
            .guest_process_calls
            .inc();
    }

    /// Record `count` guest `host-services` calls. Zero counts are skipped
    /// so untouched combinations are not reported.
    pub fn record_host_service_calls(
        &mut self,
        operation: HostServiceOperation,
        reason: HostServiceReason,
        count: u64,
    ) {
        if count == 0 {
            return;
        }
        self.host_service
            .with(HostServiceCallAttributes {
                operation,
                outcome: reason.outcome(),
                reason,
            })
            .guest_host_service_calls
            .add(count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx;
    use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
    use std::collections::BTreeMap;

    /// Scenario: All four WASM metric sets receive new counts each interval while
    /// the reporter has only one or three free slots.
    /// Guarantees: Every set publishes during congestion, and one uncongested
    /// collection publishes the remaining deltas without loss or duplication.
    #[test]
    fn wasm_metrics_make_progress_under_backpressure() {
        // End congestion mid-round so the uncongested collection has to wrap around.
        const INTERVALS: u64 = 14;
        let expected = [
            ("kernel.calls", INTERVALS),
            ("guest.counter.add.value", INTERVALS),
            ("guest.process.calls", INTERVALS),
            ("guest.host.service.calls", INTERVALS),
            ("dropped.items", 2 * INTERVALS),
        ];
        let totals = |snapshots: &[MetricSetSnapshot]| {
            let mut totals = BTreeMap::new();
            for snapshot in snapshots {
                for (field, value) in snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .zip(snapshot.get_metrics())
                {
                    let total = totals.entry(field.name).or_insert(0);
                    if field.name == "guest.counter.add.value" {
                        *total = value.to_u64_lossy();
                    } else {
                        *total += value.to_u64_lossy();
                    }
                }
            }
            totals
        };
        let record_interval = |metrics: &mut WasmProcessorAllMetrics, observed| {
            metrics.pdata.kernel_calls.inc();
            metrics.pdata.guest_counter_add_value.observe(observed);
            metrics.record_guest_process(Outcome::Success);
            metrics.record_host_service_calls(
                HostServiceOperation::CounterAdd,
                HostServiceReason::Accepted,
                1,
            );
            metrics.record_dropped_items(SignalType::Logs, 2);
        };

        for capacity in [1, 3] {
            let (pipeline, _registry) = test_pipeline_ctx();
            let mut metrics = WasmProcessorAllMetrics::new(&pipeline);
            let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(capacity);
            let mut snapshots = Vec::new();
            for observed in 1..INTERVALS {
                record_interval(&mut metrics, observed);
                metrics.report(&mut reporter).expect("report metric sets");
                snapshots.extend(receiver.try_iter());
            }

            let congested = totals(&snapshots);
            for (name, _) in expected {
                assert!(
                    congested.get(name).copied().unwrap_or_default() > 0,
                    "{name} starved with {capacity} reporting slots"
                );
            }

            let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(4);
            record_interval(&mut metrics, INTERVALS);
            metrics
                .report(&mut reporter)
                .expect("report pending metrics");
            snapshots.extend(receiver.try_iter());
            let drained = totals(&snapshots);
            for (name, count) in expected {
                assert_eq!(
                    drained.get(name),
                    Some(&count),
                    "{name} total after congestion with {capacity} slots"
                );
            }
        }
    }
}
