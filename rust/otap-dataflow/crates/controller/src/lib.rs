// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! OTAP Dataflow Engine Controller
//!
//! This controller is responsible for deploying, managing, and monitoring pipeline groups
//! within the current process.
//!
//! Each pipeline configuration declares its CPU requirements through
//! `policies.resources.core_allocation`.
//! Based on this policy, the controller allocates CPU cores and spawns one dedicated
//! thread per assigned core. Threads are pinned to distinct CPU cores, following a
//! strict thread-per-core model.
//!
//! A pipeline deployed on `n` cores results in `n` worker threads. Hot data paths are
//! fully contained within each thread to maximize CPU cache locality and minimize
//! cross-thread contention. Inter-thread communication is restricted to control
//! messages and internal telemetry only.
//!
//! By default, pipelines are expected to run on dedicated CPU cores. It is possible
//! to deploy multiple pipeline configurations on the same cores, primarily for
//! consolidation, testing, or transitional deployments. This comes at the cost of
//! reduced efficiency, especially cache locality. Even in this mode, pipeline
//! instances run in independent threads and do not share mutable data structures.
//!
//! Pipelines do not perform implicit work stealing, dynamic scheduling, or automatic
//! load balancing across threads. Any form of cross-pipeline or cross-thread data
//! exchange must be explicitly modeled.
//!
//! In the future, controller-managed named channels will be introduced as the
//! recommended mechanism to implement explicit load balancing and routing schemes
//! within the engine. These channels will complement the existing SO_REUSEPORT-based
//! load balancing mechanism already supported at the receiver level on operating
//! systems that provide it.
//!
//! Pipelines can be gracefully shut down by sending control messages through their
//! control channels.
//!
//! Future work includes:
//! - TODO: Complete status and health checks for pipelines
//! - TODO: Live pipeline updates
//! - TODO: Better resource control

use crate::error::Error;
use crate::thread_task::{ThreadLocalTaskHandle, spawn_thread_local_task};
use core_affinity::CoreId;
use otel_arrow_dfe_admin::ControlPlane;
use otel_arrow_dfe_config::codecs::ResolvedCodecsConfig;
use otel_arrow_dfe_config::engine::{
    OtelDataflowSpec, ResolvedOtelDataflowSpec, ResolvedPipelineConfig, ResolvedPipelineRole,
    SYSTEM_OBSERVABILITY_PIPELINE_ID, SYSTEM_PIPELINE_GROUP_ID,
};
use otel_arrow_dfe_config::extension::{ExtensionUrn, ExtensionUserConfig};
use otel_arrow_dfe_config::node::{NodeKind, NodeUserConfig};
use otel_arrow_dfe_config::pipeline::telemetry::AttributeValue;
use otel_arrow_dfe_config::pipeline_group::PipelineGroupConfig;
use otel_arrow_dfe_config::policy::MemoryLimiterMode;
use otel_arrow_dfe_config::policy::{
    ChannelCapacityPolicy, CoreAllocation, CoreAllocationStrategy, RateLimiterPolicy,
    RuntimeRecoveryPolicy, TelemetryPolicy,
};
use otel_arrow_dfe_config::topic::{
    TopicAckPropagationMode, TopicBackendKind, TopicBroadcastAckMode, TopicBroadcastOnLagPolicy,
    TopicImplSelectionPolicy, TopicScope, TopicSpec,
};
use otel_arrow_dfe_config::{
    DeployedPipelineKey, ExtensionId, PipelineGroupId, PipelineId, PipelineKey,
    SubscriptionGroupName, TopicName, pipeline::PipelineConfig,
};
use otel_arrow_dfe_engine::PipelineFactory;
use otel_arrow_dfe_engine::ReceivedAtNode;
use otel_arrow_dfe_engine::Unwindable;
use otel_arrow_dfe_engine::context::{ControllerContext, PipelineContext};
use otel_arrow_dfe_engine::control::{
    PipelineAdminSender, PipelineCompletionMsgReceiver, PipelineCompletionMsgSender,
    RuntimeCtrlMsgReceiver, RuntimeCtrlMsgSender, pipeline_completion_msg_channel,
    runtime_ctrl_msg_channel,
};
use otel_arrow_dfe_engine::entity_context::{
    node_entity_key, pipeline_entity_key, set_pipeline_entity_key,
};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::listener_group::ListenerGroupSnapshot;
use otel_arrow_dfe_engine::memory_limiter::{
    EffectiveMemoryLimiter, MemoryLimiterTick, MemoryPressureBehaviorConfig, MemoryPressureChanged,
    MemoryPressureLevel,
};
use otel_arrow_dfe_engine::pdata_context::{CompiledContextBindings, ContextRuntimeRequirements};
use otel_arrow_dfe_engine::processor::FlowMetricHook;
use otel_arrow_dfe_engine::topic::{
    InMemoryBackend, PipelineTopicBinding, TopicBroker, TopicOptions, TopicPublishOutcomeConfig,
    TopicSet,
};
use otel_arrow_dfe_engine::topology::NumaTopology;
use otel_arrow_dfe_state::store::{ObservedStateHandle, ObservedStateStore};
use otel_arrow_dfe_telemetry::event::{EngineEvent, ErrorSummary, ObservedEventReporter};
use otel_arrow_dfe_telemetry::output_service::{
    OutputService, OutputServiceConfig, ServiceStats, ShutdownOutcome,
};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_telemetry::{
    InternalTelemetrySettings, InternalTelemetrySystem, TracingSetup,
    log_filter::RuntimeLogFilterHandle, otel_info_span, raw_error, resource_detectors,
    self_tracing::LogContext,
};
use smallvec::smallvec;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

pub use linkme::distributed_slice;

/// Built-in controller-level extensions.
pub mod controller_monitor;
/// Error types and helpers for the controller module.
pub mod error;

/// Available controller extensions.
pub mod extension;

mod listener_group;
/// URN of the built-in dataflow controller.
pub const CONTROLLER_URN: &str = "urn:otel:controller:main";

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = CONTROLLER_URN,
    target = "otel.controller.main",
);

mod live_control;
mod placement;
/// Reusable startup helpers (validation, CLI overrides, system info).
pub mod startup;
/// Utilities to spawn async tasks on dedicated threads with graceful shutdown.
pub mod thread_task;

pub use controller_monitor::{
    CONTROLLER_MONITOR_EXTENSION_URN, ControllerMonitorConfig,
    register_builtin_controller_extensions,
};

use live_control::{ControllerRuntime, LaunchedPipelineThread, LogicalPipelineDeployment};
use placement::{CorePlacement, PipelinePlacement, PlacementPlanner, PlacementSnapshot};

use otel_arrow_dfe_engine::component_inventory;

/// Controller for managing pipelines in a thread-per-core model.
///
/// # Thread Safety
/// This struct is designed to be used in multi-threaded contexts. Each pipeline is run on a
/// dedicated thread pinned to a CPU core.
/// Intended for use as a long-lived process controller.
#[component_inventory(
    id = "urn:otel:controller:main",
    category = Controller,
    description = "Pipeline controller managing pipeline lifecycle, dynamic re-configuration, and health monitoring",
)]
pub struct Controller<PData: 'static + Clone + Send + Sync + std::fmt::Debug> {
    /// The pipeline factory used to build runtime pipelines.
    pipeline_factory: &'static PipelineFactory<PData>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    ParkMainThread,
    ShutdownWhenDone,
}

/// Error type returned by controller extension startup and runtime tasks.
pub type ControllerExtensionError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Future returned by a running controller extension task.
pub type ControllerExtensionTask =
    Pin<Box<dyn Future<Output = Result<(), ControllerExtensionError>> + 'static>>;

/// Factory for the async task that runs a configured controller extension.
pub type ControllerExtensionTaskFactory =
    Box<dyn FnOnce(CancellationToken) -> ControllerExtensionTask + Send + 'static>;

/// Static validator for controller extension user configuration.
pub type ControllerExtensionValidateFn =
    fn(config: &serde_json::Value) -> Result<(), otel_arrow_dfe_config::error::Error>;

type ControllerExtensionStartFn = dyn Fn(
        ControllerExtensionContext,
    ) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError>
    + Send
    + Sync
    + 'static;

/// A statically linked controller extension factory.
///
/// Downstream extension crates can contribute instances to
/// [`CONTROLLER_EXTENSION_FACTORIES`] with `linkme` distributed slices. The
/// default [`ControllerExtensionRegistry`] loads those linked factories
/// automatically.
#[derive(Clone, Copy)]
pub struct ControllerExtensionFactory {
    /// Extension type URN matched against `engine.controller.extensions.<id>.type`.
    pub name: &'static str,
    /// Short human-readable extension description.
    pub description: &'static str,
    /// URL to extension documentation, when available.
    pub documentation_url: &'static str,
    /// Validates the extension-specific config statically, without starting the extension.
    pub validate_config: ControllerExtensionValidateFn,
    /// Starts one configured controller extension instance.
    pub start: fn(
        ControllerExtensionContext,
    ) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError>,
}

/// Statically linked controller extension factories.
#[distributed_slice]
pub static CONTROLLER_EXTENSION_FACTORIES: [ControllerExtensionFactory] = [..];

/// Context passed to controller extension factories.
#[derive(Clone)]
pub struct ControllerExtensionContext {
    /// Configured extension instance identifier.
    pub extension_id: ExtensionId,
    /// Configured extension envelope, including type URN and opaque config.
    pub extension: Arc<ExtensionUserConfig>,
    /// Semantic control-plane handle for live engine operations.
    pub control_plane: Arc<dyn ControlPlane>,
    /// Read handle for observed runtime state.
    pub observed_state: ObservedStateHandle,
    /// Shared telemetry registry used by the engine and admin telemetry endpoints.
    pub telemetry_registry: TelemetryRegistryHandle,
    /// Initial bootstrap configuration used to start the controller.
    pub engine_config: OtelDataflowSpec,
}

#[derive(Clone)]
struct RegisteredControllerExtensionFactory {
    start: Arc<ControllerExtensionStartFn>,
    validate_config: ControllerExtensionValidateFn,
}

/// Registry of controller extension factories keyed by extension type URN.
#[derive(Clone)]
pub struct ControllerExtensionRegistry {
    factories: HashMap<ExtensionUrn, RegisteredControllerExtensionFactory>,
}

impl Default for ControllerExtensionRegistry {
    fn default() -> Self {
        Self::from_factories(&CONTROLLER_EXTENSION_FACTORIES)
    }
}

impl ControllerExtensionRegistry {
    /// Creates an empty registry without auto-discovered linked factories.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            factories: HashMap::new(),
        }
    }

    /// Creates a registry from statically linked controller extension factories.
    #[must_use]
    pub fn from_factories(factories: &'static [ControllerExtensionFactory]) -> Self {
        let mut registry = Self::empty();
        for factory in factories {
            registry.register_factory(*factory);
        }
        registry
    }

    /// Registers a statically linked controller extension factory.
    pub fn register_factory(&mut self, factory: ControllerExtensionFactory) {
        self.register(factory.name.into(), factory.start, factory.validate_config);
    }

    /// Registers a factory for a controller extension type.
    pub fn register<F>(
        &mut self,
        extension_type: ExtensionUrn,
        factory: F,
        validate_config: ControllerExtensionValidateFn,
    ) where
        F: Fn(
                ControllerExtensionContext,
            ) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError>
            + Send
            + Sync
            + 'static,
    {
        let replaced = self.factories.insert(
            extension_type.clone(),
            RegisteredControllerExtensionFactory {
                start: Arc::new(factory),
                validate_config,
            },
        );
        if replaced.is_some() {
            otel_warn!(
                "controller.extension_factory.duplicate_registration",
                extension_type = extension_type.as_str(),
                message = "Controller extension factory registration overwrote an existing factory for the same extension type"
            );
        }
    }

    fn get(&self, extension_type: &ExtensionUrn) -> Option<RegisteredControllerExtensionFactory> {
        self.factories.get(extension_type).cloned()
    }
}

/// Optional runtime integrations used when starting the controller.
#[derive(Clone, Default)]
pub struct ControllerRunOptions {
    /// Controller extension factories available to configured controller extensions.
    pub extensions: ControllerExtensionRegistry,
    /// Build-time identity of the binary, used to seed default self-telemetry resource
    /// attributes. Populate from the binary crate (e.g. `CARGO_BIN_NAME`/`CARGO_PKG_VERSION`).
    pub build_info: BuildInfo,
    /// Whether the controller handles process-wide OS termination signals.
    /// Defaults to `false` so embedding hosts retain signal ownership. Standalone
    /// binaries that own the process can opt in explicitly.
    pub handle_os_signals: bool,
    #[cfg(test)]
    fail_final_console_metrics: bool,
}

/// Build-time identity of the collector binary.
///
/// Seeds `service.name`/`service.version` as the lowest-precedence self-telemetry resource
/// defaults, so an unconfigured collector reports its own name and version. Explicit resource
/// attributes and the `env`/`service_name` detectors override these. `None` fields are not seeded.
#[derive(Clone, Debug, Default)]
pub struct BuildInfo {
    /// Default `service.name` (e.g. the binary name).
    pub service_name: Option<String>,
    /// Default `service.version` (e.g. the crate version).
    pub service_version: Option<String>,
}

impl BuildInfo {
    /// Non-empty build-info values as resource attribute pairs.
    fn seed_attrs(&self) -> Vec<(String, AttributeValue)> {
        [
            ("service.name", self.service_name.as_deref()),
            ("service.version", self.service_version.as_deref()),
        ]
        .into_iter()
        .filter_map(|(key, value)| {
            value
                .filter(|v| !v.is_empty())
                .map(|v| (key.to_string(), AttributeValue::String(v.to_string())))
        })
        .collect()
    }
}

/// Layer `detected` then `build_info` defaults into `resource`, filling only keys not already
/// present. Applied lowest-precedence-last, this yields config > detectors > build-info: the
/// existing (config) entries win, detected attributes fill remaining gaps, and build-info
/// defaults fill whatever is still unset.
fn merge_resource_defaults(
    resource: &mut HashMap<String, AttributeValue>,
    detected: Vec<(String, AttributeValue)>,
    build_info: &BuildInfo,
) {
    for (key, value) in detected {
        let _ = resource.entry(key).or_insert(value);
    }
    for (key, value) in build_info.seed_attrs() {
        let _ = resource.entry(key).or_insert(value);
    }
}

struct PreparedControllerExtension {
    extension_id: ExtensionId,
    task_factory: ControllerExtensionTaskFactory,
}

/// Handle to the dedicated controller Tokio runtime thread hosting engine- and
/// pipeline-group-scoped `Shared` capability extensions.
struct ScopedExtensionsThreadHandle {
    shutdown_tx: Option<tokio::sync::oneshot::Sender<String>>,
    join_handle: Option<thread::JoinHandle<Result<(), Error>>>,
}

impl ScopedExtensionsThreadHandle {
    /// Spawns the dedicated `"scoped-extensions"` Tokio runtime thread,
    /// constructs all engine- and group-scoped `Shared` extensions once per
    /// scope, spawns active tasks, and waits for spawn and readiness barriers
    /// before returning the handle and shared capability catalog.
    fn start(
        engine_config: OtelDataflowSpec,
        extension_factories: &'static HashMap<
            &'static str,
            otel_arrow_dfe_engine::ExtensionFactory,
        >,
        controller_ctx: ControllerContext,
        metrics_reporter: MetricsReporter,
        tracing_setup: TracingSetup,
        control_plane: Arc<dyn ControlPlane>,
        release_instance_wait: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<
        (
            Self,
            otel_arrow_dfe_engine::capability::registry::ScopedExtensionCatalog,
        ),
        Error,
    > {
        let (startup_tx, startup_rx) = std_mpsc::sync_channel::<
            Result<otel_arrow_dfe_engine::capability::registry::ScopedExtensionCatalog, Error>,
        >(1);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<String>();

        let join_handle = thread::Builder::new()
            .name("scoped-extensions".to_owned())
            .spawn(move || {
                tracing_setup.with_subscriber(|| {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .name("scoped-extensions")
                        .build_local(tokio::runtime::LocalOptions::default())
                        .map_err(|err| Error::PipelineRuntimeError {
                            source: Box::new(std::io::Error::other(format!(
                                "failed to create scoped-extensions Tokio runtime: {err}"
                            ))),
                        });
                    let rt = match rt {
                        Ok(rt) => rt,
                        Err(err) => {
                            let _ = startup_tx.send(Err(err));
                            return Ok(());
                        }
                    };

                    let host = match otel_arrow_dfe_engine::scoped_extensions::ScopedExtensionHost::build(
                        &engine_config,
                        extension_factories,
                        &controller_ctx,
                    ) {
                        Ok(host) => host,
                        Err(err) => {
                            let _ = startup_tx.send(Err(Error::PipelineRuntimeError {
                                source: Box::new(err),
                            }));
                            return Ok(());
                        }
                    };
                    let catalog = host.catalog();
                    let running = match host.spawn_and_await_ready(&rt, metrics_reporter) {
                        Ok(running) => running,
                        Err(err) => {
                            let _ = startup_tx.send(Err(Error::PipelineRuntimeError {
                                source: Box::new(err),
                            }));
                            return Ok(());
                        }
                    };

                    let _ = startup_tx.send(Ok(catalog));

                    let result = rt.block_on(running.run_until_shutdown(shutdown_rx, |err| {
                        let error = err.to_string();
                        otel_error!(
                            "controller.extension_runtime_failed",
                            extension_id = "scoped-extensions",
                            error = error.as_str(),
                            message = "Scoped shared extension failed at runtime; requesting engine shutdown"
                        );
                        if let Err(shutdown_err) = control_plane.shutdown_all(10) {
                            otel_warn!(
                                "controller.extension_runtime_shutdown_failed",
                                extension_id = "scoped-extensions",
                                error = format!("{shutdown_err:?}"),
                                message = "Failed to shut down pipelines after scoped extension runtime failure"
                            );
                        }
                        release_instance_wait();
                    }));

                    result.map_err(|err| Error::PipelineRuntimeError {
                        source: Box::new(err),
                    })
                })
            })
            .map_err(|source| Error::ThreadSpawnError {
                thread_name: "scoped-extensions".to_owned(),
                source,
            })?;

        match startup_rx.recv() {
            Ok(Ok(catalog)) => Ok((
                Self {
                    shutdown_tx: Some(shutdown_tx),
                    join_handle: Some(join_handle),
                },
                catalog,
            )),
            Ok(Err(err)) => {
                let _ = join_handle.join();
                Err(err)
            }
            Err(err) => {
                let _ = join_handle.join();
                Err(Error::PipelineRuntimeError {
                    source: Box::new(err),
                })
            }
        }
    }

    fn shutdown_and_join(mut self) -> Result<(), Error> {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send("controller pipelines drained".to_owned());
        }
        match self.join_handle.take().expect("join handle missing").join() {
            Ok(res) => res,
            Err(panic) => Err(Error::ThreadJoinPanic {
                thread_name: "scoped-extensions".to_owned(),
                panic_message: format!("{panic:?}"),
            }),
        }
    }
}

impl Drop for ScopedExtensionsThreadHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send("controller teardown".to_owned());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

struct DeclaredTopics<PData: 'static + Clone + Send + Sync + std::fmt::Debug> {
    bindings_by_scope: HashMap<TopicScope, HashMap<TopicName, PipelineTopicBinding<PData>>>,
    inferred_mode_reports: Vec<InferredTopicModeReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InferredTopicMode {
    Mixed,
    BalancedOnly,
    BroadcastOnly,
}

impl InferredTopicMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Mixed => "mixed",
            Self::BalancedOnly => "balanced_only",
            Self::BroadcastOnly => "broadcast_only",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TopicBackendCapabilities {
    supports_balanced_only: bool,
    supports_broadcast_only: bool,
    supports_mixed: bool,
    supports_broadcast_on_lag_drop_oldest: bool,
    supports_broadcast_on_lag_disconnect: bool,
    supports_ack_propagation_disabled: bool,
    supports_ack_propagation_auto: bool,
}

impl TopicBackendCapabilities {
    const fn supports_mode(self, mode: InferredTopicMode) -> bool {
        match mode {
            InferredTopicMode::BalancedOnly => self.supports_balanced_only,
            InferredTopicMode::BroadcastOnly => self.supports_broadcast_only,
            InferredTopicMode::Mixed => self.supports_mixed,
        }
    }

    const fn supports_broadcast_on_lag(self, policy: TopicBroadcastOnLagPolicy) -> bool {
        match policy {
            TopicBroadcastOnLagPolicy::DropOldest => self.supports_broadcast_on_lag_drop_oldest,
            TopicBroadcastOnLagPolicy::Disconnect => self.supports_broadcast_on_lag_disconnect,
        }
    }

    const fn supports_ack_propagation(self, policy: TopicAckPropagationMode) -> bool {
        match policy {
            TopicAckPropagationMode::Disabled => self.supports_ack_propagation_disabled,
            TopicAckPropagationMode::Auto => self.supports_ack_propagation_auto,
        }
    }
}

const fn broadcast_on_lag_policy_value(policy: TopicBroadcastOnLagPolicy) -> &'static str {
    match policy {
        TopicBroadcastOnLagPolicy::DropOldest => "drop_oldest",
        TopicBroadcastOnLagPolicy::Disconnect => "disconnect",
    }
}

const fn ack_propagation_policy_value(policy: TopicAckPropagationMode) -> &'static str {
    match policy {
        TopicAckPropagationMode::Disabled => "disabled",
        TopicAckPropagationMode::Auto => "auto",
    }
}

#[derive(Debug, Default)]
struct TopicUsageSummary {
    receiver_refs: usize,
    exporter_refs: usize,
    has_broadcast_receivers: bool,
    balanced_groups: HashSet<SubscriptionGroupName>,
    has_unknown_receiver_mode: bool,
}

#[derive(Debug)]
enum TopicReceiverMode {
    Broadcast,
    Balanced(SubscriptionGroupName),
    Unknown,
}

#[derive(Debug, Clone)]
struct InferredTopicModeReport {
    topic: TopicName,
    topology_mode: InferredTopicMode,
    selected_mode: InferredTopicMode,
    selection_policy: TopicImplSelectionPolicy,
    receiver_refs: usize,
    exporter_refs: usize,
    balanced_group_count: usize,
    has_broadcast_receivers: bool,
    has_unknown_receiver_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum TopicWiringVertex {
    PipelineNode {
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        node_id: otel_arrow_dfe_config::NodeId,
    },
    Topic {
        declared_name: TopicName,
    },
}

impl TopicWiringVertex {
    fn label(&self) -> String {
        match self {
            Self::PipelineNode {
                pipeline_group_id,
                pipeline_id,
                node_id,
            } => format!(
                "pipeline:{}/{}/{}",
                pipeline_group_id.as_ref(),
                pipeline_id.as_ref(),
                node_id.as_ref()
            ),
            Self::Topic { declared_name } => format!("topic:{}", declared_name.as_ref()),
        }
    }
}

/// Returns the set of entity keys relevant to this context.
fn engine_context() -> LogContext {
    if let Some(node) = node_entity_key() {
        smallvec![node]
    } else if let Some(pipeline) = pipeline_entity_key() {
        smallvec![pipeline]
    } else {
        smallvec![]
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> Controller<PData>
{
    /// Creates a new controller with the given pipeline factory.
    pub const fn new(pipeline_factory: &'static PipelineFactory<PData>) -> Self {
        Self { pipeline_factory }
    }

    /// Validate component configuration and direct topic delivery contracts without starting the engine.
    pub fn validate_engine_components(&self, engine_cfg: &OtelDataflowSpec) -> Result<(), String> {
        let resolved =
            startup::resolve_and_validate_engine_components(engine_cfg, self.pipeline_factory)
                .map_err(|error| error.to_string())?;
        self.validate_direct_topic_routes(engine_cfg, &resolved)
            .map_err(|error| error.to_string())
    }

    fn validate_direct_topic_routes(
        &self,
        config: &OtelDataflowSpec,
        resolved: &ResolvedOtelDataflowSpec,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (global, groups) = Self::build_declared_topic_name_maps(config)?;
        let (modes, _) = Self::infer_topic_modes(config, &global, &groups)?;
        for pipeline in &resolved.pipelines {
            let mut exporters = pipeline
                .pipeline
                .node_iter()
                .filter(|(_, node)| node.r#type.as_str() == "urn:otel:exporter:topic")
                .peekable();
            if exporters.peek().is_none() {
                continue;
            }
            let requirements = self
                .pipeline_factory
                .resolve_connection_wiring_contracts(&pipeline.pipeline)?;
            for (name, node) in exporters {
                let Some(required) = requirements.get(name) else {
                    continue;
                };
                let topic = Self::parse_topic_name_from_node_config(node)
                    .ok_or_else(|| format!("invalid topic in exporter `{name}`"))?;
                let group = &pipeline.pipeline_group_id;
                let declared =
                    Self::resolve_declared_topic_name(group, &topic, &global, &groups)
                        .ok_or_else(|| format!("unknown topic `{topic}` in exporter `{name}`"))?;
                let spec = config
                    .resolve_topic_spec(group, &topic)
                    .expect("resolved declared topic has a specification");
                let selected = Self::apply_topic_impl_selection_policy(
                    modes[&declared],
                    spec.impl_selection
                        .unwrap_or(config.engine.topics.impl_selection),
                );
                Self::validate_topic_runtime_support(&declared, &spec, selected)?;
                required.validate_topic(
                    name,
                    &topic,
                    spec.policies.ack_propagation.mode,
                    selected == InferredTopicMode::BalancedOnly,
                )?;
            }
        }
        Ok(())
    }

    /// Starts the controller with the given engine configurations.
    pub fn run_forever(&self, engine_config: OtelDataflowSpec) -> Result<(), Error> {
        self.run_forever_with_options(engine_config, ControllerRunOptions::default())
    }

    /// Starts the controller with the given engine configuration and runtime options.
    pub fn run_forever_with_options(
        &self,
        engine_config: OtelDataflowSpec,
        options: ControllerRunOptions,
    ) -> Result<(), Error> {
        self.run_with_mode(engine_config, RunMode::ParkMainThread, options)
    }

    /// Starts the controller with the given engine configurations.
    ///
    /// Runs until pipelines are shut down, then closes telemetry/admin services.
    pub fn run_till_shutdown(&self, engine_config: OtelDataflowSpec) -> Result<(), Error> {
        self.run_till_shutdown_with_options(engine_config, ControllerRunOptions::default())
    }

    /// Starts the controller with the given engine configuration and runtime options.
    ///
    /// Runs until pipelines are shut down, then closes telemetry/admin services.
    pub fn run_till_shutdown_with_options(
        &self,
        engine_config: OtelDataflowSpec,
        options: ControllerRunOptions,
    ) -> Result<(), Error> {
        self.run_with_mode(engine_config, RunMode::ShutdownWhenDone, options)
    }

    fn map_topic_spec_to_options(
        spec: &TopicSpec,
        inferred_mode: InferredTopicMode,
    ) -> TopicOptions {
        let balanced_capacity = spec.policies.balanced.queue_capacity.max(1);
        let broadcast_capacity = spec.policies.broadcast.queue_capacity.max(1);
        let broadcast_on_lag = spec.policies.broadcast.on_lag;
        let broadcast_ack_mode = spec.policies.broadcast.ack_mode;
        match inferred_mode {
            InferredTopicMode::Mixed => TopicOptions::Mixed {
                balanced_capacity,
                broadcast_capacity,
                on_lag: broadcast_on_lag,
                ack_mode: broadcast_ack_mode,
            },
            InferredTopicMode::BalancedOnly => TopicOptions::BalancedOnly {
                capacity: balanced_capacity,
            },
            InferredTopicMode::BroadcastOnly => TopicOptions::BroadcastOnly {
                capacity: broadcast_capacity,
                on_lag: broadcast_on_lag,
                ack_mode: broadcast_ack_mode,
            },
        }
    }

    fn map_topic_spec_to_publish_outcome_config(spec: &TopicSpec) -> TopicPublishOutcomeConfig {
        TopicPublishOutcomeConfig {
            max_in_flight: spec.policies.ack_propagation.max_in_flight.max(1),
            timeout: spec.policies.ack_propagation.timeout,
        }
    }

    fn build_declared_topic_name_maps(
        config: &OtelDataflowSpec,
    ) -> Result<
        (
            HashMap<TopicName, TopicName>,
            HashMap<(PipelineGroupId, TopicName), TopicName>,
        ),
        Error,
    > {
        let mut global_names = HashMap::new();
        let mut group_names = HashMap::new();

        for topic_name in config.topics.keys() {
            let declared_name =
                Self::parse_topic_name(&format!("global::{}", topic_name.as_ref()))?;
            _ = global_names.insert(topic_name.clone(), declared_name);
        }

        for (group_id, group_cfg) in &config.groups {
            for topic_name in group_cfg.topics.keys() {
                let declared_name = Self::parse_topic_name(&format!(
                    "group::{}::{}",
                    group_id.as_ref(),
                    topic_name.as_ref()
                ))?;
                _ = group_names.insert((group_id.clone(), topic_name.clone()), declared_name);
            }
        }

        Ok((global_names, group_names))
    }

    fn resolve_declared_topic_name(
        pipeline_group_id: &PipelineGroupId,
        topic_name: &TopicName,
        global_names: &HashMap<TopicName, TopicName>,
        group_names: &HashMap<(PipelineGroupId, TopicName), TopicName>,
    ) -> Option<TopicName> {
        group_names
            .get(&(pipeline_group_id.clone(), topic_name.clone()))
            .cloned()
            .or_else(|| global_names.get(topic_name).cloned())
    }

    fn parse_topic_name_from_node_config(node_config: &NodeUserConfig) -> Option<TopicName> {
        let raw_topic = node_config.config.get("topic")?.as_str()?;
        TopicName::parse(raw_topic).ok()
    }

    fn parse_topic_receiver_mode(node_config: &NodeUserConfig) -> TopicReceiverMode {
        let Some(subscription) = node_config.config.get("subscription") else {
            return TopicReceiverMode::Broadcast;
        };
        let Some(subscription) = subscription.as_object() else {
            return TopicReceiverMode::Unknown;
        };
        let Some(mode) = subscription.get("mode").and_then(|value| value.as_str()) else {
            return TopicReceiverMode::Unknown;
        };

        match mode {
            "broadcast" => TopicReceiverMode::Broadcast,
            "balanced" => {
                let Some(raw_group) = subscription.get("group").and_then(|value| value.as_str())
                else {
                    return TopicReceiverMode::Unknown;
                };
                match SubscriptionGroupName::parse(raw_group) {
                    Ok(group) => TopicReceiverMode::Balanced(group),
                    Err(_) => TopicReceiverMode::Unknown,
                }
            }
            _ => TopicReceiverMode::Unknown,
        }
    }

    fn infer_topic_mode(summary: &TopicUsageSummary) -> InferredTopicMode {
        if summary.has_unknown_receiver_mode {
            return InferredTopicMode::Mixed;
        }
        if summary.receiver_refs == 0 {
            return InferredTopicMode::Mixed;
        }
        if summary.has_broadcast_receivers && summary.balanced_groups.is_empty() {
            return InferredTopicMode::BroadcastOnly;
        }
        if !summary.has_broadcast_receivers && summary.balanced_groups.len() == 1 {
            return InferredTopicMode::BalancedOnly;
        }
        InferredTopicMode::Mixed
    }

    fn infer_topic_modes(
        config: &OtelDataflowSpec,
        global_names: &HashMap<TopicName, TopicName>,
        group_names: &HashMap<(PipelineGroupId, TopicName), TopicName>,
    ) -> Result<
        (
            HashMap<TopicName, InferredTopicMode>,
            Vec<InferredTopicModeReport>,
        ),
        Error,
    > {
        let mut usage_by_declared_topic = HashMap::<TopicName, TopicUsageSummary>::new();
        for declared_name in global_names.values().chain(group_names.values()) {
            _ = usage_by_declared_topic.insert(declared_name.clone(), TopicUsageSummary::default());
        }

        let mut visit_topic_node =
            |pipeline_group_id: &PipelineGroupId, node_config: &NodeUserConfig| {
                let topic_name = match Self::parse_topic_name_from_node_config(node_config) {
                    Some(topic_name) => topic_name,
                    None => return,
                };
                let Some(declared_topic_name) = Self::resolve_declared_topic_name(
                    pipeline_group_id,
                    &topic_name,
                    global_names,
                    group_names,
                ) else {
                    return;
                };
                let Some(summary) = usage_by_declared_topic.get_mut(&declared_topic_name) else {
                    return;
                };

                match node_config.kind() {
                    NodeKind::Receiver => {
                        summary.receiver_refs += 1;
                        match Self::parse_topic_receiver_mode(node_config) {
                            TopicReceiverMode::Broadcast => {
                                summary.has_broadcast_receivers = true;
                            }
                            TopicReceiverMode::Balanced(group) => {
                                _ = summary.balanced_groups.insert(group);
                            }
                            TopicReceiverMode::Unknown => {
                                summary.has_unknown_receiver_mode = true;
                            }
                        }
                    }
                    NodeKind::Exporter => {
                        summary.exporter_refs += 1;
                    }
                    _ => {}
                }
            };

        for (group_id, group_cfg) in &config.groups {
            for pipeline_cfg in group_cfg.pipelines.values() {
                for (_node_id, node_cfg) in pipeline_cfg.node_iter() {
                    if node_cfg.r#type.id() != "topic" {
                        continue;
                    }
                    visit_topic_node(group_id, node_cfg.as_ref());
                }
            }
        }

        let system_group_id: PipelineGroupId = SYSTEM_PIPELINE_GROUP_ID.into();
        for (_node_id, node_cfg) in config.engine.observability.pipeline.nodes.iter() {
            if node_cfg.r#type.id() != "topic" {
                continue;
            }
            visit_topic_node(&system_group_id, node_cfg.as_ref());
        }

        let mut declared_topics: Vec<_> = usage_by_declared_topic.into_iter().collect();
        declared_topics.sort_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));

        let mut inferred_modes = HashMap::with_capacity(declared_topics.len());
        let mut inferred_mode_reports = Vec::with_capacity(declared_topics.len());
        for (declared_topic, summary) in declared_topics {
            let topology_mode = Self::infer_topic_mode(&summary);
            inferred_mode_reports.push(InferredTopicModeReport {
                topic: declared_topic.clone(),
                topology_mode,
                selected_mode: topology_mode,
                selection_policy: TopicImplSelectionPolicy::Auto,
                receiver_refs: summary.receiver_refs,
                exporter_refs: summary.exporter_refs,
                balanced_group_count: summary.balanced_groups.len(),
                has_broadcast_receivers: summary.has_broadcast_receivers,
                has_unknown_receiver_mode: summary.has_unknown_receiver_mode,
            });
            _ = inferred_modes.insert(declared_topic, topology_mode);
        }

        Ok((inferred_modes, inferred_mode_reports))
    }

    fn add_topic_wiring_edge(
        adjacency: &mut HashMap<TopicWiringVertex, Vec<TopicWiringVertex>>,
        from: TopicWiringVertex,
        to: TopicWiringVertex,
    ) {
        adjacency.entry(from.clone()).or_default().push(to.clone());
        let _ = adjacency.entry(to).or_default();
    }

    fn collect_topic_wiring_edges_for_pipeline(
        adjacency: &mut HashMap<TopicWiringVertex, Vec<TopicWiringVertex>>,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        pipeline: &PipelineConfig,
        global_names: &HashMap<TopicName, TopicName>,
        group_names: &HashMap<(PipelineGroupId, TopicName), TopicName>,
    ) {
        for connection in pipeline.connection_iter() {
            let targets = connection.to_nodes();
            for source in connection.from_sources() {
                let source_vertex = TopicWiringVertex::PipelineNode {
                    pipeline_group_id: pipeline_group_id.clone(),
                    pipeline_id: pipeline_id.clone(),
                    node_id: source.node_id().clone(),
                };
                for target in &targets {
                    let target_vertex = TopicWiringVertex::PipelineNode {
                        pipeline_group_id: pipeline_group_id.clone(),
                        pipeline_id: pipeline_id.clone(),
                        node_id: target.clone(),
                    };
                    Self::add_topic_wiring_edge(adjacency, source_vertex.clone(), target_vertex);
                }
            }
        }

        let mut topic_nodes = pipeline.node_iter().collect::<Vec<_>>();
        topic_nodes.sort_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));
        for (node_id, node_config) in topic_nodes {
            if node_config.r#type.id() != "topic" {
                continue;
            }
            let Some(topic_name) = Self::parse_topic_name_from_node_config(node_config) else {
                continue;
            };
            let Some(declared_name) = Self::resolve_declared_topic_name(
                pipeline_group_id,
                &topic_name,
                global_names,
                group_names,
            ) else {
                continue;
            };
            let node_vertex = TopicWiringVertex::PipelineNode {
                pipeline_group_id: pipeline_group_id.clone(),
                pipeline_id: pipeline_id.clone(),
                node_id: node_id.clone(),
            };
            let topic_vertex = TopicWiringVertex::Topic { declared_name };
            match node_config.kind() {
                NodeKind::Exporter => {
                    Self::add_topic_wiring_edge(adjacency, node_vertex, topic_vertex);
                }
                NodeKind::Receiver => {
                    Self::add_topic_wiring_edge(adjacency, topic_vertex, node_vertex);
                }
                _ => {}
            }
        }
    }

    fn detect_topic_wiring_cycles(
        adjacency: &HashMap<TopicWiringVertex, Vec<TopicWiringVertex>>,
    ) -> Vec<Vec<TopicWiringVertex>> {
        fn visit(
            node: &TopicWiringVertex,
            adjacency: &HashMap<TopicWiringVertex, Vec<TopicWiringVertex>>,
            visiting: &mut HashSet<TopicWiringVertex>,
            visited: &mut HashSet<TopicWiringVertex>,
            current_path: &mut Vec<TopicWiringVertex>,
            cycles: &mut Vec<Vec<TopicWiringVertex>>,
        ) {
            if visited.contains(node) {
                return;
            }
            if visiting.contains(node) {
                if let Some(pos) = current_path.iter().position(|candidate| candidate == node) {
                    cycles.push(current_path[pos..].to_vec());
                }
                return;
            }

            let _ = visiting.insert(node.clone());
            current_path.push(node.clone());

            if let Some(targets) = adjacency.get(node) {
                for target in targets {
                    visit(target, adjacency, visiting, visited, current_path, cycles);
                }
            }

            let _ = visiting.remove(node);
            let _ = visited.insert(node.clone());
            let _ = current_path.pop();
        }

        let mut nodes = adjacency.keys().cloned().collect::<Vec<_>>();
        nodes.sort_by_key(TopicWiringVertex::label);

        let mut cycles = Vec::new();
        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        let mut current_path = Vec::new();

        for node in nodes {
            visit(
                &node,
                adjacency,
                &mut visiting,
                &mut visited,
                &mut current_path,
                &mut cycles,
            );
        }

        cycles
    }

    fn validate_topic_wiring_acyclic(
        config: &OtelDataflowSpec,
        global_names: &HashMap<TopicName, TopicName>,
        group_names: &HashMap<(PipelineGroupId, TopicName), TopicName>,
    ) -> Result<(), Error> {
        let mut adjacency = HashMap::<TopicWiringVertex, Vec<TopicWiringVertex>>::new();

        let mut group_ids = config.groups.keys().cloned().collect::<Vec<_>>();
        group_ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        for group_id in group_ids {
            let Some(group_cfg) = config.groups.get(&group_id) else {
                return Err(Error::PipelineRuntimeError {
                    source: Box::new(EngineError::InternalError {
                        message: format!(
                            "group `{}` disappeared while validating topic wiring",
                            group_id.as_ref()
                        ),
                    }),
                });
            };
            let mut pipelines = group_cfg.pipelines.iter().collect::<Vec<_>>();
            pipelines.sort_by(|(left, _), (right, _)| left.as_ref().cmp(right.as_ref()));
            for (pipeline_id, pipeline_cfg) in pipelines {
                Self::collect_topic_wiring_edges_for_pipeline(
                    &mut adjacency,
                    &group_id,
                    pipeline_id,
                    pipeline_cfg,
                    global_names,
                    group_names,
                );
            }
        }

        let system_group_id: PipelineGroupId = SYSTEM_PIPELINE_GROUP_ID.into();
        let observability_pipeline_id: PipelineId = SYSTEM_OBSERVABILITY_PIPELINE_ID.into();
        let pipeline_cfg = config
            .engine
            .observability
            .pipeline
            .clone()
            .into_pipeline_config();
        Self::collect_topic_wiring_edges_for_pipeline(
            &mut adjacency,
            &system_group_id,
            &observability_pipeline_id,
            &pipeline_cfg,
            global_names,
            group_names,
        );

        if let Some(cycle) = Self::detect_topic_wiring_cycles(&adjacency)
            .into_iter()
            .next()
        {
            let mut cycle_labels = cycle
                .iter()
                .map(TopicWiringVertex::label)
                .collect::<Vec<_>>();
            if let Some(first) = cycle.first() {
                cycle_labels.push(first.label());
            }
            return Err(Error::TopicWiringCycleDetected {
                cycle: cycle_labels,
            });
        }

        Ok(())
    }

    fn emit_topic_mode_reports(reports: &[InferredTopicModeReport]) {
        for report in reports {
            otel_info!(
                "controller.topic_mode_inferred",
                topic = report.topic.as_ref(),
                topology_mode = report.topology_mode.as_str(),
                selected_mode = report.selected_mode.as_str(),
                selection_policy = report.selection_policy.to_string(),
                receiver_refs = report.receiver_refs as u64,
                exporter_refs = report.exporter_refs as u64,
                balanced_group_count = report.balanced_group_count as u64,
                has_broadcast_receivers = report.has_broadcast_receivers,
                has_unknown_receiver_mode = report.has_unknown_receiver_mode,
                message = "Resolved topic mode from topology inference and config selection policy"
            );
        }
    }

    fn apply_topic_impl_selection_policy(
        topology_mode: InferredTopicMode,
        policy: TopicImplSelectionPolicy,
    ) -> InferredTopicMode {
        match policy {
            TopicImplSelectionPolicy::Auto => topology_mode,
            TopicImplSelectionPolicy::ForceMixed => InferredTopicMode::Mixed,
        }
    }

    fn update_topic_mode_report(
        reports: &mut [InferredTopicModeReport],
        topic: &TopicName,
        selection_policy: TopicImplSelectionPolicy,
        selected_mode: InferredTopicMode,
    ) {
        if let Some(report) = reports.iter_mut().find(|report| &report.topic == topic) {
            report.selection_policy = selection_policy;
            report.selected_mode = selected_mode;
        }
    }

    fn topic_backend_capabilities(backend: TopicBackendKind) -> Option<TopicBackendCapabilities> {
        match backend {
            TopicBackendKind::InMemory => Some(TopicBackendCapabilities {
                supports_balanced_only: true,
                supports_broadcast_only: true,
                supports_mixed: true,
                supports_broadcast_on_lag_drop_oldest: true,
                supports_broadcast_on_lag_disconnect: true,
                supports_ack_propagation_disabled: true,
                supports_ack_propagation_auto: true,
            }),
            TopicBackendKind::Quiver => None,
        }
    }

    fn validate_topic_runtime_support_with_capabilities(
        topic: &TopicName,
        backend: TopicBackendKind,
        policies: &otel_arrow_dfe_config::topic::TopicPolicies,
        selected_mode: InferredTopicMode,
        capabilities: TopicBackendCapabilities,
    ) -> Result<(), Error> {
        if !capabilities.supports_mode(selected_mode) {
            return Err(Error::UnsupportedTopicMode {
                topic: topic.clone(),
                backend,
                mode: selected_mode.as_str().to_owned(),
            });
        }

        if policies.broadcast.ack_mode == TopicBroadcastAckMode::All
            && selected_mode != InferredTopicMode::BroadcastOnly
        {
            return Err(Error::InvalidTopicPolicyForMode {
                topic: topic.clone(),
                policy: "broadcast.ack_mode",
                value: policies.broadcast.ack_mode.to_string(),
                required_mode: "broadcast_only",
                selected_mode: selected_mode.as_str().to_owned(),
            });
        }

        if matches!(
            selected_mode,
            InferredTopicMode::BroadcastOnly | InferredTopicMode::Mixed
        ) && !capabilities.supports_broadcast_on_lag(policies.broadcast.on_lag)
        {
            return Err(Error::UnsupportedTopicPolicy {
                topic: topic.clone(),
                backend,
                policy: "broadcast.on_lag",
                value: broadcast_on_lag_policy_value(policies.broadcast.on_lag).to_owned(),
            });
        }

        if !capabilities.supports_ack_propagation(policies.ack_propagation.mode) {
            return Err(Error::UnsupportedTopicPolicy {
                topic: topic.clone(),
                backend,
                policy: "ack_propagation",
                value: ack_propagation_policy_value(policies.ack_propagation.mode).to_owned(),
            });
        }

        Ok(())
    }

    fn validate_topic_runtime_support(
        topic: &TopicName,
        spec: &TopicSpec,
        selected_mode: InferredTopicMode,
    ) -> Result<(), Error> {
        let Some(capabilities) = Self::topic_backend_capabilities(spec.backend) else {
            return Err(Error::UnsupportedTopicBackend {
                topic: topic.clone(),
                backend: spec.backend,
            });
        };
        Self::validate_topic_runtime_support_with_capabilities(
            topic,
            spec.backend,
            &spec.policies,
            selected_mode,
            capabilities,
        )
    }

    fn declare_topic(
        broker: &TopicBroker<PData>,
        name: TopicName,
        spec: &TopicSpec,
        inferred_mode: InferredTopicMode,
    ) -> Result<PipelineTopicBinding<PData>, Error> {
        Self::validate_topic_runtime_support(&name, spec, inferred_mode)?;
        let opts = Self::map_topic_spec_to_options(spec, inferred_mode);
        let handle = match spec.backend {
            TopicBackendKind::InMemory => broker
                .create_topic(name, opts, InMemoryBackend)
                .map_err(|e| Error::PipelineRuntimeError {
                    source: Box::new(e),
                })?,
            TopicBackendKind::Quiver => unreachable!("unsupported backend must be rejected above"),
        };
        let handle = handle.with_default_publish_outcome_config(
            Self::map_topic_spec_to_publish_outcome_config(spec),
        );
        Ok(PipelineTopicBinding::from(handle)
            .with_default_queue_on_full(spec.policies.balanced.on_full.clone())
            .with_default_ack_propagation_mode(spec.policies.ack_propagation.mode))
    }

    fn parse_topic_name(raw: &str) -> Result<TopicName, Error> {
        TopicName::parse(raw).map_err(|e| Error::PipelineRuntimeError {
            source: Box::new(EngineError::InternalError {
                message: format!("invalid topic name `{raw}`: {e}"),
            }),
        })
    }

    fn declare_topics(config: &OtelDataflowSpec) -> Result<DeclaredTopics<PData>, Error> {
        let broker = TopicBroker::<PData>::new();
        let (global_names, group_names) = Self::build_declared_topic_name_maps(config)?;
        Self::validate_topic_wiring_acyclic(config, &global_names, &group_names)?;
        let (inferred_modes, mut inferred_mode_reports) =
            Self::infer_topic_modes(config, &global_names, &group_names)?;
        let default_selection_policy = config.engine.topics.impl_selection;
        let mut bindings_by_scope =
            HashMap::<TopicScope, HashMap<TopicName, PipelineTopicBinding<PData>>>::new();
        _ = bindings_by_scope.insert(TopicScope::GLOBAL, HashMap::new());

        for (topic_name, spec) in &config.topics {
            let declared_name = global_names
                .get(topic_name)
                .ok_or_else(|| Error::PipelineRuntimeError {
                    source: Box::new(EngineError::InternalError {
                        message: format!(
                            "missing declared topic name for global topic `{}` during topic declaration",
                            topic_name.as_ref()
                        ),
                    }),
                })?
                .clone();
            let topology_mode = inferred_modes
                .get(&declared_name)
                .copied()
                .unwrap_or(InferredTopicMode::Mixed);
            let selection_policy = spec.impl_selection.unwrap_or(default_selection_policy);
            let selected_mode =
                Self::apply_topic_impl_selection_policy(topology_mode, selection_policy);
            Self::update_topic_mode_report(
                &mut inferred_mode_reports,
                &declared_name,
                selection_policy,
                selected_mode,
            );
            let binding = Self::declare_topic(&broker, declared_name, spec, selected_mode)?;
            _ = bindings_by_scope
                .get_mut(&TopicScope::GLOBAL)
                .expect("global topic scope must be registered")
                .insert(topic_name.clone(), binding);
        }

        for (group_id, group_cfg) in &config.groups {
            let topic_scope = config
                .resolve_topic_scope(group_id)
                .expect("pipeline group from config must resolve");
            for (topic_name, spec) in &group_cfg.topics {
                let declared_name = group_names
                    .get(&(group_id.clone(), topic_name.clone()))
                    .ok_or_else(|| Error::PipelineRuntimeError {
                        source: Box::new(EngineError::InternalError {
                            message: format!(
                                "missing declared topic name for group `{}` topic `{}` during topic declaration",
                                group_id.as_ref(),
                                topic_name.as_ref()
                            ),
                        }),
                    })?
                    .clone();
                let topology_mode = inferred_modes
                    .get(&declared_name)
                    .copied()
                    .unwrap_or(InferredTopicMode::Mixed);
                let selection_policy = spec.impl_selection.unwrap_or(default_selection_policy);
                let selected_mode =
                    Self::apply_topic_impl_selection_policy(topology_mode, selection_policy);
                Self::update_topic_mode_report(
                    &mut inferred_mode_reports,
                    &declared_name,
                    selection_policy,
                    selected_mode,
                );
                let binding = Self::declare_topic(&broker, declared_name, spec, selected_mode)?;
                _ = bindings_by_scope
                    .entry(topic_scope.clone())
                    .or_default()
                    .insert(topic_name.clone(), binding);
            }
        }

        Ok(DeclaredTopics {
            bindings_by_scope,
            inferred_mode_reports,
        })
    }

    fn build_pipeline_topic_set(
        declared: &DeclaredTopics<PData>,
        topic_scope: &TopicScope,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        core_id: usize,
    ) -> Result<TopicSet<PData>, Error> {
        let set_name = format!(
            "{}::{}::core-{}",
            pipeline_group_id.as_ref(),
            pipeline_id.as_ref(),
            core_id
        );
        let set = TopicSet::new(set_name);

        let global_bindings = declared
            .bindings_by_scope
            .get(&TopicScope::GLOBAL)
            .expect("global topic scope must be registered");
        for (topic_name, binding) in global_bindings {
            _ = set.insert(topic_name.clone(), binding.clone());
        }

        if topic_scope != &TopicScope::GLOBAL {
            let scoped_bindings = declared.bindings_by_scope.get(topic_scope).ok_or_else(|| {
                Error::PipelineRuntimeError {
                    source: Box::new(EngineError::InternalError {
                        message: format!(
                            "topic scope {topic_scope:?} is not registered for pipeline {}:{}",
                            pipeline_group_id.as_ref(),
                            pipeline_id.as_ref()
                        ),
                    }),
                }
            })?;
            for (topic_name, binding) in scoped_bindings {
                _ = set.insert(topic_name.clone(), binding.clone());
            }
        }

        Ok(set)
    }

    fn run_with_mode(
        &self,
        engine_config: OtelDataflowSpec,
        run_mode: RunMode,
        options: ControllerRunOptions,
    ) -> Result<(), Error> {
        // Start the process-wide console writers before any pipeline or tracing
        // output exists, so every engine-owned frame is written contiguously and
        // no core thread performs blocking console I/O.
        let output_service_config = OutputServiceConfig::default();
        let _ = OutputService::init(output_service_config).map_err(|error| {
            Error::PipelineRuntimeError {
                source: Box::new(error),
            }
        })?;

        let run_console_baseline = OutputService::stats();
        let mut final_console_report = None;
        let result = self.run_pipelines(
            engine_config,
            run_mode,
            options,
            run_console_baseline,
            &mut final_console_report,
        );

        // Drained on every exit path, including the early error returns above the
        // normal shutdown sequence: a frame the writer already accepted must still
        // reach the terminal when a run ends early.
        let (console_sample, remaining_drain) = final_console_report.map_or(
            (
                run_console_baseline,
                output_service_config.shutdown_drain_deadline,
            ),
            |(sample, elapsed)| {
                (
                    sample,
                    output_service_config
                        .shutdown_drain_deadline
                        .saturating_sub(elapsed),
                )
            },
        );
        let outcome = OutputService::drain(remaining_drain);
        let result = if final_console_report.is_some() {
            Self::fold_console_output_result(result, outcome)
        } else {
            Self::finish_console_output(result, outcome)
        };
        Self::fold_late_console_diagnostics(result, console_sample, OutputService::stats())
    }

    /// Reports an incomplete drain and folds a writer failure into the run result.
    fn finish_console_output(
        result: Result<(), Error>,
        outcome: ShutdownOutcome,
    ) -> Result<(), Error> {
        if outcome.drained {
            return result;
        }
        Self::warn_console_output(outcome);
        // The report above is itself console output, so give it a chance to land.
        let _ = OutputService::drain(Duration::from_secs(1));

        Self::fold_console_output_result(result, outcome)
    }

    fn warn_console_output(outcome: ShutdownOutcome) {
        if outcome.drained {
            return;
        }
        if outcome.writer_failed {
            otel_warn!(
                "controller.console_output_writer_failed",
                frames_pending = outcome.frames_pending,
                message = "A console writer stopped on an I/O error; queued console output was not written"
            );
        } else {
            otel_warn!(
                "controller.console_output_drain_timeout",
                frames_pending = outcome.frames_pending,
                message = "Timed out draining console output; some queued frames may not have been written"
            );
        }
    }

    async fn finish_console_metrics(
        monitor: &mut otel_arrow_dfe_engine::engine_metrics::EngineMetricsMonitor,
        drain_budget: Duration,
    ) -> Result<(ServiceStats, Duration), otel_arrow_dfe_telemetry::error::Error> {
        let drain_started = Instant::now();
        let outcome = OutputService::drain(drain_budget);
        Self::warn_console_output(outcome);
        let drain_elapsed = drain_started.elapsed();
        let deadline = Instant::now() + Duration::from_secs(5);
        let sampled = monitor.finish_reporting_until(deadline).await?;
        Ok((sampled, drain_elapsed))
    }

    fn fold_late_console_diagnostics(
        result: Result<(), Error>,
        sampled: ServiceStats,
        current: ServiceStats,
    ) -> Result<(), Error> {
        let diagnostics_dropped = current
            .stdout
            .diagnostics_dropped
            .saturating_sub(sampled.stdout.diagnostics_dropped)
            .saturating_add(
                current
                    .stderr
                    .diagnostics_dropped
                    .saturating_sub(sampled.stderr.diagnostics_dropped),
            );
        if diagnostics_dropped == 0 {
            return result;
        }
        match result {
            Ok(()) => Err(Error::ConsoleDiagnosticsDropped {
                diagnostics_dropped,
            }),
            Err(error) => Err(Error::RunFailedWithConsoleDiagnosticsLoss {
                diagnostics_dropped,
                source: Box::new(error),
            }),
        }
    }

    /// Combines the engine result with an already-observed console outcome.
    fn fold_console_output_result(
        result: Result<(), Error>,
        outcome: ShutdownOutcome,
    ) -> Result<(), Error> {
        match result {
            // The engine failure stays the displayed cause, but the console loss
            // travels with it instead of being dropped.
            Err(error) if outcome.writer_failed => Err(Error::RunFailedWithConsoleOutputLoss {
                frames_pending: outcome.frames_pending,
                source: Box::new(error),
            }),
            Err(error) => Err(error),
            // A failed writer may have no console stream left to report on, so the
            // run result is the only channel that always survives.
            Ok(()) if outcome.writer_failed => Err(Error::ConsoleOutputWriterFailed {
                frames_pending: outcome.frames_pending,
            }),
            // A timeout leaves the writer running, so queued frames can still land
            // for a caller that keeps the process alive.
            Ok(()) => Ok(()),
        }
    }

    fn run_pipelines(
        &self,
        engine_config: OtelDataflowSpec,
        run_mode: RunMode,
        options: ControllerRunOptions,
        console_baseline: ServiceStats,
        final_console_report: &mut Option<(ServiceStats, Duration)>,
    ) -> Result<(), Error> {
        engine_config.validate().map_err(|error| match error {
            otel_arrow_dfe_config::error::Error::InvalidConfiguration { errors } => {
                Error::InvalidConfiguration { errors }
            }
            other => Error::InvalidConfiguration {
                errors: vec![other],
            },
        })?;

        // Synchronous startup, before any pipeline or controller extension starts.
        // Retain this capability in every context across restarts and live rollouts.
        let state_directory = engine_config
            .engine
            .state_dir
            .as_deref()
            .map(otel_arrow_dfe_engine::state_dir::StateDirectory::provision)
            .transpose()?;

        let num_pipeline_groups = engine_config.groups.len();
        let resolved_config =
            startup::resolve_and_validate_engine_components(&engine_config, self.pipeline_factory)
                .map_err(|source| Error::PipelineRuntimeError {
                    source: Box::new(std::io::Error::other(source.to_string())),
                })?;
        let context = self
            .pipeline_factory
            .compile_initial_context(&resolved_config)
            .map_err(|source| Error::PipelineRuntimeError {
                source: Box::new(source),
            })?;
        let (mut engine, pipelines, observability_pipeline) = resolved_config.into_parts();
        let observability_pipeline =
            observability_pipeline.ok_or_else(|| Error::PipelineRuntimeError {
                source: Box::new(std::io::Error::other(
                    "resolved configuration is missing the mandatory observability pipeline",
                )),
            })?;
        let num_pipelines = pipelines.len();
        let admin_settings = engine.http_admin.clone().unwrap_or_default();

        // Create the shared telemetry registry first - it is used by both the
        // observed state store and the internal telemetry system, and by the
        // controller context below.
        let telemetry_registry = TelemetryRegistryHandle::with_unregister_grace(
            engine.telemetry.metric_unregister_grace_period,
        );
        let controller_ctx = ControllerContext::new(telemetry_registry.clone());
        let controller_ctx = match state_directory {
            Some(root) => controller_ctx.with_state_directory(root),
            None => controller_ctx,
        };

        // Inject auto-detected resource attributes into the telemetry resource map so
        // they surface on the OTLP Resource / Prometheus target_info. Precedence is
        // config > detectors > build-info defaults.
        let detected = resource_detectors::detect(&engine.telemetry.detectors).map_err(|e| {
            Error::InvalidConfiguration {
                errors: vec![otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: format!("engine.telemetry.detectors: {e}"),
                }],
            }
        })?;
        merge_resource_defaults(
            &mut engine.telemetry.resource,
            detected,
            &options.build_info,
        );

        // Initialize metrics system and observed event store.
        // ToDo A hierarchical metrics system will be implemented to better support hardware with multiple NUMA nodes.
        let telemetry_config = &engine.telemetry;
        let telemetry_reporting_interval = engine.telemetry.reporting_interval;
        let metrics_sampling_interval = engine.telemetry.metrics_sampling_interval;
        let process_metrics_enabled = engine.telemetry.process_metrics;

        // Create the shared telemetry registry first - it will be used by both
        // the observed state store and the internal telemetry system.
        let log_tap_handle = telemetry_config
            .logs
            .tap
            .enabled
            .then(|| otel_arrow_dfe_telemetry::log_tap::build(&telemetry_config.logs.tap));

        // Create the observed state store for the telemetry system.
        let obs_state_store = ObservedStateStore::new_with_log_tap(
            &engine.observed_state,
            telemetry_registry.clone(),
            log_tap_handle.clone(),
        );
        let obs_state_handle = obs_state_store.handle();

        let engine_evt_reporter =
            obs_state_store.engine_reporter(engine.observed_state.engine_events);
        let console_async_reporter = telemetry_config
            .logs
            .providers
            .uses_console_async_provider()
            .then(|| obs_state_store.reporter(engine.observed_state.logging_events.clone()));

        // Create the telemetry system. The console_async reporter remains
        // available for explicit ConsoleAsync providers, while the ITS
        // transport is always created for internal metrics.
        let telemetry_system = InternalTelemetrySystem::new(
            telemetry_config,
            telemetry_reporting_interval,
            telemetry_registry.clone(),
            console_async_reporter,
            engine.observed_state.logging_events.clone(),
            engine_context,
            log_tap_handle.clone(),
        )?;

        let admin_tracing_setup = telemetry_system.admin_tracing_setup();
        let internal_tracing_setup = telemetry_system.internal_tracing_setup();

        let metrics_reporter = telemetry_system.reporter();
        let memory_pressure_state = controller_ctx.memory_pressure_state();
        let (memory_pressure_tx, _memory_pressure_rx) =
            tokio::sync::watch::channel(MemoryPressureChanged::initial());
        let mut memory_limiter_handle = None;
        if let Some(memory_limiter_policy) = engine_config
            .policies
            .resources()
            .and_then(|resources| resources.memory_limiter.as_ref())
        {
            memory_pressure_state.configure(MemoryPressureBehaviorConfig {
                retry_after_secs: memory_limiter_policy.retry_after_secs,
                fail_readiness_on_hard: memory_limiter_policy.fail_readiness_on_hard,
                mode: memory_limiter_policy.mode,
            });

            let mut limiter = EffectiveMemoryLimiter::from_policy(memory_limiter_policy)
                .map_err(|message| Error::MemoryLimiterError { message })?;
            if memory_limiter_policy.mode == MemoryLimiterMode::ObserveOnly {
                if memory_limiter_policy.purge_on_hard {
                    otel_warn!(
                        "process_memory_limiter.observe_only_ignored_setting",
                        setting = "purge_on_hard",
                        message =
                            "purge_on_hard is ignored when memory_limiter.mode is observe_only"
                    );
                }
            } else if limiter.purge_on_hard() && !limiter.purge_supported() {
                otel_warn!(
                    "process_memory_limiter.purge_unavailable",
                    source = format!("{:?}", memory_limiter_policy.source),
                    message = "purge_on_hard is enabled, but no allocator purge backend is available for this build"
                );
            }
            let initial_tick = limiter
                .tick(&memory_pressure_state)
                .map_err(|message| Error::MemoryLimiterError { message })?;
            let initial_transitioned = initial_tick.transitioned();
            Self::log_memory_limiter_tick(initial_tick);
            let mut transition_generation = 0_u64;
            if initial_transitioned {
                transition_generation += 1;
                let _ = memory_pressure_tx
                    .send(memory_pressure_state.current_update(transition_generation));
            }

            let limiter_state = memory_pressure_state.clone();
            let limiter_updates = memory_pressure_tx.clone();
            memory_limiter_handle = Some(spawn_thread_local_task(
                "process-memory-limiter",
                admin_tracing_setup.clone(),
                move |cancellation_token| async move {
                    use tokio::time::{Instant, MissedTickBehavior, interval_at};

                    let mut ticker = interval_at(
                        Instant::now() + limiter.check_interval(),
                        limiter.check_interval(),
                    );
                    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

                    loop {
                        tokio::select! {
                            _ = cancellation_token.cancelled() => {
                                return Ok::<(), otel_arrow_dfe_telemetry::error::Error>(());
                            }
                            _ = ticker.tick() => {
                                match limiter.tick(&limiter_state) {
                                    Ok(tick) => {
                                        if tick.transitioned() {
                                            transition_generation += 1;
                                            let _ = limiter_updates.send(MemoryPressureChanged {
                                                generation: transition_generation,
                                                level: tick.current_level,
                                                retry_after_secs: limiter_state.retry_after_secs(),
                                                usage_bytes: tick.sample.usage_bytes,
                                            });
                                        }
                                        Self::log_memory_limiter_tick(tick)
                                    }
                                    Err(err) => {
                                        otel_warn!(
                                            "process_memory_limiter.sample_failed",
                                            error = err.as_str()
                                        );
                                    }
                                }
                            }
                        }
                    }
                },
            )?);
        }
        // Declare all topics up front before any pipeline thread starts.
        let declared_topics = Self::declare_topics(&engine_config)?;

        for pipeline_entry in &pipelines {
            let pipeline_key = PipelineKey::new(
                pipeline_entry.pipeline_group_id.clone(),
                pipeline_entry.pipeline_id.clone(),
            );
            obs_state_store.register_pipeline_health_policy(
                pipeline_key,
                pipeline_entry.policies.health.clone(),
            );
        }

        let all_cores =
            core_affinity::get_core_ids().ok_or_else(|| Error::CoreDetectionUnavailable)?;
        let observability_core = *all_cores
            .first()
            .ok_or_else(|| Error::CoreDetectionUnavailable)?;
        let observability_key = Self::observability_pipeline_key(observability_core);
        obs_state_store.register_pipeline_health_policy(
            PipelineKey::new(
                observability_key.pipeline_group_id.clone(),
                observability_key.pipeline_id.clone(),
            ),
            observability_pipeline.policies.health.clone(),
        );
        let topology = NumaTopology::detect();
        otel_info!(
            "controller.numa_topology.detected",
            completeness = format!("{:?}", topology.completeness()),
            visible_cpu_count = topology.visible_cpus().len(),
            visible_node_count = topology.visible_nodes().len()
        );
        let placement_snapshot =
            Self::preflight_pipeline_placement(&pipelines, &all_cores, &topology)?;
        let observability_placement = PipelinePlacement {
            pipeline_group_id: observability_pipeline.pipeline_group_id.clone(),
            pipeline_id: observability_pipeline.pipeline_id.clone(),
            cores: vec![CorePlacement::from_core_id(observability_core, &topology)],
        };
        let observability_deployment = LogicalPipelineDeployment::new(
            observability_pipeline,
            Arc::clone(&context.bindings),
            0,
            observability_placement,
            Arc::new(ListenerGroupSnapshot::empty()),
        );

        let runtime = Arc::new(ControllerRuntime::new(
            self.pipeline_factory,
            controller_ctx.clone(),
            obs_state_store.clone(),
            obs_state_handle.clone(),
            engine_evt_reporter.clone(),
            metrics_reporter.clone(),
            declared_topics,
            context.runtime_requirements,
            Arc::clone(&context.bindings),
            all_cores.clone(),
            topology,
            telemetry_system.engine_tracing_setup(),
            telemetry_system.log_filter_handle(),
            telemetry_reporting_interval,
            memory_pressure_tx.clone(),
            engine_config.clone(),
        ));

        let controller_telemetry_guard = runtime.hold_controller_telemetry();
        let control_plane = runtime.control_plane();
        // Extension factories are invoked before any pipeline thread is spawned
        // so missing registrations or synchronous config errors fail startup
        // without leaving already launched pipeline threads behind. The returned
        // extension tasks are spawned later, after bootstrap pipelines have been
        // registered, to preserve the runtime lifecycle view exposed to them.
        let prepared_controller_extensions = Self::prepare_controller_extensions(
            &engine_config,
            &options,
            Arc::clone(&control_plane),
            obs_state_handle.clone(),
            telemetry_registry.clone(),
        )?;

        // Start aggregation before the engine observability pipeline. The receiver's
        // first export uses a collector barrier, so the collector must already be
        // available when that pipeline begins processing control messages or ticks.
        let internal_collector = telemetry_system.collector();
        let (collector_ready_tx, collector_ready_rx) = std::sync::mpsc::sync_channel(1);
        let metrics_agg_handle = spawn_thread_local_task(
            "metrics-aggregator",
            admin_tracing_setup.clone(),
            move |cancellation_token| {
                let task = internal_collector.run(cancellation_token);
                let _ = collector_ready_tx.send(());
                task
            },
        )?;
        collector_ready_rx.recv().map_err(|_| {
            Error::from(otel_arrow_dfe_telemetry::error::Error::MetricsCollectorNotRunning)
        })?;

        let observability_pipeline_handle = Self::spawn_observability_pipeline(
            &runtime,
            &observability_deployment,
            observability_core.id,
            &telemetry_system,
            internal_tracing_setup,
        )?;

        // Initialize the global subscriber AFTER the observability pipeline has signaled
        // successful startup. This ensures the channel receiver is being consumed
        // before we start sending logs.
        telemetry_system.init_global_subscriber();
        // Log only once the global subscriber exists; earlier events from this
        // thread are dropped on a fresh process start.
        otel_info!(
            "controller.start",
            num_pipeline_groups = num_pipeline_groups,
            num_pipelines = num_pipelines,
            http_admin_enabled = admin_settings.enabled
        );
        Self::emit_topic_mode_reports(&runtime.declared_topics().inferred_mode_reports);

        // Start the observed state store background task
        let obs_state_store_runtime = obs_state_store.clone();
        let obs_state_join_handle = spawn_thread_local_task(
            "observed-state-store",
            admin_tracing_setup.clone(),
            move |cancellation_token| obs_state_store_runtime.run(cancellation_token),
        )?;

        // Start the engine-wide metrics collection task.
        // This samples engine-level metrics (e.g. RSS) on a fixed interval and
        // reports them once per engine, rather than duplicating across pipelines.
        let engine_entity_key = controller_ctx.register_engine_entity();
        let engine_registry = controller_ctx.telemetry_registry();
        let engine_reporter = metrics_reporter.clone();
        let engine_metrics_memory_pressure_state = memory_pressure_state.clone();
        #[cfg(test)]
        let fail_final_console_metrics = options.fail_final_console_metrics;
        let mut monitor =
            otel_arrow_dfe_engine::engine_metrics::EngineMetricsMonitor::with_console_baseline(
                engine_registry,
                engine_entity_key,
                engine_reporter,
                engine_metrics_memory_pressure_state,
                console_baseline,
                process_metrics_enabled,
            );
        let engine_metrics_handle = spawn_thread_local_task(
            "engine-metrics",
            admin_tracing_setup.clone(),
            move |cancellation_token| async move {
                use tokio::time::{MissedTickBehavior, interval};

                let mut ticker = interval(metrics_sampling_interval);
                ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

                loop {
                    tokio::select! {
                        _ = cancellation_token.cancelled() => {
                            #[cfg(test)]
                            if fail_final_console_metrics {
                                return Err(otel_arrow_dfe_telemetry::error::Error::MetricsCollectorNotRunning);
                            }
                            return Self::finish_console_metrics(
                                &mut monitor,
                                OutputServiceConfig::default().shutdown_drain_deadline,
                            ).await;
                        }
                        _ = ticker.tick() => {
                            monitor.update();
                            if let Err(err) = monitor.report() {
                                otel_warn!(
                                    "engine.metrics.reporting.fail",
                                    error = err.to_string()
                                );
                            }
                        }
                    }
                }
            },
        )?;

        runtime.register_launched_instance(observability_pipeline_handle);

        // Wake handle for a fatal extension failure (scoped shared extension or
        // controller extension): release the main thread's wait even if graceful
        // drain stalls, so the controller always proceeds to teardown and
        // surfaces the error instead of hanging.
        let release_instance_wait: Arc<dyn Fn() + Send + Sync> = {
            let runtime = Arc::clone(&runtime);
            Arc::new(move || runtime.release_instance_wait())
        };

        // Construct and start engine- and group-scoped `Shared` extensions on
        // their dedicated controller Tokio runtime before launching any regular
        // pipeline threads, so consumers resolve `require_shared()` against
        // already-started instances and never admit traffic ahead of readiness.
        let mut scoped_extensions_handle = if engine_config.has_scoped_extensions() {
            match ScopedExtensionsThreadHandle::start(
                engine_config.clone(),
                self.pipeline_factory.get_extension_factory_map(),
                controller_ctx.clone(),
                metrics_reporter.clone(),
                telemetry_system.engine_tracing_setup(),
                Arc::clone(&control_plane),
                Arc::clone(&release_instance_wait),
            ) {
                Ok((handle, catalog)) => {
                    runtime.set_scoped_extension_catalog(catalog);
                    Some(handle)
                }
                Err(err) => {
                    if let Some(handle) = memory_limiter_handle
                        && let Err(stop_err) = handle.shutdown_and_join()
                    {
                        otel_warn!(
                            "controller.extension_startup_memory_limiter_shutdown_failed",
                            error = stop_err.to_string()
                        );
                    }
                    match engine_metrics_handle.shutdown_and_join() {
                        Ok(report) => *final_console_report = Some(report),
                        Err(stop_err) => {
                            otel_warn!(
                                "controller.extension_startup_engine_metrics_shutdown_failed",
                                error = stop_err.to_string()
                            );
                        }
                    }
                    drop(controller_telemetry_guard);
                    let _ = control_plane.shutdown_all(10);
                    let _ = runtime.wait_for_global_shutdown_completion();
                    return Err(err);
                }
            }
        } else {
            None
        };

        for (pipeline_entry, pipeline_placement) in
            pipelines.iter().zip(placement_snapshot.pipelines.iter())
        {
            let deployment = LogicalPipelineDeployment::new(
                pipeline_entry.clone(),
                Arc::clone(&context.bindings),
                0,
                pipeline_placement.clone(),
                Arc::new(listener_group::snapshot_for_pipeline(
                    pipeline_entry,
                    pipeline_placement,
                    placement_snapshot.generation,
                )),
            );
            runtime.register_committed_pipeline(&deployment);
            let num_cores = pipeline_placement.core_count();

            let core_allocation = pipeline_entry
                .policies
                .resources
                .core_allocation
                .to_string();
            let resolved_cores = pipeline_placement
                .cores
                .iter()
                .map(|core| core.core_id.id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let resolved_numa_nodes = pipeline_placement
                .cores
                .iter()
                .map(|core| {
                    core.known_numa_node_id
                        .map_or_else(|| "unknown".to_owned(), |node| node.to_string())
                })
                .collect::<Vec<_>>()
                .join(",");
            otel_info!(
                "pipeline.core_allocation",
                pipeline_group_id = pipeline_entry.pipeline_group_id.as_ref(),
                pipeline_id = pipeline_entry.pipeline_id.as_ref(),
                num_cores = num_cores,
                core_allocation = core_allocation,
                resolved_cores = resolved_cores,
                resolved_numa_nodes = resolved_numa_nodes
            );

            for placement in &pipeline_placement.cores {
                let launched = runtime.launch_pipeline_thread(
                    &deployment,
                    placement.core_id.id,
                    placement_snapshot.generation,
                    runtime.next_thread_id(),
                    telemetry_system.engine_tracing_setup(),
                    None,
                )?;
                runtime.register_launched_instance(launched);
            }
        }

        drop(metrics_reporter);

        let controller_extension_handles = match Self::spawn_controller_extensions(
            prepared_controller_extensions,
            admin_tracing_setup.clone(),
            Arc::clone(&control_plane),
            release_instance_wait,
        ) {
            Ok(handles) => handles,
            Err(err) => {
                if let Some(handle) = memory_limiter_handle
                    && let Err(stop_err) = handle.shutdown_and_join()
                {
                    otel_warn!(
                        "controller.extension_startup_memory_limiter_shutdown_failed",
                        error = stop_err.to_string()
                    );
                }
                match engine_metrics_handle.shutdown_and_join() {
                    Ok(report) => *final_console_report = Some(report),
                    Err(stop_err) => {
                        otel_warn!(
                            "controller.extension_startup_engine_metrics_shutdown_failed",
                            error = stop_err.to_string()
                        );
                    }
                }
                if let Err(shutdown_err) = control_plane.shutdown_all(10) {
                    otel_warn!(
                        "controller.extension_startup_shutdown_failed",
                        error = format!("{shutdown_err:?}"),
                        message = "Failed to shut down launched pipelines after controller extension startup failed"
                    );
                }
                runtime.wait_until_all_producer_instances_exit();
                if let Some(handle) = scoped_extensions_handle.take()
                    && let Err(stop_err) = handle.shutdown_and_join()
                {
                    otel_warn!(
                        "controller.extension_startup_shutdown_failed",
                        error = stop_err.to_string(),
                        message = "Failed to shut down scoped shared extensions after controller extension startup failed"
                    );
                }
                drop(controller_telemetry_guard);
                let _ = runtime.wait_for_global_shutdown_completion();
                if !runtime.all_instances_exited() {
                    otel_warn!(
                        "controller.extension_startup_pipeline_shutdown_timeout",
                        message = "Timed out waiting for pipelines and system observability to stop after controller extension startup failed"
                    );
                }
                return Err(err);
            }
        };

        let signal_control_plane = Arc::clone(&control_plane);
        let admin_control_plane = Arc::clone(&control_plane);
        let admin_server_handle = if admin_settings.enabled {
            // Snapshot the resolved resource map (config + auto-detected) for the admin
            // endpoint's target_info, mirroring the native ITS OTLP resource.
            let admin_resource = engine.telemetry.resource.clone();
            Some(spawn_thread_local_task(
                "http-admin",
                admin_tracing_setup,
                move |cancellation_token| {
                    otel_arrow_dfe_admin::run(
                        admin_settings.bind_address,
                        obs_state_handle,
                        admin_control_plane,
                        telemetry_registry,
                        memory_pressure_state,
                        log_tap_handle,
                        admin_resource,
                        cancellation_token,
                    )
                },
            )?)
        } else {
            None
        };

        if run_mode == RunMode::ShutdownWhenDone {
            runtime.wait_until_all_producer_instances_exit();
        }

        // In standard engine mode, keep the main thread blocked until an explicit
        // engine-wide shutdown drains every pipeline. An empty engine, or one whose
        // last pipeline stops independently, must remain available for live control.
        let shutdown_signal_listener =
            if run_mode == RunMode::ParkMainThread && options.handle_os_signals {
                // Listen for SIGINT/SIGTERM and trigger graceful shutdown via the
                // control plane.
                Some(Self::spawn_shutdown_signal_listener(signal_control_plane)?)
            } else {
                None
            };

        if run_mode == RunMode::ParkMainThread {
            runtime.wait_until_global_shutdown_drains_or_released();
        }

        // Stop controller-owned metric producers before waiting for the phased
        // runtime shutdown to finish. The system observability pipeline remains
        // active until every regular pipeline exits, and its final collector
        // barrier must complete before the metric aggregator is stopped.
        let memory_limiter_error =
            memory_limiter_handle.and_then(|handle| handle.shutdown_and_join().err());
        let mut controller_extension_error = None;
        for handle in controller_extension_handles {
            if let Err(err) = handle.shutdown_and_join()
                && controller_extension_error.is_none()
            {
                controller_extension_error = Some(err);
            }
        }
        // Drain engine- and group-scoped shared extensions only after all
        // consumer pipelines have stopped, while observability is still alive
        // to capture their terminal metrics.
        let scoped_extension_error = scoped_extensions_handle
            .take()
            .and_then(|handle| handle.shutdown_and_join().err());

        match engine_metrics_handle.shutdown_and_join() {
            Ok(report) => *final_console_report = Some(report),
            Err(err) => {
                otel_warn!(
                    "engine.metrics.final_reporting.fail",
                    error = err.to_string()
                );
            }
        }
        drop(controller_telemetry_guard);

        if run_mode == RunMode::ShutdownWhenDone {
            // request_shutdown_all skips observability until a timed-out coordinator returns.
            let _ = runtime.wait_for_global_shutdown_completion();
            if let Err(error) = control_plane.shutdown_all(10) {
                return Err(Error::PipelineRuntimeError {
                    source: Box::new(std::io::Error::other(format!(
                        "failed to stop system observability after producers exited: {error:?}"
                    ))),
                });
            }
            let _ = runtime.wait_for_global_shutdown_completion();
            runtime.wait_until_all_instances_exit();
        }

        if run_mode == RunMode::ParkMainThread {
            let global_shutdown_requested = runtime.wait_for_global_shutdown_completion();
            if global_shutdown_requested && runtime.only_observability_active() {
                // A coordinator that gave up waiting for the guard left observability running.
                if let Err(error) = control_plane.shutdown_all(10) {
                    otel_warn!(
                        "controller.observability_shutdown_retry_failed",
                        error = format!("{error:?}")
                    );
                }
                let _ = runtime.wait_for_global_shutdown_completion();
            }
            let all_instances_exited = if global_shutdown_requested {
                runtime.all_instances_exited()
            } else {
                runtime.wait_until_all_instances_exit_for(Duration::from_secs(12))
            };
            if !all_instances_exited {
                otel_warn!(
                    "controller.pipeline_shutdown_timeout",
                    message = "Timed out waiting for pipelines and system observability to stop before telemetry collector shutdown"
                );
            }
        }

        // All telemetry producers and pipelines have finished; shut down the
        // remaining support tasks and the metric aggregator gracefully.
        let admin_server_result = admin_server_handle
            .map(|handle| handle.shutdown_and_join())
            .transpose();
        let metrics_agg_result = metrics_agg_handle.shutdown_and_join();
        let obs_state_result = obs_state_join_handle.shutdown_and_join();
        drop(telemetry_system);
        let shutdown_signal_result = shutdown_signal_listener
            .map(|listener| listener.shutdown_and_join())
            .transpose();

        if let Some(err) = memory_limiter_error {
            return Err(err);
        }
        let _ = admin_server_result?;
        metrics_agg_result?;
        obs_state_result?;
        let _ = shutdown_signal_result?;

        if let Some(err) = controller_extension_error {
            return Err(err);
        }

        if let Some(err) = scoped_extension_error {
            return Err(err);
        }

        if let Some(err) = runtime.take_runtime_error() {
            return Err(err);
        }

        Ok(())
    }

    fn prepare_controller_extensions(
        engine_config: &OtelDataflowSpec,
        options: &ControllerRunOptions,
        control_plane: Arc<dyn ControlPlane>,
        observed_state: ObservedStateHandle,
        telemetry_registry: TelemetryRegistryHandle,
    ) -> Result<Vec<PreparedControllerExtension>, Error> {
        let mut prepared_extensions =
            Vec::with_capacity(engine_config.engine.controller.extensions.len());
        // ControllerExtensions stores entries in a HashMap. Sort by extension
        // ID so startup order is stable across runs and platforms.
        let mut configured_extensions: Vec<_> =
            engine_config.engine.controller.extensions.iter().collect();
        configured_extensions
            .sort_by(|(left_id, _), (right_id, _)| left_id.as_ref().cmp(right_id.as_ref()));

        for (extension_id, extension) in configured_extensions {
            let extension_type = extension.r#type.clone();
            let factory = options.extensions.get(&extension_type).ok_or_else(|| {
                Error::ControllerExtensionNotRegistered {
                    extension_id: extension_id.to_string(),
                    extension_type: extension_type.to_string(),
                }
            })?;
            let extension_id = extension_id.clone();
            let extension_config = Arc::clone(extension);
            let context = ControllerExtensionContext {
                extension_id: extension_id.clone(),
                extension: extension_config,
                control_plane: Arc::clone(&control_plane),
                observed_state: observed_state.clone(),
                telemetry_registry: telemetry_registry.clone(),
                engine_config: engine_config.clone(),
            };
            let task_factory = (factory.start)(context).map_err(|source| {
                Error::ControllerExtensionStartError {
                    extension_id: extension_id.to_string(),
                    source,
                }
            })?;
            prepared_extensions.push(PreparedControllerExtension {
                extension_id,
                task_factory,
            });
        }
        Ok(prepared_extensions)
    }

    fn spawn_controller_extensions(
        prepared_extensions: Vec<PreparedControllerExtension>,
        tracing_setup: TracingSetup,
        control_plane: Arc<dyn ControlPlane>,
        release_instance_wait: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Vec<ThreadLocalTaskHandle<(), Error>>, Error> {
        let mut handles = Vec::new();
        for prepared_extension in prepared_extensions {
            let PreparedControllerExtension {
                extension_id,
                task_factory,
            } = prepared_extension;
            let thread_name = format!("controller-extension-{}", extension_id.as_ref());
            let runtime_extension_id = extension_id.to_string();
            let extension_control_plane = Arc::clone(&control_plane);
            let extension_release_instance_wait = Arc::clone(&release_instance_wait);
            handles.push(spawn_thread_local_task(
                thread_name,
                tracing_setup.clone(),
                move |cancellation_token| {
                    let task = task_factory(cancellation_token);
                    async move {
                        match task.await {
                            Ok(()) => Ok(()),
                            Err(source) => {
                                let error = source.to_string();
                                otel_error!(
                                    "controller.extension_runtime_failed",
                                    extension_id = runtime_extension_id.as_str(),
                                    error = error.as_str(),
                                    message = "Controller extension failed at runtime; requesting engine shutdown"
                                );
                                if let Err(shutdown_err) = extension_control_plane.shutdown_all(10)
                                {
                                    otel_warn!(
                                        "controller.extension_runtime_shutdown_failed",
                                        extension_id = runtime_extension_id.as_str(),
                                        error = format!("{shutdown_err:?}"),
                                        message = "Failed to shut down pipelines after controller extension runtime failure"
                                    );
                                }
                                // Release the main thread's instance wait so the
                                // controller proceeds to teardown even if the drain
                                // requested above stalls or failed.
                                extension_release_instance_wait();
                                Err(Error::ControllerExtensionRuntimeError {
                                extension_id: runtime_extension_id,
                                source,
                                })
                            }
                        }
                    }
                },
            )?);
        }
        Ok(handles)
    }

    fn log_memory_limiter_tick(tick: MemoryLimiterTick) {
        if let Some(purge_error) = tick.purge_error.as_deref() {
            otel_warn!(
                "process_memory_limiter.purge_failed",
                source = tick.sample.source.as_str(),
                pre_purge_usage_bytes = tick
                    .pre_purge_usage_bytes
                    .unwrap_or(tick.sample.usage_bytes),
                usage_bytes = tick.sample.usage_bytes,
                error = purge_error
            );
        }

        if let Some(purge_duration) = tick.purge_duration {
            otel_info!(
                "process_memory_limiter.purge",
                source = tick.sample.source.as_str(),
                pre_purge_usage_bytes = tick
                    .pre_purge_usage_bytes
                    .unwrap_or(tick.sample.usage_bytes),
                post_purge_usage_bytes = tick.sample.usage_bytes,
                purge_duration_ms = purge_duration.as_millis() as u64,
                current = format!("{:?}", tick.current_level)
            );
        }

        if !tick.transitioned() {
            return;
        }

        let usage_bytes = tick.sample.usage_bytes;
        let source = tick.sample.source.as_str();
        match tick.current_level {
            MemoryPressureLevel::Hard => {
                otel_warn!(
                    "process_memory_limiter.transition",
                    previous = format!("{:?}", tick.previous_level),
                    current = format!("{:?}", tick.current_level),
                    source = source,
                    usage_bytes = usage_bytes,
                    soft_limit_bytes = tick.soft_limit_bytes,
                    hard_limit_bytes = tick.hard_limit_bytes
                );
            }
            MemoryPressureLevel::Soft => {
                otel_info!(
                    "process_memory_limiter.transition",
                    previous = format!("{:?}", tick.previous_level),
                    current = "Soft",
                    source = source,
                    usage_bytes = usage_bytes,
                    soft_limit_bytes = tick.soft_limit_bytes,
                    hard_limit_bytes = tick.hard_limit_bytes
                );
            }
            MemoryPressureLevel::Normal => {
                otel_info!(
                    "process_memory_limiter.transition",
                    previous = format!("{:?}", tick.previous_level),
                    current = "Normal",
                    source = source,
                    usage_bytes = usage_bytes,
                    soft_limit_bytes = tick.soft_limit_bytes,
                    hard_limit_bytes = tick.hard_limit_bytes
                );
            }
        }
    }

    /// Spawns a dedicated background thread that listens for OS termination
    /// signals (SIGINT / SIGTERM on Unix; Ctrl-C, Ctrl-Break, console close, and
    /// system shutdown on Windows) and initiates a graceful pipeline shutdown
    /// via the control plane.
    ///
    /// Uses a double-signal convention:
    /// - **First signal** -> initiates graceful shutdown (drain pipelines).
    /// - **Second signal** -> forces immediate process exit (`std::process::exit(1)`).
    ///
    /// This allows Kubernetes (or any process manager that sends SIGTERM, or
    /// CTRL_SHUTDOWN_EVENT on Windows) to trigger an orderly drain of in-flight
    /// telemetry data before the pod is killed. If the graceful drain hangs, a
    /// second signal provides an escape hatch.
    ///
    /// On Windows, CTRL_CLOSE_EVENT and CTRL_SHUTDOWN_EVENT are subject to an
    /// OS-imposed grace period (a few seconds by default) after which the
    /// process is force-terminated regardless of the drain deadline; the drain
    /// is best-effort in that case and the second-signal escape hatch does not
    /// apply.
    ///
    /// The returned handle cancels and joins the listener during controller teardown.
    fn spawn_shutdown_signal_listener(
        control_plane: Arc<dyn ControlPlane>,
    ) -> Result<ShutdownSignalListenerHandle, Error> {
        // Construct the runtime and register handlers before spawning the waiter.
        // This closes the window in which the thread existed but the process still
        // had the platform's default termination behavior. Registration failures
        // are also surfaced synchronously on the controller thread.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to create signal-handler runtime");
        let mut signals = {
            let _runtime_guard = rt.enter();
            TerminationSignals::register()
        };
        let cancellation_token = CancellationToken::new();
        let listener_cancellation_token = cancellation_token.clone();

        let join_handle = thread::Builder::new()
            .name("os-signal-handler".into())
            .spawn(move || {
                rt.block_on(async {
                    // First signal: graceful shutdown.
                    let signal_name = tokio::select! {
                        _ = listener_cancellation_token.cancelled() => return,
                        signal_name = signals.recv() => signal_name,
                    };

                    otel_info!(
                        "shutdown.signal_received",
                        signal = signal_name,
                        message = "OS termination signal received, initiating graceful shutdown. Send the signal again to force immediate exit."
                    );

                        // Give pipelines a generous deadline to drain (60 s by default).
                        // Note: this exceeds the default Kubernetes
                        // terminationGracePeriodSeconds (30 s), so under stock pod
                        // settings the kubelet's SIGKILL -- not this deadline -- is the
                        // binding constraint. This value only bounds the drain when the
                        // supervisor grants at least that much time.
                        // TODO: make this configurable via engine config.
                        const SHUTDOWN_TIMEOUT_SECS: u64 = 60;

                        // Retry a few times if the control channel is full under
                        // backpressure -- avoids silently dropping the shutdown request.
                        const MAX_RETRIES: u32 = 3;
                        const RETRY_INTERVAL: Duration = Duration::from_millis(500);

                    let mut last_err = None;
                    for attempt in 0..MAX_RETRIES {
                        match control_plane.shutdown_all(SHUTDOWN_TIMEOUT_SECS) {
                            Ok(()) => {
                                otel_info!(
                                    "shutdown.signal_dispatched",
                                    message = "Shutdown requested for all pipelines"
                                );
                                last_err = None;
                                break;
                            }
                            Err(e) => {
                                last_err = Some(e);
                                if attempt + 1 < MAX_RETRIES {
                                    tokio::select! {
                                        _ = listener_cancellation_token.cancelled() => return,
                                        _ = tokio::time::sleep(RETRY_INTERVAL) => {}
                                    }
                                }
                            }
                        }
                    }
                    if let Some(e) = last_err {
                        otel_error!(
                            "shutdown.signal_dispatch_failed",
                            error = ?e,
                            message = "Failed to request shutdown via control plane after retries"
                        );
                    }

                    // Second signal: force exit.
                    let signal_name = tokio::select! {
                        _ = listener_cancellation_token.cancelled() => return,
                        signal_name = signals.recv() => signal_name,
                    };
                    raw_error!(
                        "shutdown.force_exit",
                        signal = signal_name,
                        message = "Second termination signal received, forcing immediate exit"
                    );
                    std::process::exit(1);
                });
            })
            .map_err(|source| Error::ThreadSpawnError {
                thread_name: "os-signal-handler".to_owned(),
                source,
            })?;

        Ok(ShutdownSignalListenerHandle {
            cancellation_token,
            join_handle: Some(join_handle),
        })
    }

    /// Selects which CPU cores to use based on the given allocation.
    fn process_visible_core_ids(
        available_core_ids: &[CoreId],
        topology: &NumaTopology,
    ) -> Vec<CoreId> {
        let mut visible: Vec<_> = if !topology.visible_cpus_known() {
            available_core_ids.to_vec()
        } else {
            available_core_ids
                .iter()
                .copied()
                .filter(|core| topology.visible_cpus().contains(&(core.id as u32)))
                .collect()
        };
        visible.sort_by_key(|core| core.id);
        visible
    }

    #[cfg(test)]
    fn select_cores_for_allocation(
        available_core_ids: Vec<CoreId>,
        core_allocation: &CoreAllocation,
    ) -> Result<Vec<CoreId>, Error> {
        Self::select_cores_for_allocation_with_placement(
            available_core_ids,
            core_allocation,
            &NumaTopology::unknown(),
            &BTreeSet::new(),
        )
    }

    fn select_cores_for_allocation_with_placement(
        mut available_core_ids: Vec<CoreId>,
        core_allocation: &CoreAllocation,
        topology: &NumaTopology,
        reserved_core_ids: &BTreeSet<usize>,
    ) -> Result<Vec<CoreId>, Error> {
        available_core_ids = Self::process_visible_core_ids(&available_core_ids, topology);

        let max_core_id = available_core_ids.iter().map(|c| c.id).max().unwrap_or(0);
        let num_cores = available_core_ids.len();

        match core_allocation.strategy {
            CoreAllocationStrategy::AllCores => Ok(available_core_ids),
            CoreAllocationStrategy::CoreCount => match core_allocation.count {
                Some(count) => {
                    if count == 0 {
                        let selected = available_core_ids
                            .iter()
                            .copied()
                            .filter(|core| !reserved_core_ids.contains(&core.id))
                            .collect::<Vec<_>>();
                        if selected.is_empty() {
                            Err(Error::InvalidCoreAllocation {
                                alloc: core_allocation.clone(),
                                message:
                                    "Requested all unreserved cores but no unreserved cores are available"
                                        .to_owned(),
                                available: available_core_ids.iter().map(|c| c.id).collect(),
                            })
                        } else {
                            Ok(selected)
                        }
                    } else if count > num_cores {
                        Err(Error::InvalidCoreAllocation {
                            alloc: core_allocation.clone(),
                            message: format!(
                                "Requested {} cores but only {} cores available on this system",
                                count, num_cores
                            ),
                            available: available_core_ids.iter().map(|c| c.id).collect(),
                        })
                    } else {
                        PlacementPlanner::new(topology)
                            .select_core_count(&available_core_ids, reserved_core_ids, count)
                            .map_err(|err| Error::InvalidCoreAllocation {
                                alloc: core_allocation.clone(),
                                message: format!(
                                    "Requested {count} cores but placement strategy could not produce a valid unreserved core set: {err}"
                                ),
                                available: available_core_ids
                                    .iter()
                                    .filter(|core| !reserved_core_ids.contains(&core.id))
                                    .map(|core| core.id)
                                    .collect(),
                            })
                    }
                }
                None => {
                    let selected = available_core_ids
                        .iter()
                        .copied()
                        .filter(|core| !reserved_core_ids.contains(&core.id))
                        .collect::<Vec<_>>();
                    if selected.is_empty() {
                        Err(Error::InvalidCoreAllocation {
                            alloc: core_allocation.clone(),
                            message:
                                "Requested all unreserved cores but no unreserved cores are available"
                                    .to_owned(),
                            available: available_core_ids.iter().map(|c| c.id).collect(),
                        })
                    } else {
                        Ok(selected)
                    }
                }
            },
            CoreAllocationStrategy::CoreSet => match &core_allocation.set {
                Some(set) => {
                    for r in set.iter() {
                        if r.start > r.end {
                            return Err(Error::InvalidCoreAllocation {
                                alloc: core_allocation.clone(),
                                message: format!(
                                    "Invalid core range: start ({}) is greater than end ({})",
                                    r.start, r.end
                                ),
                                available: available_core_ids.iter().map(|c| c.id).collect(),
                            });
                        }
                        if r.start > max_core_id {
                            return Err(Error::InvalidCoreAllocation {
                                alloc: core_allocation.clone(),
                                message: format!(
                                    "Core ID {} exceeds available cores (system has cores 0-{})",
                                    r.start, max_core_id
                                ),
                                available: available_core_ids.iter().map(|c| c.id).collect(),
                            });
                        }
                        if r.end > max_core_id {
                            return Err(Error::InvalidCoreAllocation {
                                alloc: core_allocation.clone(),
                                message: format!(
                                    "Core ID {} exceeds available cores (system has cores 0-{})",
                                    r.end, max_core_id
                                ),
                                available: available_core_ids.iter().map(|c| c.id).collect(),
                            });
                        }
                    }

                    for (i, r1) in set.iter().enumerate() {
                        for r2 in set.iter().skip(i + 1) {
                            if r1.start <= r2.end && r2.start <= r1.end {
                                let overlap_start = r1.start.max(r2.start);
                                let overlap_end = r1.end.min(r2.end);
                                return Err(Error::InvalidCoreAllocation {
                                    alloc: core_allocation.clone(),
                                    message: format!(
                                        "Core ranges overlap: {}-{} and {}-{} share cores {}-{}",
                                        r1.start,
                                        r1.end,
                                        r2.start,
                                        r2.end,
                                        overlap_start,
                                        overlap_end
                                    ),
                                    available: available_core_ids.iter().map(|c| c.id).collect(),
                                });
                            }
                        }
                    }

                    let available_core_id_set: BTreeSet<_> =
                        available_core_ids.iter().map(|core| core.id).collect();
                    let requested_core_ids: BTreeSet<_> = set
                        .iter()
                        .flat_map(|range| range.start..=range.end)
                        .collect();
                    let unavailable_core_ids: Vec<_> = requested_core_ids
                        .difference(&available_core_id_set)
                        .copied()
                        .collect();
                    if !unavailable_core_ids.is_empty() {
                        return Err(Error::InvalidCoreAllocation {
                            alloc: core_allocation.clone(),
                            message: format!(
                                "Core set includes cores that are not visible to this process: {:?}",
                                unavailable_core_ids
                            ),
                            available: available_core_ids.iter().map(|core| core.id).collect(),
                        });
                    }

                    let visible_core_ids: Vec<_> =
                        available_core_ids.iter().map(|core| core.id).collect();
                    let selected: Vec<_> = available_core_ids
                        .into_iter()
                        .filter(|c| set.iter().any(|r| r.start <= c.id && c.id <= r.end))
                        .collect();

                    if selected.is_empty() {
                        return Err(Error::InvalidCoreAllocation {
                            alloc: core_allocation.clone(),
                            message: "No available cores in the specified ranges".to_owned(),
                            available: visible_core_ids,
                        });
                    }

                    Ok(selected)
                }
                None => Err(Error::InvalidCoreAllocation {
                    alloc: core_allocation.clone(),
                    message: "'set' is required when strategy is 'core_set'".to_owned(),
                    available: available_core_ids.iter().map(|core| core.id).collect(),
                }),
            },
        }
    }

    fn add_pipeline_context_to_core_allocation_error(
        err: Error,
        pipeline_entry: &ResolvedPipelineConfig,
    ) -> Error {
        match err {
            Error::InvalidCoreAllocation {
                alloc,
                message,
                available,
            } => Error::InvalidCoreAllocation {
                alloc,
                message: format!(
                    "Pipeline {}:{} has invalid core allocation: {}",
                    pipeline_entry.pipeline_group_id.as_ref(),
                    pipeline_entry.pipeline_id.as_ref(),
                    message
                ),
                available,
            },
            other => other,
        }
    }

    /// Pre-resolves core assignments for all regular pipelines.
    ///
    /// This validates the full pipeline set before any pipeline thread is spawned.
    fn preflight_pipeline_placement(
        pipelines: &[ResolvedPipelineConfig],
        available_core_ids: &[CoreId],
        topology: &NumaTopology,
    ) -> Result<PlacementSnapshot, Error> {
        let mut reserved_core_ids = BTreeSet::new();
        let mut placements = vec![None; pipelines.len()];

        for (idx, pipeline_entry) in pipelines.iter().enumerate() {
            if !matches!(
                pipeline_entry.policies.resources.core_allocation.strategy,
                CoreAllocationStrategy::CoreSet
            ) {
                continue;
            }
            let selected = Self::select_cores_for_allocation_with_placement(
                available_core_ids.to_vec(),
                &pipeline_entry.policies.resources.core_allocation,
                topology,
                &BTreeSet::new(),
            )
            .map_err(|err| {
                Self::add_pipeline_context_to_core_allocation_error(err, pipeline_entry)
            })?;
            reserved_core_ids.extend(selected.iter().map(|core| core.id));
            placements[idx] = Some(PipelinePlacement {
                pipeline_group_id: pipeline_entry.pipeline_group_id.clone(),
                pipeline_id: pipeline_entry.pipeline_id.clone(),
                cores: selected
                    .into_iter()
                    .map(|core_id| CorePlacement::from_core_id(core_id, topology))
                    .collect(),
            });
        }

        for (idx, pipeline_entry) in pipelines.iter().enumerate() {
            if placements[idx].is_some() {
                continue;
            }
            let selected = Self::select_cores_for_allocation_with_placement(
                available_core_ids.to_vec(),
                &pipeline_entry.policies.resources.core_allocation,
                topology,
                &reserved_core_ids,
            )
            .map_err(|err| {
                Self::add_pipeline_context_to_core_allocation_error(err, pipeline_entry)
            })?;
            if matches!(
                pipeline_entry.policies.resources.core_allocation.strategy,
                CoreAllocationStrategy::CoreCount
            ) {
                reserved_core_ids.extend(selected.iter().map(|core| core.id));
            }
            placements[idx] = Some(PipelinePlacement {
                pipeline_group_id: pipeline_entry.pipeline_group_id.clone(),
                pipeline_id: pipeline_entry.pipeline_id.clone(),
                cores: selected
                    .into_iter()
                    .map(|core_id| CorePlacement::from_core_id(core_id, topology))
                    .collect(),
            });
        }

        Ok(PlacementSnapshot::from_assignments(
            0,
            placements
                .into_iter()
                .map(|placement| placement.expect("every pipeline placement is resolved"))
                .collect(),
        ))
    }

    /// Pre-resolves core assignments for compatibility tests.
    #[cfg(test)]
    fn preflight_pipeline_core_allocations(
        pipelines: &[ResolvedPipelineConfig],
        available_core_ids: &[CoreId],
    ) -> Result<Vec<Vec<CoreId>>, Error> {
        Ok(Self::preflight_pipeline_placement(
            pipelines,
            available_core_ids,
            &NumaTopology::unknown(),
        )?
        .pipelines
        .into_iter()
        .map(|placement| {
            placement
                .cores
                .into_iter()
                .map(|core| core.core_id)
                .collect()
        })
        .collect())
    }

    fn observability_pipeline_key(core_id: CoreId) -> DeployedPipelineKey {
        DeployedPipelineKey {
            pipeline_group_id: SYSTEM_PIPELINE_GROUP_ID.into(),
            pipeline_id: SYSTEM_OBSERVABILITY_PIPELINE_ID.into(),
            core_id: core_id.id,
            deployment_generation: 0,
        }
    }

    /// Spawns the engine's mandatory observability pipeline and waits for startup.
    fn spawn_observability_pipeline(
        runtime: &Arc<ControllerRuntime<PData>>,
        deployment: &LogicalPipelineDeployment,
        observability_core: usize,
        telemetry_system: &InternalTelemetrySystem,
        tracing_setup: TracingSetup,
    ) -> Result<LaunchedPipelineThread<PData>, Error> {
        let internal_telemetry_settings = telemetry_system.internal_telemetry_settings();

        // Create a channel to signal startup success/failure
        let (startup_tx, startup_rx) = std_mpsc::sync_channel::<Result<(), EngineError>>(1);
        let launched = runtime.launch_pipeline_thread(
            deployment,
            observability_core,
            0,
            0,
            tracing_setup,
            Some((internal_telemetry_settings, startup_tx)),
        )?;

        // Wait for the observability pipeline to signal successful startup.
        match startup_rx.recv() {
            Ok(Ok(())) => {
                otel_info!(
                    "internal_pipeline.started",
                    message = "Engine observability pipeline started successfully"
                );
            }
            Ok(Err(e)) => {
                // Internal pipeline failed to build - propagate the error
                return Err(Error::PipelineRuntimeError {
                    source: Box::new(e),
                });
            }
            Err(err) => {
                // Channel closed unexpectedly - thread may have panicked
                return Err(Error::PipelineRuntimeError {
                    source: Box::new(err),
                });
            }
        }

        Ok(launched)
    }

    /// Runs a single pipeline in the current thread.
    fn run_pipeline_thread(
        pipeline_key: DeployedPipelineKey,
        core_id: CoreId,
        pipeline_config: PipelineConfig,
        channel_capacity_policy: ChannelCapacityPolicy,
        telemetry_policy: TelemetryPolicy,
        codecs_config: ResolvedCodecsConfig,
        rate_limiter_policies: BTreeMap<String, RateLimiterPolicy>,
        rate_limiter_scope: Option<otel_arrow_dfe_config::policy::RateLimiterDeclarationScope>,
        telemetry_reporting_interval: Duration,
        pipeline_factory: &'static PipelineFactory<PData>,
        pipeline_context: PipelineContext,
        obs_evt_reporter: ObservedEventReporter,
        metrics_reporter: MetricsReporter,
        runtime_ctrl_msg_tx: RuntimeCtrlMsgSender<PData>,
        runtime_ctrl_msg_rx: RuntimeCtrlMsgReceiver<PData>,
        pipeline_completion_msg_tx: PipelineCompletionMsgSender<PData>,
        pipeline_completion_msg_rx: PipelineCompletionMsgReceiver<PData>,
        memory_pressure_rx: tokio::sync::watch::Receiver<MemoryPressureChanged>,
        tracing_setup: TracingSetup,
        local_runtime_settings: otel_arrow_dfe_config::engine::TokioRuntimeSettings,
        internal_telemetry: Option<(
            InternalTelemetrySettings,
            std_mpsc::SyncSender<Result<(), EngineError>>,
        )>,
        startup_ready: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Vec<()>, Error> {
        // Pin thread to specific core. As much as possible, we pin
        // before allocating memory.
        if !core_affinity::set_for_current(core_id) {
            // Continue execution even if pinning fails.
            // This is acceptable because the OS will still schedule the thread, but performance may be less predictable.
            otel_warn!(
                "core_affinity.set_failed",
                message = "Failed to set core affinity for pipeline thread. Performance may be less predictable."
            );
        }

        // Run the pipeline with thread-local tracing subscriber active.
        tracing_setup.with_subscriber(|| {
            // Create a tracing span for this pipeline thread
            // so that all logs within this scope include pipeline context.
            let span = otel_info_span!("pipeline_thread", core.id = core_id.id);
            let _guard = span.enter();

            // The controller creates a pipeline instance into a dedicated thread. The corresponding
            // entity is registered here for proper context tracking and set into thread-local storage
            // in order to be accessible by all components within this thread.
            let pipeline_entity_key = pipeline_context.register_pipeline_entity();
            let _pipeline_entity_guard =
                set_pipeline_entity_key(pipeline_context.metrics_registry(), pipeline_entity_key);

            obs_evt_reporter.report(EngineEvent::admitted(
                pipeline_key.clone(),
                Some("Pipeline admission successful.".to_owned()),
            ));

            // Build the runtime pipeline from the configuration
            let internal_telemetry_settings = internal_telemetry
                .as_ref()
                .map(|(settings, _)| settings)
                .cloned();
            let mut runtime_pipeline = pipeline_factory
                .build(
                    pipeline_context.clone(),
                    pipeline_config.clone(),
                    channel_capacity_policy,
                    telemetry_policy,
                    codecs_config,
                    rate_limiter_policies,
                    rate_limiter_scope,
                    internal_telemetry_settings,
                )
                .map_err(|e| {
                    if let Some((_, startup_tx)) = internal_telemetry.as_ref() {
                        let _ = startup_tx.send(Err(EngineError::InternalError {
                            message: e.to_string(),
                        }));
                    }
                    otel_error!(
                        "controller.pipeline_build_failed",
                        pipeline_group_id = pipeline_key.pipeline_group_id.as_ref(),
                        pipeline_id = pipeline_key.pipeline_id.as_ref(),
                        core_id = core_id.id,
                        error = %e,
                        message = "Failed to build runtime pipeline from configuration"
                    );
                    Error::PipelineRuntimeError {
                        source: Box::new(e),
                    }
                })?;
            runtime_pipeline.set_local_runtime_settings(local_runtime_settings);

            let startup_event_reporter = obs_evt_reporter.clone();
            let startup_pipeline_key = pipeline_key.clone();
            let internal_startup_tx = internal_telemetry
                .as_ref()
                .map(|(_, startup_tx)| startup_tx.clone());
            runtime_pipeline = runtime_pipeline.with_startup_callback(move || {
                startup_ready.store(true, std::sync::atomic::Ordering::Release);
                startup_event_reporter.report(EngineEvent::ready(
                    startup_pipeline_key,
                    Some("Pipeline runtime initialization successful.".to_owned()),
                ));
                if let Some(startup_tx) = internal_startup_tx {
                    let _ = startup_tx.send(Ok(()));
                }
            });

            // Start the pipeline (this will use the current thread's Tokio runtime)
            runtime_pipeline
                .run_forever(
                    pipeline_key,
                    pipeline_context,
                    obs_evt_reporter,
                    metrics_reporter,
                    telemetry_reporting_interval,
                    memory_pressure_rx,
                    runtime_ctrl_msg_tx,
                    runtime_ctrl_msg_rx,
                    pipeline_completion_msg_tx,
                    pipeline_completion_msg_rx,
                )
                .map_err(|e| {
                    if let Some((_, startup_tx)) = internal_telemetry.as_ref() {
                        let _ = startup_tx.send(Err(EngineError::InternalError {
                            message: e.to_string(),
                        }));
                    }
                    otel_error!(
                        "controller.pipeline_runtime_failed",
                        core_id = core_id.id,
                        error = %e,
                        message = "Pipeline terminated with a runtime error"
                    );
                    Error::PipelineRuntimeError {
                        source: Box::new(e),
                    }
                })
        })
    }
}

/// OS termination-signal streams registered once and reused across waits.
///
/// The streams are created a single time and held for the lifetime of the
/// signal handler so the same registration serves both the first (graceful
/// shutdown) and second (force-exit) signal. Recreating them between waits
/// would drop a signal delivered while the shutdown request is in flight,
/// because tokio only delivers a signal to streams that already exist when it
/// arrives -- which would defeat the "second signal forces exit" escape hatch.
struct TerminationSignals {
    #[cfg(unix)]
    sigterm: tokio::signal::unix::Signal,
    #[cfg(unix)]
    sigint: tokio::signal::unix::Signal,
    #[cfg(windows)]
    ctrl_c: tokio::signal::windows::CtrlC,
    #[cfg(windows)]
    ctrl_break: tokio::signal::windows::CtrlBreak,
    // CTRL_CLOSE (console window closed) and CTRL_SHUTDOWN (system shutdown /
    // container stop) are the Windows equivalents of SIGTERM: Docker,
    // containerd, and Kubernetes deliver CTRL_SHUTDOWN_EVENT to a Windows
    // container's process on stop. Without these, orchestrated shutdown would
    // skip the graceful drain on Windows.
    //
    // Note: for these three events Windows enforces its own grace period (a few
    // seconds by default) and then force-terminates the process regardless of
    // the 60 s drain deadline. The drain is therefore best-effort under
    // CTRL_CLOSE/CTRL_SHUTDOWN, and the "second signal forces exit" escape hatch
    // does not apply because the OS reaps the process itself.
    #[cfg(windows)]
    ctrl_close: tokio::signal::windows::CtrlClose,
    #[cfg(windows)]
    ctrl_shutdown: tokio::signal::windows::CtrlShutdown,
}

impl TerminationSignals {
    /// Registers the platform's termination-signal streams.
    ///
    /// On Unix this listens for both SIGINT and SIGTERM; on Windows for Ctrl-C,
    /// Ctrl-Break, console close, and system shutdown; elsewhere only Ctrl-C
    /// (SIGINT equivalent) is supported.
    fn register() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            Self {
                sigterm: signal(SignalKind::terminate())
                    .expect("failed to register SIGTERM handler"),
                sigint: signal(SignalKind::interrupt()).expect("failed to register SIGINT handler"),
            }
        }

        #[cfg(windows)]
        {
            use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown};

            Self {
                ctrl_c: ctrl_c().expect("failed to register Ctrl-C handler"),
                ctrl_break: ctrl_break().expect("failed to register Ctrl-Break handler"),
                ctrl_close: ctrl_close().expect("failed to register Ctrl-Close handler"),
                ctrl_shutdown: ctrl_shutdown().expect("failed to register Ctrl-Shutdown handler"),
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            Self {}
        }
    }

    /// Awaits the next OS termination signal and returns its name.
    async fn recv(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.sigterm.recv() => "SIGTERM",
                _ = self.sigint.recv() => "SIGINT",
            }
        }

        #[cfg(windows)]
        {
            tokio::select! {
                _ = self.ctrl_break.recv() => "CTRL_BREAK",
                _ = self.ctrl_c.recv() => "CTRL_C",
                _ = self.ctrl_close.recv() => "CTRL_CLOSE",
                _ = self.ctrl_shutdown.recv() => "CTRL_SHUTDOWN",
            }
        }

        #[cfg(not(any(unix, windows)))]
        {
            tokio::signal::ctrl_c()
                .await
                .expect("failed to listen for Ctrl-C");
            "Ctrl-C"
        }
    }
}

struct ShutdownSignalListenerHandle {
    cancellation_token: CancellationToken,
    join_handle: Option<thread::JoinHandle<()>>,
}

impl ShutdownSignalListenerHandle {
    fn shutdown_and_join(mut self) -> Result<(), Error> {
        self.cancellation_token.cancel();
        self.join_handle
            .take()
            .expect("signal listener join handle missing")
            .join()
            .map_err(|panic| Error::ThreadJoinPanic {
                thread_name: "os-signal-handler".to_owned(),
                panic_message: format!("{panic:?}"),
            })
    }
}

impl Drop for ShutdownSignalListenerHandle {
    fn drop(&mut self) {
        self.cancellation_token.cancel();
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use otel_arrow_dfe_config::engine::{ResolvedPipelineConfig, ResolvedPipelineRole};
    use otel_arrow_dfe_config::node::NodeUserConfig;

    fn run_console_reporting_child(test_name: &str) {
        use std::process::{Command, Stdio};

        let mut child = Command::new(std::env::current_exe().expect("test binary path"))
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env("OTAP_CONSOLE_REPORTING_CHILD", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("console test child starts");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().expect("child status") {
                assert!(status.success(), "console test child failed: {status}");
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("console reporting child exceeded its deadline");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn admin_shutdown_test_config(address: std::net::SocketAddr) -> OtelDataflowSpec {
        OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "{address}"
  telemetry:
    logs:
      providers:
        global: noop
        engine: noop
        admin: noop
        internal: noop
  controller:
    extensions:
      observe_shutdown:
        type: urn:test:extension:observe_shutdown
groups: {{}}
"#
        ))
        .expect("admin shutdown test config")
    }

    fn admin_shutdown_test_options() -> (
        ControllerRunOptions,
        std::sync::mpsc::Receiver<ControllerExtensionContext>,
    ) {
        let (context_tx, context_rx) = std::sync::mpsc::channel();
        let mut extensions = ControllerExtensionRegistry::empty();
        extensions.register(
            "urn:test:extension:observe_shutdown".into(),
            move |context| {
                context_tx.send(context).expect("test receives context");
                Ok(Box::new(|cancellation| {
                    Box::pin(async move {
                        cancellation.cancelled().await;
                        Ok(())
                    })
                }))
            },
            otel_arrow_dfe_config::validation::no_config,
        );
        (
            ControllerRunOptions {
                extensions,
                ..Default::default()
            },
            context_rx,
        )
    }

    /// Registers an extension that, once cancelled, requests a 1 s global shutdown and then
    /// keeps the controller joining it past that coordinator's telemetry guard deadline.
    fn slow_extension_test_options() -> (
        ControllerRunOptions,
        std::sync::mpsc::Receiver<ControllerExtensionContext>,
    ) {
        let (context_tx, context_rx) = std::sync::mpsc::channel();
        let mut extensions = ControllerExtensionRegistry::empty();
        extensions.register(
            "urn:test:extension:observe_shutdown".into(),
            move |context| {
                let context_tx = context_tx.clone();
                Ok(Box::new(move |cancellation| {
                    Box::pin(async move {
                        // Sent from the task, which starts after system observability registers.
                        let control_plane = Arc::clone(&context.control_plane);
                        context_tx.send(context).expect("test receives context");
                        cancellation.cancelled().await;
                        let _ = control_plane.shutdown_all(1);
                        // The guard deadline is the 1 s timeout plus the 1 s test grace.
                        thread::sleep(Duration::from_secs(4));
                        Ok(())
                    })
                }))
            },
            otel_arrow_dfe_config::validation::no_config,
        );
        (
            ControllerRunOptions {
                extensions,
                ..Default::default()
            },
            context_rx,
        )
    }

    fn assert_system_observability_stopped(context: &ControllerExtensionContext) {
        use otel_arrow_dfe_state::phase::PipelinePhase;

        let snapshot = context.observed_state.snapshot();
        assert_eq!(snapshot.len(), 1, "only system observability is running");
        for status in snapshot.values() {
            assert!(!status.per_instance().is_empty());
            for instance in status.per_instance().values() {
                assert_eq!(instance.phase(), PipelinePhase::Stopped);
            }
        }
    }

    /// Scenario: an unread stdout pipe times out during the final drain, and the warning
    /// cannot fit in stderr's byte budget in an isolated process with the real output service.
    /// Guarantees: the production final handoff reports the dropped warning to the registry
    /// before shutdown and returns the exact sampled totals for detecting later losses.
    #[test]
    fn console_final_drain_warning_is_in_final_metric_snapshot() {
        use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
        use otel_arrow_dfe_engine::engine_metrics::EngineMetricsMonitor;
        use otel_arrow_dfe_telemetry::metrics::MetricValue;
        use otel_arrow_dfe_telemetry::output_service::Frame;
        use otel_arrow_dfe_telemetry::tracing_init::ProviderSetup;

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::console_final_drain_warning_is_in_final_metric_snapshot",
            );
            return;
        }
        assert!(
            OutputService::init(OutputServiceConfig {
                stderr_byte_capacity: 1,
                ..OutputServiceConfig::default()
            })
            .expect("real process-wide service starts")
        );
        let telemetry = InternalTelemetrySystem::default();
        let registry = telemetry.registry();
        let context = ControllerContext::new(registry.clone());
        let mut monitor = EngineMetricsMonitor::new(
            registry.clone(),
            context.register_engine_entity(),
            telemetry.reporter(),
            context.memory_pressure_state(),
        );
        OutputService::stdout()
            .try_submit(Frame::new(vec![b'x'; 1024 * 1024]))
            .expect("large frame admitted to the unread pipe");
        let tracing = TracingSetup::new(
            ProviderSetup::ConsoleDirect,
            LogLevel::try_from("warn".to_owned()).expect("log level"),
            Default::default,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let collection = telemetry.collector().run_collection_loop();
        let (sampled, _) = tracing
            .with_subscriber(|| {
                runtime.block_on(async {
                    tokio::select! {
                        result = Controller::<()>::finish_console_metrics(
                            &mut monitor,
                            Duration::from_millis(25),
                        ) => result,
                        result = collection => {
                            result.expect("collector remains healthy");
                            panic!("collector ended before the final report");
                        }
                    }
                })
            })
            .expect("final metric handoff");
        assert_eq!(sampled.stdout.frames_written, 0, "stdout remains blocked");
        assert_eq!(sampled.stderr.diagnostics_dropped, 1, "warning was dropped");
        let batch = registry.drain_metric_export_batch();
        let stderr = batch
            .metric_sets
            .iter()
            .find(|set| {
                set.descriptor.name == "engine.console_output"
                    && set
                        .item_attributes
                        .iter()
                        .any(|(key, value)| key == "console.stream" && value == "stderr")
            })
            .expect("stderr console metrics exported");
        let index = stderr
            .descriptor
            .metrics
            .iter()
            .position(|field| field.name == "diagnostics.dropped")
            .expect("drop instrument exists");
        assert_eq!(stderr.values[index], MetricValue::U64(1));
        std::process::exit(0);
    }

    /// Scenario: two controller runs share a real output service with pre-existing diagnostic drops.
    /// Guarantees: each run reports its own losses, including a startup diagnostic dropped
    /// before the second monitor starts, without attributing older losses to the new run.
    #[test]
    fn console_metrics_reset_across_real_controller_runs() {
        use otel_arrow_dfe_telemetry::metrics::MetricValue;
        use otel_arrow_dfe_telemetry::output_service::{Frame, SubmitError};
        use std::sync::Mutex;

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child("tests::console_metrics_reset_across_real_controller_runs");
            return;
        }
        assert!(
            OutputService::init(OutputServiceConfig {
                stderr_byte_capacity: 1,
                ..OutputServiceConfig::default()
            })
            .expect("process-wide service starts once")
        );
        let config = OtelDataflowSpec::from_yaml(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "127.0.0.1:0"
  telemetry:
    logs:
      providers:
        global: noop
        engine: noop
        admin: noop
        internal: noop
  controller:
    extensions:
      console_loss:
        type: urn:test:extension:console_loss
groups: {}
"#,
        )
        .expect("empty controller config");
        let controller = Controller::new(test_pipeline_factory());
        for expected in [1u64, 2u64] {
            assert_eq!(
                OutputService::diagnostics().try_submit(Frame::line("older loss")),
                Err(SubmitError::FrameTooLarge),
            );
            let captured = Arc::new(Mutex::new(None));
            let capture = Arc::clone(&captured);
            let mut extensions = ControllerExtensionRegistry::empty();
            extensions.register(
                "urn:test:extension:console_loss".into(),
                move |context| {
                    *capture.lock().expect("registry capture") = Some(context.telemetry_registry);
                    let control_plane = context.control_plane;
                    Ok(Box::new(move |cancellation| {
                        Box::pin(async move {
                            if expected == 1 {
                                control_plane
                                    .shutdown_all(5)
                                    .expect("global shutdown accepted");
                            }
                            cancellation.cancelled().await;
                            for _ in 0..expected {
                                assert_eq!(
                                    OutputService::diagnostics()
                                        .try_submit(Frame::line("this run")),
                                    Err(SubmitError::FrameTooLarge),
                                );
                            }
                            Ok(())
                        })
                    }))
                },
                otel_arrow_dfe_config::validation::no_config,
            );
            let options = ControllerRunOptions {
                extensions,
                ..Default::default()
            };
            let result = if expected == 1 {
                controller.run_forever_with_options(config.clone(), options)
            } else {
                controller.run_till_shutdown_with_options(config.clone(), options)
            };
            result.expect("both shutdown modes hand off all in-run drops");
            let registry = captured
                .lock()
                .expect("captured registry")
                .take()
                .expect("extension captured this run's registry");
            let batch = registry.drain_metric_export_batch();
            let stderr = batch
                .metric_sets
                .iter()
                .find(|set| {
                    set.descriptor.name == "engine.console_output"
                        && set
                            .item_attributes
                            .iter()
                            .any(|(key, value)| key == "console.stream" && value == "stderr")
                })
                .expect("this run retained its terminal console metrics");
            let index = stderr
                .descriptor
                .metrics
                .iter()
                .position(|field| field.name == "diagnostics.dropped")
                .expect("drop instrument");
            assert_eq!(
                stderr.values[index],
                MetricValue::U64(expected + u64::from(expected == 2))
            );
        }
        assert_eq!(
            OutputService::stats().stderr.diagnostics_dropped,
            6,
            "two older losses, three run losses, and the second global-subscriber notice"
        );
        assert!(OutputService::shutdown(Duration::from_secs(1)).drained);
        std::process::exit(0);
    }

    /// Scenario: an admin shutdown request waits for every pipeline to terminate.
    /// Guarantees: the controller releases its telemetry guard before joining the admin
    /// server, so a wait=true request finishes successfully before its deadline.
    #[test]
    fn admin_shutdown_wait_completes_before_the_admin_server_joins() {
        use std::io::{BufRead, Write};
        use std::net::{TcpListener, TcpStream};

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::admin_shutdown_wait_completes_before_the_admin_server_joins",
            );
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("reserve loopback port");
        let address = listener.local_addr().expect("assigned port");
        drop(listener);
        let (options, context_rx) = admin_shutdown_test_options();
        let config = admin_shutdown_test_config(address);
        let controller = thread::spawn(move || {
            Controller::new(test_pipeline_factory()).run_forever_with_options(config, options)
        });
        let context = context_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller extension starts");
        let status_line = (|| -> std::io::Result<String> {
            let waiting_started = Instant::now();
            let mut stream = loop {
                match TcpStream::connect(address) {
                    Ok(stream) => break stream,
                    Err(error) if waiting_started.elapsed() >= Duration::from_secs(5) => {
                        return Err(error);
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            };
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            stream.write_all(b"POST /api/v1/groups/shutdown?wait=true&timeout_secs=8 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
            let mut status_line = String::new();
            let _ = std::io::BufReader::new(stream).read_line(&mut status_line)?;
            Ok(status_line)
        })();
        if status_line.is_err() {
            let _ = context.control_plane.shutdown_all(5);
        }
        let result = controller.join().expect("controller thread finishes");
        result.expect("controller shuts down cleanly");
        let status_line = status_line.expect("admin request completes");
        assert!(status_line.starts_with("HTTP/1.1 200 "), "{status_line}");
        std::process::exit(0);
    }

    /// Scenario: HTTP admin is disabled and its configured port is already occupied.
    /// Guarantees: no admin bind is attempted and controller shutdown still stops observability.
    #[test]
    fn disabled_http_admin_skips_bind_and_stops_observability() {
        use std::net::TcpListener;

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::disabled_http_admin_skips_bind_and_stops_observability",
            );
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("occupy loopback port");
        let address = listener.local_addr().expect("assigned port");
        let mut config = admin_shutdown_test_config(address);
        config
            .engine
            .http_admin
            .as_mut()
            .expect("admin settings are configured")
            .enabled = false;
        let (options, context_rx) = admin_shutdown_test_options();
        Controller::new(test_pipeline_factory())
            .run_till_shutdown_with_options(config, options)
            .expect("disabled admin must not try to bind the occupied port");
        let context = context_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller extension captured observed state");
        assert_system_observability_stopped(&context);
        std::process::exit(0);
    }

    /// Scenario: the admin server cannot bind while a controller run has no producers.
    /// Guarantees: run_till_shutdown reports the bind failure only after stopping the
    /// observability pipeline and closing the other controller-owned tasks.
    #[test]
    fn admin_bind_failure_still_stops_observability() {
        use std::net::TcpListener;

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child("tests::admin_bind_failure_still_stops_observability");
            return;
        }
        let listener = TcpListener::bind("127.0.0.1:0").expect("occupy loopback port");
        let address = listener.local_addr().expect("assigned port");
        let (options, context_rx) = admin_shutdown_test_options();
        let result = Controller::new(test_pipeline_factory())
            .run_till_shutdown_with_options(admin_shutdown_test_config(address), options);
        assert!(
            matches!(
                result,
                Err(Error::AdminError(
                    otel_arrow_dfe_admin::error::Error::BindFailed { .. }
                ))
            ),
            "expected the admin bind failure after teardown: {result:?}"
        );
        let context = context_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("controller extension captured observed state");
        let snapshot = context.observed_state.snapshot();
        assert_eq!(snapshot.len(), 1, "only system observability is running");
        assert!(snapshot.values().all(|status| status.is_terminated()));
        std::process::exit(0);
    }

    /// Scenario: the metrics collector is not running during the final console handoff.
    /// Guarantees: the reporting task returns an error instead of claiming a confirmed
    /// final sample.
    #[test]
    fn final_console_report_requires_a_running_collector() {
        use otel_arrow_dfe_engine::engine_metrics::EngineMetricsMonitor;

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child("tests::final_console_report_requires_a_running_collector");
            return;
        }
        let telemetry = InternalTelemetrySystem::default();
        let registry = telemetry.registry();
        let context = ControllerContext::new(registry.clone());
        let mut monitor = EngineMetricsMonitor::new(
            registry,
            context.register_engine_entity(),
            telemetry.reporter(),
            context.memory_pressure_state(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let failure = runtime.block_on(Controller::<()>::finish_console_metrics(
            &mut monitor,
            Duration::ZERO,
        ));
        assert!(matches!(
            failure,
            Err(otel_arrow_dfe_telemetry::error::Error::MetricsCollectorNotRunning)
        ));
        std::process::exit(0);
    }

    /// Scenario: the engine metrics task fails its final handoff during a controller run.
    /// Guarantees: run_till_shutdown still succeeds after stopping system observability,
    /// rather than returning early from the failed metrics task join.
    #[test]
    fn failed_final_console_report_still_stops_observability() {
        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::failed_final_console_report_still_stops_observability",
            );
            return;
        }
        let (mut options, context_rx) = admin_shutdown_test_options();
        options.fail_final_console_metrics = true;
        let result = Controller::new(test_pipeline_factory()).run_till_shutdown_with_options(
            admin_shutdown_test_config("127.0.0.1:0".parse().expect("loopback admin address")),
            options,
        );
        assert!(result.is_ok(), "final reporting is best effort: {result:?}");
        let context = context_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("controller extension captured observed state");
        let snapshot = context.observed_state.snapshot();
        assert_eq!(snapshot.len(), 1, "only system observability is running");
        assert!(snapshot.values().all(|status| status.is_terminated()));
        std::process::exit(0);
    }

    /// Scenario: in run_forever, a global shutdown's coordinator gives up waiting for the
    /// telemetry guard while the controller is still joining a slow extension.
    /// Guarantees: after releasing the guard the controller retries the observability phase,
    /// so system observability drains to Stopped and the late handoff is not a run error.
    #[test]
    fn run_forever_stops_observability_after_a_late_telemetry_handoff() {
        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::run_forever_stops_observability_after_a_late_telemetry_handoff",
            );
            return;
        }
        let (options, context_rx) = slow_extension_test_options();
        let config =
            admin_shutdown_test_config("127.0.0.1:0".parse().expect("loopback admin address"));
        let controller = thread::spawn(move || {
            Controller::new(test_pipeline_factory()).run_forever_with_options(config, options)
        });
        let context = context_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller extension starts");
        context
            .control_plane
            .shutdown_all(1)
            .expect("global shutdown accepted");
        let result = controller.join().expect("controller thread finishes");
        assert!(
            result.is_ok(),
            "a late telemetry handoff is retried: {result:?}"
        );
        assert_system_observability_stopped(&context);
        std::process::exit(0);
    }

    /// Scenario: in run_till_shutdown, a shutdown request's coordinator gives up waiting for
    /// the telemetry guard while the controller is still joining a slow extension.
    /// Guarantees: the controller's own shutdown request still stops system observability
    /// (drained to Stopped), and the late handoff is not a run error.
    #[test]
    fn run_till_shutdown_stops_observability_after_a_late_telemetry_handoff() {
        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::run_till_shutdown_stops_observability_after_a_late_telemetry_handoff",
            );
            return;
        }
        let (options, context_rx) = slow_extension_test_options();
        let result = Controller::new(test_pipeline_factory()).run_till_shutdown_with_options(
            admin_shutdown_test_config("127.0.0.1:0".parse().expect("loopback admin address")),
            options,
        );
        assert!(
            result.is_ok(),
            "a late telemetry handoff is retried: {result:?}"
        );
        let context = context_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("controller extension captured observed state");
        assert_system_observability_stopped(&context);
        std::process::exit(0);
    }

    /// Scenario: a diagnostic is dropped after the final metrics sample and the writer later drains.
    /// Guarantees: run success becomes an observable error, existing failures keep their source,
    /// and diagnostics already represented in metrics do not cause a spurious failure.
    #[test]
    fn console_late_diagnostic_loss_survives_a_clean_drain() {
        use otel_arrow_dfe_telemetry::output_service::{Frame, SubmitError};

        if std::env::var_os("OTAP_CONSOLE_REPORTING_CHILD").is_none() {
            run_console_reporting_child(
                "tests::console_late_diagnostic_loss_survives_a_clean_drain",
            );
            return;
        }
        assert!(
            OutputService::init(OutputServiceConfig {
                stderr_byte_capacity: 1,
                ..OutputServiceConfig::default()
            })
            .expect("isolated output service starts")
        );
        let sampled = OutputService::stats();
        assert_eq!(
            OutputService::diagnostics().try_submit(Frame::line("late warning")),
            Err(SubmitError::FrameTooLarge),
        );
        let current = OutputService::stats();
        let outcome = OutputService::drain(Duration::from_secs(1));
        assert!(outcome.drained, "all accepted output really drained");
        let drained = Controller::<()>::fold_console_output_result(Ok(()), outcome);
        assert!(matches!(
            Controller::<()>::fold_late_console_diagnostics(drained, sampled, current),
            Err(Error::ConsoleDiagnosticsDropped {
                diagnostics_dropped: 1
            })
        ));
        let original = Error::PipelineRuntimeError {
            source: Box::new(std::io::Error::other("original failure")),
        };
        let dual = Controller::<()>::fold_late_console_diagnostics(Err(original), sampled, current)
            .expect_err("both failures survive");
        assert!(dual.to_string().contains("original failure"));
        assert!(std::error::Error::source(&dual).is_some());
        assert!(Controller::<()>::fold_late_console_diagnostics(Ok(()), current, current).is_ok());
        assert!(OutputService::shutdown(Duration::from_secs(1)).drained);
        std::process::exit(0);
    }

    /// Scenario: engine success or failure is combined with every console drain outcome.
    /// Guarantees: clean and timeout outcomes preserve the engine result, while writer
    /// failures return the single- or dual-failure variant without losing the cause.
    #[test]
    fn console_output_result_preserves_all_failure_information() {
        let drained = ShutdownOutcome::default();
        assert!(Controller::<()>::fold_console_output_result(Ok(()), drained).is_ok());

        let engine_error = || Error::PipelineRuntimeError {
            source: Box::new(std::io::Error::other("engine failed")),
        };
        let engine_only = Controller::<()>::fold_console_output_result(
            Err(engine_error()),
            ShutdownOutcome::default(),
        )
        .expect_err("engine error must survive a clean drain");
        assert!(matches!(engine_only, Error::PipelineRuntimeError { .. }));

        let writer_failed = ShutdownOutcome {
            drained: false,
            writer_failed: true,
            deadline_expired: false,
            frames_pending: 7,
        };
        let writer_only = Controller::<()>::fold_console_output_result(Ok(()), writer_failed)
            .expect_err("writer failure must fail the run");
        assert!(matches!(
            writer_only,
            Error::ConsoleOutputWriterFailed { frames_pending: 7 }
        ));

        let dual = Controller::<()>::fold_console_output_result(Err(engine_error()), writer_failed)
            .expect_err("both failures must be preserved");
        assert!(matches!(
            dual,
            Error::RunFailedWithConsoleOutputLoss {
                frames_pending: 7,
                ..
            }
        ));
        assert!(dual.to_string().contains("engine failed"));
        assert!(dual.to_string().contains("7 accepted frame(s) not written"));
        assert!(std::error::Error::source(&dual).is_some());

        let timed_out = ShutdownOutcome {
            drained: false,
            writer_failed: false,
            deadline_expired: true,
            frames_pending: 2,
        };
        assert!(Controller::<()>::fold_console_output_result(Ok(()), timed_out).is_ok());
        let timed_out_engine =
            Controller::<()>::fold_console_output_result(Err(engine_error()), timed_out)
                .expect_err("timeout must not hide an engine error");
        assert!(matches!(
            timed_out_engine,
            Error::PipelineRuntimeError { .. }
        ));
    }

    /// Scenario: `BuildInfo::seed_attrs` runs with a mix of set, empty, and absent fields.
    /// Guarantees: it yields typed pairs for non-empty values only, skipping empty and `None`.
    #[test]
    fn build_info_seeds_only_non_empty_values() {
        let bi = BuildInfo {
            service_name: Some("df_engine".to_string()),
            service_version: Some(String::new()),
        };
        assert_eq!(
            bi.seed_attrs(),
            vec![(
                "service.name".to_string(),
                AttributeValue::String("df_engine".to_string())
            )]
        );
        assert!(BuildInfo::default().seed_attrs().is_empty());
    }

    /// Scenario: an embedding host starts from default controller run options.
    /// Guarantees: process-wide OS signal handling remains disabled unless explicitly enabled.
    #[test]
    fn controller_run_options_disable_os_signals_by_default() {
        assert!(!ControllerRunOptions::default().handle_os_signals);
    }

    /// Scenario: `merge_resource_defaults` runs with a config-provided `service.name`, a detector
    /// providing `service.version`, and build-info defaults for both.
    /// Guarantees: config wins, a detector value wins over the build-info default, and a
    /// detector-only key is kept (config > detectors > build-info).
    #[test]
    fn merge_resource_defaults_applies_config_detector_build_info_precedence() {
        let mut resource = HashMap::new();
        let _ = resource.insert(
            "service.name".to_string(),
            AttributeValue::String("configured".to_string()),
        );
        let detected = vec![
            (
                "service.instance.id".to_string(),
                AttributeValue::String("detected-id".to_string()),
            ),
            (
                "service.version".to_string(),
                AttributeValue::String("detected-ver".to_string()),
            ),
        ];
        let build_info = BuildInfo {
            service_name: Some("df_engine".to_string()),
            service_version: Some("9.9.9".to_string()),
        };

        merge_resource_defaults(&mut resource, detected, &build_info);

        // config wins over both the detector and build-info
        assert_eq!(
            resource.get("service.name"),
            Some(&AttributeValue::String("configured".to_string()))
        );
        // detector wins over the build-info default
        assert_eq!(
            resource.get("service.version"),
            Some(&AttributeValue::String("detected-ver".to_string()))
        );
        // detector-only key is present
        assert_eq!(
            resource.get("service.instance.id"),
            Some(&AttributeValue::String("detected-id".to_string()))
        );
    }

    /// Scenario: `merge_resource_defaults` runs with neither config nor detectors setting the
    /// service identity.
    /// Guarantees: build-info defaults fill `service.name`/`service.version`.
    #[test]
    fn merge_resource_defaults_build_info_fills_gaps() {
        let mut resource = HashMap::new();
        merge_resource_defaults(
            &mut resource,
            vec![],
            &BuildInfo {
                service_name: Some("df_engine".to_string()),
                service_version: Some("9.9.9".to_string()),
            },
        );
        assert_eq!(
            resource.get("service.name"),
            Some(&AttributeValue::String("df_engine".to_string()))
        );
        assert_eq!(
            resource.get("service.version"),
            Some(&AttributeValue::String("9.9.9".to_string()))
        );
    }

    use otel_arrow_dfe_config::policy::{CoreRange, ResolvedPolicies, ResolvedResourcesPolicy};
    use otel_arrow_dfe_config::topic::{TopicAckPropagationMode, TopicBroadcastOnLagPolicy};
    use otel_arrow_dfe_engine::config::{ExporterConfig, ProcessorConfig, ReceiverConfig};
    use otel_arrow_dfe_engine::control::NodeControlMsg;
    use otel_arrow_dfe_engine::exporter::ExporterWrapper;
    use otel_arrow_dfe_engine::local::{exporter, processor, receiver};
    use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
    use otel_arrow_dfe_engine::processor::ProcessorWrapper;
    use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
    use otel_arrow_dfe_engine::terminal_state::TerminalState;
    use otel_arrow_dfe_engine::topology::{NumaTopology, TopologyCompleteness};
    use otel_arrow_dfe_engine::wiring_contract::WiringContract;
    use otel_arrow_dfe_engine::{ExporterFactory, ProcessorFactory, ReceiverFactory};
    use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
    use std::collections::{BTreeMap, BTreeSet};

    fn available_core_ids() -> Vec<CoreId> {
        vec![
            CoreId { id: 0 },
            CoreId { id: 1 },
            CoreId { id: 2 },
            CoreId { id: 3 },
            CoreId { id: 4 },
            CoreId { id: 5 },
            CoreId { id: 6 },
            CoreId { id: 7 },
        ]
    }

    fn to_ids(v: &[CoreId]) -> Vec<usize> {
        v.iter().map(|c| c.id).collect()
    }

    fn synthetic_topology(entries: &[(u32, u32)]) -> NumaTopology {
        NumaTopology::new(
            entries
                .iter()
                .map(|(cpu, node)| (*cpu, *node))
                .collect::<BTreeMap<_, _>>(),
            TopologyCompleteness::Complete,
        )
    }

    fn minimal_pipeline_config() -> PipelineConfig {
        PipelineConfig::from_yaml(
            "g".into(),
            "p".into(),
            r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
        )
        .expect("minimal test pipeline config should parse")
    }

    struct TestObservabilityReceiver;

    #[async_trait(?Send)]
    impl receiver::Receiver<()> for TestObservabilityReceiver {
        async fn start(
            self: Box<Self>,
            mut ctrl_chan: receiver::ControlChannel<()>,
            effect_handler: receiver::EffectHandler<()>,
        ) -> Result<TerminalState, otel_arrow_dfe_engine::error::Error> {
            loop {
                let msg = ctrl_chan.recv().await?;
                match msg {
                    NodeControlMsg::DrainIngress { deadline, .. } => {
                        effect_handler.notify_receiver_drained().await?;
                        return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                    }
                    NodeControlMsg::Shutdown { deadline, .. } => {
                        return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                    }
                    _ => {}
                }
            }
        }
    }

    struct TestObservabilityProcessor;

    #[async_trait(?Send)]
    impl processor::Processor<()> for TestObservabilityProcessor {
        async fn process(
            &mut self,
            _msg: Message<()>,
            _effect_handler: &mut processor::EffectHandler<()>,
        ) -> Result<(), otel_arrow_dfe_engine::error::Error> {
            Ok(())
        }
    }

    struct TestObservabilityExporter;

    #[async_trait(?Send)]
    impl exporter::Exporter<()> for TestObservabilityExporter {
        async fn start(
            self: Box<Self>,
            mut inbox: ExporterInbox<()>,
            _effect_handler: exporter::EffectHandler<()>,
        ) -> Result<TerminalState, otel_arrow_dfe_engine::error::Error> {
            loop {
                if let Message::Control(NodeControlMsg::Shutdown { deadline, .. }) =
                    inbox.recv().await?
                {
                    return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                }
            }
        }
    }

    fn create_test_observability_receiver(
        _pipeline_ctx: PipelineContext,
        node: otel_arrow_dfe_engine::node::NodeId,
        node_config: Arc<NodeUserConfig>,
        receiver_config: &ReceiverConfig,
        _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
        Ok(ReceiverWrapper::local(
            TestObservabilityReceiver,
            node,
            node_config,
            receiver_config,
        ))
    }

    fn create_test_observability_processor(
        _pipeline_ctx: PipelineContext,
        node: otel_arrow_dfe_engine::node::NodeId,
        node_config: Arc<NodeUserConfig>,
        processor_config: &ProcessorConfig,
        _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<ProcessorWrapper<()>, otel_arrow_dfe_config::error::Error> {
        Ok(ProcessorWrapper::local(
            TestObservabilityProcessor,
            node,
            node_config,
            processor_config,
        ))
    }

    fn create_test_observability_exporter(
        _pipeline_ctx: PipelineContext,
        node: otel_arrow_dfe_engine::node::NodeId,
        node_config: Arc<NodeUserConfig>,
        exporter_config: &ExporterConfig,
        _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
    ) -> Result<ExporterWrapper<()>, otel_arrow_dfe_config::error::Error> {
        Ok(ExporterWrapper::local(
            TestObservabilityExporter,
            node,
            node_config,
            exporter_config,
        ))
    }

    static TEST_OBSERVABILITY_RECEIVERS: &[ReceiverFactory<()>] = &[
        ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: create_test_observability_receiver,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: accept_any_test_config,
        },
        ReceiverFactory {
            name: "urn:test:receiver:example",
            create: create_test_observability_receiver,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: accept_any_test_config,
        },
    ];

    static TEST_OBSERVABILITY_PROCESSORS: &[ProcessorFactory<()>] = &[ProcessorFactory {
        name: "urn:otel:processor:type_router",
        create: create_test_observability_processor,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: accept_any_test_config,
    }];

    static TEST_OBSERVABILITY_EXPORTERS: &[ExporterFactory<()>] = &[
        ExporterFactory {
            name: "urn:otel:exporter:console",
            create: create_test_observability_exporter,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: accept_any_test_config,
        },
        ExporterFactory {
            name: "urn:otel:exporter:noop",
            create: create_test_observability_exporter,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: accept_any_test_config,
        },
        ExporterFactory {
            name: "urn:test:exporter:example",
            create: create_test_observability_exporter,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: accept_any_test_config,
        },
    ];

    fn test_pipeline_factory() -> &'static PipelineFactory<()> {
        Box::leak(Box::new(PipelineFactory::new(
            TEST_OBSERVABILITY_RECEIVERS,
            TEST_OBSERVABILITY_PROCESSORS,
            TEST_OBSERVABILITY_EXPORTERS,
            &[],
        )))
    }

    #[cfg(target_os = "linux")]
    mod state_directory_startup {
        use super::*;
        use std::os::fd::AsFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::path::PathBuf;

        fn create_receiver(
            context: PipelineContext,
            node: otel_arrow_dfe_engine::node::NodeId,
            node_config: Arc<NodeUserConfig>,
            receiver_config: &ReceiverConfig,
            _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
        ) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
            let expected: PathBuf = serde_json::from_value(node_config.config.clone()).unwrap();
            let root = context
                .state_directory()
                .expect("controller must inject the state root");
            assert_eq!(root.path(), expected);
            let directory = std::fs::File::from(root.as_fd().try_clone_to_owned().unwrap());
            let opened = directory.metadata().unwrap();
            let configured = std::fs::metadata(&expected).unwrap();
            assert_eq!(
                (opened.dev(), opened.ino()),
                (configured.dev(), configured.ino())
            );
            assert!(opened.is_dir());
            assert_eq!(opened.permissions().mode() & 0o777, 0o700);
            Ok(ReceiverWrapper::local(
                TestObservabilityReceiver,
                node,
                node_config,
                receiver_config,
            ))
        }

        static FACTORY: PipelineFactory<()> = PipelineFactory::new(
            &[
                ReceiverFactory {
                    name: "urn:test:receiver:state_directory",
                    create: create_receiver,
                    context_declarations: None,
                    wiring_contract: WiringContract::UNRESTRICTED,
                    validate_config: accept_any_test_config,
                },
                ReceiverFactory {
                    name: "urn:otel:receiver:internal_telemetry",
                    create: create_test_observability_receiver,
                    context_declarations: None,
                    wiring_contract: WiringContract::UNRESTRICTED,
                    validate_config: accept_any_test_config,
                },
            ],
            TEST_OBSERVABILITY_PROCESSORS,
            TEST_OBSERVABILITY_EXPORTERS,
            &[],
        );

        /// Scenario: controller startup provisions a missing state root.
        /// Guarantees: the receiver gets the correct handle and shutdown completes.
        #[test]
        fn state_dir_reaches_receiver_through_controller_startup() {
            // Shared temporary directories are deliberately outside the trust policy.
            let parent = std::env::var_os("OTAP_STATE_DIR_TEST_PARENT")
                .or_else(|| std::env::var_os("HOME"))
                .expect("set OTAP_STATE_DIR_TEST_PARENT to a trusted test directory");
            let temp = tempfile::Builder::new()
                .prefix("otap-state-startup-")
                .tempdir_in(parent)
                .unwrap();
            std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
            let path = temp.path().join("state");
            assert!(!path.exists());
            const SHUTDOWN_EXTENSION: &str = "urn:test:extension:state_directory_shutdown";
            let (control_tx, control_rx) = std_mpsc::sync_channel(1);
            let mut extensions = ControllerExtensionRegistry::empty();
            extensions.register(
                SHUTDOWN_EXTENSION.into(),
                move |context| {
                    let control_tx = control_tx.clone();
                    Ok(Box::new(move |_cancel| {
                        Box::pin(async move {
                            // Extension tasks start after pipeline instances are registered.
                            control_tx.send(context.control_plane).unwrap();
                            Ok(())
                        })
                    }))
                },
                accept_any_test_config,
            );
            let config_json = serde_json::json!({
                "version": "otel_dataflow/v1",
                "engine": {
                    "state_dir": path,
                    "http_admin": {
                        "bind_address": "127.0.0.1:0"
                    },
                    "controller": {
                        "extensions": {
                            "shutdown": {
                                "type": SHUTDOWN_EXTENSION
                            }
                        }
                    }
                },
                "groups": {
                    "g": {
                        "pipelines": {
                            "p": {
                                "policies": {
                                    "resources": {
                                        "core_allocation": {
                                            "type": "core_count",
                                            "count": 1
                                        }
                                    }
                                },
                                "nodes": {
                                    "receiver": {
                                        "type": "urn:test:receiver:state_directory",
                                        "config": path
                                    },
                                    "exporter": {
                                        "type": "urn:test:exporter:example",
                                        "config": null
                                    }
                                },
                                "connections": [
                                    {
                                        "from": "receiver",
                                        "to": "exporter"
                                    }
                                ]
                            }
                        }
                    }
                }
            });
            let config = OtelDataflowSpec::from_json(&config_json.to_string()).unwrap();
            let (result_tx, result_rx) = std_mpsc::sync_channel(1);
            let controller_thread = thread::spawn(move || {
                let result = Controller::new(&FACTORY).run_till_shutdown_with_options(
                    config,
                    ControllerRunOptions {
                        extensions,
                        ..Default::default()
                    },
                );
                result_tx
                    .send(result.map_err(|error| error.to_string()))
                    .unwrap();
            });
            let control_plane = control_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("controller must register pipeline instances before shutdown");
            control_plane
                .shutdown_all(5)
                .expect("bounded shutdown must be accepted");
            result_rx
                .recv_timeout(Duration::from_secs(15))
                .expect("controller startup and shutdown must complete within the test deadline")
                .expect("receiver must validate the provisioned state root");
            controller_thread
                .join()
                .expect("controller thread must not panic");
            assert!(path.is_dir());
        }
    }

    const TEST_LINKED_CONTROLLER_EXTENSION_URN: &str = "urn:test:extension:controller_linked";

    fn start_test_linked_controller_extension(
        _context: ControllerExtensionContext,
    ) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError> {
        Ok(Box::new(|_cancellation_token| Box::pin(async { Ok(()) })))
    }

    fn validate_test_linked_controller_extension_config(
        config: &serde_json::Value,
    ) -> Result<(), otel_arrow_dfe_config::error::Error> {
        otel_arrow_dfe_config::validation::no_config(config)
    }

    fn accept_any_test_config(
        _config: &serde_json::Value,
    ) -> Result<(), otel_arrow_dfe_config::error::Error> {
        Ok(())
    }

    #[allow(unsafe_code)]
    #[distributed_slice(CONTROLLER_EXTENSION_FACTORIES)]
    pub static TEST_LINKED_CONTROLLER_EXTENSION_FACTORY: ControllerExtensionFactory =
        ControllerExtensionFactory {
            name: TEST_LINKED_CONTROLLER_EXTENSION_URN,
            description: "Test linked controller extension.",
            documentation_url: "",
            validate_config: validate_test_linked_controller_extension_config,
            start: start_test_linked_controller_extension,
        };

    fn controller_monitor_engine_config(monitor_config: &str) -> OtelDataflowSpec {
        OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "127.0.0.1:0"
  controller:
    extensions:
      controller_monitor:
        type: "{}"
{}
groups: {{}}
        "#,
            CONTROLLER_MONITOR_EXTENSION_URN, monitor_config
        ))
        .expect("controller monitor config should parse")
    }

    fn controller_extension_engine_config_with_pipeline(extension_type: &str) -> OtelDataflowSpec {
        OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "127.0.0.1:0"
  controller:
    extensions:
      test_extension:
        type: "{}"
groups:
  g:
    pipelines:
      p:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
        "#,
            extension_type
        ))
        .expect("controller extension config should parse")
    }

    fn controller_extensions_engine_config(extension_type: &str) -> OtelDataflowSpec {
        OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "127.0.0.1:0"
  controller:
    extensions:
      beta:
        type: "{}"
      alpha:
        type: "{}"
groups: {{}}
        "#,
            extension_type, extension_type
        ))
        .expect("controller extension config should parse")
    }

    fn resolved_pipeline_with_core_allocation(
        pipeline_group_id: &str,
        pipeline_id: &str,
        core_allocation: CoreAllocation,
    ) -> ResolvedPipelineConfig {
        ResolvedPipelineConfig {
            pipeline_group_id: pipeline_group_id.to_string().into(),
            pipeline_id: pipeline_id.to_string().into(),
            pipeline: minimal_pipeline_config(),
            topic_scope: TopicScope::GLOBAL,
            policies: ResolvedPolicies {
                resources: ResolvedResourcesPolicy {
                    core_allocation,
                    memory_limiter: None,
                },
                ..Default::default()
            },
            codecs: Default::default(),
            role: ResolvedPipelineRole::Regular,
        }
    }

    fn global_topic_handle(
        declared: &DeclaredTopics<()>,
        topic_name: &str,
    ) -> otel_arrow_dfe_engine::topic::TopicHandle<()> {
        declared
            .bindings_by_scope
            .get(&TopicScope::GLOBAL)
            .expect("global topic scope must be declared")
            .get(topic_name)
            .expect("global topic must be declared")
            .handle()
            .clone()
    }

    fn group_topic_handle(
        config: &OtelDataflowSpec,
        declared: &DeclaredTopics<()>,
        group_id: &str,
        topic_name: &str,
    ) -> otel_arrow_dfe_engine::topic::TopicHandle<()> {
        let group_id: PipelineGroupId = group_id.to_owned().into();
        let topic_scope = config
            .resolve_topic_scope(&group_id)
            .expect("pipeline group must resolve");
        declared
            .bindings_by_scope
            .get(&topic_scope)
            .and_then(|bindings| bindings.get(topic_name))
            .expect("group topic must be declared")
            .handle()
            .clone()
    }

    #[test]
    fn select_all_cores_by_default() {
        let core_allocation = CoreAllocation::all_cores();
        let available_core_ids = available_core_ids();
        let expected_core_ids = available_core_ids.clone();
        let result =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap();
        assert_eq!(to_ids(&result), to_ids(&expected_core_ids));
    }

    #[test]
    fn select_limited_by_num_cores() {
        let core_allocation = CoreAllocation::core_count(4);
        let available_core_ids = available_core_ids();
        let result = Controller::<()>::select_cores_for_allocation(
            available_core_ids.clone(),
            &core_allocation,
        )
        .unwrap();
        assert_eq!(result.len(), 4);
        let expected_ids: Vec<usize> = available_core_ids
            .into_iter()
            .take(4)
            .map(|c| c.id)
            .collect();
        assert_eq!(to_ids(&result), expected_ids);
    }

    #[test]
    fn select_core_count_prefers_single_numa_node() {
        let topology = synthetic_topology(&[
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 1),
            (4, 1),
            (5, 1),
            (6, 2),
            (7, 2),
        ]);
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::core_count(3),
            &topology,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![2, 3, 4]);
    }

    #[test]
    fn select_core_count_falls_back_across_nodes_deterministically() {
        let topology = synthetic_topology(&[
            (0, 0),
            (1, 0),
            (2, 1),
            (3, 1),
            (4, 2),
            (5, 2),
            (6, 3),
            (7, 3),
        ]);
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::core_count(5),
            &topology,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn select_core_count_avoids_reserved_cores() {
        let topology = synthetic_topology(&[
            (0, 0),
            (1, 0),
            (2, 0),
            (3, 0),
            (4, 1),
            (5, 1),
            (6, 1),
            (7, 1),
        ]);
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::core_count(3),
            &topology,
            &BTreeSet::from([0, 1]),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![4, 5, 6]);
    }

    #[test]
    fn partial_topology_keeps_unmapped_visible_cores_usable() {
        let topology = NumaTopology::with_visible_cpus(
            BTreeMap::from([(0, 0), (1, 0)]),
            BTreeSet::from([0, 1, 2, 3]),
            TopologyCompleteness::Partial,
        );
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::core_set(vec![CoreRange { start: 2, end: 2 }]),
            &topology,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![2]);
    }

    #[test]
    fn unknown_topology_with_visible_cpus_still_filters_available_cores() {
        let topology = NumaTopology::with_visible_cpus(
            BTreeMap::new(),
            BTreeSet::from([2, 3]),
            TopologyCompleteness::Unknown,
        );
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::all_cores(),
            &topology,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![2, 3]);
    }

    #[test]
    fn known_empty_visible_cpus_do_not_fall_back_to_all_cores() {
        let topology = NumaTopology::with_visible_cpus(
            BTreeMap::new(),
            BTreeSet::new(),
            TopologyCompleteness::Unknown,
        );
        let err = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::core_count(1),
            &topology,
            &BTreeSet::new(),
        )
        .expect_err("known empty visibility should not fall back to all cores");

        match err {
            Error::InvalidCoreAllocation { available, .. } => assert!(available.is_empty()),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_filters_to_topology_visible_cpus() {
        let topology = synthetic_topology(&[(2, 0), (3, 0), (6, 1), (7, 1)]);
        let result = Controller::<()>::select_cores_for_allocation_with_placement(
            available_core_ids(),
            &CoreAllocation::all_cores(),
            &topology,
            &BTreeSet::new(),
        )
        .unwrap();

        assert_eq!(to_ids(&result), vec![2, 3, 6, 7]);
    }

    #[test]
    fn default_controller_extension_registry_loads_linked_factories() {
        let registry = ControllerExtensionRegistry::default();
        let monitor_type = CONTROLLER_MONITOR_EXTENSION_URN.into();
        let test_type = TEST_LINKED_CONTROLLER_EXTENSION_URN.into();

        assert!(registry.get(&monitor_type).is_some());
        assert!(registry.get(&test_type).is_some());
    }

    #[test]
    fn empty_controller_extension_registry_omits_linked_factories() {
        let registry = ControllerExtensionRegistry::empty();
        let monitor_type = CONTROLLER_MONITOR_EXTENSION_URN.into();

        assert!(registry.get(&monitor_type).is_none());
    }

    #[test]
    fn duplicate_controller_extension_registration_uses_latest_factory() {
        const DUPLICATE_CONTROLLER_EXTENSION_URN: &str = "urn:test:extension:duplicate";

        let extension_type = ExtensionUrn::parse(DUPLICATE_CONTROLLER_EXTENSION_URN)
            .expect("test extension URN should parse");
        let mut registry = ControllerExtensionRegistry::empty();
        registry.register(
            extension_type.clone(),
            start_test_linked_controller_extension,
            otel_arrow_dfe_config::validation::no_config,
        );
        registry.register(
            extension_type.clone(),
            start_test_linked_controller_extension,
            accept_any_test_config,
        );

        let factory = registry
            .get(&extension_type)
            .expect("extension factory should be registered");
        (factory.validate_config)(&serde_json::json!({ "accepted_by_latest": true }))
            .expect("duplicate registration should keep the latest factory");
    }

    #[test]
    fn controller_extensions_start_in_extension_id_order() {
        const ORDERED_CONTROLLER_EXTENSION_URN: &str = "urn:test:extension:ordered";

        let observed_order = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed_order_for_factory = Arc::clone(&observed_order);
        let mut registry = ControllerExtensionRegistry::empty();
        registry.register(
            ORDERED_CONTROLLER_EXTENSION_URN.into(),
            move |context| {
                observed_order_for_factory
                    .lock()
                    .expect("observed order mutex should not be poisoned")
                    .push(context.extension_id.to_string());
                Ok(Box::new(|_cancellation_token| Box::pin(async { Ok(()) })))
            },
            otel_arrow_dfe_config::validation::no_config,
        );

        let controller = Controller::new(test_pipeline_factory());
        controller
            .run_till_shutdown_with_options(
                controller_extensions_engine_config(ORDERED_CONTROLLER_EXTENSION_URN),
                ControllerRunOptions {
                    extensions: registry,
                    ..Default::default()
                },
            )
            .expect("controller should run ordered test extensions");

        assert_eq!(
            *observed_order
                .lock()
                .expect("observed order mutex should not be poisoned"),
            vec!["alpha".to_owned(), "beta".to_owned()]
        );
    }

    /// Scenario: an embedder deserializes a config directly and starts the controller.
    /// Guarantees: controller execution still rejects rate limiting without a memory pressure source.
    #[test]
    fn controller_run_validates_rate_limit_requires_memory_source() {
        let config: OtelDataflowSpec = serde_json::from_value(serde_json::json!({
            "version": otel_arrow_dfe_config::engine::ENGINE_CONFIG_VERSION_V1,
            "policies": {
                "resources": {
                    "rate_limiters": {
                        "ingress": {
                            "mode": "enforce",
                            "aggregation": "receiver_instance",
                            "unit": "request_bytes",
                            "pressure": "soft",
                            "token_bucket": {
                                "allow": 1000,
                                "interval": "1s",
                                "burst": 1000
                            }
                        }
                    }
                }
            },
            "groups": {}
        }))
        .expect("directly deserialized config should parse");

        let err = Controller::new(test_pipeline_factory())
            .run_till_shutdown(config)
            .expect_err("controller run should reject invalid semantic config");

        assert!(
            err.to_string()
                .contains("rate limiter policies require policies.resources.memory_limiter"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn validate_controller_extensions_accepts_valid_monitor_config() {
        startup::validate_controller_extensions(
            &controller_monitor_engine_config(
                r#"        config:
          interval: "10ms"
          log_snapshots: false"#,
            ),
            &ControllerRunOptions::default().extensions,
        )
        .expect("valid controller monitor config should pass static validation");
    }

    #[test]
    fn validate_controller_extensions_rejects_unknown_extension_type() {
        let err = startup::validate_controller_extensions(
            &controller_monitor_engine_config(""),
            &ControllerExtensionRegistry::empty(),
        )
        .expect_err("unknown controller extension should fail static validation");
        let message = err.to_string();
        assert!(message.contains("Unknown controller extension"));
        assert!(message.contains("controller_monitor"));
    }

    #[test]
    fn validate_controller_extensions_rejects_invalid_monitor_config() {
        let err = startup::validate_controller_extensions(
            &controller_monitor_engine_config(
                r#"        config:
          interval: "0s""#,
            ),
            &ControllerRunOptions::default().extensions,
        )
        .expect_err("invalid controller monitor config should fail static validation");
        let message = err.to_string();
        assert!(message.contains("Invalid config for controller extension"));
        assert!(message.contains("greater than zero"));
    }

    #[test]
    fn built_in_controller_monitor_runs_with_default_registry() {
        let controller = Controller::new(test_pipeline_factory());
        controller
            .run_till_shutdown_with_options(
                controller_monitor_engine_config(
                    r#"        config:
          interval: "10ms"
          log_snapshots: false"#,
                ),
                ControllerRunOptions::default(),
            )
            .expect("controller should run built-in monitor extension");
    }

    #[test]
    fn configured_controller_monitor_requires_registered_factory() {
        let controller = Controller::new(test_pipeline_factory());
        let err = controller
            .run_till_shutdown_with_options(
                controller_monitor_engine_config(""),
                ControllerRunOptions {
                    extensions: ControllerExtensionRegistry::empty(),
                    ..Default::default()
                },
            )
            .expect_err("missing controller extension factory should fail startup");

        match err {
            Error::ControllerExtensionNotRegistered {
                extension_id,
                extension_type,
            } => {
                assert_eq!(extension_id, "controller_monitor");
                assert_eq!(extension_type, CONTROLLER_MONITOR_EXTENSION_URN);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn controller_monitor_rejects_invalid_config_at_startup() {
        let controller = Controller::new(test_pipeline_factory());
        let err = controller
            .run_till_shutdown_with_options(
                controller_monitor_engine_config(
                    r#"        config:
          interval: "0s""#,
                ),
                ControllerRunOptions::default(),
            )
            .expect_err("invalid controller monitor config should fail startup");

        match err {
            Error::ControllerExtensionStartError {
                extension_id,
                source,
            } => {
                assert_eq!(extension_id, "controller_monitor");
                assert!(
                    source.to_string().contains("greater than zero"),
                    "unexpected error: {source}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn controller_extension_start_error_prevents_bootstrap_pipeline_registration() {
        const START_FAILING_CONTROLLER_EXTENSION_URN: &str = "urn:test:extension:start_failing";

        let controller = Controller::new(test_pipeline_factory());
        let observed_pipeline_count = Arc::new(std::sync::Mutex::new(None));
        let observed_pipeline_count_for_factory = Arc::clone(&observed_pipeline_count);
        let mut registry = ControllerExtensionRegistry::empty();
        registry.register(
            START_FAILING_CONTROLLER_EXTENSION_URN.into(),
            move |context| {
                let snapshot = context.observed_state.snapshot();
                *observed_pipeline_count_for_factory
                    .lock()
                    .expect("observed pipeline count mutex should not be poisoned") =
                    Some(snapshot.len());
                Err::<ControllerExtensionTaskFactory, ControllerExtensionError>(Box::new(
                    std::io::Error::other("simulated controller extension start failure"),
                ))
            },
            otel_arrow_dfe_config::validation::no_config,
        );

        let err = controller
            .run_till_shutdown_with_options(
                controller_extension_engine_config_with_pipeline(
                    START_FAILING_CONTROLLER_EXTENSION_URN,
                ),
                ControllerRunOptions {
                    extensions: registry,
                    ..Default::default()
                },
            )
            .expect_err("invalid controller extension config should fail startup");

        match err {
            Error::ControllerExtensionStartError {
                extension_id,
                source,
            } => {
                assert_eq!(extension_id, "test_extension");
                assert!(
                    source
                        .to_string()
                        .contains("simulated controller extension start failure"),
                    "unexpected error: {source}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }

        assert_eq!(
            *observed_pipeline_count
                .lock()
                .expect("observed pipeline count mutex should not be poisoned"),
            Some(0),
            "extension startup errors should happen before bootstrap pipelines are registered"
        );
    }

    /// Scenario: a controller extension fails while `run_forever_with_options` is parked with OS
    /// signal handling enabled.
    /// Guarantees: controller execution returns the extension error and releases the signal
    /// listener's control-plane reference before returning to the embedding host.
    #[test]
    fn controller_extension_runtime_error_stops_parked_controller() {
        const FAILING_CONTROLLER_EXTENSION_URN: &str = "urn:test:extension:failing";

        let engine_config = OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
engine:
  http_admin:
    bind_address: "127.0.0.1:0"
  controller:
    extensions:
      failing:
        type: "{}"
groups: {{}}
        "#,
            FAILING_CONTROLLER_EXTENSION_URN
        ))
        .expect("failing controller extension config should parse");

        let retained_control_plane = Arc::new(std::sync::Mutex::new(None));
        let retained_control_plane_for_factory = Arc::clone(&retained_control_plane);
        let mut registry = ControllerExtensionRegistry::empty();
        registry.register(
            FAILING_CONTROLLER_EXTENSION_URN.into(),
            move |context| {
                *retained_control_plane_for_factory
                    .lock()
                    .expect("retained control-plane mutex should not be poisoned") =
                    Some(Arc::downgrade(&context.control_plane));
                Ok(Box::new(|_cancellation_token| {
                    Box::pin(async {
                        Err::<(), ControllerExtensionError>(Box::new(std::io::Error::other(
                            "simulated controller extension failure",
                        )))
                    })
                }))
            },
            otel_arrow_dfe_config::validation::no_config,
        );

        let (result_tx, result_rx) = std_mpsc::channel();
        let controller_thread = thread::spawn(move || {
            let controller = Controller::new(test_pipeline_factory());
            let result = controller
                .run_forever_with_options(
                    engine_config,
                    ControllerRunOptions {
                        extensions: registry,
                        // Enabling OS signal handling is what makes this test cover
                        // the listener lifecycle: with the default of `false` no
                        // listener is spawned and the control-plane assertion below
                        // would pass vacuously. Note that tokio's signal registration
                        // is process-wide and permanent, so this test binary stops
                        // honoring SIGTERM/SIGINT for the remainder of the run.
                        handle_os_signals: true,
                        ..Default::default()
                    },
                )
                .map_err(|err| err.to_string());
            result_tx
                .send(result)
                .expect("test receiver should remain open");
        });

        let err = result_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("controller extension runtime error should release the controller")
            .expect_err("controller should fail when a controller extension fails at runtime");
        controller_thread
            .join()
            .expect("controller thread should not panic");

        assert!(err.contains("Controller extension `failing` failed"));
        assert!(err.contains("simulated controller extension failure"));
        assert!(
            retained_control_plane
                .lock()
                .expect("retained control-plane mutex should not be poisoned")
                .as_ref()
                .expect("controller extension should observe the control plane")
                .upgrade()
                .is_none(),
            "controller teardown should release the signal listener's control plane"
        );
    }

    #[test]
    fn select_with_valid_single_core_range() {
        let available_core_ids = available_core_ids();
        let first_id = available_core_ids[0].id;
        let core_allocation = CoreAllocation::core_set(vec![CoreRange {
            start: first_id,
            end: first_id,
        }]);
        let result =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap();
        assert_eq!(to_ids(&result), vec![first_id]);
    }

    #[test]
    fn select_with_valid_multi_core_range() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 2, end: 5 },
            CoreRange { start: 6, end: 6 },
        ]);
        let available_core_ids = available_core_ids();
        let result =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap();
        assert_eq!(to_ids(&result), vec![2, 3, 4, 5, 6]);
    }

    #[test]
    fn select_with_partially_visible_core_set_errors() {
        let core_allocation = CoreAllocation::core_set(vec![CoreRange { start: 0, end: 3 }]);
        let available_core_ids = vec![CoreId { id: 2 }, CoreId { id: 3 }];
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();

        match err {
            Error::InvalidCoreAllocation {
                message, available, ..
            } => {
                assert!(
                    message.contains("not visible to this process"),
                    "unexpected message: {message}"
                );
                assert_eq!(available, vec![2, 3]);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_inverted_range_errors() {
        let core_allocation = CoreAllocation::core_set(vec![CoreRange { start: 2, end: 1 }]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, .. } => {
                assert_eq!(alloc, core_allocation);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_out_of_bounds_range_errors() {
        let start = 100;
        let end = 110;
        let core_allocation = CoreAllocation::core_set(vec![CoreRange { start, end }]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, .. } => {
                assert_eq!(alloc, core_allocation);
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_zero_count_uses_all_cores() {
        let core_allocation = CoreAllocation::core_count(0);
        let available_core_ids = available_core_ids();
        let expected_core_ids = available_core_ids.clone();
        let result =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap();
        assert_eq!(to_ids(&result), to_ids(&expected_core_ids));
    }

    #[test]
    fn select_with_overlapping_ranges_errors() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 2, end: 5 },
            CoreRange { start: 4, end: 7 },
        ]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, message, .. } => {
                assert_eq!(alloc, core_allocation);
                assert!(
                    message.contains("overlap"),
                    "Expected overlap error message, got: {}",
                    message
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_fully_overlapping_ranges_errors() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 2, end: 6 },
            CoreRange { start: 3, end: 5 },
        ]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, message, .. } => {
                assert_eq!(alloc, core_allocation);
                assert!(
                    message.contains("overlap"),
                    "Expected overlap error message, got: {}",
                    message
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_identical_ranges_errors() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 3, end: 5 },
            CoreRange { start: 3, end: 5 },
        ]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, message, .. } => {
                assert_eq!(alloc, core_allocation);
                assert!(
                    message.contains("overlap"),
                    "Expected overlap error message, got: {}",
                    message
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn select_with_adjacent_ranges_succeeds() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 2, end: 3 },
            CoreRange { start: 4, end: 5 },
        ]);
        let available_core_ids = available_core_ids();
        let result =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap();
        assert_eq!(to_ids(&result), vec![2, 3, 4, 5]);
    }

    #[test]
    fn select_with_multiple_overlapping_ranges_errors() {
        let core_allocation = CoreAllocation::core_set(vec![
            CoreRange { start: 1, end: 3 },
            CoreRange { start: 2, end: 4 },
            CoreRange { start: 5, end: 6 },
        ]);
        let available_core_ids = available_core_ids();
        let err =
            Controller::<()>::select_cores_for_allocation(available_core_ids, &core_allocation)
                .unwrap_err();
        match err {
            Error::InvalidCoreAllocation { alloc, message, .. } => {
                assert_eq!(alloc, core_allocation);
                assert!(
                    message.contains("overlap"),
                    "Expected overlap error message, got: {}",
                    message
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn preflight_fails_fast_when_later_pipeline_allocation_is_invalid() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation("g1", "p1", CoreAllocation::core_count(2)),
            resolved_pipeline_with_core_allocation(
                "g1",
                "p2",
                CoreAllocation::core_set(vec![CoreRange {
                    start: 999,
                    end: 999,
                }]),
            ),
        ];

        let err = Controller::<()>::preflight_pipeline_core_allocations(
            &pipelines,
            &available_core_ids(),
        )
        .expect_err("preflight should fail");
        match err {
            Error::InvalidCoreAllocation { .. } => {}
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn preflight_succeeds_and_allows_cross_pipeline_core_overlap() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation(
                "g1",
                "p1",
                CoreAllocation::core_set(vec![CoreRange { start: 1, end: 2 }]),
            ),
            resolved_pipeline_with_core_allocation(
                "g1",
                "p2",
                CoreAllocation::core_set(vec![CoreRange { start: 2, end: 3 }]),
            ),
        ];

        let assignments = Controller::<()>::preflight_pipeline_core_allocations(
            &pipelines,
            &available_core_ids(),
        )
        .expect("preflight should succeed");

        assert_eq!(assignments.len(), 2);
        assert_eq!(to_ids(&assignments[0]), vec![1, 2]);
        assert_eq!(to_ids(&assignments[1]), vec![2, 3]);
    }

    #[test]
    fn preflight_reserves_core_count_across_pipelines() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation("g1", "p1", CoreAllocation::core_count(5)),
            resolved_pipeline_with_core_allocation("g1", "p2", CoreAllocation::core_count(5)),
        ];

        let err = Controller::<()>::preflight_pipeline_placement(
            &pipelines,
            &available_core_ids(),
            &NumaTopology::unknown(),
        )
        .expect_err("core_count allocations should not oversubscribe implicit cores");

        match err {
            Error::InvalidCoreAllocation { message, .. } => {
                assert!(
                    message.contains(
                        "Requested 5 cores but placement strategy could not produce a valid unreserved core set"
                    ),
                    "unexpected message: {message}"
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn preflight_reserves_explicit_core_set_before_later_core_count() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation(
                "g1",
                "p1",
                CoreAllocation::core_set(vec![CoreRange { start: 0, end: 3 }]),
            ),
            resolved_pipeline_with_core_allocation("g1", "p2", CoreAllocation::core_count(2)),
        ];

        let placement = Controller::<()>::preflight_pipeline_placement(
            &pipelines,
            &available_core_ids(),
            &NumaTopology::unknown(),
        )
        .expect("preflight should succeed");

        assert_eq!(
            to_ids(
                &placement.pipelines[0]
                    .cores
                    .iter()
                    .map(|core| core.core_id)
                    .collect::<Vec<_>>()
            ),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            to_ids(
                &placement.pipelines[1]
                    .cores
                    .iter()
                    .map(|core| core.core_id)
                    .collect::<Vec<_>>()
            ),
            vec![4, 5]
        );
    }

    #[test]
    fn preflight_core_count_all_uses_only_unreserved_cores() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation(
                "g1",
                "p1",
                CoreAllocation::core_set(vec![CoreRange { start: 0, end: 3 }]),
            ),
            resolved_pipeline_with_core_allocation("g1", "p2", CoreAllocation::core_count(0)),
        ];

        let placement = Controller::<()>::preflight_pipeline_placement(
            &pipelines,
            &available_core_ids(),
            &NumaTopology::unknown(),
        )
        .expect("preflight should succeed");

        assert_eq!(
            to_ids(
                &placement.pipelines[1]
                    .cores
                    .iter()
                    .map(|core| core.core_id)
                    .collect::<Vec<_>>()
            ),
            vec![4, 5, 6, 7]
        );
    }

    #[test]
    fn preflight_core_count_all_errors_when_no_unreserved_cores_remain() {
        let pipelines = vec![
            resolved_pipeline_with_core_allocation(
                "g1",
                "p1",
                CoreAllocation::core_set(vec![CoreRange { start: 0, end: 7 }]),
            ),
            resolved_pipeline_with_core_allocation("g1", "p2", CoreAllocation::core_count(0)),
        ];

        let err = Controller::<()>::preflight_pipeline_placement(
            &pipelines,
            &available_core_ids(),
            &NumaTopology::unknown(),
        )
        .expect_err("preflight should reject empty effective core_count placement");

        match err {
            Error::InvalidCoreAllocation {
                message, available, ..
            } => {
                assert!(
                    message.contains("no unreserved cores are available"),
                    "unexpected message: {message}"
                );
                assert_eq!(
                    available,
                    available_core_ids()
                        .iter()
                        .map(|core| core.id)
                        .collect::<Vec<_>>()
                );
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn declare_topics_accepts_default_and_explicit_in_memory_backend() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  global_default: {}
  global_mem:
    backend: in_memory
groups:
  g1:
    topics:
      local_default: {}
      local_mem:
        backend: in_memory
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");

        assert_eq!(
            declared
                .bindings_by_scope
                .get(&TopicScope::GLOBAL)
                .expect("global topic scope should exist")
                .len(),
            2
        );
        assert_eq!(declared.bindings_by_scope.len(), 2);
        let group_id: PipelineGroupId = "g1".into();
        let group_scope = config
            .resolve_topic_scope(&group_id)
            .expect("g1 topic scope should resolve");
        assert_eq!(
            declared
                .bindings_by_scope
                .get(&group_scope)
                .expect("g1 topic bindings should exist")
                .len(),
            2
        );
    }

    #[test]
    fn declare_topics_rejects_unimplemented_backend_kind() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  global_quiver:
    backend: quiver
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        match Controller::<()>::declare_topics(&config) {
            Err(Error::UnsupportedTopicBackend { topic, backend }) => {
                assert_eq!(topic.as_ref(), "global::global_quiver");
                assert_eq!(backend, TopicBackendKind::Quiver);
            }
            Ok(_) => panic!("quiver backend should be rejected"),
            Err(other) => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn validate_topic_runtime_support_rejects_unsupported_mode_for_backend_capabilities() {
        let topic = TopicName::parse("test_topic").expect("topic name should parse");
        let capabilities = TopicBackendCapabilities {
            supports_balanced_only: true,
            supports_broadcast_only: false,
            supports_mixed: false,
            supports_broadcast_on_lag_drop_oldest: true,
            supports_broadcast_on_lag_disconnect: false,
            supports_ack_propagation_disabled: true,
            supports_ack_propagation_auto: true,
        };

        let err = Controller::<()>::validate_topic_runtime_support_with_capabilities(
            &topic,
            TopicBackendKind::InMemory,
            &TopicSpec::default().policies,
            InferredTopicMode::BroadcastOnly,
            capabilities,
        )
        .expect_err("broadcast_only should be rejected");

        match err {
            Error::UnsupportedTopicMode {
                topic,
                backend,
                mode,
            } => {
                assert_eq!(topic.as_ref(), "test_topic");
                assert_eq!(backend, TopicBackendKind::InMemory);
                assert_eq!(mode, "broadcast_only");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn validate_topic_runtime_support_rejects_unsupported_broadcast_lag_policy() {
        let topic = TopicName::parse("test_topic").expect("topic name should parse");
        let capabilities = TopicBackendCapabilities {
            supports_balanced_only: true,
            supports_broadcast_only: true,
            supports_mixed: true,
            supports_broadcast_on_lag_drop_oldest: true,
            supports_broadcast_on_lag_disconnect: false,
            supports_ack_propagation_disabled: true,
            supports_ack_propagation_auto: true,
        };
        let mut spec = TopicSpec::default();
        spec.policies.broadcast.on_lag = TopicBroadcastOnLagPolicy::Disconnect;

        let err = Controller::<()>::validate_topic_runtime_support_with_capabilities(
            &topic,
            TopicBackendKind::InMemory,
            &spec.policies,
            InferredTopicMode::BroadcastOnly,
            capabilities,
        )
        .expect_err("disconnect lag policy should be rejected");

        match err {
            Error::UnsupportedTopicPolicy {
                topic,
                backend,
                policy,
                value,
            } => {
                assert_eq!(topic.as_ref(), "test_topic");
                assert_eq!(backend, TopicBackendKind::InMemory);
                assert_eq!(policy, "broadcast.on_lag");
                assert_eq!(value, "disconnect");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn validate_topic_runtime_support_rejects_unsupported_ack_propagation_policy() {
        let topic = TopicName::parse("test_topic").expect("topic name should parse");
        let capabilities = TopicBackendCapabilities {
            supports_balanced_only: true,
            supports_broadcast_only: true,
            supports_mixed: true,
            supports_broadcast_on_lag_drop_oldest: true,
            supports_broadcast_on_lag_disconnect: true,
            supports_ack_propagation_disabled: true,
            supports_ack_propagation_auto: false,
        };
        let mut spec = TopicSpec::default();
        spec.policies.ack_propagation.mode = TopicAckPropagationMode::Auto;

        let err = Controller::<()>::validate_topic_runtime_support_with_capabilities(
            &topic,
            TopicBackendKind::InMemory,
            &spec.policies,
            InferredTopicMode::BalancedOnly,
            capabilities,
        )
        .expect_err("ack auto should be rejected");

        match err {
            Error::UnsupportedTopicPolicy {
                topic,
                backend,
                policy,
                value,
            } => {
                assert_eq!(topic.as_ref(), "test_topic");
                assert_eq!(backend, TopicBackendKind::InMemory);
                assert_eq!(policy, "ack_propagation");
                assert_eq!(value, "auto");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn declare_topics_rejects_same_pipeline_topic_wiring_cycle() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  loop: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          loop_receiver:
            type: "urn:otel:receiver:topic"
            config:
              topic: loop
          loop_exporter:
            type: "urn:otel:exporter:topic"
            config:
              topic: loop
        connections:
          - from: loop_receiver
            to: loop_exporter
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let err = Controller::<()>::declare_topics(&config)
            .err()
            .expect("same-pipeline topic feedback loop should be rejected");
        match err {
            Error::TopicWiringCycleDetected { cycle } => {
                assert!(cycle.len() >= 4, "unexpected cycle path: {cycle:?}");
                assert_eq!(cycle.first(), cycle.last());
                assert!(cycle.contains(&"topic:global::loop".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p1/loop_receiver".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p1/loop_exporter".to_owned()));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn declare_topics_rejects_cross_pipeline_topic_wiring_cycle() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  topic_a: {}
  topic_b: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          from_topic_a:
            type: "urn:otel:receiver:topic"
            config:
              topic: topic_a
          to_topic_b:
            type: "urn:otel:exporter:topic"
            config:
              topic: topic_b
        connections:
          - from: from_topic_a
            to: to_topic_b
      p2:
        nodes:
          from_topic_b:
            type: "urn:otel:receiver:topic"
            config:
              topic: topic_b
          to_topic_a:
            type: "urn:otel:exporter:topic"
            config:
              topic: topic_a
        connections:
          - from: from_topic_b
            to: to_topic_a
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let err = Controller::<()>::declare_topics(&config)
            .err()
            .expect("cross-pipeline topic cycle should be rejected");
        match err {
            Error::TopicWiringCycleDetected { cycle } => {
                assert!(cycle.len() >= 6, "unexpected cycle path: {cycle:?}");
                assert_eq!(cycle.first(), cycle.last());
                assert!(cycle.contains(&"topic:global::topic_a".to_owned()));
                assert!(cycle.contains(&"topic:global::topic_b".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p1/from_topic_a".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p1/to_topic_b".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p2/from_topic_b".to_owned()));
                assert!(cycle.contains(&"pipeline:g1/p2/to_topic_a".to_owned()));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn declare_topics_infers_balanced_only_for_single_consumer_group() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  balanced_topic: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: balanced_topic
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "balanced_topic");

        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced {
                        group: "workers".into(),
                    },
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(matches!(
            topic.subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            ),
            Err(otel_arrow_dfe_engine::error::Error::SubscribeBroadcastNotSupported)
        ));
    }

    #[test]
    fn declare_topics_infers_broadcast_only_when_only_broadcast_receivers_exist() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  broadcast_topic: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: broadcast_topic
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "broadcast_topic");

        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(matches!(
            topic.subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced { group: "g1".into() },
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            ),
            Err(otel_arrow_dfe_engine::error::Error::SubscribeBalancedNotSupported)
        ));
    }

    /// Scenario: YAML config enables all-subscriber Ack consensus on a broadcast-only topic.
    /// Guarantees: controller mapping preserves `ack_mode: all` and waits for every subscriber.
    #[tokio::test]
    async fn declare_topics_maps_all_ack_mode_to_broadcast_consensus() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  broadcast_topic:
    policies:
      broadcast:
        on_lag: disconnect
        ack_mode: all
      ack_propagation:
        mode: auto
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: broadcast_topic
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
      p2:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: broadcast_topic
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "broadcast_topic");
        let mut sub1 = topic
            .subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            )
            .expect("first broadcast subscriber should be created");
        let mut sub2 = topic
            .subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            )
            .expect("second broadcast subscriber should be created");
        let receipt = topic
            .tracked_publisher()
            .publish(Arc::new(()))
            .await
            .expect("tracked publish should succeed");
        let message_id = match sub1.recv().await.expect("first delivery should arrive") {
            otel_arrow_dfe_engine::topic::RecvItem::Message(envelope) => envelope.id,
            otel_arrow_dfe_engine::topic::RecvItem::Lagged { missed } => {
                panic!("first subscriber unexpectedly lagged by {missed} messages")
            }
        };
        let second_message_id = match sub2.recv().await.expect("second delivery should arrive") {
            otel_arrow_dfe_engine::topic::RecvItem::Message(envelope) => envelope.id,
            otel_arrow_dfe_engine::topic::RecvItem::Lagged { missed } => {
                panic!("second subscriber unexpectedly lagged by {missed} messages")
            }
        };
        assert_eq!(second_message_id, message_id);

        let mut outcome = Box::pin(receipt.wait_for_outcome());
        sub1.ack(message_id).expect("first Ack should succeed");
        assert!(
            tokio::time::timeout(Duration::from_millis(10), outcome.as_mut())
                .await
                .is_err(),
            "upstream resolved before all configured subscribers Acked"
        );
        sub2.ack(message_id).expect("second Ack should succeed");
        assert_eq!(
            outcome.await,
            otel_arrow_dfe_engine::topic::TrackedPublishOutcome::Ack
        );
    }

    /// Scenario: `ack_mode: all` is configured for a topic inferred as balanced-only.
    /// Guarantees: startup rejects the configuration before creating the topic.
    #[test]
    fn declare_topics_rejects_all_ack_mode_for_balanced_only_topic() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  balanced_topic:
    policies:
      broadcast:
        on_lag: disconnect
        ack_mode: all
      ack_propagation:
        mode: auto
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: balanced_topic
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let err = match Controller::<()>::declare_topics(&config) {
            Ok(_) => panic!("balanced-only all Ack mode should be rejected"),
            Err(err) => err,
        };

        match err {
            Error::InvalidTopicPolicyForMode {
                topic,
                policy,
                value,
                required_mode,
                selected_mode,
            } => {
                assert_eq!(topic.as_str(), "global::balanced_topic");
                assert_eq!(policy, "broadcast.ack_mode");
                assert_eq!(value, "all");
                assert_eq!(required_mode, "broadcast_only");
                assert_eq!(selected_mode, "balanced_only");
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    /// Scenario: `ack_mode: all` is configured while implementation selection forces mixed mode.
    /// Guarantees: startup rejects all-subscriber consensus when balanced delivery is also active.
    #[test]
    fn declare_topics_rejects_all_ack_mode_for_mixed_topic() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  topics:
    impl_selection: force_mixed
topics:
  broadcast_topic:
    policies:
      broadcast:
        on_lag: disconnect
        ack_mode: all
      ack_propagation:
        mode: auto
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: broadcast_topic
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let err = match Controller::<()>::declare_topics(&config) {
            Ok(_) => panic!("mixed all Ack mode should be rejected"),
            Err(err) => err,
        };

        assert!(matches!(
            err,
            Error::InvalidTopicPolicyForMode {
                policy: "broadcast.ack_mode",
                required_mode: "broadcast_only",
                ..
            }
        ));
    }

    #[test]
    fn declare_topics_keeps_mixed_for_multiple_balanced_groups() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  mixed_topic: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: mixed_topic
              subscription:
                mode: balanced
                group: g1
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
      p2:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: mixed_topic
              subscription:
                mode: balanced
                group: g2
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "mixed_topic");

        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced { group: "g3".into() },
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
    }

    #[test]
    fn declare_topics_defaults_to_mixed_when_topic_has_no_receivers() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  idle_topic: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "idle_topic");

        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced { group: "g1".into() },
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
    }

    #[test]
    fn declare_topics_inference_respects_group_local_topic_shadowing() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  shared: {}
groups:
  g1:
    topics:
      shared: {}
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: shared
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let global_topic = global_topic_handle(&declared, "shared");
        let group_topic = group_topic_handle(&config, &declared, "g1", "shared");

        assert!(
            global_topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(matches!(
            group_topic.subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            ),
            Err(otel_arrow_dfe_engine::error::Error::SubscribeBroadcastNotSupported)
        ));
    }

    #[test]
    fn declare_topics_engine_default_force_mixed_disables_optimization() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  topics:
    impl_selection: force_mixed
topics:
  balanced_topic: {}
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: balanced_topic
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "balanced_topic");

        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced {
                        group: "workers".into(),
                    },
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
    }

    #[test]
    fn declare_topics_topic_override_auto_wins_over_engine_force_mixed() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  topics:
    impl_selection: force_mixed
topics:
  balanced_topic:
    impl_selection: auto
groups:
  g1:
    pipelines:
      p1:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: balanced_topic
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "balanced_topic");

        assert!(matches!(
            topic.subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            ),
            Err(otel_arrow_dfe_engine::error::Error::SubscribeBroadcastNotSupported)
        ));
        assert!(
            topic
                .subscribe(
                    otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced {
                        group: "workers".into(),
                    },
                    otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
                )
                .is_ok()
        );
    }

    #[test]
    fn build_pipeline_topic_set_wires_topic_queue_on_full_policy() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  global_drop:
    policies:
      balanced:
        queue_capacity: 8
        on_full: drop_newest
      broadcast:
        queue_capacity: 8
        on_lag: disconnect
      ack_propagation:
        mode: auto
        max_in_flight: 21
        timeout: 45s
groups:
  g1:
    topics:
      local_block:
        policies:
          balanced:
            queue_capacity: 8
            on_full: block
          broadcast:
            queue_capacity: 8
            on_lag: drop_oldest
          ack_propagation:
            mode: disabled
            max_in_flight: 22
            timeout: 46s
      # Same local alias as global to verify group-local override path.
      global_drop:
        policies:
          balanced:
            queue_capacity: 8
            on_full: block
          broadcast:
            queue_capacity: 8
            on_lag: drop_oldest
          ack_propagation:
            mode: disabled
            max_in_flight: 23
            timeout: 47s
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let group_id: PipelineGroupId = "g1".into();
        let pipeline_id: PipelineId = "p1".into();
        let topic_scope = config
            .resolve_topic_scope(&group_id)
            .expect("g1 topic scope should resolve");
        let set = Controller::<()>::build_pipeline_topic_set(
            &declared,
            &topic_scope,
            &group_id,
            &pipeline_id,
            0,
        )
        .expect("topic set should build");

        let local_block = set
            .get_required(TopicName::from("local_block"))
            .expect("local_block topic must exist");
        assert_eq!(
            local_block.default_queue_on_full(),
            otel_arrow_dfe_config::topic::TopicQueueOnFullPolicy::Block
        );
        assert_eq!(
            local_block.default_ack_propagation_mode(),
            otel_arrow_dfe_config::topic::TopicAckPropagationMode::Disabled
        );
        assert_eq!(
            local_block.broadcast_on_lag_policy(),
            otel_arrow_dfe_config::topic::TopicBroadcastOnLagPolicy::DropOldest
        );
        assert_eq!(
            local_block.default_publish_outcome_config().max_in_flight,
            22
        );
        assert_eq!(
            local_block.default_publish_outcome_config().timeout,
            Duration::from_secs(46)
        );

        // group-local declaration must override global policy for same local name
        let overridden = set
            .get_required(TopicName::from("global_drop"))
            .expect("overridden topic must exist");
        assert_eq!(
            overridden.default_queue_on_full(),
            otel_arrow_dfe_config::topic::TopicQueueOnFullPolicy::Block
        );
        assert_eq!(
            overridden.default_ack_propagation_mode(),
            otel_arrow_dfe_config::topic::TopicAckPropagationMode::Disabled
        );
        assert_eq!(
            overridden.broadcast_on_lag_policy(),
            otel_arrow_dfe_config::topic::TopicBroadcastOnLagPolicy::DropOldest
        );
        assert_eq!(
            overridden.default_publish_outcome_config().max_in_flight,
            23
        );
        assert_eq!(
            overridden.default_publish_outcome_config().timeout,
            Duration::from_secs(47)
        );
    }

    /// Scenario: a startup group shadows a global topic, then is deleted and recreated without
    /// local topic declarations while the startup topic runtimes remain cached.
    /// Guarantees: pipelines resolved from the recreated group use the global binding rather than
    /// the stale startup group binding.
    #[test]
    fn recreated_empty_group_uses_global_topic_scope() {
        let yaml = r#"
version: otel_dataflow/v1
topics:
  shared: {}
groups:
  g1:
    topics:
      shared: {}
    pipelines:
      p1:
        nodes:
          receiver:
            type: "urn:test:receiver:example"
            config: null
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#;

        let startup_config =
            OtelDataflowSpec::from_yaml(yaml).expect("startup config should parse");
        let declared =
            Controller::<()>::declare_topics(&startup_config).expect("topics should declare");
        let group_id: PipelineGroupId = "g1".into();
        let pipeline_id: PipelineId = "p1".into();
        let startup_group_topic = group_topic_handle(&startup_config, &declared, "g1", "shared");

        let mut recreated_config = startup_config.clone();
        recreated_config
            .groups
            .get_mut(&group_id)
            .expect("g1 should exist")
            .topics
            .clear();
        let resolved = recreated_config
            .resolve()
            .pipelines
            .into_iter()
            .find(|pipeline| {
                pipeline.pipeline_group_id == group_id && pipeline.pipeline_id == pipeline_id
            })
            .expect("p1 should resolve");
        assert_eq!(resolved.topic_scope, TopicScope::GLOBAL);

        let set = Controller::<()>::build_pipeline_topic_set(
            &declared,
            &resolved.topic_scope,
            &group_id,
            &pipeline_id,
            0,
        )
        .expect("topic set should build");
        let selected = set
            .get_required(TopicName::from("shared"))
            .expect("shared topic should resolve");
        let global_topic = global_topic_handle(&declared, "shared");

        assert_eq!(selected.name(), global_topic.name());
        assert_ne!(selected.name(), startup_group_topic.name());
    }

    #[tokio::test]
    async fn declare_topics_preserves_separate_balanced_and_broadcast_capacities() {
        let yaml = r#"
version: otel_dataflow/v1
engine:
  topics:
    impl_selection: force_mixed
topics:
  mixed_topic:
    policies:
      balanced:
        queue_capacity: 1
      broadcast:
        queue_capacity: 3
        on_lag: disconnect
groups:
  g1:
    pipelines:
      balanced_consumer:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: mixed_topic
              subscription:
                mode: balanced
                group: workers
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
      broadcast_consumer:
        nodes:
          recv:
            type: "urn:otel:receiver:topic"
            config:
              topic: mixed_topic
              subscription:
                mode: broadcast
          sink:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: recv
            to: sink
"#;

        let config = OtelDataflowSpec::from_yaml(yaml).expect("test config should parse");
        let declared = Controller::<()>::declare_topics(&config).expect("topics should declare");
        let topic = global_topic_handle(&declared, "mixed_topic");

        let mut balanced = topic
            .subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Balanced {
                    group: "workers".into(),
                },
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            )
            .expect("balanced subscription should succeed");
        let mut broadcast = topic
            .subscribe(
                otel_arrow_dfe_engine::topic::SubscriptionMode::Broadcast,
                otel_arrow_dfe_engine::topic::SubscriberOptions::default(),
            )
            .expect("broadcast subscription should succeed");

        assert_eq!(
            topic
                .try_publish(Arc::new(()))
                .expect("publish should succeed"),
            otel_arrow_dfe_engine::topic::PublishOutcome::Published
        );
        assert_eq!(
            topic
                .try_publish(Arc::new(()))
                .expect("publish should report backpressure once balanced is full"),
            otel_arrow_dfe_engine::topic::PublishOutcome::DroppedOnFull
        );
        assert_eq!(
            topic
                .try_publish(Arc::new(()))
                .expect("publish should keep reporting backpressure while balanced is full"),
            otel_arrow_dfe_engine::topic::PublishOutcome::DroppedOnFull
        );
        assert_eq!(
            topic.broadcast_on_lag_policy(),
            otel_arrow_dfe_config::topic::TopicBroadcastOnLagPolicy::Disconnect
        );
        topic.close();

        let mut balanced_messages = 0usize;
        while let Ok(item) = balanced.recv().await {
            match item {
                otel_arrow_dfe_engine::topic::RecvItem::Message(_) => balanced_messages += 1,
                otel_arrow_dfe_engine::topic::RecvItem::Lagged { missed } => {
                    panic!("unexpected lag for balanced subscription: missed={missed}");
                }
            }
        }
        assert_eq!(balanced_messages, 1);

        let mut broadcast_messages = 0usize;
        while let Ok(item) = broadcast.recv().await {
            match item {
                otel_arrow_dfe_engine::topic::RecvItem::Message(_) => broadcast_messages += 1,
                otel_arrow_dfe_engine::topic::RecvItem::Lagged { missed } => {
                    panic!("unexpected lag with broadcast capacity 3: missed={missed}");
                }
            }
        }
        assert_eq!(broadcast_messages, 1);
    }

    /// Scenario: termination-signal streams are registered inside a Tokio runtime in a child process.
    /// Guarantees: every platform signal source registers without altering the parent test process.
    #[test]
    fn termination_signals_register_on_current_platform() {
        const CHILD_ENV: &str = "OTAP_DF_SIGNAL_REGISTRATION_TEST_CHILD";

        if std::env::var_os(CHILD_ENV).is_none() {
            let output = std::process::Command::new(
                std::env::current_exe().expect("current test executable should be available"),
            )
            .args([
                "--exact",
                "tests::termination_signals_register_on_current_platform",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("signal-registration child process should start");

            assert!(
                output.status.success(),
                "signal-registration child failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("failed to build signal-handler runtime");

        rt.block_on(async {
            // `register()` panics on failure, so a successful return is the
            // assertion. Any process-global handlers disappear with this child.
            let signals = TerminationSignals::register();
            drop(signals);
        });
    }

    mod scoped_extension_tests {
        use super::*;
        use otel_arrow_dfe_engine::config::{ExporterConfig, ExtensionConfig, ReceiverConfig};
        use otel_arrow_dfe_engine::context::ExtensionContext;
        use otel_arrow_dfe_engine::control::ExtensionControlMsg;
        use otel_arrow_dfe_engine::exporter::ExporterWrapper;
        use otel_arrow_dfe_engine::extension::{EffectHandler, ExtensionBundle, ExtensionWrapper};
        use otel_arrow_dfe_engine::local::extension as local_ext;
        use otel_arrow_dfe_engine::message::ExporterInbox;
        use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
        use otel_arrow_dfe_engine::shared::extension as shared_ext;
        use otel_arrow_dfe_engine::terminal_state::TerminalState;
        use otel_arrow_dfe_engine::testing::capability::no_op_stateless::{
            LocalNoOpStateless, NoOpStateless, SharedNoOpStateless,
        };
        use otel_arrow_dfe_engine::{
            ExporterFactory, ExtensionFactory, ReceiverFactory, extension_capabilities,
        };
        use std::rc::Rc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{LazyLock, Mutex};

        const SCOPED_EXT_URN: &str = "urn:test:extension:controller_scoped_shared";
        const SCOPED_LOCAL_ONLY_URN: &str = "urn:test:extension:controller_scoped_local_only";
        const SCOPED_CRASH_URN: &str = "urn:test:extension:controller_scoped_crash";
        const SCOPED_RECV_URN: &str = "urn:test:receiver:controller_scoped_oneshot";
        const SCOPED_EXP_URN: &str = "urn:test:exporter:controller_scoped_consumer";

        #[derive(Default)]
        struct RecordedRun {
            events: Vec<String>,
            extension_threads: Vec<String>,
            create_count: usize,
        }

        static RECORDED: LazyLock<Mutex<RecordedRun>> =
            LazyLock::new(|| Mutex::new(RecordedRun::default()));
        static SCOPED_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

        fn reset_recorded() {
            *RECORDED.lock().unwrap_or_else(|p| p.into_inner()) = RecordedRun::default();
        }

        fn record(event: String) {
            RECORDED
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .events
                .push(event);
        }

        fn accept_any_config(
            _: &serde_json::Value,
        ) -> Result<(), otel_arrow_dfe_config::error::Error> {
            Ok(())
        }

        fn validate_tag_config(
            config: &serde_json::Value,
        ) -> Result<(), otel_arrow_dfe_config::error::Error> {
            if let Some(obj) = config.as_object()
                && obj.get("invalid").and_then(serde_json::Value::as_bool) == Some(true)
            {
                return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: "invalid flag set in scoped extension config".to_owned(),
                });
            }
            Ok(())
        }

        #[derive(Clone)]
        struct ScopedSharedExt {
            tag: Arc<String>,
            instance_id: usize,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait::async_trait]
        impl SharedNoOpStateless for ScopedSharedExt {
            fn name(&self) -> &str {
                self.tag.as_str()
            }

            fn echo(&self, _value: u64) -> u64 {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                (self.instance_id as u64) * 100 + n as u64
            }

            async fn ping(&self) -> u64 {
                self.instance_id as u64
            }

            async fn echo_async(&self, value: String) -> String {
                value
            }
        }

        #[async_trait::async_trait]
        impl shared_ext::Extension for ScopedSharedExt {
            async fn start(
                self: Box<Self>,
                mut ctrl_chan: shared_ext::ControlChannel,
                effect_handler: EffectHandler,
            ) -> Result<TerminalState, EngineError> {
                let thread_name = thread::current().name().unwrap_or("<unnamed>").to_owned();
                {
                    let mut rec = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
                    rec.extension_threads.push(thread_name);
                    rec.events.push(format!("ext:started:{}", self.tag));
                }
                effect_handler.signal_ready();
                while let Ok(msg) = ctrl_chan.recv().await {
                    if let ExtensionControlMsg::Shutdown { .. } = msg {
                        record(format!("ext:shutdown:{}", self.tag));
                        break;
                    }
                }
                Ok(TerminalState::default())
            }
        }

        #[derive(Clone)]
        struct LocalOnlyTestExt;

        #[async_trait::async_trait(?Send)]
        impl LocalNoOpStateless for LocalOnlyTestExt {
            fn name(&self) -> &str {
                "local"
            }

            fn echo(&self, value: u64) -> u64 {
                value
            }

            async fn ping(&self) -> u64 {
                0
            }

            async fn echo_async(&self, value: String) -> String {
                value
            }
        }

        #[async_trait::async_trait(?Send)]
        impl local_ext::Extension for LocalOnlyTestExt {
            async fn start(
                self: Rc<Self>,
                mut ctrl_chan: local_ext::ControlChannel,
                _eh: EffectHandler,
            ) -> Result<TerminalState, EngineError> {
                while let Ok(msg) = ctrl_chan.recv().await {
                    if msg.is_shutdown() {
                        break;
                    }
                }
                Ok(TerminalState::default())
            }
        }

        #[derive(Clone)]
        struct CrashingScopedExt;

        #[async_trait::async_trait]
        impl SharedNoOpStateless for CrashingScopedExt {
            fn name(&self) -> &str {
                "crash"
            }

            fn echo(&self, value: u64) -> u64 {
                value
            }

            async fn ping(&self) -> u64 {
                0
            }

            async fn echo_async(&self, value: String) -> String {
                value
            }
        }

        #[async_trait::async_trait]
        impl shared_ext::Extension for CrashingScopedExt {
            async fn start(
                self: Box<Self>,
                _ctrl_chan: shared_ext::ControlChannel,
                effect_handler: EffectHandler,
            ) -> Result<TerminalState, EngineError> {
                effect_handler.signal_ready();
                tokio::time::sleep(Duration::from_millis(25)).await;
                Err(EngineError::InternalError {
                    message: "scoped controller crash test".to_owned(),
                })
            }
        }

        struct OneshotReceiver {
            hold_until_shutdown: bool,
        }

        #[async_trait::async_trait(?Send)]
        impl receiver::Receiver<()> for OneshotReceiver {
            async fn start(
                self: Box<Self>,
                mut ctrl_chan: receiver::ControlChannel<()>,
                effect_handler: receiver::EffectHandler<()>,
            ) -> Result<TerminalState, EngineError> {
                if self.hold_until_shutdown {
                    while let Ok(msg) = ctrl_chan.recv().await {
                        match msg {
                            NodeControlMsg::DrainIngress { deadline, .. } => {
                                effect_handler.notify_receiver_drained().await?;
                                return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(
                                    deadline,
                                    [],
                                ));
                            }
                            NodeControlMsg::Shutdown { deadline, .. } => {
                                return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(
                                    deadline,
                                    [],
                                ));
                            }
                            _ => {}
                        }
                    }
                    return Ok(TerminalState::default());
                }
                effect_handler
                    .send_message(())
                    .await
                    .map_err(|e| EngineError::InternalError {
                        message: e.to_string(),
                    })?;
                Ok(TerminalState::default())
            }
        }

        struct ConsumerExporter {
            label: String,
            cap: Box<dyn SharedNoOpStateless>,
            exit_after_one: bool,
        }

        #[async_trait::async_trait(?Send)]
        impl exporter::Exporter<()> for ConsumerExporter {
            async fn start(
                self: Box<Self>,
                mut inbox: ExporterInbox<()>,
                _effect_handler: exporter::EffectHandler<()>,
            ) -> Result<TerminalState, EngineError> {
                let token = self.cap.echo(0);
                record(format!(
                    "node:start:{}:{}:{}:{}",
                    self.label,
                    self.cap.name(),
                    token / 100,
                    token % 100
                ));
                while let Ok(msg) = inbox.recv().await {
                    match msg {
                        Message::PData(()) if self.exit_after_one => break,
                        Message::Control(NodeControlMsg::Shutdown { .. }) => break,
                        _ => {}
                    }
                }
                record(format!("node:stop:{}", self.label));
                Ok(TerminalState::default())
            }
        }

        fn create_scoped_shared(
            ext_ctx: &ExtensionContext,
            name: ExtensionId,
            user_config: Arc<ExtensionUserConfig>,
            runtime_config: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            let tag = user_config
                .config
                .get("tag")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("default")
                .to_owned();
            let instance_id = {
                let mut rec = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
                rec.create_count += 1;
                let id = rec.create_count;
                rec.events
                    .push(format!("ext:create:{}:{}", ext_ctx.scope_kind(), tag));
                id
            };
            let ext = ScopedSharedExt {
                tag: Arc::new(tag),
                instance_id,
                calls: Arc::new(AtomicUsize::new(0)),
            };
            ExtensionWrapper::builder(name, user_config, runtime_config)
                .active()
                .with_readiness_probe()
                .shared(ext)
                .build()
                .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                })
        }

        fn create_local_only(
            _ext_ctx: &ExtensionContext,
            name: ExtensionId,
            user_config: Arc<ExtensionUserConfig>,
            runtime_config: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            ExtensionWrapper::builder(name, user_config, runtime_config)
                .active()
                .local(Rc::new(LocalOnlyTestExt))
                .build()
                .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                })
        }

        fn create_crashing_scoped(
            _ext_ctx: &ExtensionContext,
            name: ExtensionId,
            user_config: Arc<ExtensionUserConfig>,
            runtime_config: &ExtensionConfig,
        ) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
            ExtensionWrapper::builder(name, user_config, runtime_config)
                .active()
                .with_readiness_probe()
                .shared(CrashingScopedExt)
                .build()
                .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                })
        }

        fn create_oneshot_receiver(
            _ctx: PipelineContext,
            node: otel_arrow_dfe_engine::node::NodeId,
            node_config: Arc<NodeUserConfig>,
            receiver_config: &ReceiverConfig,
            _caps: &otel_arrow_dfe_engine::capability::registry::Capabilities,
        ) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
            let hold_until_shutdown = node_config
                .config
                .get("hold")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Ok(ReceiverWrapper::local(
                OneshotReceiver {
                    hold_until_shutdown,
                },
                node,
                node_config,
                receiver_config,
            ))
        }

        fn create_consumer_exporter(
            ctx: PipelineContext,
            node: otel_arrow_dfe_engine::node::NodeId,
            node_config: Arc<NodeUserConfig>,
            exporter_config: &ExporterConfig,
            caps: &otel_arrow_dfe_engine::capability::registry::Capabilities,
        ) -> Result<ExporterWrapper<()>, otel_arrow_dfe_config::error::Error> {
            let cap = caps.require_shared::<NoOpStateless>().map_err(|e| {
                otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                    error: e.to_string(),
                }
            })?;
            let label = format!("{}/{}", ctx.pipeline_group_id(), ctx.pipeline_id());
            let exit_after_one = node_config
                .config
                .get("exit_after_one")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            Ok(ExporterWrapper::local(
                ConsumerExporter {
                    label,
                    cap,
                    exit_after_one,
                },
                node,
                node_config,
                exporter_config,
            ))
        }

        static SCOPED_RECEIVERS: [ReceiverFactory<()>; 2] = [
            ReceiverFactory {
                name: "urn:otel:receiver:internal_telemetry",
                create: create_test_observability_receiver,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: accept_any_test_config,
            },
            ReceiverFactory {
                name: SCOPED_RECV_URN,
                create: create_oneshot_receiver,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: accept_any_config,
            },
        ];

        static SCOPED_EXPORTERS: [ExporterFactory<()>; 3] = [
            ExporterFactory {
                name: "urn:otel:exporter:console",
                create: create_test_observability_exporter,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: accept_any_test_config,
            },
            ExporterFactory {
                name: "urn:otel:exporter:noop",
                create: create_test_observability_exporter,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: accept_any_test_config,
            },
            ExporterFactory {
                name: SCOPED_EXP_URN,
                create: create_consumer_exporter,
                context_declarations: None,
                wiring_contract: WiringContract::UNRESTRICTED,
                validate_config: accept_any_config,
            },
        ];

        static SCOPED_EXTENSIONS: [ExtensionFactory; 3] = [
            ExtensionFactory {
                name: SCOPED_EXT_URN,
                description: "test scoped shared extension",
                documentation_url: "",
                capabilities: Some(
                    extension_capabilities!(shared: ScopedSharedExt => [NoOpStateless]),
                ),
                create: create_scoped_shared,
                validate_config: validate_tag_config,
            },
            ExtensionFactory {
                name: SCOPED_LOCAL_ONLY_URN,
                description: "test local-only extension",
                documentation_url: "",
                capabilities: Some(
                    extension_capabilities!(local: LocalOnlyTestExt => [NoOpStateless]),
                ),
                create: create_local_only,
                validate_config: accept_any_config,
            },
            ExtensionFactory {
                name: SCOPED_CRASH_URN,
                description: "test crashing scoped extension",
                documentation_url: "",
                capabilities: Some(
                    extension_capabilities!(shared: CrashingScopedExt => [NoOpStateless]),
                ),
                create: create_crashing_scoped,
                validate_config: accept_any_config,
            },
        ];

        static SCOPED_FACTORY: PipelineFactory<()> = PipelineFactory::new(
            &SCOPED_RECEIVERS,
            TEST_OBSERVABILITY_PROCESSORS,
            &SCOPED_EXPORTERS,
            &SCOPED_EXTENSIONS,
        );

        /// Scenario: engine-scoped and group-scoped shared extensions are declared alongside
        /// pipelines in two groups, and run to completion under `Controller::run_till_shutdown`.
        /// Guarantees: each scoped extension is constructed once on the dedicated
        /// `scoped-extensions` Tokio runtime, started before consumer nodes run, shared across
        /// pipelines in scope while isolated across sibling groups, and shut down via
        /// `ExtensionControlMsg::Shutdown` only after all consumers stop.
        #[test]
        fn scoped_extensions_start_before_consumers_share_state_and_drain_after_consumers_stop() {
            let _guard = SCOPED_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            reset_recorded();

            let yaml = format!(
                r#"
version: otel_dataflow/v1
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
extensions:
  eng_ext:
    type: "{SCOPED_EXT_URN}"
    config:
      tag: engine
engine:
  http_admin:
    enabled: false
  controller:
    extensions:
      shutdown_driver:
        type: "urn:test:extension:scoped_shutdown_driver"
groups:
  g1:
    extensions:
      grp_ext:
        type: "{SCOPED_EXT_URN}"
        config:
          tag: group_one
    pipelines:
      p1:
        nodes:
          r:
            type: "{SCOPED_RECV_URN}"
            config:
              hold: true
          e:
            type: "{SCOPED_EXP_URN}"
            capabilities:
              no_op_stateless: eng_ext
        connections:
          - from: r
            to: e
      p2:
        nodes:
          r:
            type: "{SCOPED_RECV_URN}"
            config:
              hold: true
          e:
            type: "{SCOPED_EXP_URN}"
            capabilities:
              no_op_stateless: eng_ext
        connections:
          - from: r
            to: e
      p3:
        nodes:
          r:
            type: "{SCOPED_RECV_URN}"
            config:
              hold: true
          e:
            type: "{SCOPED_EXP_URN}"
            capabilities:
              no_op_stateless: grp_ext
        connections:
          - from: r
            to: e
  g2:
    extensions:
      grp_ext:
        type: "{SCOPED_EXT_URN}"
        config:
          tag: group_two
    pipelines:
      p4:
        nodes:
          r:
            type: "{SCOPED_RECV_URN}"
            config:
              hold: true
          e:
            type: "{SCOPED_EXP_URN}"
            capabilities:
              no_op_stateless: grp_ext
        connections:
          - from: r
            to: e
"#
            );
            let spec = OtelDataflowSpec::from_yaml(&yaml).expect("valid scoped config");
            let mut registry = ControllerExtensionRegistry::empty();
            registry.register(
                "urn:test:extension:scoped_shutdown_driver".into(),
                |ctx| {
                    Ok(Box::new(move |_cancel| {
                        Box::pin(async move {
                            let deadline = Instant::now() + Duration::from_secs(5);
                            loop {
                                let started = RECORDED
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .events
                                    .iter()
                                    .filter(|e| e.starts_with("node:start:"))
                                    .count();
                                if started >= 4 || Instant::now() >= deadline {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            let _ = ctx.control_plane.shutdown_all(5);
                            Ok(())
                        })
                    }))
                },
                accept_any_config,
            );
            Controller::new(&SCOPED_FACTORY)
                .run_till_shutdown_with_options(
                    spec,
                    ControllerRunOptions {
                        extensions: registry,
                        ..Default::default()
                    },
                )
                .expect("controller run with scoped extensions should succeed");

            let rec = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(rec.create_count, 3, "expected 1 engine + 2 group instances");
            assert_eq!(rec.extension_threads.len(), 3);
            assert!(
                rec.extension_threads
                    .iter()
                    .all(|name| name == "scoped-extensions"),
                "scoped extensions must run on the dedicated controller runtime thread, got: {:?}",
                rec.extension_threads
            );

            let last_ext_started = rec
                .events
                .iter()
                .rposition(|e| e.starts_with("ext:started:"))
                .expect("all scoped extensions started");
            let first_node_started = rec
                .events
                .iter()
                .position(|e| e.starts_with("node:start:"))
                .expect("all consumer nodes started");
            assert!(
                last_ext_started < first_node_started,
                "scoped extensions must start before any consumer runs: {:?}",
                rec.events
            );

            let last_node_stopped = rec
                .events
                .iter()
                .rposition(|e| e.starts_with("node:stop:"))
                .expect("all consumer nodes stopped");
            let first_ext_shutdown = rec
                .events
                .iter()
                .position(|e| e.starts_with("ext:shutdown:"))
                .expect("all scoped extensions received Shutdown");
            assert!(
                last_node_stopped < first_ext_shutdown,
                "scoped extensions must drain after all consumers stop: {:?}",
                rec.events
            );

            // Both g1/p1 and g1/p2 hit the single engine instance (#1), producing call #1 and #2.
            let engine_hits: Vec<&String> = rec
                .events
                .iter()
                .filter(|e| e.contains(":engine:1:"))
                .collect();
            assert_eq!(
                engine_hits.len(),
                2,
                "both pipelines must share engine instance #1: {:?}",
                rec.events
            );
            assert!(
                rec.events
                    .iter()
                    .any(|e| e == "node:start:g1/p3:group_one:2:1"),
                "g1/p3 must bind g1's group instance: {:?}",
                rec.events
            );
            assert!(
                rec.events
                    .iter()
                    .any(|e| e == "node:start:g2/p4:group_two:3:1"),
                "g2/p4 must bind g2's isolated group instance: {:?}",
                rec.events
            );
            assert_eq!(
                rec.events
                    .iter()
                    .filter(|e| e.starts_with("ext:shutdown:"))
                    .count(),
                3
            );
        }

        /// Scenario: a scoped shared extension fails while the controller is parked in
        /// `run_forever` mode.
        /// Guarantees: the failure triggers engine shutdown, releases the main-thread wait, and
        /// surfaces the error from `run_forever`.
        #[test]
        fn scoped_extension_runtime_failure_stops_parked_controller() {
            let _guard = SCOPED_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            reset_recorded();

            let yaml = format!(
                r#"
version: otel_dataflow/v1
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
extensions:
  crasher:
    type: "{SCOPED_CRASH_URN}"
engine:
  http_admin:
    enabled: false
groups:
  g1:
    pipelines:
      p1:
        nodes:
          r:
            type: "{SCOPED_RECV_URN}"
            config:
              hold: true
          e:
            type: "{SCOPED_EXP_URN}"
            capabilities:
              no_op_stateless: crasher
        connections:
          - from: r
            to: e
"#
            );
            let spec = OtelDataflowSpec::from_yaml(&yaml).expect("valid config");
            let err = Controller::new(&SCOPED_FACTORY)
                .run_forever(spec)
                .expect_err("crashing scoped extension must stop controller with error");
            assert!(
                err.to_string().contains("scoped controller crash test"),
                "unexpected error: {err}"
            );
        }

        /// Scenario: static component validation inspects engine- and group-scoped extensions.
        /// Guarantees: unknown URNs, invalid configs, and local-only capability extensions fail
        /// static validation before startup (including on empty groups).
        #[test]
        fn static_validation_rejects_invalid_and_local_only_scoped_extensions() {
            let unknown_engine = OtelDataflowSpec::from_yaml(
                r#"
version: otel_dataflow/v1
extensions:
  missing:
    type: "urn:test:extension:does_not_exist"
engine: {}
groups: {}
"#,
            )
            .expect("parses");
            let err = startup::validate_engine_components(&unknown_engine, &SCOPED_FACTORY)
                .expect_err("unknown engine extension must fail")
                .to_string();
            assert!(err.contains("Unknown extension component"), "{err}");

            let local_group = OtelDataflowSpec::from_yaml(&format!(
                r#"
version: otel_dataflow/v1
engine: {{}}
groups:
  empty_group:
    extensions:
      bad:
        type: "{SCOPED_LOCAL_ONLY_URN}"
    pipelines: {{}}
"#
            ))
            .expect("parses");
            let err = startup::validate_engine_components(&local_group, &SCOPED_FACTORY)
                .expect_err("local-only group extension must fail")
                .to_string();
            assert!(err.contains("shared variant"), "{err}");

            let invalid_cfg = OtelDataflowSpec::from_yaml(&format!(
                r#"
version: otel_dataflow/v1
extensions:
  bad_cfg:
    type: "{SCOPED_EXT_URN}"
    config:
      invalid: true
engine: {{}}
groups: {{}}
"#
            ))
            .expect("parses");
            let err = startup::validate_engine_components(&invalid_cfg, &SCOPED_FACTORY)
                .expect_err("invalid extension config must fail")
                .to_string();
            assert!(err.contains("invalid flag set"), "{err}");
        }

        /// Scenario: live control attempts to mutate scoped extension declarations, create a group
        /// with extensions, delete a group owning startup extensions, or add a live pipeline that
        /// binds an existing startup-hosted scoped extension.
        /// Guarantees: declaration mutations and group deletion are rejected, while adding a new
        /// pipeline binding an existing scoped extension succeeds and shares the live instance.
        #[test]
        fn live_control_guards_scoped_extension_mutations_and_binds_new_pipelines() {
            let _guard = SCOPED_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
            reset_recorded();

            let initial_yaml = format!(
                r#"
version: otel_dataflow/v1
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
extensions:
  eng_ext:
    type: "{SCOPED_EXT_URN}"
    config:
      tag: engine_live
engine:
  http_admin:
    enabled: false
  controller:
    extensions:
      driver:
        type: "urn:test:extension:scoped_live_driver"
groups:
  g1:
    extensions:
      grp_ext:
        type: "{SCOPED_EXT_URN}"
        config:
          tag: group_live
    pipelines: {{}}
"#
            );
            let spec = OtelDataflowSpec::from_yaml(&initial_yaml).expect("initial spec parses");
            let driver_results: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let driver_results_cb = Arc::clone(&driver_results);

            let mut registry = ControllerExtensionRegistry::empty();
            registry.register(
                "urn:test:extension:scoped_live_driver".into(),
                move |ctx| {
                    let results = Arc::clone(&driver_results_cb);
                    Ok(Box::new(move |_cancel| {
                        Box::pin(async move {
                            // 1. Reject create_group with extensions.
                            let mut new_group = PipelineGroupConfig::new();
                            new_group
                                .extensions
                                .insert("x".into(), ExtensionUserConfig::with_type(SCOPED_EXT_URN));
                            let create_err = ctx
                                .control_plane
                                .create_group("g2", new_group)
                                .expect_err("create_group with extensions must fail");
                            results
                                .lock()
                                .unwrap()
                                .push(format!("create_group:{create_err:?}"));

                            // 2. Reject delete_group for group declaring startup extensions.
                            let delete_err = ctx
                                .control_plane
                                .delete_group("g1", 5)
                                .expect_err("delete_group with extensions must fail");
                            results
                                .lock()
                                .unwrap()
                                .push(format!("delete_group:{delete_err:?}"));

                            // 3. Reject reconcile changing engine extensions.
                            let mut mutated = ctx.engine_config.clone();
                            mutated.extensions.insert(
                                "extra".into(),
                                ExtensionUserConfig::with_type(SCOPED_EXT_URN),
                            );
                            let reconcile_err = ctx
                                .control_plane
                                .reconcile_engine_config(
                                    otel_arrow_dfe_admin::EngineConfigReconcileRequest {
                                        config: mutated,
                                        step_timeout_secs: 5,
                                        drain_timeout_secs: 5,
                                        delete_timeout_secs: 5,
                                        delete_missing: false,
                                    },
                                )
                                .expect_err("reconcile mutating scoped extensions must fail");
                            results
                                .lock()
                                .unwrap()
                                .push(format!("reconcile:{reconcile_err:?}"));

                            // 4. Add a new live pipeline binding the existing group-scoped ext.
                            let live_pipeline_yaml = format!(
                                r#"
nodes:
  r:
    type: "{SCOPED_RECV_URN}"
    config:
      hold: true
  e:
    type: "{SCOPED_EXP_URN}"
    capabilities:
      no_op_stateless: grp_ext
connections:
  - from: r
    to: e
"#
                            );
                            let mut live_pipeline: PipelineConfig =
                                serde_yaml::from_str(&live_pipeline_yaml)
                                    .expect("live pipeline parses");
                            // Canonicalize via full config parse check isn't needed for canonical URNs.
                            let _ = &mut live_pipeline;
                            let rollout = ctx
                                .control_plane
                                .reconfigure_pipeline(
                                    "g1",
                                    "live_p",
                                    otel_arrow_dfe_admin::ReconfigureRequest {
                                        pipeline: live_pipeline,
                                        step_timeout_secs: 5,
                                        drain_timeout_secs: 5,
                                    },
                                )
                                .expect("live pipeline binding existing group ext must succeed");
                            let deadline = Instant::now() + Duration::from_secs(5);
                            let mut final_state = rollout.state;
                            while matches!(
                                final_state,
                                otel_arrow_dfe_admin::PipelineRolloutState::Pending
                                    | otel_arrow_dfe_admin::PipelineRolloutState::Running
                            ) && Instant::now() < deadline
                            {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                                if let Ok(Some(status)) = ctx.control_plane.rollout_status(
                                    "g1",
                                    "live_p",
                                    &rollout.rollout_id,
                                ) {
                                    final_state = status.state;
                                }
                            }
                            while !RECORDED
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .events
                                .iter()
                                .any(|e| e.starts_with("node:start:g1/live_p:"))
                                && Instant::now() < deadline
                            {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            results
                                .lock()
                                .unwrap()
                                .push(format!("rollout:{final_state:?}"));

                            let _ = ctx.control_plane.shutdown_all(5);
                            Ok(())
                        })
                    }))
                },
                accept_any_config,
            );

            Controller::new(&SCOPED_FACTORY)
                .run_forever_with_options(
                    spec,
                    ControllerRunOptions {
                        extensions: registry,
                        ..Default::default()
                    },
                )
                .expect("controller should finish cleanly after live-control checks");

            let checks = driver_results.lock().unwrap();
            assert!(
                checks[0].contains("InvalidRequest"),
                "expected InvalidRequest for create_group: {:?}",
                *checks
            );
            assert!(
                checks[1].contains("UnsupportedMutation"),
                "expected UnsupportedMutation for delete_group: {:?}",
                *checks
            );
            assert!(
                checks[2].contains("UnsupportedMutation"),
                "expected UnsupportedMutation for reconcile: {:?}",
                *checks
            );
            assert_eq!(checks[3], "rollout:Succeeded", "checks: {:?}", *checks);

            let rec = RECORDED.lock().unwrap_or_else(|p| p.into_inner());
            assert_eq!(rec.create_count, 2, "scoped extensions constructed once");
            assert!(
                rec.events
                    .iter()
                    .any(|e| e == "node:start:g1/live_p:group_live:2:1"),
                "live pipeline must bind startup-hosted group extension: {:?}",
                rec.events
            );
        }
    }
}
