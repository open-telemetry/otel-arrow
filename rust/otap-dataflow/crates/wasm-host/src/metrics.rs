// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Metrics for the WASM processor node.

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::common_attributes::{Outcome, OutcomeAttributes, SignalAttributes};
use otel_arrow_dfe_telemetry::error::Error;
use otel_arrow_dfe_telemetry::instrument::{Counter, ObserveCounter};
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSet};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};

/// Non-signal-partitioned operational metrics for the WASM processor node.
#[metric_set(name = "processor.wasm_processor")]
#[derive(Debug, Default, Clone)]
pub struct WasmProcessorMetrics {
    // ---- host kernel call tracking ----
    /// Total host kernel invocations dispatched by the guest.
    #[metric(unit = "{item}")]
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
        }
    }

    /// Report all metric sets to the provided reporter.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), Error> {
        reporter
            .report(&mut self.pdata)
            .and_then(|()| reporter.report_measurement(&mut self.guest_process))
            .and_then(|()| reporter.report_measurement(&mut self.host_service))
            .and_then(|()| reporter.report_measurement(&mut self.dropped))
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
