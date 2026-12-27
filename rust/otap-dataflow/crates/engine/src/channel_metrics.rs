// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Channel-oriented metrics for the OTAP engine.
//!
//! Every metric set is registered on the `channel` entity. Metrics are split into the
//! endpoint roles (sender vs receiver) and the state of the queue, which has no endpoint.
//! The endpoints of a pdata channel are told apart by [`ChannelPortAttributes`].

use crate::attributes::{ChannelKind, PortAttributes};
use crate::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_telemetry::attributes::AttributeEnum as _;
use otel_arrow_dfe_telemetry::common_attributes::{
    Outcome, OutcomeAttributes, SignalAttributes, SignalOutcomeAttributes,
};
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, Gauge, HistogramNormal};
use otel_arrow_dfe_telemetry::metrics::{
    MeasurementMetricSet, MetricSet, MetricSetRegistrar, MetricSetSnapshot,
};
use otel_arrow_dfe_telemetry::registry::MetricSetKey;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

/// Represents the outcome of a request for metrics recording.
///
/// Used to consolidate success/failure/refused counter updates into a single
/// method call, reducing code duplication in both producer and consumer metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
    /// Request completed successfully (ack received).
    Success,
    /// Request failed but may be retried (transient / retryable, non-permanent nack).
    Failure,
    /// Request was permanently refused (permanent nack).
    Refused,
}

/// Actionable category for a channel send failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, AttributeEnum)]
pub(crate) enum ChannelSendErrorType {
    /// The bounded channel had no capacity for a non-blocking send.
    Full,
    /// The receiving endpoint was closed.
    Closed,
}

/// Id of the only input port of a node.
pub(crate) const INPUT_PORT_ID: &str = "input";

/// The connected port that an endpoint of a pdata channel reports for.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct ChannelPortAttributes {
    /// Id of the node at this end of the channel.
    #[attribute_key = "node.id"]
    pub node_id: String,
    /// Port id.
    #[attribute_key = "port.id"]
    pub port_id: String,
}

/// The extension that a control channel belongs to.
#[attribute_set(item, registration)]
#[derive(Debug, Clone)]
pub struct ExtensionChannelAttributes {
    /// Extension id.
    #[attribute_key = "pipeline_extension.id"]
    pub extension_id: String,
    /// `local` or `shared`.
    #[attribute_key = "pipeline_extension.variant"]
    pub variant: ExtensionVariant,
}

/// Error classification for a control-channel send failure.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChannelSendFailureAttributes {
    /// Bounded failure category.
    #[attribute_key = "error.type"]
    pub(crate) error_type: ChannelSendErrorType,
}

/// Signal and error classification for a PData channel send failure.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct SignalChannelSendFailureAttributes {
    /// Pipeline signal carried by the refused or failed message.
    pub(crate) signal: SignalType,
    /// Bounded failure category.
    #[attribute_key = "error.type"]
    pub(crate) error_type: ChannelSendErrorType,
}

/// PData channel send attempts grouped by signal and terminal local outcome.
#[metric_set(
    name = "channel.sender",
    registration_attributes = ChannelPortAttributes,
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ChannelSenderMetrics {
    /// Messages whose immediate channel send attempt terminated.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// PData channel send failures grouped by signal and actionable error category.
#[metric_set(
    name = "channel.sender",
    registration_attributes = ChannelPortAttributes,
    measurement_attributes = SignalChannelSendFailureAttributes
)]
#[derive(Debug, Default, Clone)]
pub(crate) struct ChannelSenderFailureMetrics {
    /// Failed or refused immediate send attempts.
    #[metric(unit = "{message}")]
    pub(crate) failures: Counter<u64>,
}

/// Control-channel send attempts grouped by terminal local outcome.
#[metric_set(
    name = "channel.sender",
    measurement_attributes = OutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub(crate) struct ControlChannelSenderMetrics {
    /// Control messages whose immediate channel send attempt terminated.
    #[metric(unit = "{message}")]
    pub(crate) messages: Counter<u64>,
}

/// Control-channel send failures grouped by actionable error category.
#[metric_set(
    name = "channel.sender",
    measurement_attributes = ChannelSendFailureAttributes
)]
#[derive(Debug, Default, Clone)]
pub(crate) struct ControlChannelSenderFailureMetrics {
    /// Failed or refused immediate control-message send attempts.
    #[metric(unit = "{message}")]
    pub(crate) failures: Counter<u64>,
}

/// Successfully dequeued PData messages grouped by signal.
#[metric_set(
    name = "channel.receiver",
    registration_attributes = ChannelPortAttributes,
    measurement_attributes = SignalAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ChannelReceiverMetrics {
    /// Messages successfully dequeued from the channel.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// Current state of a channel queue, reported once per channel.
#[metric_set(name = "channel")]
#[derive(Debug, Default, Clone)]
pub struct ChannelQueueMetrics {
    /// Current number of messages buffered in the channel.
    #[metric(unit = "{message}")]
    pub queue_depth: Gauge<u64>,
    /// Configured maximum number of buffered messages.
    #[metric(unit = "{message}")]
    pub capacity: Gauge<u64>,
}

/// Successfully dequeued control messages.
#[metric_set(name = "channel.receiver")]
#[derive(Debug, Default, Clone)]
pub(crate) struct ControlChannelReceiverMetrics {
    /// Control messages successfully dequeued from the channel.
    #[metric(unit = "{message}")]
    pub(crate) messages: Counter<u64>,
}

/// Ack/nack metrics for input messages, owned exclusively by the runtime control manager.
/// Registered on the node, once however many channels it reads from.
#[metric_set(
    name = "node.input",
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeInputMetrics {
    /// Input messages, grouped by `signal` and `outcome` datapoint attributes.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// Ack/nack completion duration associated with one node boundary.
///
/// Registered on the node. Receivers register it once per output port, with
/// [`PortAttributes`], because they have no input.
#[metric_set(
    name = "node.completion",
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeCompletionMetrics {
    /// Duration from the tracked node boundary until the corresponding
    /// terminal ack or nack is routed, in seconds.
    #[metric(unit = "s")]
    pub duration: HistogramNormal,
}

/// Optional per-signal item metrics for the input of a node.
#[metric_set(
    name = "node.input",
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeInputItemMetrics {
    /// Input signal items, grouped by the `signal` datapoint attribute.
    #[metric(unit = "{item}")]
    pub items: Counter<u64>,
}

/// Optional per-signal logical payload-size metrics for the input of a node.
#[metric_set(
    name = "node.input",
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeInputSizeMetrics {
    /// Input logical payload size, grouped by `signal` and `outcome`.
    #[metric(unit = "By")]
    pub size: Counter<u64>,
}

/// Ack/nack metrics for output messages, owned exclusively by the runtime control manager.
/// Registered on the node, once per output port.
#[metric_set(
    name = "node.output",
    registration_attributes = PortAttributes,
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeOutputMetrics {
    /// Output messages, grouped by `signal` and `outcome` datapoint attributes.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
}

/// Optional per-signal item metrics for a node output port.
#[metric_set(
    name = "node.output",
    registration_attributes = PortAttributes,
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeOutputItemMetrics {
    /// Output signal items, grouped by the `signal` datapoint attribute.
    #[metric(unit = "{item}")]
    pub items: Counter<u64>,
}

/// Optional per-signal logical payload-size metrics for a node output port.
#[metric_set(
    name = "node.output",
    registration_attributes = PortAttributes,
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct NodeOutputSizeMetrics {
    /// Output logical payload size, grouped by `signal` and `outcome`.
    #[metric(unit = "By")]
    pub size: Counter<u64>,
}

/// Returns the id of the control channel of a node.
pub(crate) fn node_control_channel_id(node_id: &str) -> String {
    format!("node:{node_id}:{}", ChannelKind::Control.as_str())
}

/// Returns the id of the control channel of an extension, which may have the same name as
/// a node.
pub(crate) fn extension_control_channel_id(extension_id: &str) -> String {
    format!("extension:{extension_id}:{}", ChannelKind::Control.as_str())
}

pub(crate) struct PdataChannelSenderMetricSets {
    pub(crate) messages: MeasurementMetricSet<ChannelSenderMetrics>,
    pub(crate) failures: MeasurementMetricSet<ChannelSenderFailureMetrics>,
}

impl PdataChannelSenderMetricSets {
    pub(crate) fn register(
        registrar: &impl MetricSetRegistrar,
        port: &ChannelPortAttributes,
    ) -> Self {
        Self {
            messages: ChannelSenderMetrics::register(registrar, port),
            failures: ChannelSenderFailureMetrics::register(registrar, port),
        }
    }

    pub(crate) fn metric_set_keys(&self) -> [MetricSetKey; 2] {
        [
            self.messages.metric_set_key(),
            self.failures.metric_set_key(),
        ]
    }
}

pub(crate) struct ControlChannelSenderMetricSets {
    pub(crate) messages: MeasurementMetricSet<ControlChannelSenderMetrics>,
    pub(crate) failures: MeasurementMetricSet<ControlChannelSenderFailureMetrics>,
}

/// Every metric set of a control channel.
pub(crate) struct ControlChannelMetricSets {
    pub(crate) sender: ControlChannelSenderMetricSets,
    pub(crate) receiver: MetricSet<ControlChannelReceiverMetrics>,
    pub(crate) queue: MetricSet<ChannelQueueMetrics>,
}

impl ControlChannelMetricSets {
    pub(crate) fn register(registrar: &impl MetricSetRegistrar) -> Self {
        Self {
            sender: ControlChannelSenderMetricSets {
                messages: ControlChannelSenderMetrics::register(registrar),
                failures: ControlChannelSenderFailureMetrics::register(registrar),
            },
            receiver: ControlChannelReceiverMetrics::register(registrar),
            queue: ChannelQueueMetrics::register(registrar),
        }
    }
}

pub(crate) enum ChannelSenderMetricSets {
    Pdata(PdataChannelSenderMetricSets),
    Control(ControlChannelSenderMetricSets),
}

pub(crate) enum ChannelReceiverMetricSets {
    Pdata(MeasurementMetricSet<ChannelReceiverMetrics>),
    Control(MetricSet<ControlChannelReceiverMetrics>),
}

pub(crate) struct ChannelSenderMetricsState {
    metrics: ChannelSenderMetricSets,
}

impl ChannelSenderMetricsState {
    pub(crate) const fn new(metrics: ChannelSenderMetricSets) -> Self {
        Self { metrics }
    }

    #[inline]
    pub(crate) fn record_send_ok(&mut self, signal: Option<SignalType>) {
        match &mut self.metrics {
            ChannelSenderMetricSets::Pdata(metrics) => {
                if let Some(signal) = signal {
                    metrics
                        .messages
                        .with(SignalOutcomeAttributes {
                            signal,
                            outcome: Outcome::Success,
                        })
                        .messages
                        .inc();
                }
            }
            ChannelSenderMetricSets::Control(metrics) => metrics
                .messages
                .with(OutcomeAttributes {
                    outcome: Outcome::Success,
                })
                .messages
                .inc(),
        }
    }

    #[inline]
    pub(crate) fn record_send_error(
        &mut self,
        signal: Option<SignalType>,
        error_type: ChannelSendErrorType,
    ) {
        let outcome = match error_type {
            ChannelSendErrorType::Full => Outcome::Refused,
            ChannelSendErrorType::Closed => Outcome::Failure,
        };
        match &mut self.metrics {
            ChannelSenderMetricSets::Pdata(metrics) => {
                if let Some(signal) = signal {
                    metrics
                        .messages
                        .with(SignalOutcomeAttributes { signal, outcome })
                        .messages
                        .inc();
                    metrics
                        .failures
                        .with(SignalChannelSendFailureAttributes { signal, error_type })
                        .failures
                        .inc();
                }
            }
            ChannelSenderMetricSets::Control(metrics) => {
                metrics
                    .messages
                    .with(OutcomeAttributes { outcome })
                    .messages
                    .inc();
                metrics
                    .failures
                    .with(ChannelSendFailureAttributes { error_type })
                    .failures
                    .inc();
            }
        }
    }

    #[inline]
    pub(crate) fn report(
        &mut self,
        metrics_reporter: &mut MetricsReporter,
    ) -> Result<(), TelemetryError> {
        match &mut self.metrics {
            ChannelSenderMetricSets::Pdata(metrics) => {
                metrics_reporter.report_measurement(&mut metrics.messages)?;
                metrics_reporter.report_measurement(&mut metrics.failures)
            }
            ChannelSenderMetricSets::Control(metrics) => {
                metrics_reporter.report_measurement(&mut metrics.messages)?;
                metrics_reporter.report_measurement(&mut metrics.failures)
            }
        }
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = Vec::new();
        match &mut self.metrics {
            ChannelSenderMetricSets::Pdata(metrics) => {
                snapshots.extend(metrics.messages.terminal_snapshots());
                snapshots.extend(metrics.failures.terminal_snapshots());
            }
            ChannelSenderMetricSets::Control(metrics) => {
                snapshots.extend(metrics.messages.terminal_snapshots());
                snapshots.extend(metrics.failures.terminal_snapshots());
            }
        }
        snapshots
    }
}

pub(crate) trait ChannelQueueDepth: Clone {
    fn record_send(&self);
    fn record_receive(&self);
    fn current(&self) -> u64;
    fn metrics_handle(state: ChannelQueueMetricsState<Self>) -> ChannelMetricsHandle
    where
        Self: Sized;
}

#[derive(Clone, Default)]
pub(crate) struct LocalChannelQueueDepth(Rc<Cell<i64>>);

impl ChannelQueueDepth for LocalChannelQueueDepth {
    fn record_send(&self) {
        self.0.set(self.0.get().saturating_add(1));
    }

    fn record_receive(&self) {
        self.0.set(self.0.get().saturating_sub(1));
    }

    fn current(&self) -> u64 {
        self.0.get().max(0) as u64
    }

    fn metrics_handle(state: ChannelQueueMetricsState<Self>) -> ChannelMetricsHandle {
        ChannelMetricsHandle::LocalQueue(Rc::new(RefCell::new(state)))
    }
}

#[derive(Clone, Default)]
pub(crate) struct SharedChannelQueueDepth(Arc<AtomicI64>);

impl ChannelQueueDepth for SharedChannelQueueDepth {
    fn record_send(&self) {
        let _ = self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn record_receive(&self) {
        let _ = self.0.fetch_sub(1, Ordering::Relaxed);
    }

    fn current(&self) -> u64 {
        self.0.load(Ordering::Relaxed).max(0) as u64
    }

    fn metrics_handle(state: ChannelQueueMetricsState<Self>) -> ChannelMetricsHandle {
        ChannelMetricsHandle::SharedQueue(Rc::new(RefCell::new(state)))
    }
}

pub(crate) struct ChannelReceiverMetricsState {
    metrics: ChannelReceiverMetricSets,
}

impl ChannelReceiverMetricsState {
    pub(crate) const fn new(metrics: ChannelReceiverMetricSets) -> Self {
        Self { metrics }
    }

    #[inline]
    pub(crate) fn record_recv_ok(&mut self, signal: Option<SignalType>) {
        match &mut self.metrics {
            ChannelReceiverMetricSets::Pdata(metrics) => {
                if let Some(signal) = signal {
                    metrics.with(SignalAttributes { signal }).messages.inc();
                }
            }
            ChannelReceiverMetricSets::Control(metrics) => metrics.messages.inc(),
        }
    }

    #[inline]
    pub(crate) fn report(
        &mut self,
        metrics_reporter: &mut MetricsReporter,
    ) -> Result<(), TelemetryError> {
        match &mut self.metrics {
            ChannelReceiverMetricSets::Pdata(metrics) => {
                metrics_reporter.report_measurement(metrics)
            }
            ChannelReceiverMetricSets::Control(metrics) => metrics_reporter.report(metrics),
        }
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        match &mut self.metrics {
            ChannelReceiverMetricSets::Pdata(metrics) => metrics.terminal_snapshots(),
            ChannelReceiverMetricSets::Control(metrics) => metrics.terminal_snapshots(),
        }
    }
}

/// Reports the state of one queue, independently of the endpoints that use it.
pub(crate) struct ChannelQueueMetricsState<Q> {
    metrics: MetricSet<ChannelQueueMetrics>,
    capacity: u64,
    queue_depth: Q,
}

impl<Q: ChannelQueueDepth> ChannelQueueMetricsState<Q> {
    pub(crate) const fn new(
        metrics: MetricSet<ChannelQueueMetrics>,
        capacity: u64,
        queue_depth: Q,
    ) -> Self {
        Self {
            metrics,
            capacity,
            queue_depth,
        }
    }

    fn update(&mut self) {
        self.metrics
            .queue_depth
            .set(self.queue_depth.current().min(self.capacity));
        self.metrics.capacity.set(self.capacity);
    }

    fn report(&mut self, metrics_reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.update();
        metrics_reporter.report(&mut self.metrics)
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.update();
        self.metrics.terminal_snapshots()
    }
}

pub(crate) type LocalChannelSenderMetricsHandle = Rc<RefCell<ChannelSenderMetricsState>>;
pub(crate) type LocalChannelReceiverMetricsHandle = Rc<RefCell<ChannelReceiverMetricsState>>;
pub(crate) type SharedChannelSenderMetricsHandle = Arc<Mutex<ChannelSenderMetricsState>>;
pub(crate) type SharedChannelReceiverMetricsHandle = Arc<Mutex<ChannelReceiverMetricsState>>;

#[derive(Clone)]
pub(crate) enum ChannelMetricsHandle {
    LocalSender(LocalChannelSenderMetricsHandle),
    SharedSender(SharedChannelSenderMetricsHandle),
    LocalReceiver(LocalChannelReceiverMetricsHandle),
    SharedReceiver(SharedChannelReceiverMetricsHandle),
    LocalQueue(Rc<RefCell<ChannelQueueMetricsState<LocalChannelQueueDepth>>>),
    SharedQueue(Rc<RefCell<ChannelQueueMetricsState<SharedChannelQueueDepth>>>),
}

impl ChannelMetricsHandle {
    #[inline]
    pub(crate) fn report(
        &self,
        metrics_reporter: &mut MetricsReporter,
    ) -> Result<(), TelemetryError> {
        match self {
            ChannelMetricsHandle::LocalSender(metrics) => match metrics.try_borrow_mut() {
                Ok(mut metrics) => metrics.report(metrics_reporter),
                Err(_) => Ok(()),
            },
            ChannelMetricsHandle::SharedSender(metrics) => match metrics.try_lock() {
                Ok(mut metrics) => metrics.report(metrics_reporter),
                Err(_) => Ok(()),
            },
            ChannelMetricsHandle::LocalReceiver(metrics) => match metrics.try_borrow_mut() {
                Ok(mut metrics) => metrics.report(metrics_reporter),
                Err(_) => Ok(()),
            },
            ChannelMetricsHandle::SharedReceiver(metrics) => match metrics.try_lock() {
                Ok(mut metrics) => metrics.report(metrics_reporter),
                Err(_) => Ok(()),
            },
            ChannelMetricsHandle::LocalQueue(queue) => queue.borrow_mut().report(metrics_reporter),
            ChannelMetricsHandle::SharedQueue(queue) => queue.borrow_mut().report(metrics_reporter),
        }
    }

    pub(crate) fn terminal_snapshots(&self) -> Vec<MetricSetSnapshot> {
        match self {
            ChannelMetricsHandle::LocalSender(metrics) => metrics
                .try_borrow_mut()
                .map_or_else(|_| Vec::new(), |mut metrics| metrics.terminal_snapshots()),
            ChannelMetricsHandle::SharedSender(metrics) => metrics
                .try_lock()
                .map_or_else(|_| Vec::new(), |mut metrics| metrics.terminal_snapshots()),
            ChannelMetricsHandle::LocalReceiver(metrics) => metrics
                .try_borrow_mut()
                .map_or_else(|_| Vec::new(), |mut metrics| metrics.terminal_snapshots()),
            ChannelMetricsHandle::SharedReceiver(metrics) => metrics
                .try_lock()
                .map_or_else(|_| Vec::new(), |mut metrics| metrics.terminal_snapshots()),
            ChannelMetricsHandle::LocalQueue(queue) => queue.borrow_mut().terminal_snapshots(),
            ChannelMetricsHandle::SharedQueue(queue) => queue.borrow_mut().terminal_snapshots(),
        }
    }
}

#[derive(Default)]
pub(crate) struct ChannelMetricsRegistry {
    handles: Vec<ChannelMetricsHandle>,
}

impl ChannelMetricsRegistry {
    pub(crate) fn register(&mut self, handle: ChannelMetricsHandle) {
        self.handles.push(handle);
    }

    /// Reports the state of a queue for as long as the registered handles are reported.
    pub(crate) fn register_queue<Q: ChannelQueueDepth>(
        &mut self,
        metrics: MetricSet<ChannelQueueMetrics>,
        capacity: u64,
        queue_depth: Q,
    ) {
        self.register(Q::metrics_handle(ChannelQueueMetricsState::new(
            metrics,
            capacity,
            queue_depth,
        )));
    }

    pub(crate) fn into_handles(self) -> Vec<ChannelMetricsHandle> {
        self.handles
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{ChannelImplementation, ChannelMode, ChannelType};
    use crate::context::PipelineContext;
    use crate::local::message::{LocalReceiver, LocalSender};
    use otel_arrow_dfe_channel::error::{RecvError, SendError};
    use otel_arrow_dfe_channel::mpsc;
    use otel_arrow_dfe_telemetry::registry::EntityKey;

    #[derive(Debug)]
    struct TestMessage {
        signal: SignalType,
    }

    fn test_signal(message: &TestMessage) -> Option<SignalType> {
        Some(message.signal)
    }

    /// Scenario: a node and an extension have the same name, or a node is named after the
    /// prefix of an extension's control channel.
    /// Guarantees: the control channel of a node never has the id of an extension's one.
    #[test]
    fn control_channel_ids_of_nodes_and_extensions_differ() {
        assert_eq!(node_control_channel_id("auth"), "node:auth:control");
        assert_eq!(
            node_control_channel_id("extension:auth"),
            "node:extension:auth:control"
        );
        assert_eq!(
            extension_control_channel_id("auth"),
            "extension:auth:control"
        );
    }

    fn test_channel() -> (PipelineContext, EntityKey) {
        let (context, _registry) = crate::testing::test_pipeline_ctx();
        let channel = crate::testing::register_test_channel(
            &context,
            ChannelMode::Local,
            ChannelType::Mpsc,
            ChannelImplementation::Internal,
        );
        (context, channel)
    }

    fn test_port(node_id: &str, port_id: &str) -> ChannelPortAttributes {
        ChannelPortAttributes {
            node_id: node_id.into(),
            port_id: port_id.into(),
        }
    }

    fn take_local_sender_handle(
        handles: &[ChannelMetricsHandle],
    ) -> LocalChannelSenderMetricsHandle {
        handles
            .iter()
            .find_map(|handle| match handle {
                ChannelMetricsHandle::LocalSender(handle) => Some(handle.clone()),
                _ => None,
            })
            .expect("missing local sender metrics handle")
    }

    fn take_local_receiver_handle(
        handles: &[ChannelMetricsHandle],
    ) -> LocalChannelReceiverMetricsHandle {
        handles
            .iter()
            .find_map(|handle| match handle {
                ChannelMetricsHandle::LocalReceiver(handle) => Some(handle.clone()),
                _ => None,
            })
            .expect("missing local receiver metrics handle")
    }

    /// Scenario: PData sends succeed, encounter capacity backpressure, and find a closed receiver.
    /// Guarantees: Send outcomes and failure categories remain isolated by bounded signal buckets.
    #[test]
    fn channel_sender_metrics_record_send_outcomes() {
        let (context, channel) = test_channel();
        let registrar = context.metric_set_registrar_for_entity(channel);
        let mut registry = ChannelMetricsRegistry::default();
        let (sender, receiver) = mpsc::Channel::new(1);
        let queue_depth = LocalChannelQueueDepth::default();
        let sender = LocalSender::mpsc_with_metrics(
            sender,
            &mut registry,
            ChannelSenderMetricSets::Pdata(PdataChannelSenderMetricSets::register(
                &registrar,
                &test_port("source", "out"),
            )),
            queue_depth,
            Some(test_signal),
        );
        sender
            .try_send(TestMessage {
                signal: SignalType::Logs,
            })
            .unwrap();
        assert!(matches!(
            sender.try_send(TestMessage {
                signal: SignalType::Metrics,
            }),
            Err(SendError::Full(_))
        ));
        drop(receiver);
        assert!(matches!(
            sender.try_send(TestMessage {
                signal: SignalType::Traces,
            }),
            Err(SendError::Closed(_))
        ));

        let handles = registry.into_handles();
        let sender_handle = take_local_sender_handle(&handles);
        let metrics = sender_handle.borrow();
        let ChannelSenderMetricSets::Pdata(metrics) = &metrics.metrics else {
            panic!("expected pdata sender metrics");
        };
        assert_eq!(
            metrics
                .messages
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Logs,
                    outcome: Outcome::Success,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .messages
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Metrics,
                    outcome: Outcome::Refused,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .messages
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Traces,
                    outcome: Outcome::Failure,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .failures
                .get(SignalChannelSendFailureAttributes {
                    signal: SignalType::Metrics,
                    error_type: ChannelSendErrorType::Full,
                })
                .failures
                .get(),
            1
        );
        assert_eq!(
            metrics
                .failures
                .get(SignalChannelSendFailureAttributes {
                    signal: SignalType::Traces,
                    error_type: ChannelSendErrorType::Closed,
                })
                .failures
                .get(),
            1
        );
    }

    /// Scenario: A PData receiver observes an empty poll, a queued message, and channel closure.
    /// Guarantees: Only dequeued messages are counted and queue state reports depth and capacity.
    #[test]
    fn channel_receiver_metrics_record_messages_and_queue_state() {
        let (context, channel) = test_channel();
        let registrar = context.metric_set_registrar_for_entity(channel);
        let mut registry = ChannelMetricsRegistry::default();
        let (sender, receiver) = mpsc::Channel::new(1);
        let queue_depth = LocalChannelQueueDepth::default();
        let sender = LocalSender::mpsc_with_metrics(
            sender,
            &mut registry,
            ChannelSenderMetricSets::Pdata(PdataChannelSenderMetricSets::register(
                &registrar,
                &test_port("source", "out"),
            )),
            queue_depth.clone(),
            Some(test_signal),
        );
        let mut receiver = LocalReceiver::mpsc_with_metrics(
            receiver,
            &mut registry,
            ChannelReceiverMetricSets::Pdata(ChannelReceiverMetrics::register(
                &registrar,
                &test_port("destination", "input"),
            )),
            queue_depth.clone(),
            Some(test_signal),
        );

        let mut queue = ChannelQueueMetricsState::new(
            ChannelQueueMetrics::register(&registrar),
            1,
            queue_depth,
        );

        assert!(matches!(receiver.try_recv(), Err(RecvError::Empty)));
        sender
            .try_send(TestMessage {
                signal: SignalType::Logs,
            })
            .unwrap();

        let handles = registry.into_handles();
        let receiver_handle = take_local_receiver_handle(&handles);
        queue.update();
        assert_eq!(queue.metrics.queue_depth.get(), 1);
        assert_eq!(queue.metrics.capacity.get(), 1);

        let received = receiver.try_recv().unwrap();
        assert_eq!(received.signal, SignalType::Logs);
        drop(sender);
        assert!(matches!(receiver.try_recv(), Err(RecvError::Closed)));

        let metrics = receiver_handle.borrow();
        let ChannelReceiverMetricSets::Pdata(metrics) = &metrics.metrics else {
            panic!("expected pdata receiver metrics");
        };
        assert_eq!(
            metrics
                .get(SignalAttributes {
                    signal: SignalType::Logs,
                })
                .messages
                .get(),
            1
        );
    }
}
