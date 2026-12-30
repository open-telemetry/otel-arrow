// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Flow metrics that sum per-message compute duration and signal counts
//! across a contiguous range of processor nodes.
//!
//! Flow metrics are declared in the pipeline telemetry policy YAML and
//! managed entirely by the engine. On the forward path, each processor's
//! per-message compute time is measured by the EffectHandler's
//! `Instant`-based send marker (advanced by `take_elapsed_since_send_marker_ns`
//! at each `send_message` call) and accumulated onto the PData's
//! `flow_compute_ns` field. The start and end nodes record item counts, and
//! the end node records the total compute duration into the flow metric entity.
//!
//! Timing measures wall-clock elapsed time, not CPU time. Send markers are not
//! paused across `.await`, including cooperative codec yields, so time spent
//! running other tasks can contribute when a processor suspends before sending.
//! Receivers and exporters do not measure flow duration. Excluding suspension
//! requires an engine-wide timing change rather than a codec-specific adjustment.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use otel_arrow_dfe_telemetry::common_attributes::SignalAttributes;
use otel_arrow_dfe_telemetry::instrument::{Counter, HistogramDetailed, HistogramNormal, Mmsc};
#[cfg(test)]
use otel_arrow_dfe_telemetry::metrics::MetricSetHandler;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{attribute_set, metric_set};

use crate::context::PipelineContext;
use crate::entities::Flow;
use crate::entity_context::{EntityTelemetryGuard, EntityTelemetryHandle};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::policy::{DistributionTier, FlowMetric, TelemetryPolicy};

/// Metric set emitted by the start node of a flow range.
#[metric_set(name = "flow.input", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowInputMessageMetrics {
    /// Number of PData messages entering the flow range.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// Item count emitted by the start node of a flow range.
#[metric_set(name = "flow.input", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowInputItemsMetrics {
    /// Number of signal items (log records, spans, or metric data points)
    /// entering the flow range.
    #[metric(unit = "{item}")]
    pub items: Counter<u64>,
}

/// Logical payload size emitted by the start node of a flow range.
#[metric_set(name = "flow.input", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowInputSizeMetrics {
    /// Logical payload bytes entering the flow range.
    #[metric(unit = "By")]
    pub size: Counter<u64>,
}

/// Basic-tier duration metric set emitted by the end node of a flow range.
#[metric_set(name = "flow.compute", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowDurationBasicMetrics {
    /// Sum of per-node compute durations, in seconds, for messages traversing the flow range.
    #[metric(unit = "s")]
    pub duration: Mmsc,
}

/// Normal-tier duration metric set emitted by the end node of a flow range.
#[metric_set(name = "flow.compute", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowDurationNormalMetrics {
    /// Sum of per-node compute durations, in seconds, for messages traversing the flow range.
    #[metric(unit = "s")]
    pub duration: HistogramNormal,
}

/// Detailed-tier duration metric set emitted by the end node of a flow range.
#[metric_set(name = "flow.compute", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowDurationDetailedMetrics {
    /// Sum of per-node compute durations, in seconds, for messages traversing the flow range.
    #[metric(unit = "s")]
    pub duration: HistogramDetailed,
}

/// Registered flow-duration metric set whose descriptor matches its configured tier.
#[derive(Clone)]
pub(crate) enum FlowDurationMetricSet {
    Basic(MeasurementMetricSet<FlowDurationBasicMetrics>),
    Normal(MeasurementMetricSet<FlowDurationNormalMetrics>),
    Detailed(MeasurementMetricSet<FlowDurationDetailedMetrics>),
}

impl From<MeasurementMetricSet<FlowDurationNormalMetrics>> for FlowDurationMetricSet {
    fn from(metrics: MeasurementMetricSet<FlowDurationNormalMetrics>) -> Self {
        Self::Normal(metrics)
    }
}

impl FlowDurationMetricSet {
    pub(crate) fn into_measurement(self) -> FlowDurationMeasurement {
        match self {
            Self::Basic(metrics) => FlowDurationMeasurement::Basic {
                metrics,
                accumulator: Box::new(std::array::from_fn(|_| Mmsc::default())),
            },
            Self::Normal(metrics) => FlowDurationMeasurement::Normal {
                metrics,
                accumulator: Box::new(std::array::from_fn(|_| HistogramNormal::default())),
            },
            Self::Detailed(metrics) => FlowDurationMeasurement::Detailed {
                metrics,
                accumulator: Box::new(std::array::from_fn(|_| HistogramDetailed::default())),
            },
        }
    }
}

/// Flow-duration metric set paired with its matching accumulator.
#[derive(Clone)]
pub(crate) enum FlowDurationMeasurement {
    Basic {
        metrics: MeasurementMetricSet<FlowDurationBasicMetrics>,
        accumulator: Box<[Mmsc; FLOW_SIGNAL_COUNT]>,
    },
    Normal {
        metrics: MeasurementMetricSet<FlowDurationNormalMetrics>,
        accumulator: Box<[HistogramNormal; FLOW_SIGNAL_COUNT]>,
    },
    Detailed {
        metrics: MeasurementMetricSet<FlowDurationDetailedMetrics>,
        accumulator: Box<[HistogramDetailed; FLOW_SIGNAL_COUNT]>,
    },
}

impl FlowDurationMeasurement {
    pub(crate) fn record(&mut self, signal: SignalType, value: f64) {
        let index = flow_signal_index(signal);
        match self {
            Self::Basic { accumulator, .. } => accumulator[index].record(value),
            Self::Normal { accumulator, .. } => accumulator[index].record(value),
            Self::Detailed { accumulator, .. } => accumulator[index].record(value),
        }
    }

    fn merge_pending(&mut self) {
        match self {
            Self::Basic {
                metrics,
                accumulator,
            } => {
                for (duration, signal) in accumulator.iter_mut().zip(FLOW_SIGNALS) {
                    if !duration.is_empty() {
                        metrics
                            .with(SignalAttributes { signal })
                            .duration
                            .merge(std::mem::take(duration));
                    }
                }
            }
            Self::Normal {
                metrics,
                accumulator,
            } => {
                for (duration, signal) in accumulator.iter_mut().zip(FLOW_SIGNALS) {
                    if !duration.is_empty() {
                        metrics
                            .with(SignalAttributes { signal })
                            .duration
                            .merge(std::mem::take(duration));
                    }
                }
            }
            Self::Detailed {
                metrics,
                accumulator,
            } => {
                for (duration, signal) in accumulator.iter_mut().zip(FLOW_SIGNALS) {
                    if !duration.is_empty() {
                        metrics
                            .with(SignalAttributes { signal })
                            .duration
                            .merge(std::mem::take(duration));
                    }
                }
            }
        }
    }

    pub(crate) fn report(&mut self, reporter: &mut MetricsReporter) {
        self.merge_pending();
        match self {
            Self::Basic { metrics, .. } => {
                let _ = reporter.report_measurement(metrics);
            }
            Self::Normal { metrics, .. } => {
                let _ = reporter.report_measurement(metrics);
            }
            Self::Detailed { metrics, .. } => {
                let _ = reporter.report_measurement(metrics);
            }
        }
    }

    pub(crate) fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.merge_pending();
        match self {
            Self::Basic { metrics, .. } => metrics.terminal_snapshots(),
            Self::Normal { metrics, .. } => metrics.terminal_snapshots(),
            Self::Detailed { metrics, .. } => metrics.terminal_snapshots(),
        }
    }
}

/// Outgoing signal metric set emitted by the end node of a flow range.
#[metric_set(name = "flow.output", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowOutputMessageMetrics {
    /// Number of PData messages leaving the flow range.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// Outgoing item metric set emitted by the end node of a flow range.
#[metric_set(name = "flow.output", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowOutputItemsMetrics {
    /// Number of signal items (log records, spans, or metric data points) leaving the flow range.
    #[metric(unit = "{item}")]
    pub items: Counter<u64>,
}

/// Logical payload size emitted by the end node of a flow range.
#[metric_set(name = "flow.output", measurement_attributes = SignalAttributes)]
#[derive(Debug, Default, Clone)]
pub struct FlowOutputSizeMetrics {
    /// Logical payload bytes leaving the flow range.
    #[metric(unit = "By")]
    pub size: Counter<u64>,
}

/// Dropped signal metric set emitted by a decision node within a flow range.
#[metric_set(
    name = "flow.dropped",
    registration_attributes = FlowDecisionAttributes,
    measurement_attributes = SignalAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct FlowDroppedItemsMetrics {
    /// Number of signal items (log records, spans, or metric data points) a
    /// decision node chose to drop.
    #[metric(unit = "{item}")]
    pub items: Counter<u64>,
}

/// The decision node that dropped the items of a flow.
///
/// `flow.dropped.items` adds up across decision nodes: a dropped item never reaches a
/// later node, so in a linear flow the sum equals `flow.input.items - flow.output.items`.
/// There is deliberately no "kept" metric per node. Survivor counts of consecutive nodes
/// overlap, and the count for the whole flow is `flow.output.items`.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct FlowDecisionAttributes {
    /// Id of the decision node.
    #[attribute_key = "node.id"]
    pub node_id: String,
}

/// Index of a flow_metric within the pipeline's flow_metric table.
pub type FlowMetricId = usize;

pub(crate) const FLOW_SIGNAL_COUNT: usize = 3;
pub(crate) type FlowItemAccumulator = [u64; FLOW_SIGNAL_COUNT];

#[must_use]
pub(crate) const fn flow_signal_index(signal: SignalType) -> usize {
    match signal {
        SignalType::Traces => 0,
        SignalType::Metrics => 1,
        SignalType::Logs => 2,
    }
}

pub(crate) const FLOW_SIGNALS: [SignalType; FLOW_SIGNAL_COUNT] =
    [SignalType::Traces, SignalType::Metrics, SignalType::Logs];

bitflags::bitflags! {
    /// Flow measurements enabled for a processor effect handler.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FlowMetricInterests: u8 {
        /// Aggregate processor compute duration.
        const COMPUTE_DURATION = 1 << 0;
        /// Messages entering the flow.
        const INPUT_MESSAGES = 1 << 1;
        /// Items entering the flow.
        const INPUT_ITEMS = 1 << 2;
        /// Logical payload bytes entering the flow.
        const INPUT_SIZE = 1 << 3;
        /// Messages leaving the flow.
        const OUTPUT_MESSAGES = 1 << 4;
        /// Items leaving the flow.
        const OUTPUT_ITEMS = 1 << 5;
        /// Logical payload bytes leaving the flow.
        const OUTPUT_SIZE = 1 << 6;
        /// Items dropped by a decision node.
        const DROPPED_ITEMS = 1 << 7;
    }
}

/// Per-pipeline flow_metric state.
///
/// Holds the start/stop node lookup tables used during processor wiring.
/// Metric sets are cloned to the processor `EffectHandler` (local or
/// shared) at build time; reporting happens from the processor's own
/// telemetry path, not from this state.
pub(crate) struct PipelineFlowMetricState {
    /// Input message metric sets indexed by internal flow index.
    pub input_message_metrics: Vec<Option<MeasurementMetricSet<FlowInputMessageMetrics>>>,
    /// Consumed item metric sets indexed by internal flow index.
    pub input_items_metrics: Vec<Option<MeasurementMetricSet<FlowInputItemsMetrics>>>,
    /// Input size metric sets indexed by internal flow index.
    pub input_size_metrics: Vec<Option<MeasurementMetricSet<FlowInputSizeMetrics>>>,
    /// Duration metric sets indexed by internal flow index.
    pub duration_metrics: Vec<Option<FlowDurationMetricSet>>,
    /// Produced item metric sets indexed by internal flow index.
    pub output_items_metrics: Vec<Option<MeasurementMetricSet<FlowOutputItemsMetrics>>>,
    /// Output message metric sets indexed by internal flow index.
    pub output_message_metrics: Vec<Option<MeasurementMetricSet<FlowOutputMessageMetrics>>>,
    /// Output size metric sets indexed by internal flow index.
    pub output_size_metrics: Vec<Option<MeasurementMetricSet<FlowOutputSizeMetrics>>>,
    /// Mapping from node index -> flow metric index where this node is the end node.
    pub end_nodes: HashMap<usize, usize>,
    /// Mapping from node index -> flow metric index where this node is the start node.
    pub start_nodes: HashMap<usize, usize>,
    /// Decision-node candidates keyed by node index. A processor at one of
    /// these indices that declares the drop capability records
    /// `dropped.items` with its own `node.id`.
    /// Populated only for flows that enable the dropped metric, for every
    /// processor node within the flow's active range (start..=end).
    pub decision_candidates: HashMap<usize, DecisionCandidate>,
    /// Owns the flow entities with their metric sets, including those that
    /// [`DecisionCandidate::register`] adds, and releases them on drop.
    pub flows: Vec<EntityTelemetryGuard>,
}

/// A node that may record `dropped.items` for a flow.
#[derive(Clone)]
pub(crate) struct DecisionCandidate {
    flow_id: String,
    flow: EntityTelemetryHandle,
}

impl DecisionCandidate {
    /// Registers `dropped.items` of the flow for the decision node `node_id`.
    pub(crate) fn register(&self, node_id: &str) -> MeasurementMetricSet<FlowDroppedItemsMetrics> {
        FlowDroppedItemsMetrics::register(
            &self
                .flow
                .metric_set_registrar_for_entity(self.flow.entity_key()),
            &FlowDecisionAttributes {
                node_id: node_id.to_owned(),
            },
        )
    }
}

/// Start-side measurements for a node that begins a flow_metric range.
///
/// Groups the metric set and its accumulator so that they share the
/// `Option` on `FlowMetricState` -- non-start nodes pay no allocation for
/// either.
#[derive(Clone)]
pub(crate) struct InputFlowMetrics<ItemAccumulator> {
    /// Input message measurement, if enabled for this flow.
    pub input_messages: Option<(
        MeasurementMetricSet<FlowInputMessageMetrics>,
        ItemAccumulator,
    )>,
    /// Consumed item measurement, if enabled for this flow.
    pub input_items: Option<(MeasurementMetricSet<FlowInputItemsMetrics>, ItemAccumulator)>,
    /// Input size measurement, if enabled for this flow.
    pub input_size: Option<(MeasurementMetricSet<FlowInputSizeMetrics>, ItemAccumulator)>,
}

/// Stop-side measurements for a node that terminates a flow_metric range.
///
/// Groups the metric set and its accumulators so that they share the
/// `Option` on `FlowMetricState` -- non-stop nodes pay no allocation for
/// either.
#[derive(Clone)]
pub(crate) struct EndFlowMetrics<DurationMeasurement, ItemAccumulator> {
    /// Duration measurement, if enabled for this flow.
    pub duration: Option<DurationMeasurement>,
    /// Produced item measurement, if enabled for this flow.
    pub output_items: Option<(
        MeasurementMetricSet<FlowOutputItemsMetrics>,
        ItemAccumulator,
    )>,
    /// Output message measurement, if enabled for this flow.
    pub output_messages: Option<(
        MeasurementMetricSet<FlowOutputMessageMetrics>,
        ItemAccumulator,
    )>,
    /// Output size measurement, if enabled for this flow.
    pub output_size: Option<(MeasurementMetricSet<FlowOutputSizeMetrics>, ItemAccumulator)>,
}

/// Decision-side measurements for a node that records drop decisions
/// within a flow_metric range.
///
/// Groups the metric sets and their accumulators so that they share the
/// `Option` on `FlowMetricState` -- non-decision nodes pay no allocation for
/// either.
#[derive(Clone)]
pub(crate) struct DecisionFlowMetrics<ItemAccumulator> {
    /// Dropped item measurement, if enabled for this flow and this node is a
    /// decision node.
    pub dropped_items: Option<(
        MeasurementMetricSet<FlowDroppedItemsMetrics>,
        ItemAccumulator,
    )>,
}

/// Per-`EffectHandler` flow_metric state.
///
/// Groups the flow_metric-related fields that every processor
/// `EffectHandler` carries. Generic over the cell types used to store
/// the per-message send marker and the periodic-report accumulator --
/// the local (`!Send`) handler instantiates it with `Rc<Cell<_>>` /
/// `Cell<_>`, the shared (`Send + Sync`) handler with
/// `Arc<Mutex<_>>` / `Arc<Mutex<_>>`. The plain fields
/// (`is_start`, `active`) are identical in both instantiations and
/// live here once. Start- and stop-side state lives in
/// [`InputFlowMetrics`] and [`EndFlowMetrics`] and is `None` for nodes
/// that are not the corresponding endpoint of a flow_metric.
///
/// All fields are `pub(crate)` so the local/shared `EffectHandler`
/// methods can read and write them directly through the
/// `flow_metric.<field>` access path.
#[derive(Clone)]
pub(crate) struct FlowMetricState<Marker, DurationMeasurement, ItemAccumulator> {
    /// Marker for the most recent timing point on the current message's
    /// path through `process()`. Armed by `begin_process_timing` before
    /// each PData `process()` call and advanced by
    /// `take_elapsed_since_send_marker_ns` on each send. Stays `None`
    /// when flow_metrics are inactive on this pipeline; otherwise stays
    /// `Some(_)` once armed.
    pub last_send_marker: Marker,
    /// Whether this node is a flow metric start node.
    pub is_start: bool,
    /// Whether this node is a flow metric end node.
    pub is_end: bool,
    /// Whether this node is a decision node for some flow.
    pub is_decision: bool,
    /// Measurements enabled for this handler.
    pub interests: FlowMetricInterests,
    /// Whether any flow_metric is configured in this pipeline. Gates the
    /// per-message hook block (consumed item counting and periodic reporting).
    /// True even for count-only flows such as `dropped.items`.
    pub active: bool,
    /// Whether any flow in this pipeline tracks `compute.duration`, i.e.
    /// whether per-message send-marker timing is needed. When false,
    /// `begin_process_timing` is a no-op even if `active` is true (e.g. a
    /// `dropped.items`-only flow pays no `Instant::now()` cost).
    pub needs_timing: bool,
    /// Start-side measurements (metric set + accumulator).
    /// `None` when this node is not a flow_metric start node -- non-start
    /// nodes pay no allocation cost for the metric set or accumulator.
    pub input: InputFlowMetrics<ItemAccumulator>,
    /// End-side measurements.
    pub end: EndFlowMetrics<DurationMeasurement, ItemAccumulator>,
    /// Decision-side measurements (dropped).
    /// Leaving this as 'DecisionFlowMetrics' in case
    /// it will be used to represent other decision-related
    /// metrics like routing decisions.
    pub decision: DecisionFlowMetrics<ItemAccumulator>,
}

/// Concrete `FlowMetricState` for the local (`!Send`) `EffectHandler`.
pub(crate) type LocalFlowMetricState = FlowMetricState<
    Rc<Cell<Option<Instant>>>,
    RefCell<FlowDurationMeasurement>,
    Cell<FlowItemAccumulator>,
>;

/// Concrete `FlowMetricState` for the shared (`Send + Sync`)
/// `EffectHandler`.
pub(crate) type SharedFlowMetricState = FlowMetricState<
    Arc<Mutex<Option<Instant>>>,
    Arc<Mutex<FlowDurationMeasurement>>,
    Arc<Mutex<FlowItemAccumulator>>,
>;

impl Default for LocalFlowMetricState {
    fn default() -> Self {
        Self {
            last_send_marker: Rc::new(Cell::new(None)),
            is_start: false,
            is_end: false,
            is_decision: false,
            interests: FlowMetricInterests::empty(),
            active: false,
            needs_timing: false,
            input: InputFlowMetrics {
                input_messages: None,
                input_items: None,
                input_size: None,
            },
            end: EndFlowMetrics {
                duration: None,
                output_messages: None,
                output_items: None,
                output_size: None,
            },
            decision: DecisionFlowMetrics {
                dropped_items: None,
            },
        }
    }
}

impl Default for SharedFlowMetricState {
    fn default() -> Self {
        Self {
            last_send_marker: Arc::new(Mutex::new(None)),
            is_start: false,
            is_end: false,
            is_decision: false,
            interests: FlowMetricInterests::empty(),
            active: false,
            needs_timing: false,
            input: InputFlowMetrics {
                input_messages: None,
                input_items: None,
                input_size: None,
            },
            end: EndFlowMetrics {
                duration: None,
                output_messages: None,
                output_items: None,
                output_size: None,
            },
            decision: DecisionFlowMetrics {
                dropped_items: None,
            },
        }
    }
}

/// Build flow_metric state from the telemetry policy configuration.
///
/// Resolves flow_metric start/stop node names to node indices, validates
/// that endpoints are processor nodes (local or shared; receivers and
/// exporters are rejected) and ranges don't overlap, registers metric
/// entities, and builds the lookup tables used for processor wiring.
///
/// FlowMetrics are explicit opt-in via the telemetry policy YAML and require
/// no separate metric-level gating. When configured, the engine wires both
/// item-count and duration accumulation for the declared range.
///
/// Returns `Err(Error::ConfigError(InvalidUserConfig))` if any flow_metric
/// references an unknown node, has a non-processor endpoint, or overlaps
/// with another flow_metric -- these are configuration mistakes that should
/// fail pipeline startup rather than be silently skipped.
pub(crate) fn build_flow_metric_state(
    telemetry_policy: &TelemetryPolicy,
    node_name_to_index: &HashMap<String, usize>,
    processor_indices: &HashSet<usize>,
    pipeline_context: &PipelineContext,
    pipeline_connections: &[(usize, usize)],
) -> Result<PipelineFlowMetricState, crate::error::Error> {
    let mut input_message_metrics = Vec::new();
    let mut input_items_metrics = Vec::new();
    let mut input_size_metrics = Vec::new();
    let mut duration_metrics = Vec::new();
    let mut output_items_metrics = Vec::new();
    let mut output_message_metrics = Vec::new();
    let mut output_size_metrics = Vec::new();
    let mut end_nodes: HashMap<usize, usize> = HashMap::new();
    let mut start_nodes: HashMap<usize, usize> = HashMap::new();
    let mut decision_candidates: HashMap<usize, DecisionCandidate> = HashMap::new();

    let mut flows = Vec::with_capacity(telemetry_policy.flow_metrics.len());
    let adjacency = build_adjacency(pipeline_connections);

    // Collect resolved (start, end, name) triples for the graph-based
    // interleave check that runs after all flow metrics are registered.
    let mut resolved_ranges: Vec<(usize, usize, String)> = Vec::new();

    for flow_config in &telemetry_policy.flow_metrics {
        let start_idx = node_name_to_index
            .get(&flow_config.bounds.start_node)
            .copied();
        let end_idx = node_name_to_index
            .get(&flow_config.bounds.end_node)
            .copied();

        let (Some(start_idx), Some(end_idx)) = (start_idx, end_idx) else {
            return Err(invalid_flow_metric_config(format!(
                "flow metric `{}` references unknown node(s): start=`{}`, end=`{}`",
                flow_config.id, flow_config.bounds.start_node, flow_config.bounds.end_node
            )));
        };

        if !processor_indices.contains(&start_idx) || !processor_indices.contains(&end_idx) {
            return Err(invalid_flow_metric_config(format!(
                "flow metric `{}` start/end nodes must be processors: start=`{}`, end=`{}`",
                flow_config.id, flow_config.bounds.start_node, flow_config.bounds.end_node
            )));
        }

        if start_nodes.contains_key(&start_idx)
            || end_nodes.contains_key(&start_idx)
            || start_nodes.contains_key(&end_idx)
            || end_nodes.contains_key(&end_idx)
        {
            return Err(invalid_flow_metric_config(format!(
                "flow metric `{}` overlaps with another flow metric (non-overlapping ranges only): start=`{}`, end=`{}`",
                flow_config.id, flow_config.bounds.start_node, flow_config.bounds.end_node
            )));
        }

        let registry = pipeline_context.metrics_registry();
        let entity_key = registry.register_typed_entity(
            Flow {
                id: flow_config.id.clone(),
                start_node: flow_config.bounds.start_node.clone(),
                end_node: flow_config.bounds.end_node.clone(),
                purpose: flow_config.purpose.clone().unwrap_or_default(),
                pipeline_instance: pipeline_context.instance_entities().instance,
            },
            &[],
        );
        let flow = EntityTelemetryHandle::new(registry, entity_key);
        flows.push(EntityTelemetryGuard::new(flow.clone()));
        let registrar = flow.metric_set_registrar_for_entity(entity_key);
        let input_message_metric = flow_config
            .has(FlowMetric::InputMessages)
            .then(|| FlowInputMessageMetrics::register(&registrar));
        let input_items_metric = flow_config
            .has(FlowMetric::InputItems)
            .then(|| FlowInputItemsMetrics::register(&registrar));
        let input_size_metric = flow_config
            .has(FlowMetric::InputSize)
            .then(|| FlowInputSizeMetrics::register(&registrar));
        let duration_metric = if flow_config.has(FlowMetric::ComputeDuration) {
            Some(match flow_config.duration_distribution {
                DistributionTier::Basic => {
                    FlowDurationMetricSet::Basic(FlowDurationBasicMetrics::register(&registrar))
                }
                DistributionTier::Normal => {
                    FlowDurationMetricSet::Normal(FlowDurationNormalMetrics::register(&registrar))
                }
                DistributionTier::Detailed => FlowDurationMetricSet::Detailed(
                    FlowDurationDetailedMetrics::register(&registrar),
                ),
            })
        } else {
            None
        };
        let output_message_metric = flow_config
            .has(FlowMetric::OutputMessages)
            .then(|| FlowOutputMessageMetrics::register(&registrar));
        let output_items_metric = flow_config
            .has(FlowMetric::OutputItems)
            .then(|| FlowOutputItemsMetrics::register(&registrar));
        let output_size_metric = flow_config
            .has(FlowMetric::OutputSize)
            .then(|| FlowOutputSizeMetrics::register(&registrar));

        // Register drop decision candidates for every processor node
        // within this flow's active range (inclusive of start and end). A
        // processor at one of these indices that declares the drop
        // capability records `dropped.items` attributed to itself. A decision
        // node must belong to at most one flow -- otherwise its single dropped
        // count could not be unambiguously attributed to one `flow.id`. The
        // pairwise overlap check below only rejects shared start/end nodes, so
        // we explicitly reject shared interior nodes here (e.g. fan-in/merge
        // topologies where two ranges meet at a node).
        if flow_config.has(FlowMetric::DroppedItems) {
            let (mut range_nodes, _) = active_range(start_idx, end_idx, &adjacency);
            let _ = range_nodes.insert(start_idx);
            let _ = range_nodes.insert(end_idx);
            for node_idx in range_nodes {
                if processor_indices.contains(&node_idx) {
                    if let Some(existing) = decision_candidates.get(&node_idx) {
                        return Err(invalid_flow_metric_config(format!(
                            "flow metric `{}` shares decision node `{}` with flow metric `{}`: a decision node may belong to at most one flow",
                            flow_config.id,
                            node_name_to_index
                                .iter()
                                .find(|&(_, &idx)| idx == node_idx)
                                .map_or("<unknown>", |(name, _)| name.as_str()),
                            existing.flow_id,
                        )));
                    }
                    let _ = decision_candidates.insert(
                        node_idx,
                        DecisionCandidate {
                            flow_id: flow_config.id.clone(),
                            flow: flow.clone(),
                        },
                    );
                }
            }
        }

        let id = duration_metrics.len();
        input_message_metrics.push(input_message_metric);
        input_items_metrics.push(input_items_metric);
        input_size_metrics.push(input_size_metric);
        duration_metrics.push(duration_metric);
        output_items_metrics.push(output_items_metric);
        output_message_metrics.push(output_message_metric);
        output_size_metrics.push(output_size_metric);
        let _ = end_nodes.insert(end_idx, id);
        let _ = start_nodes.insert(start_idx, id);
        resolved_ranges.push((start_idx, end_idx, flow_config.id.clone()));
    }

    if !resolved_ranges.is_empty() {
        validate_metric_ranges(&resolved_ranges, &adjacency)?;
    }

    Ok(PipelineFlowMetricState {
        input_message_metrics,
        input_items_metrics,
        input_size_metrics,
        duration_metrics,
        output_items_metrics,
        output_message_metrics,
        output_size_metrics,
        end_nodes,
        start_nodes,
        decision_candidates,
        flows,
    })
}

fn invalid_flow_metric_config(error: String) -> crate::error::Error {
    crate::error::Error::ConfigError(Box::new(
        otel_arrow_dfe_config::error::Error::InvalidUserConfig { error },
    ))
}

/// Compute the "active range" of a flow metric: the set of node indices
/// reachable from "start" via the forward adjacency list, stopping
/// expansion at "end".
fn active_range(
    start: usize,
    end: usize,
    adjacency: &HashMap<usize, Vec<usize>>,
) -> (HashSet<usize>, bool) {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    let _ = visited.insert(start);
    queue.push_back(start);

    while let Some(node) = queue.pop_front() {
        if node == end {
            continue;
        }
        if let Some(neighbors) = adjacency.get(&node) {
            for &next in neighbors {
                if visited.insert(next) {
                    queue.push_back(next);
                }
            }
        }
    }

    // The end node does not alter the accumulator for this
    // flow metric range.
    let end_reachable = visited.remove(&end);
    (visited, end_reachable)
}

/// Validate flow metric ranges. We can fail range validation for one of two reasons:
/// 1. The ranges interleave, meaning the start node of one range falls within the
///    other's active range.
/// 2. The end node of a metric is not reachable from its start node.
fn validate_metric_ranges(
    ranges: &[(usize, usize, String)],
    adjacency: &HashMap<usize, Vec<usize>>,
) -> Result<(), crate::error::Error> {
    // Pre-compute the active range for each flow metric, rejecting any
    // whose end node is not reachable from its start node.
    let mut active_ranges: Vec<HashSet<usize>> = Vec::with_capacity(ranges.len());
    for &(start, end, ref name) in ranges {
        let (set, end_reachable) = active_range(start, end, adjacency);
        if !end_reachable {
            return Err(invalid_flow_metric_config(format!(
                "flow metric `{name}` end node is not reachable from its start node"
            )));
        }
        active_ranges.push(set);
    }

    // Pairwise check: does any flow metric's start fall inside another's
    // active range?
    for i in 0..ranges.len() {
        for j in (i + 1)..ranges.len() {
            let (start_j, _, ref name_j) = ranges[j];
            if active_ranges[i].contains(&start_j) {
                return Err(invalid_flow_metric_config(format!(
                    "flow metric `{}` interleaves with `{}`: \
                     start node of `{}` is reachable from start of `{}` \
                     before reaching its end node",
                    name_j, ranges[i].2, name_j, ranges[i].2,
                )));
            }
            let (start_i, _, ref name_i) = ranges[i];
            if active_ranges[j].contains(&start_i) {
                return Err(invalid_flow_metric_config(format!(
                    "flow metric `{}` interleaves with `{}`: \
                     start node of `{}` is reachable from start of `{}` \
                     before reaching its end node",
                    name_i, name_j, name_i, name_j,
                )));
            }
        }
    }
    Ok(())
}

/// Build a forward-edge adjacency list from a flat edge list.
fn build_adjacency(edges: &[(usize, usize)]) -> HashMap<usize, Vec<usize>> {
    let mut adj: HashMap<usize, Vec<usize>> = HashMap::new();
    for &(src, dst) in edges {
        adj.entry(src).or_default().push(dst);
    }
    adj
}

/// Saturating cast of `u128` nanoseconds to `u64`.
///
/// Used by EffectHandlers when computing elapsed durations between
/// `Instant`s for flow_metric accumulation.
#[inline]
#[must_use]
pub fn nanos_u64(ns: u128) -> u64 {
    ns.min(u128::from(u64::MAX)) as u64
}

impl PipelineFlowMetricState {
    /// Create an empty flow_metric state (no flow_metrics configured).
    #[must_use]
    #[allow(dead_code)]
    pub fn empty() -> Self {
        Self {
            input_message_metrics: Vec::new(),
            input_items_metrics: Vec::new(),
            input_size_metrics: Vec::new(),
            duration_metrics: Vec::new(),
            output_items_metrics: Vec::new(),
            output_message_metrics: Vec::new(),
            output_size_metrics: Vec::new(),
            end_nodes: HashMap::new(),
            start_nodes: HashMap::new(),
            decision_candidates: HashMap::new(),
            flows: Vec::new(),
        }
    }

    /// Returns `true` if any flow_metrics are configured.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.input_message_metrics.iter().any(Option::is_some)
            || self.input_items_metrics.iter().any(Option::is_some)
            || self.input_size_metrics.iter().any(Option::is_some)
            || self.duration_metrics.iter().any(Option::is_some)
            || self.output_items_metrics.iter().any(Option::is_some)
            || self.output_message_metrics.iter().any(Option::is_some)
            || self.output_size_metrics.iter().any(Option::is_some)
            || !self.decision_candidates.is_empty()
    }

    /// Returns `true` if any flow tracks `compute.duration`, i.e. whether
    /// per-message send-marker timing (`Instant::now()`) is needed.
    ///
    /// Distinct from [`is_active`](Self::is_active): a count-only flow (e.g.
    /// `dropped.items`) is active but needs no timing, so it must not pay
    /// the per-message `Instant::now()` cost.
    #[must_use]
    pub fn needs_timing(&self) -> bool {
        self.duration_metrics.iter().any(Option::is_some)
    }
}

#[cfg(test)]
impl FlowDurationMeasurement {
    pub(crate) fn pending_summary(&self, signal: SignalType) -> (u64, f64, f64, f64) {
        let index = flow_signal_index(signal);
        match self {
            Self::Basic { accumulator, .. } => {
                let value = accumulator[index].get();
                (value.count, value.sum, value.min, value.max)
            }
            Self::Normal { accumulator, .. } => accumulator[index].get().summary(),
            Self::Detailed { accumulator, .. } => accumulator[index].get().summary(),
        }
    }

    pub(crate) fn reported_summary(&self, signal: SignalType) -> (u64, f64, f64, f64) {
        match self {
            Self::Basic { metrics, .. } => {
                let value = metrics.get(SignalAttributes { signal }).duration.get();
                (value.count, value.sum, value.min, value.max)
            }
            Self::Normal { metrics, .. } => metrics
                .get(SignalAttributes { signal })
                .duration
                .get()
                .summary(),
            Self::Detailed { metrics, .. } => metrics
                .get(SignalAttributes { signal })
                .duration
                .get()
                .summary(),
        }
    }

    pub(crate) fn is_empty(&self, signal: SignalType) -> bool {
        self.pending_summary(signal).0 == 0
    }

    pub(crate) fn accumulator_address(&self) -> *const () {
        match self {
            Self::Basic { accumulator, .. } => accumulator.as_ptr().cast(),
            Self::Normal { accumulator, .. } => accumulator.as_ptr().cast(),
            Self::Detailed { accumulator, .. } => accumulator.as_ptr().cast(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::InstanceOwner;
    use crate::testing::{register_test_flow, register_test_instance, test_pipeline_ctx};
    use otel_arrow_dfe_telemetry::attributes::AttributeValue;
    use otel_arrow_dfe_telemetry::descriptor::Instrument;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::collections::BTreeMap;

    fn duration_instrument(metrics: &FlowDurationMetricSet) -> Instrument {
        let attrs = SignalAttributes {
            signal: SignalType::Logs,
        };
        match metrics {
            FlowDurationMetricSet::Basic(metrics) => {
                metrics.get(attrs).descriptor().metrics[0].instrument
            }
            FlowDurationMetricSet::Normal(metrics) => {
                metrics.get(attrs).descriptor().metrics[0].instrument
            }
            FlowDurationMetricSet::Detailed(metrics) => {
                metrics.get(attrs).descriptor().metrics[0].instrument
            }
        }
    }

    fn one_flow_metric_state(tier: DistributionTier) -> PipelineFlowMetricState {
        let (mut ctx, _) = test_pipeline_ctx();
        let entity_key = register_test_flow(&mut ctx);
        let registrar = ctx.metric_set_registrar_for_entity(entity_key);
        let input_items_metric = FlowInputItemsMetrics::register(&registrar);
        let duration_metric = match tier {
            DistributionTier::Basic => {
                FlowDurationMetricSet::Basic(FlowDurationBasicMetrics::register(&registrar))
            }
            DistributionTier::Normal => {
                FlowDurationMetricSet::Normal(FlowDurationNormalMetrics::register(&registrar))
            }
            DistributionTier::Detailed => {
                FlowDurationMetricSet::Detailed(FlowDurationDetailedMetrics::register(&registrar))
            }
        };
        let output_items_metric = FlowOutputItemsMetrics::register(&registrar);
        PipelineFlowMetricState {
            input_message_metrics: vec![None],
            input_items_metrics: vec![Some(input_items_metric)],
            input_size_metrics: vec![None],
            duration_metrics: vec![Some(duration_metric)],
            output_items_metrics: vec![Some(output_items_metric)],
            output_message_metrics: vec![None],
            output_size_metrics: vec![None],
            end_nodes: HashMap::from([(2, 0)]),
            start_nodes: HashMap::from([(0, 0)]),
            decision_candidates: HashMap::new(),
            flows: Vec::new(),
        }
    }

    /// Scenario: a pipeline has no configured flow metric sets.
    /// Guarantees: the flow metric state remains inactive.
    #[test]
    fn empty_state_is_inactive() {
        let state = PipelineFlowMetricState::empty();
        assert!(!state.is_active());
    }

    /// Scenario: a pipeline has at least one configured flow metric set.
    /// Guarantees: the flow metric state is active.
    #[test]
    fn nonempty_state_is_active() {
        let state = one_flow_metric_state(DistributionTier::Normal);
        assert!(state.is_active());
    }

    /// Scenario: Compute-duration observations are recorded at each configured tier.
    /// Guarantees: Every tier retains identical count, sum, min, and max statistics.
    #[test]
    fn duration_tiers_preserve_summary_statistics() {
        for tier in [
            DistributionTier::Basic,
            DistributionTier::Normal,
            DistributionTier::Detailed,
        ] {
            let mut state = one_flow_metric_state(tier);
            let metrics = state.duration_metrics[0].take().unwrap();
            let mut duration = metrics.into_measurement();
            duration.record(SignalType::Logs, 100.0);
            duration.record(SignalType::Logs, 200.0);

            let (count, sum, min, max) = duration.pending_summary(SignalType::Logs);
            assert_eq!(count, 2, "tier: {tier:?}");
            assert!((min - 100.0).abs() < f64::EPSILON, "tier: {tier:?}");
            assert!((max - 200.0).abs() < f64::EPSILON, "tier: {tier:?}");
            assert!((sum - 300.0).abs() < f64::EPSILON, "tier: {tier:?}");
        }
    }

    /// Scenario: Each supported duration tier registers its typed metric set.
    /// Guarantees: Basic declares an MMSC descriptor and bucketed tiers declare exponential histograms.
    #[test]
    fn duration_tiers_register_matching_descriptors() {
        for (tier, expected) in [
            (DistributionTier::Basic, Instrument::Mmsc),
            (DistributionTier::Normal, Instrument::ExponentialHistogram),
            (DistributionTier::Detailed, Instrument::ExponentialHistogram),
        ] {
            let state = one_flow_metric_state(tier);
            let duration = state.duration_metrics[0].as_ref().unwrap();
            assert_eq!(duration_instrument(duration), expected, "tier: {tier:?}");
        }
    }

    /// Scenario: Each duration tier records through the runtime accumulator and reports a snapshot.
    /// Guarantees: The descriptor, distribution value, summary, and delta reset all retain the selected tier.
    #[test]
    fn duration_tiers_report_matching_distribution_values() {
        for (tier, expected_instrument, expected_tier) in [
            (DistributionTier::Basic, Instrument::Mmsc, "basic"),
            (
                DistributionTier::Normal,
                Instrument::ExponentialHistogram,
                "normal",
            ),
            (
                DistributionTier::Detailed,
                Instrument::ExponentialHistogram,
                "detailed",
            ),
        ] {
            let mut state = one_flow_metric_state(tier);
            let metrics = state.duration_metrics[0].take().unwrap();
            let mut measurement = metrics.into_measurement();
            measurement.record(SignalType::Logs, 1.25);
            measurement.record(SignalType::Logs, 2.75);

            let (snapshot_rx, mut reporter) = MetricsReporter::create_new_and_receiver(1);
            measurement.report(&mut reporter);

            assert!(measurement.is_empty(SignalType::Logs), "tier: {tier:?}");
            let snapshot = snapshot_rx.try_recv().expect("duration snapshot");
            assert_eq!(
                snapshot.descriptor().metrics[0].instrument,
                expected_instrument
            );
            let [MetricValue::Distribution(value)] = snapshot.get_metrics() else {
                panic!("expected one distribution value");
            };
            assert_eq!(value.tier_name(), expected_tier);
            assert_eq!(value.summary(), (2, 4.0, 1.25, 2.75));
        }
    }

    /// Scenario: Duration measurements are collected repeatedly at each supported tier.
    /// Guarantees: Collection resets entries in place and retains the boxed accumulator allocation.
    #[test]
    fn duration_tiers_reuse_accumulator_allocation() {
        for tier in [
            DistributionTier::Basic,
            DistributionTier::Normal,
            DistributionTier::Detailed,
        ] {
            let mut state = one_flow_metric_state(tier);
            let metrics = state.duration_metrics[0].take().unwrap();
            let mut measurement = metrics.into_measurement();
            let accumulator_address = measurement.accumulator_address();
            let (_snapshot_rx, mut reporter) = MetricsReporter::create_new_and_receiver(2);

            measurement.record(SignalType::Logs, 1.0);
            measurement.report(&mut reporter);
            assert_eq!(
                measurement.accumulator_address(),
                accumulator_address,
                "tier: {tier:?}"
            );

            measurement.report(&mut reporter);
            assert_eq!(
                measurement.accumulator_address(),
                accumulator_address,
                "tier: {tier:?}"
            );
        }
    }

    /// Scenario: input and output items are recorded for one signal bucket.
    /// Guarantees: each counter accumulates its item total independently.
    #[test]
    fn direct_record_increments_items() {
        let mut state = one_flow_metric_state(DistributionTier::Normal);
        state.input_items_metrics[0]
            .as_mut()
            .unwrap()
            .with(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .add(10);
        state.input_items_metrics[0]
            .as_mut()
            .unwrap()
            .with(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .add(20);
        state.output_items_metrics[0]
            .as_mut()
            .unwrap()
            .with(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .add(7);
        state.output_items_metrics[0]
            .as_mut()
            .unwrap()
            .with(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .add(8);

        let input = state.input_items_metrics[0]
            .as_mut()
            .unwrap()
            .get(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .get();
        assert_eq!(input, 30);

        let output = state.output_items_metrics[0]
            .as_mut()
            .unwrap()
            .get(SignalAttributes {
                signal: SignalType::Logs,
            })
            .items
            .get();
        assert_eq!(output, 15);
    }

    // -- build_flow_metric_state validation tests --

    use otel_arrow_dfe_config::policy::{
        FlowBounds, FlowMetric, FlowMetricConfig, TelemetryPolicy,
    };

    fn instance_ctx() -> (PipelineContext, InstanceOwner) {
        let (mut ctx, _) = test_pipeline_ctx();
        let instance = register_test_instance(&mut ctx);
        (ctx, instance)
    }

    fn policy_with(flow_metrics: Vec<FlowMetricConfig>) -> TelemetryPolicy {
        TelemetryPolicy {
            flow_metrics,
            ..TelemetryPolicy::default()
        }
    }

    fn sw(name: &str, start: &str, stop: &str) -> FlowMetricConfig {
        FlowMetricConfig {
            id: name.to_string(),
            bounds: FlowBounds {
                start_node: start.to_string(),
                end_node: stop.to_string(),
            },
            metrics: None,
            duration_distribution: DistributionTier::Normal,
            purpose: None,
        }
    }

    /// Asserts that `err` is `Error::ConfigError(InvalidUserConfig)` whose
    /// message mentions the given flow_metric name.
    fn assert_invalid_user_config(err: &crate::error::Error, sw_name: &str) {
        match err {
            crate::error::Error::ConfigError(boxed) => match boxed.as_ref() {
                otel_arrow_dfe_config::error::Error::InvalidUserConfig { error } => {
                    assert!(
                        error.contains(sw_name),
                        "expected error to mention `{sw_name}`, got: {error}"
                    );
                }
                other => panic!("expected InvalidUserConfig, got: {other:?}"),
            },
            other => panic!("expected ConfigError(InvalidUserConfig), got: {other:?}"),
        }
    }

    /// Helper: build name->index and processor_indices for a set of node
    /// names.  All nodes are processors unless listed in `non_processors`.
    fn test_maps(
        all_nodes: &[&str],
        non_processors: &[&str],
    ) -> (HashMap<String, usize>, HashSet<usize>) {
        let name_to_index: HashMap<String, usize> = all_nodes
            .iter()
            .enumerate()
            .map(|(i, &n)| (n.to_string(), i))
            .collect();
        let processor_indices: HashSet<usize> = all_nodes
            .iter()
            .enumerate()
            .filter(|&(_, &n)| !non_processors.contains(&n))
            .map(|(i, _)| i)
            .collect();
        (name_to_index, processor_indices)
    }

    /// Helper: build a flat edge list from `(from, to)` string pairs,
    /// resolving names through the provided `name_to_index` map.
    fn test_edges(
        edges: &[(&str, &str)],
        name_to_index: &HashMap<String, usize>,
    ) -> Vec<(usize, usize)> {
        edges
            .iter()
            .filter_map(|&(from, to)| {
                let src = *name_to_index.get(from)?;
                let dst = *name_to_index.get(to)?;
                Some((src, dst))
            })
            .collect()
    }

    #[test]
    fn valid_flow_metric_is_registered() {
        let (ctx, _instance) = instance_ctx();
        // Shared processors are accepted because the caller in runtime_pipeline
        // includes them in `processor_indices`; this validator is kind-agnostic.
        let (names, procs) = test_maps(&["a", "b", "c"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "c")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("valid config should build");

        assert_eq!(state.duration_metrics.len(), 1);
        assert!(state.start_nodes.contains_key(&0)); // "a" = index 0
        assert_eq!(state.end_nodes.get(&2), Some(&0)); // "c" = index 2
    }

    #[test]
    fn duration_only_registers_only_duration_metric_set() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b"], &[]);
        let edges = test_edges(&[("a", "b")], &names);
        let mut flow = sw("duration_only", "a", "b");
        flow.metrics = Some(vec![FlowMetric::ComputeDuration]);
        let policy = policy_with(vec![flow]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("duration-only config should build");

        assert!(state.duration_metrics[0].is_some());
        assert!(state.input_message_metrics[0].is_none());
        assert!(state.input_items_metrics[0].is_none());
        assert!(state.input_size_metrics[0].is_none());
        assert!(state.output_message_metrics[0].is_none());
        assert!(state.output_items_metrics[0].is_none());
        assert!(state.output_size_metrics[0].is_none());
    }

    /// Scenario: Flow duration is configured at each supported distribution tier.
    /// Guarantees: Runtime registration selects the matching typed metric set and descriptor.
    #[test]
    fn duration_distribution_selects_matching_metric_set() {
        for (tier, expected) in [
            (DistributionTier::Basic, Instrument::Mmsc),
            (DistributionTier::Normal, Instrument::ExponentialHistogram),
            (DistributionTier::Detailed, Instrument::ExponentialHistogram),
        ] {
            let (ctx, _instance) = instance_ctx();
            let (names, procs) = test_maps(&["a", "b"], &[]);
            let edges = test_edges(&[("a", "b")], &names);
            let mut flow = sw("duration", "a", "b");
            flow.metrics = Some(vec![FlowMetric::ComputeDuration]);
            flow.duration_distribution = tier;

            let state =
                build_flow_metric_state(&policy_with(vec![flow]), &names, &procs, &ctx, &edges)
                    .expect("supported duration tier should build");

            assert_eq!(
                duration_instrument(state.duration_metrics[0].as_ref().unwrap()),
                expected,
                "tier: {tier:?}"
            );
        }
    }

    /// Scenario: Two flows use duration tiers with different OTLP data types.
    /// Guarantees: Existing flow attributes keep their `flow.compute.duration` streams in distinct scope identities.
    #[test]
    fn mixed_duration_types_have_distinct_flow_scopes() {
        let (ctx, _instance) = instance_ctx();
        let registry = ctx.metrics_registry();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("c", "d")], &names);
        let mut basic = sw("basic_flow", "a", "b");
        basic.metrics = Some(vec![FlowMetric::ComputeDuration]);
        basic.duration_distribution = DistributionTier::Basic;
        let mut normal = sw("normal_flow", "c", "d");
        normal.metrics = Some(vec![FlowMetric::ComputeDuration]);
        normal.duration_distribution = DistributionTier::Normal;

        let _state = build_flow_metric_state(
            &policy_with(vec![basic, normal]),
            &names,
            &procs,
            &ctx,
            &edges,
        )
        .expect("mixed duration tiers should build");

        let mut scopes = Vec::new();
        registry.visit_metrics_and_reset_with_zeroes(
            |descriptor, attrs, _| {
                if descriptor.name != "flow.compute" {
                    return;
                }
                let flow_id = attrs
                    .iter_attributes()
                    .find_map(|(key, value)| {
                        (key == "flow.id").then(|| match value.as_ref() {
                            AttributeValue::String(value) => value.clone(),
                            other => panic!("flow.id must be a string, got {other:?}"),
                        })
                    })
                    .expect("flow.compute scope must include flow.id");
                scopes.push((flow_id, descriptor.metrics[0].instrument));
            },
            true,
        );
        scopes.sort_by(|left, right| left.0.cmp(&right.0));
        scopes.dedup();

        assert_eq!(
            scopes,
            [
                ("basic_flow".to_string(), Instrument::Mmsc),
                ("normal_flow".to_string(), Instrument::ExponentialHistogram),
            ]
        );
    }

    /// Scenario: A count-only flow specifies a duration distribution.
    /// Guarantees: No duration metric set or accumulator is allocated when compute duration is disabled.
    #[test]
    fn duration_distribution_does_not_allocate_when_duration_is_disabled() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b"], &[]);
        let edges = test_edges(&[("a", "b")], &names);
        let mut flow = sw("items", "a", "b");
        flow.metrics = Some(vec![FlowMetric::InputItems]);
        flow.duration_distribution = DistributionTier::Detailed;

        let state = build_flow_metric_state(&policy_with(vec![flow]), &names, &procs, &ctx, &edges)
            .expect("count-only flow should build");

        assert!(state.duration_metrics[0].is_none());
    }

    #[test]
    fn dropped_registers_decision_candidates_for_range_processors() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c")], &names);
        let mut flow = sw("decisions", "a", "c");
        flow.metrics = Some(vec![FlowMetric::DroppedItems]);
        let policy = policy_with(vec![flow]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("dropped config should build");

        // Every processor node in the range a..=c is a decision candidate.
        assert_eq!(state.decision_candidates.len(), 3);
        for idx in [0usize, 1, 2] {
            let candidate = state
                .decision_candidates
                .get(&idx)
                .expect("each range node should be a candidate");
            assert_eq!(candidate.flow_id, "decisions");
        }
        assert!(state.is_active());
    }

    #[test]
    fn no_dropped_means_no_decision_candidates() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b"], &[]);
        let edges = test_edges(&[("a", "b")], &names);
        let mut flow = sw("duration_only", "a", "b");
        flow.metrics = Some(vec![FlowMetric::ComputeDuration]);
        let policy = policy_with(vec![flow]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("config should build");

        assert!(state.decision_candidates.is_empty());
    }

    #[test]
    fn single_node_flow_is_supported() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["solo"], &[]);
        let mut flow = sw("single", "solo", "solo");
        flow.metrics = Some(vec![FlowMetric::DroppedItems]);
        let policy = policy_with(vec![flow]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .expect("single-node flow should build");

        assert_eq!(state.decision_candidates.len(), 1);
        assert!(state.decision_candidates.contains_key(&0));
    }

    #[test]
    fn shared_interior_decision_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        // Fan-in/merge topology: two ranges meet at interior node `m`.
        // a -> m -> b  and  c -> m -> d. Neither range contains the other's
        // start node, so the interleave check passes -- but both ranges include
        // `m`, which would otherwise silently overwrite the decision candidate.
        let (names, procs) = test_maps(&["a", "c", "m", "b", "d"], &[]);
        let edges = test_edges(&[("a", "m"), ("c", "m"), ("m", "b"), ("m", "d")], &names);
        let mut flow1 = sw("flow1", "a", "b");
        flow1.metrics = Some(vec![FlowMetric::DroppedItems]);
        let mut flow2 = sw("flow2", "c", "d");
        flow2.metrics = Some(vec![FlowMetric::DroppedItems]);
        let policy = policy_with(vec![flow1, flow2]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("shared interior decision node should be rejected");
        assert_invalid_user_config(&err, "flow2");
    }

    #[test]
    fn unknown_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b"], &[]);
        let policy = policy_with(vec![sw("sw1", "a", "missing")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn non_processor_start_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["recv", "proc1", "proc2"], &["recv"]);
        let policy = policy_with(vec![sw("sw1", "recv", "proc2")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn non_processor_end_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["proc1", "proc2", "exp"], &["exp"]);
        let policy = policy_with(vec![sw("sw1", "proc1", "exp")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn shared_start_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        // Two flow_metrics share "a" as start node.
        let policy = policy_with(vec![sw("sw1", "a", "b"), sw("sw2", "a", "d")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn shared_end_node_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        // Two flow_metrics share "d" as stop node.
        let policy = policy_with(vec![sw("sw1", "a", "d"), sw("sw2", "c", "d")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn stop_of_one_is_start_of_another_is_rejected() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c"], &[]);
        let policy = policy_with(vec![sw("sw1", "a", "b"), sw("sw2", "b", "c")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .err()
            .expect("expected Err");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn disjoint_flow_metrics_are_both_registered() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        // Non-overlapping: a->b and c->d.
        let policy = policy_with(vec![sw("sw1", "a", "b"), sw("sw2", "c", "d")]);

        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d")], &names);
        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("disjoint config should build");

        assert_eq!(state.duration_metrics.len(), 2);
        assert!(state.start_nodes.contains_key(&0)); // "a"
        assert!(state.start_nodes.contains_key(&2)); // "c"
        assert_eq!(state.end_nodes.get(&1), Some(&0)); // "b" -> sw1
        assert_eq!(state.end_nodes.get(&3), Some(&1)); // "d" -> sw2
    }

    // Validation of flow metric interleaving detection.

    #[test]
    fn interleaved_distinct_endpoints_linear_path_is_rejected() {
        // Toplogy: a -> b -> c -> d
        // Flow metrics: a->c and b->d
        // Vanilla interleaving on linear path. Should fail validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "c"), sw("sw2", "b", "d")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for interleaved ranges");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn interleaved_reverse_order_is_rejected() {
        // Toplogy: a -> b -> c -> d
        // Flow metrics: a->c and b->d
        // Vanilla interleaving on linear path, but with reverse declaration order. Should fail validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d")], &names);
        let policy = policy_with(vec![sw("sw1", "b", "d"), sw("sw2", "a", "c")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for interleaved ranges");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn disjoint_on_linear_path_is_accepted() {
        // Topology: a -> b -> c -> d -> e -> f
        // Flow metrics: a->c and d->f
        // Fully disjoint. Should pass validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d", "e", "f"], &[]);
        let edges = test_edges(
            &[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e"), ("e", "f")],
            &names,
        );
        let policy = policy_with(vec![sw("sw1", "a", "c"), sw("sw2", "d", "f")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("disjoint ranges should build");

        assert_eq!(state.duration_metrics.len(), 2);
    }

    #[test]
    fn interleaved_on_branching_path_is_rejected() {
        // Topology: a -> b -> d, a -> c -> d, d -> e (Diamond pattern)
        // Flow metrics: a->d and b->e.
        // b is inside a->d's range, so these interleave. Should fail validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d", "e"], &[]);
        let edges = test_edges(
            &[("a", "b"), ("a", "c"), ("b", "d"), ("c", "d"), ("d", "e")],
            &names,
        );
        let policy = policy_with(vec![sw("sw1", "a", "d"), sw("sw2", "b", "e")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for interleaved ranges on diamond");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn disjoint_on_separate_branches_is_accepted() {
        // Topology: a -> b -> c, a -> d -> e
        // Flow metrics: b->c and d->e
        // Separate branches, should have no overlap. Should pass validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d", "e"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("a", "d"), ("d", "e")], &names);
        let policy = policy_with(vec![sw("sw1", "b", "c"), sw("sw2", "d", "e")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("separate-branch ranges should build");

        assert_eq!(state.duration_metrics.len(), 2);
    }

    #[test]
    fn nested_ranges_are_rejected() {
        // Topology: a -> b -> c -> d
        // Flow metrics: a->d and b->c
        // The single-accumulator design does not support nesting. Should fail validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "d"), sw("sw2", "b", "c")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for nested ranges");

        assert_invalid_user_config(&err, "sw2");
    }

    #[test]
    fn single_flow_metric_accepted() {
        // Topology: a -> b -> c
        // Flow metrics: a->b and b->c
        // Only one flow metric, so no interleaving possible. Should pass validation.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "c")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("single flow metric should build");

        assert_eq!(state.duration_metrics.len(), 1);
    }

    // Validation of active_range helper for interleaved flow metrics detection.

    #[test]
    fn active_range_linear() {
        // a(0) -> b(1) -> c(2) -> d(3)
        let adj = build_adjacency(&[(0, 1), (1, 2), (2, 3)]);
        let (range, _end_reachable) = active_range(0, 2, &adj);
        // Start=0 included, 1 is between, end=2 excluded.
        assert!(range.contains(&0));
        assert!(range.contains(&1));
        assert!(!range.contains(&2));
        assert!(!range.contains(&3));
    }

    #[test]
    fn active_range_diamond() {
        // a(0) -> b(1) -> d(3)
        // a(0) -> c(2) -> d(3)
        let adj = build_adjacency(&[(0, 1), (0, 2), (1, 3), (2, 3)]);
        let (range, _end_reachable) = active_range(0, 3, &adj);
        assert!(range.contains(&0));
        assert!(range.contains(&1));
        assert!(range.contains(&2));
        assert!(!range.contains(&3));
    }

    #[test]
    fn active_range_end_unreachable() {
        // a(0) -> b(1), end=5 not reachable from start=0.
        let adj = build_adjacency(&[(0, 1), (4, 5)]);
        let (range, _end_reachable) = active_range(0, 5, &adj);
        assert!(range.contains(&0));
        assert!(range.contains(&1));
        assert!(!range.contains(&5));
    }

    #[test]
    fn unreachable_end_is_rejected() {
        // Topology: a -> b -> c (no edge to d)
        // Flow metric: a->d. d is not reachable from a.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "d")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for unreachable end node");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn unreachable_end_on_separate_branch_is_rejected() {
        // Topology: a -> b, a -> c -> d
        // Flow metric: b->d. d is reachable from a (via c) but not from b.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("a", "c"), ("c", "d")], &names);
        let policy = policy_with(vec![sw("sw1", "b", "d")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for unreachable end node on separate branch");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn reverse_direction_is_rejected() {
        // Topology: a -> b -> c
        // Flow metric: c->a. Edges are forward-only; a is not reachable from c.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c")], &names);
        let policy = policy_with(vec![sw("sw1", "c", "a")]);

        let err = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .err()
            .expect("expected Err for reverse-direction flow metric");

        assert_invalid_user_config(&err, "sw1");
    }

    #[test]
    fn adjacent_nodes_are_accepted() {
        // Topology: a -> b
        // Flow metric: a->b. Minimal reachable range (single direct edge).
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b"], &[]);
        let edges = test_edges(&[("a", "b")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "b")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("adjacent-node flow metric should build");

        assert_eq!(state.duration_metrics.len(), 1);
    }

    #[test]
    fn multi_hop_reachable_end_is_accepted() {
        // Topology: a -> b -> c -> d -> e
        // Flow metric: a->e. End is reachable via a long forward path.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d", "e"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d"), ("d", "e")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "e")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("multi-hop reachable flow metric should build");

        assert_eq!(state.duration_metrics.len(), 1);
    }

    #[test]
    fn diamond_end_reachable_via_either_branch_is_accepted() {
        // Topology: a -> b -> d, a -> c -> d
        // Flow metric: a->d. End is reachable via two parallel paths.
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("a", "c"), ("b", "d"), ("c", "d")], &names);
        let policy = policy_with(vec![sw("sw1", "a", "d")]);

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("diamond-reachable flow metric should build");

        assert_eq!(state.duration_metrics.len(), 1);
    }

    /// Returns every flow metric set as `<name> <flow.id> <node.id>`, with the sum of its counters.
    fn flow_series(registry: &TelemetryRegistryHandle) -> BTreeMap<String, u64> {
        let mut series = BTreeMap::new();
        registry.visit_current_metrics_with_item_attrs(
            |descriptor, scope, attributes, metrics| {
                let flow_id = scope
                    .iter_attributes()
                    .find(|(key, _)| *key == "flow.id")
                    .map(|(_, value)| value.to_string_value())
                    .expect("the scope has a flow.id");
                let node_id = attributes
                    .iter()
                    .find(|(key, _)| *key == "node.id")
                    .map_or("-", |(_, value)| *value);
                let count: u64 = metrics
                    .filter_map(|(_, value)| match value {
                        MetricValue::U64(value) => Some(*value),
                        _ => None,
                    })
                    .sum();
                *series
                    .entry(format!("{} {flow_id} {node_id}", descriptor.name))
                    .or_default() += count;
            },
            true,
        );
        series
    }

    /// Scenario: two flows enable every kind of flow metric set. The first has a purpose and
    /// two decision nodes, which drop different numbers of items. The second has one.
    /// Guarantees: each flow is one entity of the instance that all of its sets belong to.
    /// Only `flow.dropped` has a `node.id`, and it counts the drops of that node alone.
    /// Dropping the state releases everything.
    #[test]
    fn each_flow_is_one_entity_with_drops_per_decision_node() {
        let (ctx, _instance) = instance_ctx();
        let registry = ctx.metrics_registry();
        let entities = registry.entity_count();
        let (names, procs) = test_maps(&["a", "b", "c", "d"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("c", "d")], &names);
        let flows = [("f1", "a", "b", Some("filter")), ("f2", "c", "d", None)];
        let policy = policy_with(
            flows
                .iter()
                .map(|(id, start, end, purpose)| FlowMetricConfig {
                    purpose: purpose.map(str::to_owned),
                    metrics: Some(vec![
                        FlowMetric::InputItems,
                        FlowMetric::OutputItems,
                        FlowMetric::ComputeDuration,
                        FlowMetric::DroppedItems,
                    ]),
                    ..sw(id, start, end)
                })
                .collect(),
        );

        let state = build_flow_metric_state(&policy, &names, &procs, &ctx, &edges)
            .expect("both flows are valid");
        for (node, dropped) in [("a", 1), ("b", 2), ("d", 4)] {
            let mut metrics = state.decision_candidates[&names[node]].register(node);
            metrics
                .with(SignalAttributes {
                    signal: SignalType::Logs,
                })
                .items
                .add(dropped);
            for snapshot in metrics.terminal_snapshots() {
                registry.accumulate_metric_set_snapshot(
                    snapshot.key(),
                    snapshot.bucket(),
                    snapshot.get_metrics(),
                );
            }
        }

        assert_eq!(registry.entity_count(), entities + flows.len());
        for (guard, (id, start, end, purpose)) in state.flows.iter().zip(flows) {
            let flow = registry
                .typed_entity(guard.handle().entity_key())
                .expect("the flow is registered");
            assert_eq!(flow.entity_type(), "flow");
            assert_eq!(
                flow.relationships()[0].target,
                ctx.instance_entities().instance
            );
            let attributes: Vec<_> = flow
                .attributes()
                .map(|(key, value)| (key, value.to_string_value()))
                .collect();
            assert_eq!(
                attributes,
                [
                    ("id", id.to_owned()),
                    ("start_node", start.to_owned()),
                    ("end_node", end.to_owned()),
                    ("purpose", purpose.unwrap_or_default().to_owned()),
                ]
            );
        }
        // With one entity per flow, sets with the same `flow.id` share their entity.
        let expected = [
            ("flow.compute f1 -", 0),
            ("flow.compute f2 -", 0),
            ("flow.dropped f1 a", 1),
            ("flow.dropped f1 b", 2),
            ("flow.dropped f2 d", 4),
            ("flow.input f1 -", 0),
            ("flow.input f2 -", 0),
            ("flow.output f1 -", 0),
            ("flow.output f2 -", 0),
        ]
        .map(|(series, count)| (series.to_owned(), count));
        assert_eq!(flow_series(&registry), expected.into());

        drop(state);
        let _ = registry.drain_metric_export_batch();
        assert_eq!(registry.entity_count(), entities);
        assert_eq!(registry.metric_set_count(), 0);
    }

    /// Scenario: a flow does not configure a purpose.
    /// Guarantees: the scope of its metrics still has the `flow.purpose` attribute, which is empty.
    #[test]
    fn a_flow_without_purpose_reports_an_empty_purpose() {
        let (ctx, _instance) = instance_ctx();
        let (names, procs) = test_maps(&["a"], &[]);
        let policy = policy_with(vec![sw("f", "a", "a")]);
        let _state = build_flow_metric_state(&policy, &names, &procs, &ctx, &[])
            .expect("single-node flow should build");

        let mut scopes = 0;
        ctx.metrics_registry()
            .visit_current_metrics_with_item_attrs(
                |_, scope, _, _| {
                    let purpose = scope
                        .iter_attributes()
                        .find(|(key, _)| *key == "flow.purpose")
                        .map(|(_, value)| value.to_string_value());
                    assert_eq!(purpose.as_deref(), Some(""));
                    scopes += 1;
                },
                true,
            );
        assert!(scopes > 0);
    }

    /// Scenario: the first of two flows is valid. The second one fails before it is registered,
    /// after it is registered, or in the check of all flows.
    /// Guarantees: the error is returned, and no flow or metric set is left behind.
    #[test]
    fn a_failed_build_leaves_no_flow_registered() {
        let (names, procs) = test_maps(&["a", "b", "c", "d", "e"], &[]);
        let edges = test_edges(&[("a", "b"), ("b", "c"), ("d", "b"), ("b", "e")], &names);
        for (start, end, metric) in [
            ("d", "missing", FlowMetric::DroppedItems),
            // Both flows have the decision node `b`.
            ("d", "e", FlowMetric::DroppedItems),
            // `d` is not reachable from `e`.
            ("e", "d", FlowMetric::InputItems),
        ] {
            let (ctx, _instance) = instance_ctx();
            let registry = ctx.metrics_registry();
            let entities = registry.entity_count();
            let [first, second] =
                [sw("f1", "a", "c"), sw("f2", start, end)].map(|flow| FlowMetricConfig {
                    metrics: Some(vec![FlowMetric::InputItems, metric]),
                    ..flow
                });

            let err = build_flow_metric_state(
                &policy_with(vec![first, second]),
                &names,
                &procs,
                &ctx,
                &edges,
            )
            .err()
            .expect("the second flow is invalid");

            assert_invalid_user_config(&err, "f2");
            assert_eq!(registry.entity_count(), entities);
            assert_eq!(registry.metric_set_count(), 0);
        }
    }
}
