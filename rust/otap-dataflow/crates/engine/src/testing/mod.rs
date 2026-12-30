// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Common testing utilities for engine components.
//!
//! This module provides shared testing constructs used across tests for receivers,
//! processors, and exporters. It includes:
//!
//! - Shared types like `TestMsg` for passing data through the pipeline in tests
//! - Counter mechanisms for tracking control message processing
//! - Utilities for setting up single-threaded async test runtimes
//! - Channel creation helpers for connecting components
//!
//! The specialized testing utilities for receivers, processors, and exporters are in their respective
//! submodules.

use crate::Interests;
use crate::context::{ControllerContext, PipelineContext};
#[cfg(any(test, feature = "test-utils"))]
use crate::context::{ExtensionContext, ExtensionHostContext};
use crate::control::NodeControlMsg;
#[cfg(test)]
use crate::entities::Flow;
#[cfg(any(test, feature = "test-utils"))]
use crate::entities::{EntityOwner, InstanceOwner, Pipeline, PipelineGroup};
#[cfg(any(test, feature = "test-utils"))]
use crate::entity_context::{NodeTelemetryHandle, with_node_telemetry_handle};
use crate::runtime::build_local_runtime;
use crate::runtime_services::PipelineRuntimeServices;
use otel_arrow_dfe_channel::mpsc;
use otel_arrow_dfe_config::engine::TokioRuntimeSettings;
use otel_arrow_dfe_config::engine::{
    ResolvedOtelDataflowSpec, ResolvedPipelineConfig, ResolvedPipelineRole,
};
use otel_arrow_dfe_config::node::NodeKind;
use otel_arrow_dfe_config::pipeline::PipelineConfig;
use otel_arrow_dfe_config::policy::{DistributionTier, Policies};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use tokio::runtime::LocalRuntime;

pub mod capability;
#[cfg(any(test, feature = "test-utils"))]
pub mod context;
#[cfg(any(test, feature = "test-utils"))]
pub mod dst;
pub mod exporter;
pub mod liveness;
pub mod node;
pub mod processor;
pub mod receiver;

pub use node::{test_node, test_nodes};

/// Registers a flow, and the pipeline instance that contains it. They stay registered, and
/// their registry stays in memory until the test process exits.
#[cfg(test)]
pub(crate) fn register_test_flow(
    context: &mut PipelineContext,
) -> otel_arrow_dfe_telemetry::registry::EntityKey {
    let owner = register_test_instance(context);
    let instance = owner.entities().instance;
    std::mem::forget(owner);
    context.metrics_registry().register_entity(
        Flow {
            id: "test_flow".into(),
            start_node: "start".into(),
            end_node: "end".into(),
            purpose: String::new(),
            pipeline_instance: instance,
        },
        &[],
    )
}

/// Registers the entities of a pipeline instance for a context that no controller launched.
///
/// The parents are released with the instance.
#[cfg(any(test, feature = "test-utils"))]
pub fn register_test_instance(context: &mut PipelineContext) -> InstanceOwner {
    let delete_queue = context.entity_delete_queue();
    let group = Arc::new(EntityOwner::register(
        Arc::clone(&delete_queue),
        PipelineGroup {
            id: context.pipeline_group_id().to_string(),
            engine: context.controller_context.engine_entity(),
        },
        None,
    ));
    let pipeline = EntityOwner::register(
        delete_queue,
        Pipeline {
            id: context.pipeline_id().to_string(),
            pipeline_group: group.key(),
        },
        Some(group),
    );
    context.register_instance(Arc::new(pipeline))
}

/// Registers a pdata channel that is connected to nothing.
#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn register_test_channel(
    context: &PipelineContext,
    mode: crate::attributes::ChannelMode,
    r#type: crate::attributes::ChannelType,
    r#impl: crate::attributes::ChannelImplementation,
) -> otel_arrow_dfe_telemetry::registry::EntityKey {
    context.register_channel_entity(
        "test_channel".into(),
        crate::attributes::ChannelKind::Pdata,
        mode,
        r#type,
        r#impl,
        Vec::new(),
    )
}

/// Creates instrumented shared MPMC endpoints and a terminal metrics snapshot reader.
///
/// Uses the production endpoint instrumentation with a test-local telemetry registry.
#[cfg(any(test, feature = "test-utils"))]
pub fn instrumented_shared_mpmc<T: crate::Unwindable>(
    capacity: usize,
) -> (
    crate::shared::message::SharedSender<T>,
    crate::shared::message::SharedReceiver<T>,
    impl Fn() -> Vec<otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot>,
) {
    use crate::attributes::{ChannelImplementation, ChannelMode, ChannelType};
    use crate::channel_metrics::{
        ChannelMetricsRegistry, ChannelPortAttributes, ChannelQueueMetrics,
        ChannelReceiverMetricSets, ChannelReceiverMetrics, ChannelSenderMetricSets,
        PdataChannelSenderMetricSets, SharedChannelQueueDepth,
    };
    use crate::shared::message::{SharedReceiver, SharedSender};

    let (ctx, _registry) = test_pipeline_ctx();
    let channel = register_test_channel(
        &ctx,
        ChannelMode::Shared,
        ChannelType::Mpmc,
        ChannelImplementation::Flume,
    );
    let registrar = ctx.metric_set_registrar_for_entity(channel);
    let port = |node_id: &str, port_id: &str| ChannelPortAttributes {
        node_id: node_id.into(),
        port_id: port_id.into(),
    };
    let sender_metrics = ChannelSenderMetricSets::Pdata(PdataChannelSenderMetricSets::register(
        &registrar,
        &port("source", "output"),
    ));
    let receiver_metrics = ChannelReceiverMetricSets::Pdata(ChannelReceiverMetrics::register(
        &registrar,
        &port("destination", "input"),
    ));
    let mut metrics = ChannelMetricsRegistry::default();
    let depth = SharedChannelQueueDepth::default();
    metrics.register_queue(
        ChannelQueueMetrics::register(&registrar),
        capacity as u64,
        depth.clone(),
    );
    let (sender, receiver) = flume::bounded(capacity);
    let sender = SharedSender::mpmc_with_metrics(
        sender,
        &mut metrics,
        sender_metrics,
        depth.clone(),
        Some(T::signal),
    );
    let receiver = SharedReceiver::mpmc_with_metrics(
        receiver,
        &mut metrics,
        receiver_metrics,
        depth,
        Some(T::signal),
    );
    let handles = metrics.into_handles();
    (sender, receiver, move || {
        handles
            .iter()
            .flat_map(|handle| handle.terminal_snapshots())
            .collect()
    })
}

/// Creates fresh pipeline runtime services for one logical test pipeline.
///
/// Tests that construct multiple effect handlers for the same pipeline should clone the returned
/// value and inject one clone into each handler.
///
/// # Panics
///
/// Panics when the test binary links invalid pdata codec registrations. Such registrations are a
/// test assembly error; tests for registry validation should construct the registry directly.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn test_pipeline_runtime_services() -> PipelineRuntimeServices {
    create_test_pipeline_runtime_services()
}

fn create_test_pipeline_runtime_services() -> PipelineRuntimeServices {
    PipelineRuntimeServices::new(Default::default())
        .expect("test binary must link valid pdata codec registrations")
}

/// Create a minimal [`PipelineContext`] suitable for unit tests that
/// need to register metrics or construct engine objects.
///
/// Returns both the context and the [`TelemetryRegistryHandle`] so
/// callers can inspect registered metrics.
#[must_use]
pub fn test_pipeline_ctx() -> (PipelineContext, TelemetryRegistryHandle) {
    test_pipeline_ctx_with_interests(Interests::empty())
}

/// Create a minimal [`PipelineContext`] with explicit node interests for tests.
#[must_use]
pub fn test_pipeline_ctx_with_interests(
    interests: Interests,
) -> (PipelineContext, TelemetryRegistryHandle) {
    test_pipeline_ctx_with_interests_and_duration_distribution(interests, DistributionTier::Normal)
}

/// Create a minimal [`PipelineContext`] with explicit node interests and local duration tier.
#[must_use]
pub fn test_pipeline_ctx_with_interests_and_duration_distribution(
    interests: Interests,
    duration_distribution: DistributionTier,
) -> (PipelineContext, TelemetryRegistryHandle) {
    let registry = TelemetryRegistryHandle::new();
    let controller = ControllerContext::new(registry.clone());
    let mut ctx = controller
        .pipeline_context_with("test_grp".into(), "test_pipeline".into(), 0, 1, 0)
        .with_node_context(
            "test_node".into(),
            "urn:test:processor:example".into(),
            NodeKind::Processor,
            HashMap::new(),
        );
    ctx.set_node_interests(interests);
    ctx.set_node_duration_distribution(duration_distribution);
    (ctx, registry)
}

/// Registers one node entity and calls `register` in its scope, as the engine does when it
/// creates a node.
///
/// Without a scope, tests register every metric set on a node entity of its own, so duplicate
/// metric sets are not detected.
#[cfg(any(test, feature = "test-utils"))]
pub fn with_test_node_scope<R>(ctx: &PipelineContext, register: impl FnOnce() -> R) -> R {
    let handle = NodeTelemetryHandle::new(ctx.metrics_registry(), ctx.register_node_entity());
    with_node_telemetry_handle(handle, register)
}

/// Compiles and installs bindings for one test pipeline.
///
/// Ignores engine and group policies.
/// Compile the full engine configuration to test inheritance or multiple pipelines.
///
/// # Errors
///
/// Returns configuration or declaration errors.
pub fn install_test_context_bindings<PData: 'static + Clone + std::fmt::Debug>(
    pipeline_ctx: &mut PipelineContext,
    factory: &crate::PipelineFactory<PData>,
    pipeline: PipelineConfig,
) -> Result<(), crate::error::Error> {
    install_bindings_with_context_policy(pipeline_ctx, factory, pipeline, None)
}

/// Like [`install_test_context_bindings`], but resolves the pipeline with
/// `context` as its context policy, as the engine resolver does for the
/// pipeline-level `policies.context`.
pub(crate) fn install_bindings_with_context_policy<PData: 'static + Clone + std::fmt::Debug>(
    pipeline_ctx: &mut PipelineContext,
    factory: &crate::PipelineFactory<PData>,
    pipeline: PipelineConfig,
    context: Option<otel_arrow_dfe_config::context::policy::ContextPolicy>,
) -> Result<(), crate::error::Error> {
    let mut policies = Policies::resolve(pipeline.policies());
    if let Some(mut context) = context {
        for definition in context.entries.values_mut() {
            definition.normalize();
        }
        policies.context = context;
    }
    let resolved = ResolvedOtelDataflowSpec {
        engine: Default::default(),
        pipelines: vec![ResolvedPipelineConfig {
            pipeline_group_id: pipeline_ctx.pipeline_group_id(),
            pipeline_id: pipeline_ctx.pipeline_id(),
            policies,
            codecs: otel_arrow_dfe_config::codecs::CodecsConfig::resolve(pipeline.codecs()),
            pipeline,
            topic_scope: otel_arrow_dfe_config::topic::TopicScope::GLOBAL,
            role: ResolvedPipelineRole::Regular,
        }],
    };
    pipeline_ctx
        .set_compiled_context_bindings(factory.compile_initial_context(&resolved)?.bindings);
    Ok(())
}

/// Returns the context for a node constructed outside a pipeline, with the
/// bindings compiled for a pipeline holding only that node.
///
/// # Errors
///
/// Returns the node's configuration or declaration errors.
///
/// # Panics
///
/// Panics if the node configuration does not serialize into a pipeline.
pub fn single_node_test_context<PData: 'static + Clone + std::fmt::Debug>(
    mut pipeline_ctx: PipelineContext,
    factory: &crate::PipelineFactory<PData>,
    node_id: &str,
    node_config: &otel_arrow_dfe_config::node::NodeUserConfig,
) -> Result<PipelineContext, crate::error::Error> {
    let pipeline = serde_json::from_value(serde_json::json!({ "nodes": { node_id: node_config } }))
        .expect("single-node pipeline configuration");
    install_test_context_bindings(&mut pipeline_ctx, factory, pipeline)?;
    Ok(pipeline_ctx.with_node_context(
        node_id.to_owned().into(),
        node_config.r#type.clone(),
        node_config.kind(),
        HashMap::new(),
    ))
}

/// Create a minimal [`ExtensionContext`] suitable for unit tests of the
/// extension subsystem. Returns the context and the underlying registry.
///
/// The entities of the extension have the id `test_extension`.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn test_extension_ctx() -> (ExtensionContext, TelemetryRegistryHandle) {
    let (host, registry) = test_extension_host_ctx();
    (
        ExtensionContext::new(host, "test_extension".into()),
        registry,
    )
}

/// Creates the context that the extensions of a test pipeline have in common.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub(crate) fn test_extension_host_ctx() -> (ExtensionHostContext, TelemetryRegistryHandle) {
    let registry = TelemetryRegistryHandle::new();
    let mut context = ControllerContext::new(registry.clone()).pipeline_context_with(
        "test_group".into(),
        "test_pipeline".into(),
        0,
        1,
        0,
    );
    // Keeps the instance registered. This also keeps the registry in memory until the test
    // process exits, so tests must not rely on it being freed earlier.
    std::mem::forget(register_test_instance(&mut context));
    (context.extension_host_context(), registry)
}

/// Create a minimal extension effect handler for tests that run an extension directly.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn test_extension_effect_handler(
    name: otel_arrow_dfe_config::ExtensionId,
) -> crate::extension::EffectHandler {
    let (tx, _rx) = flume::bounded(1);
    crate::extension::EffectHandler::new(
        name,
        otel_arrow_dfe_telemetry::reporter::MetricsReporter::new(tx),
        None,
    )
}

/// Creates an effect handler with an observable readiness probe for extension tests.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn test_extension_effect_handler_with_readiness(
    name: otel_arrow_dfe_config::ExtensionId,
    timeout: std::time::Duration,
) -> (
    crate::extension::EffectHandler,
    crate::extension::readiness::ReadinessProbe,
) {
    let (signaller, probe) = crate::extension::readiness::ReadinessSignaller::pair(timeout);
    let (tx, _rx) = flume::bounded(1);
    let effects = crate::extension::EffectHandler::new(
        name,
        otel_arrow_dfe_telemetry::reporter::MetricsReporter::new(tx),
        Some(signaller),
    );
    (effects, probe)
}

/// Takes a factory-built extension's readiness probe for offline wiring tests.
#[cfg(any(test, feature = "test-utils"))]
pub fn take_test_extension_readiness_probe(
    wrapper: &mut crate::extension::ExtensionWrapper,
) -> Option<crate::extension::readiness::ReadinessProbe> {
    wrapper.take_readiness_probe()
}

/// Wires the telemetry of an extension variant as the engine does when it keeps the variant.
///
/// `ext_ctx` is the context that the variant was created with. The entities and metric sets are
/// released with the returned wrapper.
#[cfg(any(test, feature = "test-utils"))]
#[must_use]
pub fn wire_test_extension(
    wrapper: crate::extension::ExtensionWrapper,
    ext_ctx: &mut ExtensionContext,
) -> (
    crate::extension::ExtensionWrapper,
    otel_arrow_dfe_telemetry::registry::EntityKey,
) {
    wrapper.wire_telemetry(ext_ctx, &mut Default::default(), false)
}

/// Run an extension through the engine's spawn and readiness gates, then shut it down.
///
/// The caller must drive `runtime` with [`tokio::runtime::LocalRuntime::block_on`].
///
/// # Errors
///
/// Returns engine startup errors, including readiness timeout and premature task exit.
///
/// # Panics
///
/// Panics if an extension still running after the gate fails to shut down cleanly.
#[cfg(any(test, feature = "test-utils"))]
pub async fn test_extension_readiness(
    wrapper: crate::extension::ExtensionWrapper,
    runtime: &LocalRuntime,
    ext_ctx: &mut ExtensionContext,
) -> Result<(), crate::error::Error> {
    let wired = wire_test_extension(wrapper, ext_ctx);
    let (tx, _rx) = flume::bounded(8);
    let mut lifecycle = crate::extension_lifecycle::ExtensionLifecycle::spawn(
        vec![wired],
        runtime,
        otel_arrow_dfe_telemetry::reporter::MetricsReporter::new(tx),
        Default::default(),
        ext_ctx.host(),
        crate::extension_monitor::ExtensionMetricsMonitor::disabled(),
    );
    let outcome = async {
        lifecycle.wait_all_spawned().await?;
        lifecycle.wait_all_ready().await
    }
    .await;
    lifecycle.initiate_shutdown(Some("extension readiness test finished"));
    while !lifecycle.is_empty() {
        match lifecycle.next_event().await {
            crate::extension_lifecycle::LifecycleEvent::Completion(result) => result
                .expect("test extension task joins")
                .expect("test extension shuts down cleanly"),
            crate::extension_lifecycle::LifecycleEvent::MonitorTick(_) => {
                unreachable!("test lifecycle monitoring is disabled")
            }
        }
    }
    outcome
}

/// A test message type used in component tests.
#[derive(Debug, PartialEq, Clone)]
pub struct TestMsg(pub String);

impl crate::ReceivedAtNode for TestMsg {
    fn received_at_node(&mut self, _node_id: usize, _node_interests: Interests) {}
}

impl crate::processor::FlowMetricHook for TestMsg {}

impl TestMsg {
    /// Creates a new test message with the given content.
    pub fn new<S: Into<String>>(content: S) -> Self {
        TestMsg(content.into())
    }
}

/// Set of counters for tracking the number of control messages processed.
#[derive(Clone)]
pub struct CtrlMsgCounters {
    timer_tick_count: Arc<AtomicUsize>,
    message_count: Arc<AtomicUsize>,
    config_count: Arc<AtomicUsize>,
    shutdown_count: Arc<AtomicUsize>,
}

impl CtrlMsgCounters {
    /// Creates a new set of counters with all counts initialized to zero.
    #[must_use]
    pub fn new() -> Self {
        CtrlMsgCounters {
            timer_tick_count: Arc::new(AtomicUsize::new(0)),
            message_count: Arc::new(AtomicUsize::new(0)),
            config_count: Arc::new(AtomicUsize::new(0)),
            shutdown_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Handles incoming control messages and increments the appropriate counter.
    pub fn update_with<PData>(&self, msg: &NodeControlMsg<PData>) {
        match msg {
            NodeControlMsg::TimerTick { .. } => self.increment_timer_tick(),
            NodeControlMsg::Config { .. } => self.increment_config(),
            NodeControlMsg::Shutdown { .. } => self.increment_shutdown(),
            _ => {}
        }
    }

    /// Increments the timer tick count.
    pub fn increment_timer_tick(&self) {
        _ = self
            .timer_tick_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Increments the message count.
    pub fn increment_message(&self) {
        _ = self
            .message_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Increments the config count.
    pub fn increment_config(&self) {
        _ = self
            .config_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Increments the shutdown count.
    pub fn increment_shutdown(&self) {
        _ = self
            .shutdown_count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// Gets the current timer tick count.
    #[must_use]
    pub fn get_timer_tick_count(&self) -> usize {
        self.timer_tick_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gets the current message count.
    #[must_use]
    pub fn get_message_count(&self) -> usize {
        self.message_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gets the current config count.
    #[must_use]
    pub fn get_config_count(&self) -> usize {
        self.config_count.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Gets the current shutdown count.
    #[must_use]
    pub fn get_shutdown_count(&self) -> usize {
        self.shutdown_count
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Asserts that the current counters match the expected values.
    pub fn assert(
        &self,
        timer_tick_count: usize,
        message_count: usize,
        config_count: usize,
        shutdown_count: usize,
    ) {
        assert_eq!(
            self.get_timer_tick_count(),
            timer_tick_count,
            "Timer tick count mismatch"
        );
        assert_eq!(
            self.get_message_count(),
            message_count,
            "Message count mismatch"
        );
        assert_eq!(
            self.get_config_count(),
            config_count,
            "Config count mismatch"
        );
        assert_eq!(
            self.get_shutdown_count(),
            shutdown_count,
            "Shutdown count mismatch"
        );
    }
}

impl Default for CtrlMsgCounters {
    fn default() -> Self {
        Self::new()
    }
}

/// Creates a local runtime for testing components.
#[must_use]
pub fn setup_test_runtime() -> LocalRuntime {
    // Check if we're already inside a Tokio runtime
    if tokio::runtime::Handle::try_current().is_ok() {
        panic!(
            "TestRuntime used inside an existing async runtime: change #[tokio::test] to #[test]."
        );
    }

    build_local_runtime("otap-test-local-runtime", &TokioRuntimeSettings::default())
        .expect("Failed to create new local runtime")
}

/// Helper to create `!Send` MPSC channels with a specific capacity.
///
/// This function creates a sender-receiver pair with the given capacity.
#[must_use]
pub fn create_not_send_channel<T>(capacity: usize) -> (mpsc::Sender<T>, mpsc::Receiver<T>) {
    mpsc::Channel::new(capacity)
}
