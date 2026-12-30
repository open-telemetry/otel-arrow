// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Async Pipeline Engine

use crate::{
    admission::AdmissionBinder,
    attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType},
    channel_metrics::{
        ChannelMetricsRegistry, ChannelReceiverMetricSets, ChannelReceiverMetrics,
        ChannelReceiverStateMetrics, ChannelSenderFailureMetrics, ChannelSenderMetricSets,
        ChannelSenderMetrics, LocalChannelQueueDepth, PdataChannelReceiverMetricSets,
        PdataChannelSenderMetricSets, SharedChannelQueueDepth,
    },
    config::{ExporterConfig, ExtensionConfig, ProcessorConfig, ReceiverConfig},
    control::{AckMsg, CallData, NackMsg},
    effect_handler::SourceTagging,
    entity_context::{NodeTelemetryGuard, NodeTelemetryHandle, with_node_telemetry_handle},
    error::{Error, TypedError},
    exporter::ExporterWrapper,
    extension::ExtensionBundle,
    local::message::{LocalReceiver, LocalSender},
    message::{Receiver, Sender},
    node::{Node, NodeDefs, NodeId, NodeName, NodeType},
    processor::{ProcessorWrapper, validate_local_wakeup_requirements},
    receiver::ReceiverWrapper,
    runtime_pipeline::{PipeNode, RuntimePipeline},
    shared::message::{SharedReceiver, SharedSender},
};
use async_trait::async_trait;
pub use channel_metrics::RequestOutcome;
use context::ExtensionContext;
use context::NodeNameIndex;
use context::PipelineContext;
pub use linkme::distributed_slice;
use otel_arrow_dfe_config::MetricLevel;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::codecs::ResolvedCodecsConfig;
use otel_arrow_dfe_config::{
    PipelineGroupId, PipelineId, PortName,
    engine::INTERNAL_TELEMETRY_RECEIVER_URN,
    node::NodeUserConfig,
    pipeline::{DispatchPolicy, PipelineConfig},
    policy::{
        ChannelCapacityPolicy, RateLimiterDeclarationScope, RateLimiterPolicy, TelemetryPolicy,
    },
};
use otel_arrow_dfe_telemetry::InternalTelemetrySettings;
use otel_arrow_dfe_telemetry::{otel_debug, otel_debug_span, otel_info, otel_warn};
use std::borrow::Cow;
use std::fmt::Debug;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::OnceLock,
};

pub mod admission;
pub mod capability;
#[doc(hidden)]
pub mod clock;
pub mod error;
pub mod exporter;
pub mod extension;
mod extension_lifecycle;
mod extension_monitor;
mod forced_shutdown;
pub mod inventory;
pub mod pdata_context;
pub use otel_arrow_dfe_engine_macros::component_inventory;
pub mod message;
pub mod processor;
pub mod readiness;
pub mod receiver;
pub mod retained_work;
pub mod runtime_services;

mod attributes;
#[cfg(feature = "bench")]
pub mod bench_support;
mod channel_metrics;
mod channel_mode;
mod completion_emission_metrics;
pub mod config;
pub mod context;
pub mod control;
mod control_plane_metrics;
pub mod effect_handler;
pub mod engine_metrics;
pub mod entities;
pub mod entity_context;
pub mod flow_metrics;
pub(crate) mod indexed_min_heap;
pub mod listener_group;
pub mod local;
pub mod memory_limiter;
pub mod node;
mod node_local_scheduler;
pub mod output_router;
pub mod pipeline_ctrl;
mod pipeline_metrics;
pub mod process_duration;
mod route_admission;
pub(crate) mod runtime;
pub use runtime::validate_local_runtime_settings;
pub mod runtime_pipeline;
pub mod shared;
pub mod state_dir;
pub mod terminal_state;
pub mod testing;
pub mod topic;
pub mod topology;
pub mod wiring_contract;
pub mod work_coordinator;
pub use node_local_scheduler::{WakeupError, WakeupSetOutcome};
pub use processor::{LocalWakeupRequirements, ProcessorRuntimeRequirements};
pub use route_admission::RouteAdmission;

fn resolve_admission_binding(
    node_config: &NodeUserConfig,
    policies: &BTreeMap<String, RateLimiterPolicy>,
    declaration_scope: Option<RateLimiterDeclarationScope>,
) -> Result<AdmissionBinder, String> {
    match node_config.rate_limiters.as_deref() {
        Some([]) => Ok(AdmissionBinder::none()),
        Some([limiter_name]) => {
            let policy = policies.get(limiter_name).copied().ok_or_else(|| {
                format!("rate limiter binding '{limiter_name}' does not name an effective limiter")
            })?;
            Ok(AdmissionBinder::configured_at_scope(
                limiter_name.clone(),
                declaration_scope,
                policy,
            ))
        }
        Some(limiter_names) => Err(format!(
            "V1 supports at most one rate limiter binding per node; found {}",
            limiter_names.len()
        )),
        None => Ok(AdmissionBinder::none()),
    }
}

/// Trait for factory types that expose a name.
///
/// This trait is used to define a common interface for different types of factories
/// that create instances of receivers, processors, or exporters.
pub trait NamedFactory {
    /// Returns the name of the node factory.
    fn name(&self) -> &'static str;
}

/// A factory for creating receivers.
pub struct ReceiverFactory<PData> {
    /// The name of the receiver.
    pub name: &'static str,
    /// A function that creates a new receiver instance.
    ///
    /// `capabilities` is a per-node, one-shot view of the extension capabilities
    /// bound to this receiver in the pipeline configuration. Factories that
    /// don't depend on any extension can ignore the parameter.
    pub create: fn(
        pipeline_ctx: PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &ReceiverConfig,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ReceiverWrapper<PData>, otel_arrow_dfe_config::error::Error>,
    /// Optional context declarations derived from the node configuration.
    pub context_declarations: Option<pdata_context::ContextDeclarationProvider>,
    /// Optional node-declared coordinators hosted once per logical pipeline.
    pub work_coordinators: Option<work_coordinator::CoordinatorDeclarationsFn>,
    /// Optional wiring constraints enforced during pipeline build.
    pub wiring_contract: wiring_contract::WiringContract,
    /// Validates the node-specific config statically, without creating the component.
    ///
    /// Use [`otel_arrow_dfe_config::validation::validate_typed_config`] for components with a
    /// typed `Config` struct, or [`otel_arrow_dfe_config::validation::no_config`] for components
    /// that accept no user configuration.
    pub validate_config:
        fn(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error>,
}

// Note: We don't use `#[derive(Clone)]` here to avoid forcing the `PData` type to implement `Clone`.
impl<PData> Clone for ReceiverFactory<PData> {
    fn clone(&self) -> Self {
        ReceiverFactory {
            name: self.name,
            create: self.create,
            context_declarations: self.context_declarations,
            work_coordinators: self.work_coordinators,
            wiring_contract: self.wiring_contract,
            validate_config: self.validate_config,
        }
    }
}

impl<PData> NamedFactory for ReceiverFactory<PData> {
    fn name(&self) -> &'static str {
        self.name
    }
}

/// A factory for creating processors.
pub struct ProcessorFactory<PData> {
    /// The name of the processor.
    pub name: &'static str,
    /// A function that creates a new processor instance.
    ///
    /// `capabilities` is a per-node, one-shot view of the extension capabilities
    /// bound to this processor in the pipeline configuration. Factories that
    /// don't depend on any extension can ignore the parameter.
    pub create: fn(
        pipeline: PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        processor_config: &ProcessorConfig,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ProcessorWrapper<PData>, otel_arrow_dfe_config::error::Error>,
    /// Optional context declarations derived from the node configuration.
    pub context_declarations: Option<pdata_context::ContextDeclarationProvider>,
    /// Optional node-declared coordinators hosted once per logical pipeline.
    pub work_coordinators: Option<work_coordinator::CoordinatorDeclarationsFn>,
    /// Optional wiring constraints enforced during pipeline build.
    pub wiring_contract: wiring_contract::WiringContract,
    /// Validates the node-specific config statically, without creating the component.
    ///
    /// Use [`otel_arrow_dfe_config::validation::validate_typed_config`] for components with a
    /// typed `Config` struct, or [`otel_arrow_dfe_config::validation::no_config`] for components
    /// that accept no user configuration.
    pub validate_config:
        fn(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error>,
}

// Note: We don't use `#[derive(Clone)]` here to avoid forcing the `PData` type to implement `Clone`.
impl<PData> Clone for ProcessorFactory<PData> {
    fn clone(&self) -> Self {
        ProcessorFactory {
            name: self.name,
            create: self.create,
            context_declarations: self.context_declarations,
            work_coordinators: self.work_coordinators,
            wiring_contract: self.wiring_contract,
            validate_config: self.validate_config,
        }
    }
}

impl<PData> NamedFactory for ProcessorFactory<PData> {
    fn name(&self) -> &'static str {
        self.name
    }
}

/// A factory for creating exporter.
pub struct ExporterFactory<PData> {
    /// The name of the receiver.
    pub name: &'static str,
    /// A function that creates a new exporter instance.
    ///
    /// `capabilities` is a per-node, one-shot view of the extension capabilities
    /// bound to this exporter in the pipeline configuration. Factories that
    /// don't depend on any extension can ignore the parameter.
    pub create: fn(
        pipeline: PipelineContext,
        node: NodeId,
        node_config: Arc<NodeUserConfig>,
        exporter_config: &ExporterConfig,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ExporterWrapper<PData>, otel_arrow_dfe_config::error::Error>,
    /// Optional context declarations derived from the node configuration.
    pub context_declarations: Option<pdata_context::ContextDeclarationProvider>,
    /// Optional node-declared coordinators hosted once per logical pipeline.
    pub work_coordinators: Option<work_coordinator::CoordinatorDeclarationsFn>,
    /// Optional wiring constraints enforced during pipeline build.
    pub wiring_contract: wiring_contract::WiringContract,
    /// Validates the node-specific config statically, without creating the component.
    ///
    /// Use [`otel_arrow_dfe_config::validation::validate_typed_config`] for components with a
    /// typed `Config` struct, or [`otel_arrow_dfe_config::validation::no_config`] for components
    /// that accept no user configuration.
    pub validate_config:
        fn(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error>,
}

// Note: We don't use `#[derive(Clone)]` here to avoid forcing the `PData` type to implement `Clone`.
impl<PData> Clone for ExporterFactory<PData> {
    fn clone(&self) -> Self {
        ExporterFactory {
            name: self.name,
            create: self.create,
            context_declarations: self.context_declarations,
            work_coordinators: self.work_coordinators,
            wiring_contract: self.wiring_contract,
            validate_config: self.validate_config,
        }
    }
}

impl<PData> NamedFactory for ExporterFactory<PData> {
    fn name(&self) -> &'static str {
        self.name
    }
}

/// A factory for creating extensions.
///
/// Extension factories are NOT generic over PData -- extensions never process
/// pipeline data. This makes them fully decoupled from the data-plane type.
#[derive(Clone)]
pub struct ExtensionFactory {
    /// The name of the extension.
    pub name: &'static str,
    /// A short, human-readable description of the extension.
    pub description: &'static str,
    /// URL to the extension's documentation.
    pub documentation_url: &'static str,
    /// The capabilities this extension provides.
    ///
    /// `Some(caps)` for active or passive extensions (caps lists are
    /// non-empty by macro construction). `None` marks a Background
    /// extension -- engine-driven event loop with no capabilities
    /// exposed to nodes; `register_into` skips capability registration.
    pub capabilities: Option<capability::ExtensionCapabilities>,
    /// A function that creates a new extension instance.
    pub create: fn(
        ext_ctx: &ExtensionContext,
        name: otel_arrow_dfe_config::ExtensionId,
        ext_config: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
        extension_config: &ExtensionConfig,
    ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error>,
    /// Validates the node-specific config statically, without creating the component.
    pub validate_config:
        fn(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error>,
}

impl NamedFactory for ExtensionFactory {
    fn name(&self) -> &'static str {
        self.name
    }
}

/// Returns a map of factory names to factory instances.
pub fn get_factory_map<T>(
    factory_map: &'static OnceLock<HashMap<&'static str, T>>,
    factory_slice: &'static [T],
) -> &'static HashMap<&'static str, T>
where
    T: NamedFactory + Clone,
{
    factory_map.get_or_init(|| {
        factory_slice
            .iter()
            .map(|f| (f.name(), f.clone()))
            .collect::<HashMap<&'static str, T>>()
    })
}

bitflags::bitflags! {
/// A 16-bit flags struct intended to store various intents describing
/// callers in a pipeline, e.g., detail about whether Ack and/or
/// Nack should be delivered.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Interests: u16 {
    /// Acks interest
    const ACKS   = 1 << 0;

    /// Nacks interest
    const NACKS  = 1 << 1;

    /// Acks or Nacks interest subset
    const ACKS_OR_NACKS = Self::ACKS.bits() | Self::NACKS.bits();

    /// Return data
    const RETURN_DATA = 1 << 2;

    /// Collect node completion duration through terminal Ack/Nack unwinding.
    const NODE_COMPLETION_DURATION = 1 << 3;

    /// Instrument the node input metric family.
    const NODE_INPUT_METRICS = 1 << 4;

    /// Instrument the node output metric family.
    const NODE_OUTPUT_METRICS = 1 << 5;

    /// Source-tagging requested. A frame with no other interests may be inserted.
    const SOURCE_TAGGING = 1 << 6;

    /// Collect item counts for telemetry associated with this node. This feeds
    /// engine-owned node input/output metrics and node-implemented metrics that
    /// report item counts. Opt-in because counting OTLP items is expensive.
    const NODE_ITEM_COUNTS = 1 << 8;

    /// Collect size measurements for telemetry associated with this node. This
    /// feeds engine-owned logical PData size and node-implemented boundary
    /// payload size metrics, each using the semantics of its metric contract.
    const NODE_SIZE = 1 << 9;

    /// Collect node-implemented local duration measurements. Engine-owned node
    /// and flow timing is controlled separately by the pipeline metric
    /// interests and `NODE_COMPLETION_DURATION`.
    const NODE_LOCAL_DURATION = 1 << 7;

    /// Node metrics include either the input or output metric family.
    const NODE_METRICS = Self::NODE_INPUT_METRICS.bits() | Self::NODE_OUTPUT_METRICS.bits();
}
}

impl Interests {
    /// Derive Interests from MetricLevel.
    ///
    /// None:     empty()
    /// Basic:    empty() with only channel metrics, no use of Context
    /// Normal:   NODE_INPUT_METRICS | NODE_OUTPUT_METRICS
    /// Detailed: NODE_INPUT_METRICS | NODE_OUTPUT_METRICS
    ///           | NODE_COMPLETION_DURATION | NODE_ITEM_COUNTS
    ///           | NODE_SIZE | NODE_LOCAL_DURATION
    #[must_use]
    pub fn from_metric_level(level: MetricLevel) -> Self {
        match level {
            MetricLevel::None | MetricLevel::Basic => Self::empty(),
            MetricLevel::Normal => Self::NODE_METRICS,
            MetricLevel::Detailed => {
                Self::NODE_METRICS
                    | Self::NODE_COMPLETION_DURATION
                    | Self::NODE_ITEM_COUNTS
                    | Self::NODE_SIZE
                    | Self::NODE_LOCAL_DURATION
            }
        }
    }

    /// Derives effective interests for one node from the pipeline metric level
    /// and the node's optional telemetry policy.
    #[must_use]
    pub fn for_node(level: MetricLevel, node_config: &NodeUserConfig) -> Self {
        let mut interests = Self::from_metric_level(level);
        if let Some(telemetry) = node_config
            .policies
            .as_ref()
            .and_then(|policies| policies.telemetry.as_ref())
        {
            if telemetry.messages {
                interests |= Self::NODE_METRICS;
            }
            if telemetry.completion_duration {
                interests |= Self::NODE_COMPLETION_DURATION;
            }
            if telemetry.item_counts {
                interests |= Self::NODE_ITEM_COUNTS;
            }
            if telemetry.size {
                interests |= Self::NODE_SIZE;
            }
            if telemetry.duration {
                interests |= Self::NODE_LOCAL_DURATION;
            }
        }
        interests
    }
}

/// Trait for context-stack unwinding during ack/nack delivery.
pub trait Unwindable {
    /// Returns true if the context stack has any frames.
    ///
    /// TODO: there are cases where having frames does not necessarily
    /// mean there are interests. This can be refined.
    fn has_frames(&self) -> bool;

    /// Remove and return the top frame.
    fn pop_frame(&mut self) -> Option<control::Frame>;

    /// Signal type carried by the payload. Returns `None` when unknown or not
    /// applicable. Implementations must keep this metadata available after
    /// [`Unwindable::drop_payload`] so it remains readable during unwinding.
    fn signal(&self) -> Option<SignalType>;

    /// Drop the retained payload unless RETURN_DATA is set.
    fn drop_payload(&mut self);
}

impl Unwindable for () {
    fn has_frames(&self) -> bool {
        false
    }
    fn pop_frame(&mut self) -> Option<control::Frame> {
        None
    }
    fn signal(&self) -> Option<SignalType> {
        None
    }
    fn drop_payload(&mut self) {}
}

impl Unwindable for String {
    fn has_frames(&self) -> bool {
        false
    }
    fn pop_frame(&mut self) -> Option<control::Frame> {
        None
    }
    fn signal(&self) -> Option<SignalType> {
        None
    }
    fn drop_payload(&mut self) {}
}

/// Trait for setting entry information in the Context, for PData consumers.
pub trait ReceivedAtNode {
    /// Called automatically when a PData message is received from the input channel.
    fn received_at_node(&mut self, node_id: usize, node_interests: Interests);
}

// No-op implementations for types used as PData in tests.
impl ReceivedAtNode for () {
    fn received_at_node(&mut self, _node_id: usize, _node_interests: Interests) {}
}
impl ReceivedAtNode for String {
    fn received_at_node(&mut self, _node_id: usize, _node_interests: Interests) {}
}
// `FlowMetricHook` is a bound on the `PData` generic of `ProcessorWrapper::start*`,
// `RuntimePipeline`, and the controller. Test code uses `()` and `String` as stand-in PData
// types (e.g. `Controller<()>`); these blanket no-op impls let those tests compile without
// requiring every test PData type to define hook behavior. Real PData types (e.g. `OtapPdata`)
// override these methods to drive flow_metric signal counting and compute-duration accumulation.
impl processor::FlowMetricHook for () {}
impl processor::FlowMetricHook for String {}

/// Trait for setting exit information in the Context, for PData consumers.
pub trait StampOutputPort {
    /// Called automatically when a PData message is sent on an output channel.
    fn stamp_output_port_index(&mut self, node_id: usize, index: u16);
}

impl StampOutputPort for () {
    fn stamp_output_port_index(&mut self, _node_id: usize, _index: u16) {}
}

impl StampOutputPort for String {
    fn stamp_output_port_index(&mut self, _node_id: usize, _index: u16) {}
}

/// Trait for forward-path flow_metric compute accumulation on PData.
///
/// At most one flow_metric range can be active on a given message at a
/// time (non-overlapping ranges).
pub trait FlowMetricAccumulation {
    /// Initialise a fresh flow_metric accumulator (set to 0).
    /// Called at the start node.
    fn start_flow_metric(&mut self);

    /// Add `ns` nanoseconds to the active flow_metric accumulator, if any.
    fn add_flow_compute(&mut self, ns: u64);

    /// Remove and return the accumulated total.
    /// Returns `None` if no accumulator was active.
    fn take_flow_compute(&mut self) -> Option<u64>;
}

/// Effect handler extensions for producers specific to data type.
#[async_trait(?Send)]
pub trait ProducerEffectHandlerExtension<PData> {
    /// Subscribe to a set of interests.
    fn subscribe_to(&self, int: Interests, ctx: CallData, data: &mut PData);
}

/// Effect handler extensions for consumers specific to data type.
#[async_trait(?Send)]
pub trait ConsumerEffectHandlerExtension<PData> {
    /// Triggers the next step of work (if any) in Ack processing.
    async fn notify_ack(&self, ack: AckMsg<PData>) -> Result<(), Error>;

    /// Triggers the next step of work (if any) in Nack processing.
    async fn notify_nack(&self, nack: NackMsg<PData>) -> Result<(), Error>;
}

/// Implementation-detail module re-exporting the internal
/// `AckNackRouting` trait.
///
/// **Do not use directly.** Prefer
/// [`ConsumerEffectHandlerExtension::notify_ack`] /
/// [`ConsumerEffectHandlerExtension::notify_nack`] which stamp timing
/// information required for correct duration metrics.
#[doc(hidden)]
pub mod _private {
    use super::*;

    /// Internal routing trait for ack/nack messages.
    ///
    /// Callers should use [`ConsumerEffectHandlerExtension::notify_ack`] and
    /// [`ConsumerEffectHandlerExtension::notify_nack`] instead of calling these
    /// methods directly. Those wrappers stamp timing information required for
    /// correct duration metrics before forwarding to `route_ack`/`route_nack`.
    #[async_trait(?Send)]
    pub trait AckNackRouting<PData> {
        /// Routes an ack message to the runtime control manager.
        async fn route_ack(&self, ack: AckMsg<PData>) -> Result<(), Error>;

        /// Routes a nack message to the runtime control manager.
        async fn route_nack(&self, nack: NackMsg<PData>) -> Result<(), Error>;
    }
}

/// Effect handler extension for adding message source
#[async_trait(?Send)]
pub trait MessageSourceLocalEffectHandlerExtension<PData> {
    /// Send data after tagging with the source node.
    async fn send_message_with_source_node(&self, data: PData) -> Result<(), TypedError<PData>>;
    /// Try to send data after tagging with the source node.
    fn try_send_message_with_source_node(&self, data: PData) -> Result<(), TypedError<PData>>;
    /// Try to admit data to the default output without awaiting.
    ///
    /// This preserves non-channel errors (for example, a missing default port)
    /// while classifying `Full` and `Closed` as explicit route rejections.
    fn try_admit_message_with_source_node(
        &self,
        data: PData,
    ) -> Result<RouteAdmission<PData>, TypedError<PData>> {
        route_admission::classify_route_admission(self.try_send_message_with_source_node(data))
    }
    /// Send data to a specific port after tagging with the source node.
    async fn send_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<(), TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static;
    /// Try to send data to a specific port after tagging with the source node.
    fn try_send_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<(), TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static;
    /// Try to admit data to a specific selected output without awaiting.
    ///
    /// This preserves non-channel errors (for example, an unknown port) while
    /// classifying `Full` and `Closed` as explicit route rejections.
    fn try_admit_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<RouteAdmission<PData>, TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static,
    {
        route_admission::classify_route_admission(
            self.try_send_message_with_source_node_to(port, data),
        )
    }
}

/// Send-friendly variant for use in `Send` contexts (e.g., `tokio::spawn`).
#[async_trait]
pub trait MessageSourceSharedEffectHandlerExtension<PData: Send + 'static> {
    /// Send data after tagging with the source node.
    async fn send_message_with_source_node(&self, data: PData) -> Result<(), TypedError<PData>>;
    /// Try to send data after tagging with the source node.
    fn try_send_message_with_source_node(&self, data: PData) -> Result<(), TypedError<PData>>;
    /// Try to admit data to the default output without awaiting.
    ///
    /// This preserves non-channel errors (for example, a missing default port)
    /// while classifying `Full` and `Closed` as explicit route rejections.
    fn try_admit_message_with_source_node(
        &self,
        data: PData,
    ) -> Result<RouteAdmission<PData>, TypedError<PData>> {
        route_admission::classify_route_admission(self.try_send_message_with_source_node(data))
    }
    /// Send data to a specific port after tagging with the source node.
    async fn send_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<(), TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static;
    /// Try to send data to a specific port after tagging with the source node.
    fn try_send_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<(), TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static;
    /// Try to admit data to a specific selected output without awaiting.
    ///
    /// This preserves non-channel errors (for example, an unknown port) while
    /// classifying `Full` and `Closed` as explicit route rejections.
    fn try_admit_message_with_source_node_to<P>(
        &self,
        port: P,
        data: PData,
    ) -> Result<RouteAdmission<PData>, TypedError<PData>>
    where
        P: Into<PortName> + Send + 'static,
    {
        route_admission::classify_route_admission(
            self.try_send_message_with_source_node_to(port, data),
        )
    }
}

/// Builds a pipeline factory for initialization.
///
/// This function is used as a placeholder when declaring a pipeline factory with the
/// `#[factory_registry]` attribute macro. The macro will replace this placeholder with
/// proper lazy initialization using `LazyLock`.
///
/// # Example
/// ```rust,ignore
/// #[factory_registry(MyData)]
/// static FACTORY_REGISTRY: PipelineFactory<MyData> = build_factory();
/// ```
#[must_use]
pub const fn build_factory<PData: 'static + Clone>() -> PipelineFactory<PData> {
    // This function should never actually be called since the macro replaces it entirely.
    // If it is called, that indicates a bug in the macro system.
    panic!(
        "build_registry() should never be called - it's replaced by the #[factory_registry] macro"
    )
}

/// A pipeline factory.
///
/// This factory contains a registry of all the micro-factories for receivers, processors, and
/// exporters, as well as the logic for creating pipelines based on a given configuration.
pub struct PipelineFactory<PData: 'static + Clone> {
    receiver_factory_map: OnceLock<HashMap<&'static str, ReceiverFactory<PData>>>,
    processor_factory_map: OnceLock<HashMap<&'static str, ProcessorFactory<PData>>>,
    exporter_factory_map: OnceLock<HashMap<&'static str, ExporterFactory<PData>>>,
    extension_factory_map: OnceLock<HashMap<&'static str, ExtensionFactory>>,
    receiver_factories: &'static [ReceiverFactory<PData>],
    processor_factories: &'static [ProcessorFactory<PData>],
    exporter_factories: &'static [ExporterFactory<PData>],
    extension_factories: &'static [ExtensionFactory],
    context_materializer: Option<fn(&mut PData, &pdata_context::ContextMaterializationPlan)>,
}

fn validate_context_materialization_support<PData>(
    plan: Option<&pdata_context::ContextMaterializationPlan>,
    materializer: Option<fn(&mut PData, &pdata_context::ContextMaterializationPlan)>,
) -> Result<(), Error> {
    if plan.is_some() && materializer.is_none() {
        return Err(Error::ConfigError(Box::new(
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: "pipeline data type does not support context materialization".to_owned(),
            },
        )));
    }
    Ok(())
}

impl<PData: 'static + Clone + Debug> PipelineFactory<PData> {
    /// Collect and validate node-declared coordinators without constructing hosts.
    /// Unconnected nodes are excluded, just as in `build`.
    pub fn work_coordinator_declarations(
        &self,
        config: &PipelineConfig,
    ) -> Result<
        Vec<(
            otel_arrow_dfe_config::NodeId,
            work_coordinator::CoordinatorDeclaration,
        )>,
        work_coordinator::CoordinatorError,
    > {
        use otel_arrow_dfe_config::node::NodeKind;
        use work_coordinator::CoordinatorError;
        let mut config = config.clone();
        let _ = config.remove_unconnected_nodes();
        let mut declarations = Vec::new();
        for (node, settings) in config.node_iter() {
            let provider = match settings.kind() {
                NodeKind::Receiver => self
                    .get_receiver_factory_map()
                    .get(settings.r#type.as_str())
                    .and_then(|f| f.work_coordinators),
                NodeKind::Processor => self
                    .get_processor_factory_map()
                    .get(settings.r#type.as_str())
                    .and_then(|f| f.work_coordinators),
                NodeKind::Exporter => self
                    .get_exporter_factory_map()
                    .get(settings.r#type.as_str())
                    .and_then(|f| f.work_coordinators),
            };
            if let Some(provider) = provider {
                let mut roles = HashSet::new();
                for declaration in
                    provider(settings).map_err(|e| CoordinatorError::Failed(e.to_string()))?
                {
                    declaration.validate()?;
                    if !roles.insert(declaration.role.clone()) {
                        return Err(CoordinatorError::Invalid("duplicate coordinator role"));
                    }
                    declarations.push((node.clone(), declaration));
                    if declarations.len() > 32 {
                        return Err(CoordinatorError::Capacity);
                    }
                }
            }
        }
        Ok(declarations)
    }

    /// Creates a new factory registry with the given factory slices.
    #[must_use]
    pub const fn new(
        receiver_factories: &'static [ReceiverFactory<PData>],
        processor_factories: &'static [ProcessorFactory<PData>],
        exporter_factories: &'static [ExporterFactory<PData>],
        extension_factories: &'static [ExtensionFactory],
    ) -> Self {
        Self {
            receiver_factory_map: OnceLock::new(),
            processor_factory_map: OnceLock::new(),
            exporter_factory_map: OnceLock::new(),
            extension_factory_map: OnceLock::new(),
            receiver_factories,
            processor_factories,
            exporter_factories,
            extension_factories,
            context_materializer: None,
        }
    }

    /// Installs the data-type-specific runtime context materializer.
    #[must_use]
    pub const fn with_context_materializer(
        mut self,
        materialize: fn(&mut PData, &pdata_context::ContextMaterializationPlan),
    ) -> Self {
        self.context_materializer = Some(materialize);
        self
    }

    /// Gets the receiver factory map, initializing it if necessary.
    pub fn get_receiver_factory_map(&self) -> &HashMap<&'static str, ReceiverFactory<PData>> {
        self.receiver_factory_map.get_or_init(|| {
            self.receiver_factories
                .iter()
                .map(|f| (f.name(), f.clone()))
                .collect::<HashMap<&'static str, ReceiverFactory<PData>>>()
        })
    }

    /// Gets the processor factory map, initializing it if necessary.
    pub fn get_processor_factory_map(&self) -> &HashMap<&'static str, ProcessorFactory<PData>> {
        self.processor_factory_map.get_or_init(|| {
            self.processor_factories
                .iter()
                .map(|f| (f.name(), f.clone()))
                .collect::<HashMap<&'static str, ProcessorFactory<PData>>>()
        })
    }

    /// Gets the exporter factory map, initializing it if necessary.
    pub fn get_exporter_factory_map(&self) -> &HashMap<&'static str, ExporterFactory<PData>> {
        self.exporter_factory_map.get_or_init(|| {
            self.exporter_factories
                .iter()
                .map(|f| (f.name(), f.clone()))
                .collect::<HashMap<&'static str, ExporterFactory<PData>>>()
        })
    }

    /// Gets the extension factory map, initializing it if necessary.
    pub fn get_extension_factory_map(&self) -> &HashMap<&'static str, ExtensionFactory> {
        self.extension_factory_map.get_or_init(|| {
            self.extension_factories
                .iter()
                .map(|f| (f.name(), f.clone()))
                .collect::<HashMap<&'static str, ExtensionFactory>>()
        })
    }

    /// Builds a runtime pipeline from the given pipeline configuration.
    /// `codecs_config` must be the effective snapshot from configuration resolution,
    /// including inherited bindings; this method does not resolve parent scopes.
    ///
    /// Main phases:
    /// 1) Create runtime nodes and register telemetry.
    /// 2) Plan hyper edge wiring: resolve destinations, pick channel type (shared/local,
    ///    MPSC/MPMC), create channel endpoints, and register channel metrics.
    /// 3) Apply wiring: attach senders to source ports and receivers to destination nodes,
    ///    then publish collected channel metrics on the pipeline.
    ///
    /// `[config] -> [nodes] -> [hyper-edges] -> [wiring plan] -> [pipeline]`
    ///
    /// The `internal_telemetry` settings are injected into any receiver with the
    /// `INTERNAL_TELEMETRY_RECEIVER_URN` plugin URN, enabling it to consume logs
    /// from the Internal Telemetry System.
    pub fn build(
        self: &PipelineFactory<PData>,
        mut pipeline_ctx: PipelineContext,
        mut config: PipelineConfig,
        channel_capacity_policy: ChannelCapacityPolicy,
        telemetry_policy: TelemetryPolicy,
        codecs_config: ResolvedCodecsConfig,
        rate_limiter_policies: BTreeMap<String, RateLimiterPolicy>,
        rate_limiter_scope: Option<RateLimiterDeclarationScope>,
        internal_telemetry: Option<InternalTelemetrySettings>,
    ) -> Result<RuntimePipeline<PData>, Error>
    where
        PData: Unwindable,
    {
        // Resolve implementation selection before node factories build capability plans.
        // Mutable instances remain lazy and are owned by this runtime's services.
        let runtime_services = runtime_services::PipelineRuntimeServices::new(codecs_config)?;
        pipeline_ctx.set_codec_registry(Arc::new(runtime_services.codecs().registry().clone()));
        let mut receivers = Vec::new();
        let mut processors = Vec::new();
        let mut exporters = Vec::new();
        let mut build_state = BuildState::new();

        let pipeline_group_id = pipeline_ctx.pipeline_group_id();
        let pipeline_id = pipeline_ctx.pipeline_id();
        let core_id = pipeline_ctx.core_id();

        let span = otel_debug_span!(
            "pipeline.build",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id
        );
        let _enter = span.enter();

        // Remove unconnected nodes before building the pipeline.
        // Nodes that have no incoming or outgoing connections are filtered out
        // with a warning instead of causing a startup failure.
        let unconnected = config.remove_unconnected_nodes();
        for (node_id, node_kind) in &unconnected {
            let kind: Cow<'static, str> = (*node_kind).into();
            otel_info!(
                "pipeline.build.unconnected_node.removed",
                message = "Removed unconnected node from pipeline.",
                pipeline_group_id = pipeline_group_id.as_ref(),
                pipeline_id = pipeline_id.as_ref(),
                core_id = core_id,
                node_id = node_id.as_ref(),
                node_kind = kind.as_ref(),
            );
        }
        if !unconnected.is_empty() {
            otel_warn!(
                "pipeline.build.unconnected_nodes",
                message = "Some pipeline nodes were removed because they had no active incoming or outgoing edges. These nodes will not participate in data processing. Check pipeline configuration if this is unintentional.",
                pipeline_group_id = pipeline_group_id.as_ref(),
                pipeline_id = pipeline_id.as_ref(),
                core_id = core_id,
                removed_count = unconnected.len(),
            );
        }

        // If every node was removed, the pipeline config is broken -- fail early.
        if config.nodes().is_empty() {
            return Err(Error::EmptyPipeline);
        }

        let topic_requirements = self.resolve_connection_wiring_contracts(&config)?;

        let basic_runtime_metrics_enabled = telemetry_policy.runtime_metrics >= MetricLevel::Basic;

        // First pass: allocate all node IDs from the build_state.
        let mut receiver_count = 0usize;
        let mut processor_count = 0usize;
        let mut exporter_count = 0usize;
        let mut node_ids: HashMap<NodeName, NodeId> = HashMap::new();

        for (name, node_config) in config.node_iter() {
            let (node_type, pipe_node) = match node_config.kind() {
                otel_arrow_dfe_config::node::NodeKind::Receiver => {
                    let pn = PipeNode::new(receiver_count);
                    receiver_count += 1;
                    (NodeType::Receiver, pn)
                }
                otel_arrow_dfe_config::node::NodeKind::Processor => {
                    let pn = PipeNode::new(processor_count);
                    processor_count += 1;
                    (NodeType::Processor, pn)
                }
                otel_arrow_dfe_config::node::NodeKind::Exporter => {
                    let pn = PipeNode::new(exporter_count);
                    exporter_count += 1;
                    (NodeType::Exporter, pn)
                }
            };
            let node_id = build_state.next_node_id(name.clone(), node_type, pipe_node)?;
            let _ = node_ids.insert(name.clone(), node_id);
        }

        let node_names: NodeNameIndex = Arc::new(
            node_ids
                .iter()
                .map(|(name, id)| (name.clone(), id.clone()))
                .collect(),
        );
        pipeline_ctx.set_node_names(node_names);

        // -- Extension instantiation + capability registry build -------------
        //
        // Run before node-wrapper creation so resolve_bindings can validate
        // each node's `node_config.capabilities` against the populated
        // registry, and so factories that call `require_local::<C>()` /
        // `require_shared::<C>()` see a fully-populated `Capabilities`.
        // Capabilities are resolved EAGERLY at build time -- node create()
        // bodies run inside this same `build` call, so extension `start()`
        // side effects (which happen later, in `run_forever`) cannot be
        // observed by capability construction.
        let known_extensions: HashSet<otel_arrow_dfe_config::ExtensionId> =
            config.extensions().keys().cloned().collect();
        let mut capability_registry = capability::registry::CapabilityRegistry::new();
        // Each entry tracks (extension id, bundle, is_background). The
        // `is_background` flag is captured here while we still have the
        // factory in hand -- Background extensions register zero
        // capabilities (`factory.capabilities == None`), and the
        // post-build pruning step uses this flag to keep them
        // unconditionally (they are engine-driven and do not need a
        // node binding to be useful).
        let mut extension_bundles: Vec<(
            otel_arrow_dfe_config::ExtensionId,
            ExtensionBundle,
            bool,
            extension::wrapper::ExtensionEntityKeys,
        )> = Vec::new();
        for (ext_id, ext_user_config) in config.extension_iter() {
            let raw_urn = ext_user_config.r#type.as_str();
            let factory = self
                .get_extension_factory_map()
                .get(raw_urn)
                .ok_or_else(|| Error::UnknownExtension {
                    plugin_urn: raw_urn.to_string(),
                })?;
            let runtime_config = ExtensionConfig::with_control_channel_capacity(
                ext_id.clone(),
                channel_capacity_policy.control.node,
            );
            let ext_ctx = pipeline_ctx.extension_context();
            let bundle = (factory.create)(
                &ext_ctx,
                ext_id.clone(),
                ext_user_config.clone(),
                &runtime_config,
            )
            .map_err(|e| Error::ConfigError(Box::new(e)))?;
            let mut bundle = bundle;
            let entity_keys = bundle.wire_telemetry(
                ext_id.clone(),
                &ext_ctx,
                &mut build_state.channel_metrics,
                basic_runtime_metrics_enabled,
            );
            bundle
                .register_into(factory.capabilities.as_ref(), &mut capability_registry)
                .map_err(|e| Error::CapabilityRegistrationFailed {
                    extension: ext_id.clone(),
                    message: format!("{e}"),
                })?;
            let is_background = factory.capabilities.is_none();
            extension_bundles.push((ext_id.clone(), bundle, is_background, entity_keys));
        }

        // Resolve each node's bindings against the populated registry. A
        // single shared `ConsumedTracker` records consumption across all
        // nodes so the engine can prune unused extension variants after
        // the build phase.
        let mut consumed_tracker = capability::registry::ConsumedTracker::new();
        let mut per_node_capabilities: HashMap<NodeName, capability::registry::Capabilities> =
            HashMap::new();
        for (name, node_config) in config.node_iter() {
            let caps = capability::registry::resolve_bindings(
                &node_config.capabilities,
                &capability_registry,
                &known_extensions,
                &mut consumed_tracker,
            )
            .map_err(|e| Error::CapabilityResolutionFailed {
                node: name.clone(),
                message: format!("{e}"),
            })?;
            let _ = per_node_capabilities.insert(name.clone(), caps);
        }

        // Second pass: create runtime nodes.  Node IDs were pre-assigned above,
        // so we look them up from `node_ids` instead of calling `next_node_id`.
        // ToDo(LQ): Collect all errors instead of failing fast to provide better feedback.
        let empty_capabilities = capability::registry::Capabilities::empty();
        let mut admission_bound_nodes = Vec::new();
        let mut admission_explicitly_opted_out_nodes = Vec::new();
        for (name, node_config) in config.node_iter() {
            let node_kind = node_config.kind();
            let node_id = node_ids.get(name).expect("allocated in first pass").clone();
            let mut base_ctx = pipeline_ctx.with_node_context(
                name.clone(),
                node_config.r#type.clone(),
                node_kind,
                node_config.identity_attributes(),
            );
            base_ctx.set_input_topic_requirements(
                topic_requirements.get(name).copied().unwrap_or_default(),
            );
            base_ctx.set_node_interests(Interests::for_node(
                telemetry_policy.runtime_metrics,
                node_config,
            ));
            base_ctx.set_node_duration_distribution(node_config.duration_distribution());
            let invalid_binding = |error: String| {
                Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: format!(
                            "Component `{}` in pipeline_group={} pipeline={} node={}: {error}",
                            node_config.r#type.as_ref(),
                            pipeline_ctx.pipeline_group_id().as_ref(),
                            pipeline_ctx.pipeline_id().as_ref(),
                            name.as_ref(),
                        ),
                    },
                ))
            };
            let admission = resolve_admission_binding(
                node_config,
                &rate_limiter_policies,
                rate_limiter_scope.clone(),
            )
            .map_err(invalid_binding)?;
            base_ctx.set_admission(admission);
            // Per-node Capabilities resolved in the build-time pass above.
            // Falls back to empty for nodes that declared no bindings (the
            // resolver populates the map for every node, including those
            // with no `capabilities` block, so this fallback is defensive).
            let node_capabilities = per_node_capabilities
                .get(name)
                .unwrap_or(&empty_capabilities);

            match node_kind {
                otel_arrow_dfe_config::node::NodeKind::Receiver => {
                    // Inject internal telemetry settings into context if this is the ITR node.
                    // The ITR factory will extract these settings during construction.
                    if node_config.r#type.as_ref() == INTERNAL_TELEMETRY_RECEIVER_URN
                        && let Some(ref settings) = internal_telemetry
                    {
                        base_ctx.set_internal_telemetry(settings.clone());
                    }

                    let wrapper = self.build_node_wrapper(
                        &mut build_state,
                        &base_ctx,
                        NodeType::Receiver,
                        node_id.clone(),
                        basic_runtime_metrics_enabled,
                        || {
                            self.create_receiver(
                                &base_ctx,
                                node_id.clone(),
                                node_config.clone(),
                                channel_capacity_policy.control.node,
                                channel_capacity_policy.pdata,
                                node_capabilities,
                            )
                        },
                    )?;
                    receivers.push(wrapper);
                }
                otel_arrow_dfe_config::node::NodeKind::Processor => {
                    let wrapper = self.build_node_wrapper(
                        &mut build_state,
                        &base_ctx,
                        NodeType::Processor,
                        node_id.clone(),
                        basic_runtime_metrics_enabled,
                        || {
                            self.create_processor(
                                &base_ctx,
                                node_id.clone(),
                                node_config.clone(),
                                channel_capacity_policy.control.node,
                                channel_capacity_policy.pdata,
                                node_capabilities,
                            )
                        },
                    )?;
                    processors.push(wrapper);
                }
                otel_arrow_dfe_config::node::NodeKind::Exporter => {
                    let wrapper = self.build_node_wrapper(
                        &mut build_state,
                        &base_ctx,
                        NodeType::Exporter,
                        node_id.clone(),
                        basic_runtime_metrics_enabled,
                        || {
                            self.create_exporter(
                                &base_ctx,
                                node_id.clone(),
                                node_config.clone(),
                                channel_capacity_policy.control.node,
                                channel_capacity_policy.pdata,
                                node_capabilities,
                            )
                        },
                    )?;
                    exporters.push(wrapper);
                }
            }

            if base_ctx.admission().was_bound() {
                admission_bound_nodes.push(name.as_ref().to_owned());
            } else if matches!(node_config.rate_limiters.as_deref(), Some([])) {
                admission_explicitly_opted_out_nodes.push(name.as_ref().to_owned());
            }
        }

        if !admission_bound_nodes.is_empty() || !admission_explicitly_opted_out_nodes.is_empty() {
            otel_info!(
                "admission.binding.summary",
                bound_nodes = admission_bound_nodes.join(","),
                explicitly_opted_out_nodes = admission_explicitly_opted_out_nodes.join(","),
                message = "Resolved pipeline admission bindings"
            );
        }

        // -- Decide which extension variants to keep --------------------
        //
        // Three categories of extension-level decision are handled here.
        // Per-variant decisions (drop a single local or shared variant
        // because nothing consumes it while the other variant *is*
        // consumed) are made silently -- no warning, since the extension
        // as a whole is serving its purpose.
        //
        //   1. **Background extension** (`factory.capabilities == None`):
        //      always kept. Background extensions are engine-driven and
        //      register zero capabilities, so they cannot appear in any
        //      node's binding map and cannot show up in the consumed
        //      tracker. Pruning them based on consumption would silently
        //      drop their event loop, which is exactly the work they
        //      exist to do. They're spawned in `run_forever` like Active.
        //
        //   2. **Defined but unbound** (no node references this extension
        //      from `node_config.capabilities`): warn + drop the entire
        //      bundle. The author wrote an extension into the pipeline
        //      config but no node references it -- keeping it would
        //      waste the resources of an active lifecycle (or hold
        //      passive state) for nothing. The warning helps debug
        //      "why isn't my extension running?" by surfacing the
        //      missing binding.
        //
        //   3. **Bound but neither variant consumed**: warn + drop the
        //      entire bundle. At least one node declared a binding to
        //      this extension but no node's `create()` actually called
        //      `require_*` / `optional_*` for *any* of its variants.
        //      The warning surfaces node factories that declared a
        //      binding but forgot to consume it.
        //
        //   3a. **Bound and at least one variant consumed**: keep each
        //       consumed variant; silently drop the variant(s) that
        //       weren't consumed. Dropping an unused variant when the
        //       other is in use is a normal optimization (no node ever
        //       wanted that path), not an error condition.
        //
        // A bundle's two variants (local + shared) are evaluated
        // independently in 3/3a -- a SharedAsLocal-fallback bundle
        // (shared-only) only ever populates the consumed_shared set,
        // so the local check naturally fails for it (and the bundle's
        // missing local variant is dropped accordingly).
        let bound_extensions: HashSet<otel_arrow_dfe_config::ExtensionId> = config
            .node_iter()
            .flat_map(|(_, node_config)| node_config.capabilities.values().cloned())
            .collect();
        // Per-variant consumption: an extension's local (resp. shared)
        // variant is considered "in use" iff at least one of the
        // capabilities it exposes for that variant was bound by some
        // node. Tracking presence-of-consumed (rather than
        // presence-of-unconsumed) is required because an extension may
        // expose multiple capabilities of the same variant -- under the
        // unconsumed view, a single unbound capability would mask the
        // bound ones and the whole variant would be incorrectly dropped.
        let consumed_local: HashSet<otel_arrow_dfe_config::ExtensionId> =
            consumed_tracker.consumed_local();
        let consumed_shared: HashSet<otel_arrow_dfe_config::ExtensionId> =
            consumed_tracker.consumed_shared();
        let extension_wrappers: Vec<(
            extension::ExtensionWrapper,
            otel_arrow_dfe_telemetry::registry::EntityKey,
        )> = extension_bundles
            .into_iter()
            .flat_map(|(ext_id, mut bundle, is_background, entity_keys)| {
                let mut kept: Vec<(
                    extension::ExtensionWrapper,
                    otel_arrow_dfe_telemetry::registry::EntityKey,
                )> = Vec::new();

                // Category 1: Background -- always kept, no warning.
                if is_background {
                    if let Some(local) = bundle.take_local() {
                        kept.push((
                            local,
                            entity_keys
                                .local
                                .expect("wire_telemetry mints a key for every present variant"),
                        ));
                    }
                    if let Some(shared) = bundle.take_shared() {
                        kept.push((
                            shared,
                            entity_keys
                                .shared
                                .expect("wire_telemetry mints a key for every present variant"),
                        ));
                    }
                    return kept;
                }

                // Category 2: defined but no node binds to it. Warn and
                // drop the whole bundle (both variants if present).
                if !bound_extensions.contains(&ext_id) {
                    otel_warn!(
                        "extension.unbound",
                        message = "extension defined in pipeline config but no node binds to any of its capabilities; dropping",
                        pipeline_group_id = pipeline_group_id.as_ref(),
                        pipeline_id = pipeline_id.as_ref(),
                        core_id = core_id,
                        extension = ext_id.as_ref(),
                    );
                    return kept;
                }

                // Category 3 / 3a: per-variant consumption.
                // A variant is "consumed" iff it exists in the bundle
                // AND at least one of the extension's capabilities for
                // that variant was bound by a node (i.e., ext_id is
                // present in the corresponding consumed set).
                let local_present = bundle.local().is_some();
                let shared_present = bundle.shared().is_some();
                let local_consumed = local_present && consumed_local.contains(&ext_id);
                let shared_consumed = shared_present && consumed_shared.contains(&ext_id);

                // Category 3: bound but no variant consumed -> warn + drop.
                if !local_consumed && !shared_consumed {
                    otel_warn!(
                        "extension.unconsumed",
                        message = "node bindings reference this extension but no node called require_*/optional_* for any of its variants; dropping",
                        pipeline_group_id = pipeline_group_id.as_ref(),
                        pipeline_id = pipeline_id.as_ref(),
                        core_id = core_id,
                        extension = ext_id.as_ref(),
                    );
                    return kept;
                }

                // Category 3a: at least one variant consumed. Keep the
                // consumed variant(s); silently drop the unused one -- no
                // warning, since the extension as a whole is in use.
                if let Some(local) = bundle.take_local()
                    && local_consumed
                {
                    kept.push((
                        local,
                        entity_keys
                            .local
                            .expect("wire_telemetry mints a key for every present variant"),
                    ));
                }
                if let Some(shared) = bundle.take_shared()
                    && shared_consumed
                {
                    kept.push((
                        shared,
                        entity_keys
                            .shared
                            .expect("wire_telemetry mints a key for every present variant"),
                    ));
                }
                kept
            })
            .collect();

        let edges = collect_hyper_edges_runtime_from_connections(&config, &build_state)?;

        // First pass: plan hyper-edge wiring to avoid multiple mutable borrows
        let buffer_size = NonZeroUsize::new(channel_capacity_policy.pdata)
            .expect("channel_capacity.pdata must be non-zero");
        let nodes = std::mem::take(&mut build_state.nodes);
        let mut pipeline = RuntimePipeline::new(
            config,
            receivers,
            processors,
            exporters,
            extension_wrappers,
            nodes,
            telemetry_policy,
            runtime_services,
        );
        let wirings = edges
            .into_iter()
            .map(|hyper_edge| {
                let resolved = hyper_edge.resolve(&build_state)?;
                resolved.into_wiring(
                    &pipeline,
                    &mut build_state,
                    buffer_size,
                    basic_runtime_metrics_enabled,
                    &pipeline_group_id,
                    &pipeline_id,
                    core_id,
                )
            })
            .collect::<Result<Vec<_>, Error>>()?;

        // Second pass: apply hyper-edge wiring
        for wiring in wirings {
            wiring.apply(&mut pipeline, &pipeline_group_id, &pipeline_id, core_id)?;
        }
        pipeline.set_channel_metrics(build_state.channel_metrics.into_handles());
        pipeline.set_admission_metrics(build_state.admission_metrics.into_handles());

        Ok(pipeline)
    }

    /// Validate output fanout and combine topic requirements for directly connected destinations.
    pub fn resolve_connection_wiring_contracts(
        &self,
        config: &PipelineConfig,
    ) -> Result<HashMap<NodeName, wiring_contract::TopicRequirements>, Error> {
        let mut contracts_by_node: HashMap<NodeName, wiring_contract::WiringContract> =
            HashMap::new();

        for (node_name, node_config) in config.node_iter() {
            let contract = match node_config.kind() {
                otel_arrow_dfe_config::node::NodeKind::Receiver => {
                    let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
                        node_config.r#type.as_ref(),
                        otel_arrow_dfe_config::node::NodeKind::Receiver,
                    )
                    .map_err(|e| Error::ConfigError(Box::new(e)))?;
                    self.get_receiver_factory_map()
                        .get(normalized.as_str())
                        .ok_or(Error::UnknownReceiver {
                            plugin_urn: normalized,
                        })?
                        .wiring_contract
                }
                otel_arrow_dfe_config::node::NodeKind::Processor => {
                    let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
                        node_config.r#type.as_ref(),
                        otel_arrow_dfe_config::node::NodeKind::Processor,
                    )
                    .map_err(|e| Error::ConfigError(Box::new(e)))?;
                    self.get_processor_factory_map()
                        .get(normalized.as_str())
                        .ok_or(Error::UnknownProcessor {
                            plugin_urn: normalized,
                        })?
                        .wiring_contract
                }
                otel_arrow_dfe_config::node::NodeKind::Exporter => {
                    let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
                        node_config.r#type.as_ref(),
                        otel_arrow_dfe_config::node::NodeKind::Exporter,
                    )
                    .map_err(|e| Error::ConfigError(Box::new(e)))?;
                    self.get_exporter_factory_map()
                        .get(normalized.as_str())
                        .ok_or(Error::UnknownExporter {
                            plugin_urn: normalized,
                        })?
                        .wiring_contract
                }
            };

            _ = contracts_by_node.insert(node_name.as_ref().to_string().into(), contract);
        }

        // Count distinct connected ports for nodes whose contract spans all outputs.
        let mut single_outputs: HashMap<_, usize> = contracts_by_node
            .iter()
            .filter(|(_, c)| {
                c.output_fanout == wiring_contract::OutputFanoutRule::ExactlyOneDestination
            })
            .map(|(name, _)| (name, 0))
            .collect();
        let mut destinations_by_source_output: HashMap<(NodeName, PortName), HashSet<NodeName>> =
            HashMap::new();
        for connection in config.connection_iter() {
            let mut destinations: Vec<NodeName> = connection
                .to_nodes()
                .into_iter()
                .map(|node_id| node_id.as_ref().to_string().into())
                .collect();
            if destinations.is_empty() {
                continue;
            }
            destinations.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
            destinations.dedup_by(|left, right| left.as_ref() == right.as_ref());

            for source in connection.from_sources() {
                let source_name: NodeName = source.node_id().as_ref().to_string().into();
                let source_port = source.resolved_output_port();
                let entry = destinations_by_source_output
                    .entry((source_name, source_port))
                    .or_default();
                entry.extend(destinations.iter().cloned());
            }
        }

        let mut topic_requirements = HashMap::new();
        for ((source, output), destination_set) in destinations_by_source_output {
            let Some(contract) = contracts_by_node.get(&source) else {
                return Err(Error::UnknownNode { node: source });
            };
            let mut destinations: Vec<NodeName> = destination_set.into_iter().collect();
            destinations.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
            if let Some(count) = single_outputs.get_mut(&source) {
                *count += 1;
            }
            contract.validate_output_destinations(&source, &output, &destinations)?;
            if !contract.topic_requirements.is_empty() {
                for destination in destinations {
                    *topic_requirements.entry(destination).or_default() |=
                        contract.topic_requirements;
                }
            }
        }

        for (node, count) in single_outputs {
            if count != 1 {
                return Err(Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: format!(
                            "node `{node}` requires exactly one connected output port, found {count}"
                        ),
                    },
                )));
            }
        }
        Ok(topic_requirements)
    }

    fn build_node_wrapper<W, F>(
        &self,
        build_state: &mut BuildState<PData>,
        base_ctx: &PipelineContext,
        node_type: NodeType,
        node_id: NodeId,
        basic_runtime_metrics_enabled: bool,
        create_wrapper: F,
    ) -> Result<W, Error>
    where
        W: TelemetryWrapped,
        F: FnOnce() -> Result<W, Error>,
    {
        let node_entity_key = base_ctx.register_node_entity();
        let node_telemetry_handle =
            NodeTelemetryHandle::new(base_ctx.metrics_registry(), node_entity_key);
        // Create the guard before any fallible work so failed builds still clean up.
        let mut node_guard = Some(NodeTelemetryGuard::new(node_telemetry_handle.clone()));
        build_state.register_node(
            node_type,
            node_id,
            base_ctx.clone(),
            node_telemetry_handle.clone(),
        )?;
        let wrapper =
            with_node_telemetry_handle(node_telemetry_handle.clone(), || -> Result<W, Error> {
                let wrapper = create_wrapper()?;
                let wrapper = wrapper.with_control_channel_metrics(
                    base_ctx,
                    &mut build_state.channel_metrics,
                    basic_runtime_metrics_enabled,
                );
                build_state
                    .admission_metrics
                    .register_if_enabled(basic_runtime_metrics_enabled, || {
                        base_ctx.admission().metrics_handle(base_ctx)
                    });
                Ok(wrapper)
            })?;
        Ok(wrapper
            .with_node_telemetry_guard(node_guard.take().expect("node telemetry guard missing")))
    }

    /// Determines the best channel type from the following parameters:
    /// - The number of sources connected to the channel.
    /// - The number of destinations connected to the channel.
    ///
    /// Current behavior:
    /// - multi-destination edges use competing consumers over a shared channel
    ///   (`one_of` semantics).
    /// - broadcast semantics are not yet implemented.
    ///
    /// This function returns a tuple containing one sender per source and one receiver per
    /// destination.
    fn select_channel_type(
        src_nodes: &[&dyn Node<PData>],
        dest_nodes: &[&dyn Node<PData>],
        buffer_size: NonZeroUsize,
        channel_id: Cow<'static, str>,
        source_ports: &[PortName],
        source_contexts: &[PipelineContext],
        source_telemetries: &[NodeTelemetryHandle],
        dest_contexts: &[PipelineContext],
        dest_telemetries: &[NodeTelemetryHandle],
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Result<(Vec<Sender<PData>>, Vec<Receiver<PData>>), Error>
    where
        PData: Unwindable,
    {
        let any_source_is_shared = src_nodes.iter().any(|source| source.is_shared());
        let any_dest_is_shared = dest_nodes.iter().any(|dest| dest.is_shared());
        let use_shared_channels = any_source_is_shared || any_dest_is_shared;
        let num_sources = src_nodes.len();
        let num_destinations = dest_nodes.len();
        debug_assert_eq!(num_sources, source_ports.len());
        debug_assert_eq!(num_sources, source_contexts.len());
        debug_assert_eq!(num_sources, source_telemetries.len());
        debug_assert_eq!(num_destinations, dest_contexts.len());
        debug_assert_eq!(num_destinations, dest_telemetries.len());

        let channel_kind = ChannelKind::Pdata;
        let capacity = buffer_size.get() as u64;

        let register_sender_metrics = |ctx: &PipelineContext,
                                       telemetry: &NodeTelemetryHandle,
                                       entity_key| {
            let metrics = PdataChannelSenderMetricSets {
                messages: ctx
                    .register_measurement_metric_set_for_entity::<ChannelSenderMetrics>(entity_key),
                failures: ctx
                    .register_measurement_metric_set_for_entity::<ChannelSenderFailureMetrics>(
                        entity_key,
                    ),
            };
            for key in metrics.metric_set_keys() {
                telemetry.track_metric_set(key);
            }
            ChannelSenderMetricSets::Pdata(metrics)
        };
        let register_receiver_metrics = |ctx: &PipelineContext,
                                         telemetry: &NodeTelemetryHandle,
                                         entity_key| {
            let metrics = PdataChannelReceiverMetricSets {
                messages: ctx.register_measurement_metric_set_for_entity::<ChannelReceiverMetrics>(
                    entity_key,
                ),
                state: ctx
                    .register_metric_set_for_entity::<ChannelReceiverStateMetrics>(entity_key),
            };
            for key in metrics.metric_set_keys() {
                telemetry.track_metric_set(key);
            }
            ChannelReceiverMetricSets::Pdata(metrics)
        };

        if channel_metrics_enabled {
            match (use_shared_channels, num_destinations > 1) {
                (true, true) => {
                    let channel_mode = ChannelMode::Shared;
                    let channel_type = ChannelType::Mpmc;
                    let channel_impl = ChannelImplementation::Flume;
                    let (pdata_sender, pdata_receiver) = flume::bounded(buffer_size.get());
                    let queue_depth = SharedChannelQueueDepth::default();
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender_metrics =
                            register_sender_metrics(ctx, telemetry, sender_entity_key);
                        let sender = SharedSender::mpmc_with_metrics(
                            pdata_sender.clone(),
                            channel_metrics,
                            sender_metrics,
                            queue_depth.clone(),
                            Some(<PData as Unwindable>::signal),
                        );
                        pdata_senders.push(Sender::Shared(sender));
                    }
                    let pdata_receivers = dest_contexts
                        .iter()
                        .zip(dest_telemetries.iter())
                        .map(|(ctx, telemetry)| {
                            let receiver_entity_key = ctx.register_node_channel_entity(
                                channel_id.clone(),
                                "input".into(),
                                channel_kind,
                                channel_mode,
                                channel_type,
                                channel_impl,
                            );
                            telemetry.set_input_channel_key(receiver_entity_key);
                            let receiver_metrics =
                                register_receiver_metrics(ctx, telemetry, receiver_entity_key);
                            let receiver = SharedReceiver::mpmc_with_metrics(
                                pdata_receiver.clone(),
                                channel_metrics,
                                receiver_metrics,
                                capacity,
                                queue_depth.clone(),
                                Some(<PData as Unwindable>::signal),
                            );
                            Receiver::Shared(receiver)
                        })
                        .collect::<Vec<_>>();
                    Ok((pdata_senders, pdata_receivers))
                }
                (true, false) => {
                    let channel_mode = ChannelMode::Shared;
                    let channel_type = ChannelType::Mpsc;
                    let channel_impl = ChannelImplementation::Tokio;
                    let (pdata_sender, pdata_receiver) =
                        tokio::sync::mpsc::channel::<PData>(buffer_size.get());
                    let queue_depth = SharedChannelQueueDepth::default();
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender_metrics =
                            register_sender_metrics(ctx, telemetry, sender_entity_key);
                        let sender = SharedSender::mpsc_with_metrics(
                            pdata_sender.clone(),
                            channel_metrics,
                            sender_metrics,
                            queue_depth.clone(),
                            Some(<PData as Unwindable>::signal),
                        );
                        pdata_senders.push(Sender::Shared(sender));
                    }
                    let ctx = dest_contexts.first().expect("dest_contexts is empty");
                    let telemetry = dest_telemetries.first().expect("dest_telemetries is empty");
                    let receiver_entity_key = ctx.register_node_channel_entity(
                        channel_id.clone(),
                        "input".into(),
                        channel_kind,
                        channel_mode,
                        channel_type,
                        channel_impl,
                    );
                    telemetry.set_input_channel_key(receiver_entity_key);
                    let receiver_metrics =
                        register_receiver_metrics(ctx, telemetry, receiver_entity_key);
                    let pdata_receiver = SharedReceiver::mpsc_with_metrics(
                        pdata_receiver,
                        channel_metrics,
                        receiver_metrics,
                        capacity,
                        queue_depth,
                        Some(<PData as Unwindable>::signal),
                    );
                    Ok((pdata_senders, vec![Receiver::Shared(pdata_receiver)]))
                }
                (false, true) => {
                    let channel_mode = ChannelMode::Local;
                    let channel_type = ChannelType::Mpmc;
                    let channel_impl = ChannelImplementation::Internal;
                    // ToDo(LQ): Use a local SPMC channel when available.
                    let (pdata_sender, pdata_receiver) =
                        otel_arrow_dfe_channel::mpmc::Channel::new(buffer_size);
                    let queue_depth = LocalChannelQueueDepth::default();
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender_metrics =
                            register_sender_metrics(ctx, telemetry, sender_entity_key);
                        let sender = LocalSender::mpmc_with_metrics(
                            pdata_sender.clone(),
                            channel_metrics,
                            sender_metrics,
                            queue_depth.clone(),
                            Some(<PData as Unwindable>::signal),
                        );
                        pdata_senders.push(Sender::Local(sender));
                    }
                    let pdata_receivers = dest_contexts
                        .iter()
                        .zip(dest_telemetries.iter())
                        .map(|(ctx, telemetry)| {
                            let receiver_entity_key = ctx.register_node_channel_entity(
                                channel_id.clone(),
                                "input".into(),
                                channel_kind,
                                channel_mode,
                                channel_type,
                                channel_impl,
                            );
                            telemetry.set_input_channel_key(receiver_entity_key);
                            let receiver_metrics =
                                register_receiver_metrics(ctx, telemetry, receiver_entity_key);
                            let receiver = LocalReceiver::mpmc_with_metrics(
                                pdata_receiver.clone(),
                                channel_metrics,
                                receiver_metrics,
                                capacity,
                                queue_depth.clone(),
                                Some(<PData as Unwindable>::signal),
                            );
                            Receiver::Local(receiver)
                        })
                        .collect::<Vec<_>>();
                    Ok((pdata_senders, pdata_receivers))
                }
                (false, false) => {
                    let channel_mode = ChannelMode::Local;
                    let channel_type = ChannelType::Mpsc;
                    let channel_impl = ChannelImplementation::Internal;
                    // ToDo(LQ): Use a local SPSC channel when available.
                    let (pdata_sender, pdata_receiver) =
                        otel_arrow_dfe_channel::mpsc::Channel::new(buffer_size.get());
                    let queue_depth = LocalChannelQueueDepth::default();
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender_metrics =
                            register_sender_metrics(ctx, telemetry, sender_entity_key);
                        let sender = LocalSender::mpsc_with_metrics(
                            pdata_sender.clone(),
                            channel_metrics,
                            sender_metrics,
                            queue_depth.clone(),
                            Some(<PData as Unwindable>::signal),
                        );
                        pdata_senders.push(Sender::Local(sender));
                    }
                    let ctx = dest_contexts.first().expect("dest_contexts is empty");
                    let telemetry = dest_telemetries.first().expect("dest_telemetries is empty");
                    let receiver_entity_key = ctx.register_node_channel_entity(
                        channel_id.clone(),
                        "input".into(),
                        channel_kind,
                        channel_mode,
                        channel_type,
                        channel_impl,
                    );
                    telemetry.set_input_channel_key(receiver_entity_key);
                    let receiver_metrics =
                        register_receiver_metrics(ctx, telemetry, receiver_entity_key);
                    let pdata_receiver = LocalReceiver::mpsc_with_metrics(
                        pdata_receiver,
                        channel_metrics,
                        receiver_metrics,
                        capacity,
                        queue_depth,
                        Some(<PData as Unwindable>::signal),
                    );
                    Ok((pdata_senders, vec![Receiver::Local(pdata_receiver)]))
                }
            }
        } else {
            match (use_shared_channels, num_destinations > 1) {
                (true, true) => {
                    let channel_mode = ChannelMode::Shared;
                    let channel_type = ChannelType::Mpmc;
                    let channel_impl = ChannelImplementation::Flume;
                    let (pdata_sender, pdata_receiver) = flume::bounded(buffer_size.get());
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender = SharedSender::mpmc(pdata_sender.clone());
                        pdata_senders.push(Sender::Shared(sender));
                    }
                    let pdata_receivers = dest_contexts
                        .iter()
                        .zip(dest_telemetries.iter())
                        .map(|(ctx, telemetry)| {
                            let receiver_entity_key = ctx.register_node_channel_entity(
                                channel_id.clone(),
                                "input".into(),
                                channel_kind,
                                channel_mode,
                                channel_type,
                                channel_impl,
                            );
                            telemetry.set_input_channel_key(receiver_entity_key);
                            Receiver::Shared(SharedReceiver::mpmc(pdata_receiver.clone()))
                        })
                        .collect::<Vec<_>>();
                    Ok((pdata_senders, pdata_receivers))
                }
                (true, false) => {
                    let channel_mode = ChannelMode::Shared;
                    let channel_type = ChannelType::Mpsc;
                    let channel_impl = ChannelImplementation::Tokio;
                    let (pdata_sender, pdata_receiver) =
                        tokio::sync::mpsc::channel::<PData>(buffer_size.get());
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender = SharedSender::mpsc(pdata_sender.clone());
                        pdata_senders.push(Sender::Shared(sender));
                    }
                    let ctx = dest_contexts.first().expect("dest_contexts is empty");
                    let telemetry = dest_telemetries.first().expect("dest_telemetries is empty");
                    let receiver_entity_key = ctx.register_node_channel_entity(
                        channel_id.clone(),
                        "input".into(),
                        channel_kind,
                        channel_mode,
                        channel_type,
                        channel_impl,
                    );
                    telemetry.set_input_channel_key(receiver_entity_key);
                    Ok((
                        pdata_senders,
                        vec![Receiver::Shared(SharedReceiver::mpsc(pdata_receiver))],
                    ))
                }
                (false, true) => {
                    let channel_mode = ChannelMode::Local;
                    let channel_type = ChannelType::Mpmc;
                    let channel_impl = ChannelImplementation::Internal;
                    // ToDo(LQ): Use a local SPMC channel when available.
                    let (pdata_sender, pdata_receiver) =
                        otel_arrow_dfe_channel::mpmc::Channel::new(buffer_size);
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender = LocalSender::mpmc(pdata_sender.clone());
                        pdata_senders.push(Sender::Local(sender));
                    }
                    let pdata_receivers = dest_contexts
                        .iter()
                        .zip(dest_telemetries.iter())
                        .map(|(ctx, telemetry)| {
                            let receiver_entity_key = ctx.register_node_channel_entity(
                                channel_id.clone(),
                                "input".into(),
                                channel_kind,
                                channel_mode,
                                channel_type,
                                channel_impl,
                            );
                            telemetry.set_input_channel_key(receiver_entity_key);
                            Receiver::Local(LocalReceiver::mpmc(pdata_receiver.clone()))
                        })
                        .collect::<Vec<_>>();
                    Ok((pdata_senders, pdata_receivers))
                }
                (false, false) => {
                    let channel_mode = ChannelMode::Local;
                    let channel_type = ChannelType::Mpsc;
                    let channel_impl = ChannelImplementation::Internal;
                    // ToDo(LQ): Use a local SPSC channel when available.
                    let (pdata_sender, pdata_receiver) =
                        otel_arrow_dfe_channel::mpsc::Channel::new(buffer_size.get());
                    let mut pdata_senders = Vec::with_capacity(num_sources);
                    for ((ctx, telemetry), port) in source_contexts
                        .iter()
                        .zip(source_telemetries.iter())
                        .zip(source_ports.iter())
                    {
                        let sender_entity_key = ctx.register_node_channel_entity(
                            channel_id.clone(),
                            port.clone(),
                            channel_kind,
                            channel_mode,
                            channel_type,
                            channel_impl,
                        );
                        telemetry.add_output_channel_key(port.clone(), sender_entity_key);
                        let sender = LocalSender::mpsc(pdata_sender.clone());
                        pdata_senders.push(Sender::Local(sender));
                    }
                    let ctx = dest_contexts.first().expect("dest_contexts is empty");
                    let telemetry = dest_telemetries.first().expect("dest_telemetries is empty");
                    let receiver_entity_key = ctx.register_node_channel_entity(
                        channel_id.clone(),
                        "input".into(),
                        channel_kind,
                        channel_mode,
                        channel_type,
                        channel_impl,
                    );
                    telemetry.set_input_channel_key(receiver_entity_key);
                    Ok((
                        pdata_senders,
                        vec![Receiver::Local(LocalReceiver::mpsc(pdata_receiver))],
                    ))
                }
            }
        }
    }

    /// Creates a receiver node and adds it to the list of runtime nodes.
    fn create_receiver(
        &self,
        pipeline_ctx: &PipelineContext,
        node_id: NodeId,
        node_config: Arc<NodeUserConfig>,
        control_channel_capacity: usize,
        pdata_channel_capacity: usize,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ReceiverWrapper<PData>, Error> {
        let pipeline_group_id = pipeline_ctx.pipeline_group_id();
        let pipeline_id = pipeline_ctx.pipeline_id();
        let core_id = pipeline_ctx.core_id();
        let name = node_id.name.clone();

        otel_debug!(
            "receiver.create.start",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        // Validate plugin URN structure during registration
        let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
            node_config.r#type.as_ref(),
            otel_arrow_dfe_config::node::NodeKind::Receiver,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?;

        let factory = self
            .get_receiver_factory_map()
            .get(normalized.as_str())
            .ok_or_else(|| Error::UnknownReceiver {
                plugin_urn: normalized.clone(),
            })?;
        let runtime_config = ReceiverConfig::with_channel_capacities(
            name.clone(),
            control_channel_capacity,
            pdata_channel_capacity,
        );
        let create = factory.create;

        // A receiver with component context declarations (`Arrival`
        // or `Produces`) materializes through the bindings; other
        // receivers get an implicit Arrival binding and
        // materialization plan invoked during `send`.
        let send_materialization_plan = if pipeline_ctx.has_component_declarations() {
            None
        } else {
            pipeline_ctx
                .compiled_context_bindings()
                .context_materialization_plan(&pipeline_ctx.pipeline_key())
                .cloned()
        };
        validate_context_materialization_support(
            send_materialization_plan.as_ref(),
            self.context_materializer,
        )?;

        let receiver = create(
            (*pipeline_ctx).clone(),
            node_id.clone(),
            node_config,
            &runtime_config,
            capabilities,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?
        .with_context_materialization(send_materialization_plan, self.context_materializer)
        .with_node_bindings(pipeline_ctx.node_bindings());
        pipeline_ctx
            .admission()
            .validate_factory_consumption(normalized.as_str())
            .map_err(|error| {
                Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: error.to_string(),
                    },
                ))
            })?;

        otel_debug!(
            "receiver.create.complete",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        Ok(receiver)
    }

    /// Creates a processor node and adds it to the list of runtime nodes.
    fn create_processor(
        &self,
        pipeline_ctx: &PipelineContext,
        node_id: NodeId,
        node_config: Arc<NodeUserConfig>,
        control_channel_capacity: usize,
        pdata_channel_capacity: usize,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ProcessorWrapper<PData>, Error> {
        let pipeline_group_id = pipeline_ctx.pipeline_group_id();
        let pipeline_id = pipeline_ctx.pipeline_id();
        let core_id = pipeline_ctx.core_id();
        let name = node_id.name.clone();

        otel_debug!(
            "processor.create.start",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        // Validate plugin URN structure during registration
        let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
            node_config.r#type.as_ref(),
            otel_arrow_dfe_config::node::NodeKind::Processor,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?;

        let factory = self
            .get_processor_factory_map()
            .get(normalized.as_str())
            .ok_or(Error::UnknownProcessor {
                plugin_urn: normalized.clone(),
            })?;
        let processor_config = ProcessorConfig::with_channel_capacities(
            name.clone(),
            control_channel_capacity,
            pdata_channel_capacity,
        );
        let create = factory.create;

        let processor = create(
            (*pipeline_ctx).clone(),
            node_id.clone(),
            node_config.clone(),
            &processor_config,
            capabilities,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?;
        pipeline_ctx
            .admission()
            .validate_factory_consumption(normalized.as_str())
            .map_err(|error| {
                Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: error.to_string(),
                    },
                ))
            })?;

        validate_local_wakeup_requirements(&node_id, processor.runtime_requirements())?;

        otel_debug!(
            "processor.create.complete",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        Ok(processor)
    }

    /// Creates an exporter node and adds it to the list of runtime nodes.
    fn create_exporter(
        &self,
        pipeline_ctx: &PipelineContext,
        node_id: NodeId,
        node_config: Arc<NodeUserConfig>,
        control_channel_capacity: usize,
        pdata_channel_capacity: usize,
        capabilities: &capability::registry::Capabilities,
    ) -> Result<ExporterWrapper<PData>, Error> {
        let pipeline_group_id = pipeline_ctx.pipeline_group_id();
        let pipeline_id = pipeline_ctx.pipeline_id();
        let core_id = pipeline_ctx.core_id();
        let name = node_id.name.clone();

        otel_debug!(
            "exporter.create.start",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        // Validate plugin URN structure during registration
        let normalized = otel_arrow_dfe_config::node_urn::validate_plugin_urn(
            node_config.r#type.as_ref(),
            otel_arrow_dfe_config::node::NodeKind::Exporter,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?;

        let factory = self
            .get_exporter_factory_map()
            .get(normalized.as_str())
            .ok_or(Error::UnknownExporter {
                plugin_urn: normalized.clone(),
            })?;
        let exporter_config = ExporterConfig::with_channel_capacities(
            name.clone(),
            control_channel_capacity,
            pdata_channel_capacity,
        );
        let create = factory.create;

        let exporter = create(
            (*pipeline_ctx).clone(),
            node_id.clone(),
            node_config,
            &exporter_config,
            capabilities,
        )
        .map_err(|e| Error::ConfigError(Box::new(e)))?
        .with_node_bindings(pipeline_ctx.node_bindings());
        pipeline_ctx
            .admission()
            .validate_factory_consumption(normalized.as_str())
            .map_err(|error| {
                Error::ConfigError(Box::new(
                    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                        error: error.to_string(),
                    },
                ))
            })?;

        otel_debug!(
            "exporter.create.complete",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            node_id = name.as_ref(),
        );

        Ok(exporter)
    }
}

trait TelemetryWrapped: Sized {
    fn with_control_channel_metrics(
        self,
        pipeline_ctx: &PipelineContext,
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Self;
    fn with_node_telemetry_guard(self, guard: NodeTelemetryGuard) -> Self;
}

impl<PData> TelemetryWrapped for ReceiverWrapper<PData> {
    fn with_control_channel_metrics(
        self,
        pipeline_ctx: &PipelineContext,
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Self {
        ReceiverWrapper::with_control_channel_metrics(
            self,
            pipeline_ctx,
            channel_metrics,
            channel_metrics_enabled,
        )
    }

    fn with_node_telemetry_guard(self, guard: NodeTelemetryGuard) -> Self {
        ReceiverWrapper::with_node_telemetry_guard(self, guard)
    }
}

impl<PData> TelemetryWrapped for ProcessorWrapper<PData> {
    fn with_control_channel_metrics(
        self,
        pipeline_ctx: &PipelineContext,
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Self {
        ProcessorWrapper::with_control_channel_metrics(
            self,
            pipeline_ctx,
            channel_metrics,
            channel_metrics_enabled,
        )
    }

    fn with_node_telemetry_guard(self, guard: NodeTelemetryGuard) -> Self {
        ProcessorWrapper::with_node_telemetry_guard(self, guard)
    }
}

impl<PData> TelemetryWrapped for ExporterWrapper<PData> {
    fn with_control_channel_metrics(
        self,
        pipeline_ctx: &PipelineContext,
        channel_metrics: &mut ChannelMetricsRegistry,
        channel_metrics_enabled: bool,
    ) -> Self {
        ExporterWrapper::with_control_channel_metrics(
            self,
            pipeline_ctx,
            channel_metrics,
            channel_metrics_enabled,
        )
    }

    fn with_node_telemetry_guard(self, guard: NodeTelemetryGuard) -> Self {
        ExporterWrapper::with_node_telemetry_guard(self, guard)
    }
}

struct NodeRegistration {
    node_id: NodeId,
    node_type: NodeType,
    context: PipelineContext,
    telemetry: NodeTelemetryHandle,
}

struct BuildState<PData> {
    nodes: NodeDefs<PData, PipeNode>,
    registry: HashMap<NodeName, NodeRegistration>,
    channel_metrics: ChannelMetricsRegistry,
    admission_metrics: admission::metrics::AdmissionMetricsRegistry,
}

impl<PData> BuildState<PData> {
    fn new() -> Self {
        Self {
            nodes: NodeDefs::default(),
            registry: HashMap::new(),
            channel_metrics: ChannelMetricsRegistry::default(),
            admission_metrics: admission::metrics::AdmissionMetricsRegistry::default(),
        }
    }

    fn next_node_id(
        &mut self,
        name: NodeName,
        node_type: NodeType,
        inner: PipeNode,
    ) -> Result<NodeId, Error> {
        self.nodes.next(name, node_type, inner)
    }

    fn register_node(
        &mut self,
        node_type: NodeType,
        node_id: NodeId,
        context: PipelineContext,
        telemetry: NodeTelemetryHandle,
    ) -> Result<(), Error> {
        if self.registry.contains_key(&node_id.name) {
            return Err(match node_type {
                NodeType::Receiver => Error::ReceiverAlreadyExists { receiver: node_id },
                NodeType::Processor => Error::ProcessorAlreadyExists { processor: node_id },
                NodeType::Exporter => Error::ExporterAlreadyExists { exporter: node_id },
            });
        }

        let _ = self.registry.insert(
            node_id.name.clone(),
            NodeRegistration {
                node_id,
                node_type,
                context,
                telemetry,
            },
        );
        Ok(())
    }

    fn registration(&self, name: &NodeName) -> Result<&NodeRegistration, Error> {
        self.registry
            .get(name)
            .ok_or_else(|| Error::UnknownNode { node: name.clone() })
    }

    fn node_context(&self, name: &NodeName) -> Result<PipelineContext, Error> {
        Ok(self.registration(name)?.context.clone())
    }

    fn node_telemetry(&self, name: &NodeName) -> Result<NodeTelemetryHandle, Error> {
        Ok(self.registration(name)?.telemetry.clone())
    }

    fn resolve_destination_id(&self, name: &NodeName) -> Result<NodeId, Error> {
        let registration = self.registration(name)?;
        match registration.node_type {
            NodeType::Processor | NodeType::Exporter => Ok(registration.node_id.clone()),
            NodeType::Receiver => Err(Error::UnknownNode { node: name.clone() }),
        }
    }
}

/// Represents a source endpoint for a hyper-edge in the runtime graph.
struct NodeIdPortName {
    node_id: NodeId,
    port: PortName,
}

/// Represents the channel wiring for a hyper-edge in the runtime graph.
struct HyperEdgeWiring<PData> {
    /// All the source endpoints for this hyper-edge.
    sources: Vec<NodeIdPortName>,
    /// The senders assigned to the sources.
    senders: Vec<Sender<PData>>,
    /// The destinations and their assigned receivers.
    destinations: Vec<(NodeId, Receiver<PData>)>,
}

impl<PData> HyperEdgeWiring<PData>
where
    PData: 'static + Clone + Debug,
{
    fn apply(
        self,
        pipeline: &mut RuntimePipeline<PData>,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        core_id: usize,
    ) -> Result<(), Error> {
        debug_assert_eq!(self.sources.len(), self.senders.len());

        // When there are multiple sources sharing a channel to the same
        // destination(s), mark each source so it tags outgoing messages with
        // its node id.  This lets the destination distinguish which source
        // sent each message.
        let multi_source = self.sources.len() > 1;

        for (source, sender) in self.sources.into_iter().zip(self.senders) {
            let src_node = pipeline
                .get_mut_node_with_pdata_sender(source.node_id.index)
                .ok_or_else(|| Error::UnknownNode {
                    node: source.node_id.name.clone(),
                })?;
            if multi_source {
                src_node.set_source_tagging(SourceTagging::Enabled);
            }
            otel_debug!(
                "pdata.sender.set",
                pipeline_group_id = pipeline_group_id.as_ref(),
                pipeline_id = pipeline_id.as_ref(),
                core_id = core_id,
                node_id = source.node_id.name.as_ref(),
                port = source.port.as_ref(),
            );
            src_node.set_pdata_sender(source.node_id, source.port, sender)?;
        }
        for (dest, receiver) in self.destinations {
            let dest_node = pipeline
                .get_mut_node_with_pdata_receiver(dest.index)
                .ok_or_else(|| Error::UnknownNode {
                    node: dest.name.clone(),
                })?;
            otel_debug!(
                "pdata.receiver.set",
                pipeline_group_id = pipeline_group_id.as_ref(),
                pipeline_id = pipeline_id.as_ref(),
                core_id = core_id,
                node_id = dest.name.as_ref(),
            );

            dest_node.set_pdata_receiver(dest, receiver)?;
        }
        Ok(())
    }
}

/// Represents a hyper-edge in the runtime graph, corresponding to one or more source ports,
/// its dispatch policy, and the set of destination node ids connected to those ports.
struct HyperEdgeRuntime {
    sources: Vec<NodeIdPortName>,

    dispatch_policy: DispatchPolicy,

    // names are from the configuration, not yet resolved
    destinations: Vec<NodeName>,
}

/// Represents a hyper-edge with resolved destination node IDs.
struct ResolvedHyperEdgeRuntime {
    sources: Vec<NodeIdPortName>,
    destinations: Vec<NodeId>,
    dispatch_policy: DispatchPolicy,
    source_ids_display: String,
    destination_ids_display: String,
}

#[derive(Hash, PartialEq, Eq)]
struct HyperEdgeKey {
    dispatch_policy: std::mem::Discriminant<DispatchPolicy>,
    destinations: Vec<NodeName>,
}
impl HyperEdgeRuntime {
    fn resolve<PData>(
        self,
        build_state: &BuildState<PData>,
    ) -> Result<ResolvedHyperEdgeRuntime, Error> {
        let destinations = self
            .destinations
            .iter()
            .map(|name| build_state.resolve_destination_id(name))
            .collect::<Result<Vec<_>, Error>>()?;
        let source_ids_display = self
            .sources
            .iter()
            .map(|source| format!("{}:{}", source.node_id.name, source.port))
            .collect::<Vec<_>>()
            .join(", ");
        let destination_ids_display = destinations
            .iter()
            .map(|dest| dest.name.as_ref().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Ok(ResolvedHyperEdgeRuntime {
            sources: self.sources,
            destinations,
            dispatch_policy: self.dispatch_policy,
            source_ids_display,
            destination_ids_display,
        })
    }
}

impl ResolvedHyperEdgeRuntime {
    fn channel_id(&self) -> Cow<'static, str> {
        let sources = self
            .sources
            .iter()
            .map(|source| format!("{}:{}", source.node_id.name, source.port))
            .collect::<Vec<_>>();
        let destinations = self
            .destinations
            .iter()
            .map(|dest| dest.name.as_ref().to_string())
            .collect::<Vec<_>>();
        let signature = format!(
            "src:[{}]|dst:[{}]|dispatch:{}",
            sources.join(","),
            destinations.join(","),
            dispatch_policy_label(&self.dispatch_policy)
        );
        let hash = stable_hash64(&signature);
        format!("hyperedge:{:016x}", hash).into()
    }

    fn into_wiring<PData>(
        self,
        pipeline: &RuntimePipeline<PData>,
        build_state: &mut BuildState<PData>,
        buffer_size: NonZeroUsize,
        channel_metrics_enabled: bool,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        core_id: usize,
    ) -> Result<HyperEdgeWiring<PData>, Error>
    where
        PData: 'static + Clone + Debug + Unwindable,
    {
        let channel_id = self.channel_id();
        let ResolvedHyperEdgeRuntime {
            sources,
            destinations,
            dispatch_policy: _,
            source_ids_display,
            destination_ids_display,
        } = self;
        let span = otel_debug_span!(
            "hyper_edge.wireup",
            pipeline_group_id = pipeline_group_id.as_ref(),
            pipeline_id = pipeline_id.as_ref(),
            core_id = core_id,
            source_ids = source_ids_display,
            dest_ids = destination_ids_display
        );
        let _enter = span.enter();

        let mut source_nodes = Vec::with_capacity(sources.len());
        let mut source_ports = Vec::with_capacity(sources.len());
        let mut source_contexts = Vec::with_capacity(sources.len());
        let mut source_telemetries = Vec::with_capacity(sources.len());
        for source in &sources {
            let src_node =
                pipeline
                    .get_node(source.node_id.index)
                    .ok_or_else(|| Error::UnknownNode {
                        node: source.node_id.name.clone(),
                    })?;
            source_nodes.push(src_node);
            source_ports.push(source.port.clone());
            source_contexts.push(build_state.node_context(&source.node_id.name)?);
            source_telemetries.push(build_state.node_telemetry(&source.node_id.name)?);
        }

        // Get destination nodes: note the order of dest_nodes matches destinations and is
        // preserved by select_channel_type(). The zip() below depends on both of these.
        let mut dest_nodes = Vec::with_capacity(destinations.len());
        let mut dest_contexts = Vec::with_capacity(destinations.len());
        let mut dest_telemetries = Vec::with_capacity(destinations.len());
        for node_id in &destinations {
            let node = pipeline
                .get_node(node_id.index)
                .ok_or_else(|| Error::UnknownNode {
                    node: node_id.name.clone(),
                })?;
            dest_nodes.push(node);
            dest_contexts.push(build_state.node_context(&node_id.name)?);
            dest_telemetries.push(build_state.node_telemetry(&node_id.name)?);
        }

        let (pdata_senders, pdata_receivers) = PipelineFactory::<PData>::select_channel_type(
            &source_nodes,
            &dest_nodes,
            buffer_size,
            channel_id,
            &source_ports,
            &source_contexts,
            &source_telemetries,
            &dest_contexts,
            &dest_telemetries,
            &mut build_state.channel_metrics,
            channel_metrics_enabled,
        )?;

        let destinations = destinations.into_iter().zip(pdata_receivers).collect();
        Ok(HyperEdgeWiring {
            sources,
            senders: pdata_senders,
            destinations,
        })
    }
}

/// Builds hyper-edges directly from the top-level `connections` section.
fn collect_hyper_edges_runtime_from_connections<PData>(
    config: &PipelineConfig,
    build_state: &BuildState<PData>,
) -> Result<Vec<HyperEdgeRuntime>, Error> {
    let mut edges: Vec<HyperEdgeRuntime> = Vec::new();
    let mut edge_index: HashMap<HyperEdgeKey, Vec<usize>> = HashMap::new();

    for connection in config.connection_iter() {
        let mut destinations: Vec<NodeName> = connection
            .to_nodes()
            .into_iter()
            .map(|node_id| node_id.as_ref().to_string().into())
            .collect();
        if destinations.is_empty() {
            continue;
        }
        destinations.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
        destinations.dedup_by(|a, b| a.as_ref() == b.as_ref());

        let mut sources = Vec::new();
        for source in connection.from_sources() {
            let source_name: NodeName = source.node_id().as_ref().to_string().into();
            let registration = build_state.registration(&source_name)?;
            if !matches!(
                registration.node_type,
                NodeType::Receiver | NodeType::Processor
            ) {
                return Err(Error::UnknownNode { node: source_name });
            }
            sources.push(NodeIdPortName {
                node_id: registration.node_id.clone(),
                port: source.resolved_output_port(),
            });
        }
        if sources.is_empty() {
            continue;
        }
        sources.sort_by(|left, right| {
            let left_key = (left.node_id.name.as_ref(), left.port.as_ref());
            let right_key = (right.node_id.name.as_ref(), right.port.as_ref());
            left_key.cmp(&right_key)
        });
        sources.dedup_by(|left, right| {
            left.node_id.index == right.node_id.index && left.port.as_ref() == right.port.as_ref()
        });

        let dispatch_policy = connection.effective_dispatch_policy();
        let key = HyperEdgeKey {
            dispatch_policy: std::mem::discriminant(&dispatch_policy),
            destinations: destinations.clone(),
        };

        let mut match_index = None;
        if let Some(indexes) = edge_index.get(&key) {
            'candidate: for &index in indexes {
                let edge = &edges[index];
                for source in &sources {
                    if edge.sources.iter().any(|existing| {
                        existing.node_id.index == source.node_id.index
                            && existing.port.as_ref() != source.port.as_ref()
                    }) {
                        continue 'candidate;
                    }
                }
                match_index = Some(index);
                break;
            }
        }

        if let Some(index) = match_index {
            edges[index].sources.extend(sources);
        } else {
            edges.push(HyperEdgeRuntime {
                sources,
                dispatch_policy,
                destinations,
            });
            edge_index.entry(key).or_default().push(edges.len() - 1);
        }
    }

    for edge in &mut edges {
        edge.sources.sort_by(|left, right| {
            let left_key = (left.node_id.name.as_ref(), left.port.as_ref());
            let right_key = (right.node_id.name.as_ref(), right.port.as_ref());
            left_key.cmp(&right_key)
        });
        edge.sources.dedup_by(|left, right| {
            left.node_id.index == right.node_id.index && left.port.as_ref() == right.port.as_ref()
        });
    }

    Ok(edges)
}

const fn dispatch_policy_label(policy: &DispatchPolicy) -> &'static str {
    match policy {
        DispatchPolicy::OneOf => "one_of",
        DispatchPolicy::Broadcast => "broadcast",
    }
}

fn stable_hash64(value: &str) -> u64 {
    // FNV-1a 64-bit hash for a deterministic, dependency-free channel id.
    let mut hash = 0xcbf29ce484222325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod test {
    use super::*;
    use otel_arrow_dfe_config::ContextEntryName;
    use otel_arrow_dfe_config::context::policy::{
        ContextEntryDeclaration, ContextEntryDefinition, ContextEntryPart,
    };
    use otel_arrow_dfe_config::policy::{
        RateLimitAggregation, RateLimitEnforcement, RateLimitPressure, RateLimitUnit,
        TokenBucketPolicy,
    };
    use std::time::Duration;

    fn materialize_unit(_: &mut (), _: &pdata_context::ContextMaterializationPlan) {}

    /// Scenario: the factory of a node registers a metric set and then fails.
    /// Guarantees: the failed build leaves neither the node entity nor the metric set behind.
    #[test]
    fn failed_node_build_releases_the_node_entity() {
        static FACTORY: PipelineFactory<()> = PipelineFactory::new(&[], &[], &[], &[]);
        let (mut context, registry) = testing::test_pipeline_ctx();
        let _instance = testing::register_test_instance(&mut context);
        let entities = registry.entity_count();
        let mut build_state = BuildState::new();
        let node_id = build_state
            .next_node_id("node".into(), NodeType::Exporter, PipeNode::new(0))
            .expect("node id");

        let result: Result<ExporterWrapper<()>, Error> = FACTORY.build_node_wrapper(
            &mut build_state,
            &context,
            NodeType::Exporter,
            node_id,
            false,
            || {
                let _metrics = flow_metrics::FlowInputMessageMetrics::register(
                    &context.metric_set_registrar(),
                );
                assert_eq!(registry.entity_count(), entities + 1);
                assert_eq!(registry.metric_set_count(), 1);
                Err(Error::InternalError {
                    message: "node build failed".into(),
                })
            },
        );

        assert!(result.is_err());
        assert_eq!(registry.entity_count(), entities);
        assert_eq!(registry.metric_set_count(), 0);
    }

    /// Scenario: receiver construction sees every plan/materializer compatibility combination.
    /// Guarantees: only a present plan without a registered materializer fails configuration.
    #[test]
    fn context_materialization_support_fails_closed() {
        let declaration = ContextEntryDeclaration {
            name: ContextEntryName::try_from("request").expect("valid composite name"),
            definition: ContextEntryDefinition(vec![ContextEntryPart::Constant {
                name: ContextEntryName::try_from("route").expect("valid member name"),
                value: "dedicated".to_owned(),
            }]),
        };
        let plan = pdata_context::ContextMaterializationPlan::compile(&[declaration])
            .expect("plan compiles");

        assert!(validate_context_materialization_support::<()>(None, None).is_ok());
        assert!(validate_context_materialization_support(None, Some(materialize_unit)).is_ok());
        assert!(
            validate_context_materialization_support(Some(&plan), Some(materialize_unit)).is_ok()
        );
        let error = validate_context_materialization_support::<()>(Some(&plan), None)
            .expect_err("plan without materializer must fail");
        match error {
            Error::ConfigError(error) => match error.as_ref() {
                otel_arrow_dfe_config::error::Error::InvalidUserConfig { error } => {
                    assert_eq!(
                        error,
                        "pipeline data type does not support context materialization"
                    );
                }
                error => panic!("unexpected configuration error: {error}"),
            },
            error => panic!("unexpected receiver construction error: {error}"),
        }
    }

    /// Scenario: runtime metric levels resolve optional data-path measurements.
    /// Guarantees: detailed metrics enable node duration, item counts, and size while normal metrics enable none by default.
    #[test]
    fn detailed_runtime_metrics_enable_optional_data_path_measurements() {
        let normal = Interests::from_metric_level(MetricLevel::Normal);
        assert!(normal.contains(Interests::NODE_METRICS));
        assert!(!normal.contains(Interests::NODE_COMPLETION_DURATION));
        assert!(!normal.contains(Interests::NODE_LOCAL_DURATION));
        assert!(!normal.contains(Interests::NODE_ITEM_COUNTS));
        assert!(!normal.contains(Interests::NODE_SIZE));

        let detailed = Interests::from_metric_level(MetricLevel::Detailed);
        assert!(detailed.contains(Interests::NODE_METRICS));
        assert!(detailed.contains(Interests::NODE_COMPLETION_DURATION));
        assert!(detailed.contains(Interests::NODE_LOCAL_DURATION));
        assert!(detailed.contains(Interests::NODE_ITEM_COUNTS));
        assert!(detailed.contains(Interests::NODE_SIZE));
    }

    /// Scenario: One node opts into optional measurements below the detailed metric level.
    /// Guarantees: Effective node interests combine the pipeline level with only that node's telemetry policy.
    #[test]
    fn node_telemetry_policy_extends_effective_interests() {
        let mut node_config = NodeUserConfig::new_exporter_config("console");
        node_config.policies = Some(otel_arrow_dfe_config::node::NodePolicies {
            telemetry: Some(otel_arrow_dfe_config::node::NodeTelemetryPolicy {
                messages: true,
                completion_duration: true,
                duration: true,
                duration_distribution: otel_arrow_dfe_config::policy::DistributionTier::Detailed,
                item_counts: true,
                size: true,
            }),
        });

        let interests = Interests::for_node(MetricLevel::Normal, &node_config);
        assert!(interests.contains(Interests::NODE_METRICS));
        assert!(interests.contains(Interests::NODE_COMPLETION_DURATION));
        assert!(interests.contains(Interests::NODE_LOCAL_DURATION));
        assert!(interests.contains(Interests::NODE_ITEM_COUNTS));
        assert!(interests.contains(Interests::NODE_SIZE));
    }

    /// Scenario: One node opts into optional telemetry measurements at the basic metric level.
    /// Guarantees: all node telemetry interests, including message metrics, can be enabled below their default levels.
    #[test]
    fn node_telemetry_policy_enables_interests_at_basic_level() {
        let mut node_config = NodeUserConfig::new_exporter_config("console");
        node_config.policies = Some(otel_arrow_dfe_config::node::NodePolicies {
            telemetry: Some(otel_arrow_dfe_config::node::NodeTelemetryPolicy {
                messages: true,
                completion_duration: true,
                duration: true,
                duration_distribution: otel_arrow_dfe_config::policy::DistributionTier::Detailed,
                item_counts: true,
                size: true,
            }),
        });

        let interests = Interests::for_node(MetricLevel::Basic, &node_config);
        assert!(interests.contains(Interests::NODE_METRICS));
        assert!(interests.contains(Interests::NODE_COMPLETION_DURATION));
        assert!(interests.contains(Interests::NODE_LOCAL_DURATION));
        assert!(interests.contains(Interests::NODE_ITEM_COUNTS));
        assert!(interests.contains(Interests::NODE_SIZE));
    }

    fn admission_policy(unit: RateLimitUnit) -> RateLimiterPolicy {
        RateLimiterPolicy {
            enforcement: RateLimitEnforcement::Enforce,
            aggregation: RateLimitAggregation::ReceiverInstance,
            unit,
            pressure: RateLimitPressure::Soft,
            token_bucket: TokenBucketPolicy {
                allow: 10,
                interval: Duration::from_secs(1),
                burst: Some(10),
            },
        }
    }

    /// Scenario: a node explicitly opts out while effective limiters are available.
    /// Guarantees: an empty binding list produces an unconfigured binder.
    #[test]
    fn admission_resolution_honors_explicit_empty_opt_out() {
        let mut node = NodeUserConfig::new_receiver_config("urn:test:receiver:example");
        node.rate_limiters = Some(Vec::new());
        let policies = BTreeMap::from([(
            "ingress".to_owned(),
            admission_policy(RateLimitUnit::RequestBytes),
        )]);

        let binder = resolve_admission_binding(&node, &policies, None).expect("opt out resolves");

        assert!(!binder.is_configured());
    }

    /// Scenario: a node explicitly names a limiter absent from its effective policy map.
    /// Guarantees: resolution fails at startup instead of silently disabling admission.
    #[test]
    fn admission_resolution_rejects_unknown_explicit_name() {
        let mut node = NodeUserConfig::new_receiver_config("urn:test:receiver:example");
        node.rate_limiters = Some(vec!["missing".to_owned()]);

        let error = resolve_admission_binding(&node, &BTreeMap::new(), None)
            .expect_err("unknown limiter must fail");

        assert!(error.contains("does not name an effective limiter"));
    }

    /// Scenario: a node explicitly names two otherwise valid limiters.
    /// Guarantees: V1 rejects multi-limiter composition rather than applying only one
    /// or charging two buckets without atomic reservation semantics.
    #[test]
    fn admission_resolution_rejects_multiple_explicit_names() {
        let mut node = NodeUserConfig::new_receiver_config("urn:test:receiver:example");
        node.rate_limiters = Some(vec!["first".to_owned(), "second".to_owned()]);
        let policy = admission_policy(RateLimitUnit::RequestBytes);
        let policies =
            BTreeMap::from([("first".to_owned(), policy), ("second".to_owned(), policy)]);

        let error = resolve_admission_binding(&node, &policies, None)
            .expect_err("multiple bindings must fail");

        assert!(error.contains("at most one rate limiter binding"));
    }

    /// Scenario: a node omits its binding while an effective limiter exists.
    /// Guarantees: policy declarations remain ambient configuration until a node explicitly
    /// selects a limiter.
    #[test]
    fn admission_resolution_requires_explicit_binding() {
        let node = NodeUserConfig::new_receiver_config("urn:test:receiver:example");
        let policies = BTreeMap::from([(
            "ingress".to_owned(),
            admission_policy(RateLimitUnit::RequestBytes),
        )]);

        let binder =
            resolve_admission_binding(&node, &policies, Some(RateLimiterDeclarationScope::Engine))
                .expect("omitted binding resolves");

        assert!(!binder.is_configured());
    }

    /// Scenario: a node omits its binding while several effective limiters exist.
    /// Guarantees: the node remains unbound without requiring special ambiguity handling.
    #[test]
    fn admission_resolution_ignores_unselected_limiters() {
        let node = NodeUserConfig::new_receiver_config("urn:test:receiver:example");
        let policy = admission_policy(RateLimitUnit::RequestBytes);
        let policies =
            BTreeMap::from([("first".to_owned(), policy), ("second".to_owned(), policy)]);

        let binder =
            resolve_admission_binding(&node, &policies, None).expect("omitted binding resolves");

        assert!(!binder.is_configured());
    }

    #[test]
    fn test_interests() {
        assert_eq!(Interests::ACKS | Interests::NACKS, Interests::ACKS_OR_NACKS);
        assert_eq!(
            Interests::NODE_INPUT_METRICS | Interests::NODE_OUTPUT_METRICS,
            Interests::NODE_METRICS
        );
    }

    // -- ExtensionFactory tests -----------------------------------------------

    #[test]
    fn test_extension_factory_named_factory() {
        fn dummy_create(
            _: &ExtensionContext,
            _: otel_arrow_dfe_config::ExtensionId,
            _: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
            _: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            unimplemented!()
        }
        fn dummy_validate(
            _: &serde_json::Value,
        ) -> Result<(), otel_arrow_dfe_config::error::Error> {
            Ok(())
        }

        let factory = ExtensionFactory {
            name: "urn:test:example",
            description: "test extension",
            documentation_url: "",
            capabilities: None,
            create: dummy_create,
            validate_config: dummy_validate,
        };

        assert_eq!(factory.name(), "urn:test:example");

        let cloned = factory.clone();
        assert_eq!(cloned.name(), "urn:test:example");
        assert_eq!(cloned.description, "test extension");
    }

    // -- Error variant_name tests ---------------------------------------------

    #[test]
    fn test_extension_already_exists_variant_name() {
        let err = Error::ExtensionAlreadyExists {
            extension: "dup_ext".into(),
        };
        assert_eq!(err.variant_name(), "ExtensionAlreadyExists");
    }

    #[test]
    fn test_extension_factory_validate_config() {
        fn dummy_create(
            _: &ExtensionContext,
            _: otel_arrow_dfe_config::ExtensionId,
            _: Arc<otel_arrow_dfe_config::extension::ExtensionUserConfig>,
            _: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            unimplemented!()
        }
        fn dummy_validate(
            config: &serde_json::Value,
        ) -> Result<(), otel_arrow_dfe_config::error::Error> {
            if config.is_null() {
                Ok(())
            } else {
                Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: "expected null".into(),
                })
            }
        }

        let factory = ExtensionFactory {
            name: "urn:test:example",
            description: "test",
            documentation_url: "",
            capabilities: None,
            create: dummy_create,
            validate_config: dummy_validate,
        };

        assert!((factory.validate_config)(&serde_json::Value::Null).is_ok());
        assert!((factory.validate_config)(&serde_json::json!({"key": "val"})).is_err());
    }

    #[otel_arrow_dfe_telemetry_macros::metric_set(name = "test.extension.factory")]
    #[derive(Debug, Default, Clone)]
    struct FactoryTestMetrics {
        #[metric(unit = "{tick}")]
        ticks: otel_arrow_dfe_telemetry::instrument::Counter<u64>,
    }

    #[test]
    fn test_extension_factory_create_receives_extension_context() {
        use crate::extension::wrapper::ExtensionVariant;
        use crate::testing::test_extension_ctx;
        use otel_arrow_dfe_config::extension::{ExtensionUrn, ExtensionUserConfig};
        use otel_arrow_dfe_telemetry::registry::EntityKey;
        use std::cell::Cell;

        thread_local! {
            static REGISTERED_ENTITY: Cell<Option<EntityKey>> = const { Cell::new(None) };
        }

        fn entity_registering_create(
            ext_ctx: &ExtensionContext,
            name: otel_arrow_dfe_config::ExtensionId,
            _: Arc<ExtensionUserConfig>,
            _: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            let entity = ext_ctx.register_extension_entity(name, ExtensionVariant::Local);
            REGISTERED_ENTITY.with(|cell| cell.set(Some(entity)));
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: "no-op factory".into(),
            })
        }
        fn dummy_validate(
            _: &serde_json::Value,
        ) -> Result<(), otel_arrow_dfe_config::error::Error> {
            Ok(())
        }

        let factory = ExtensionFactory {
            name: "urn:otel:extension:test_ext",
            description: "test extension that registers an entity via ext_ctx",
            documentation_url: "",
            capabilities: None,
            create: entity_registering_create,
            validate_config: dummy_validate,
        };

        let (ctx, registry) = test_extension_ctx();
        let entities_before = registry.entity_count();
        let metrics_before = registry.metric_set_count();
        let user_config = Arc::new(ExtensionUserConfig::with_type(ExtensionUrn::from(
            "urn:otel:extension:test_ext",
        )));
        let ext_config = ExtensionConfig::with_control_channel_capacity("test_ext", 16);

        let result = (factory.create)(&ctx, "test_ext".into(), user_config, &ext_config);
        assert!(result.is_err());
        assert_eq!(registry.entity_count(), entities_before + 1);

        let entity_key = REGISTERED_ENTITY
            .with(|cell| cell.take())
            .expect("factory should have registered an entity via ext_ctx");
        let _metrics = ctx.register_metric_set_for_entity::<FactoryTestMetrics>(entity_key);
        assert_eq!(registry.metric_set_count(), metrics_before + 1);
    }
}
