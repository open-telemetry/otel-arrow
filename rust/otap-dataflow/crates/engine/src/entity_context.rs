// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Thread/task-local storage for entity keys used by our internal telemetry instrumentation
//! to associate metrics and events with the correct pipeline instance entity, node entity or
//! input/output channel entities.

use crate::entities::InstanceOwner;
use otel_arrow_dfe_config::PortName;
use otel_arrow_dfe_telemetry::metrics::{
    MeasurementMetricSet, MeasurementMetricSetHandler, MetricSet, MetricSetHandler,
    MetricSetRegistrar, RegistrationMetricSetHandler,
};
use otel_arrow_dfe_telemetry::registry::{EntityKey, MetricSetKey, TelemetryRegistryHandle};
use std::cell::{Cell, RefCell};
use std::fmt::Debug;
use std::future::Future;
use std::marker::PhantomData;
use std::rc::Rc;

thread_local! {
    /// The pipeline instance that logs of this thread are attributed to while no node task runs.
    static INSTANCE_ENTITY_KEY: Cell<Option<EntityKey>> = const { Cell::new(None) };
    /// Set for each node being built to provide telemetry handle during construction.
    static BUILD_NODE_TELEMETRY_HANDLE: RefCell<Option<NodeTelemetryHandle>> = const { RefCell::new(None) };
}

/// Attributes the telemetry of the current thread to a pipeline instance.
///
/// Dropping it ends the attribution and releases the entities of the instance.
#[must_use = "dropping the scope releases the entities"]
pub struct InstanceScope {
    _owner: InstanceOwner,
    /// The key is thread-local, so the scope must be dropped on the thread it was created on.
    _not_send: PhantomData<*const ()>,
}

impl InstanceScope {
    pub(crate) fn new(owner: InstanceOwner) -> Self {
        INSTANCE_ENTITY_KEY.with(|cell| cell.set(Some(owner.entities().instance)));
        Self {
            _owner: owner,
            _not_send: PhantomData,
        }
    }
}

impl Drop for InstanceScope {
    fn drop(&mut self) {
        INSTANCE_ENTITY_KEY.with(|cell| cell.set(None));
    }
}

/// Returns the entity key of the pipeline instance that runs on the current thread, if any.
#[must_use]
pub fn instance_entity_key() -> Option<EntityKey> {
    INSTANCE_ENTITY_KEY.with(Cell::get)
}

tokio::task_local! {
    /// Task-local context for nodes, including entity keys and telemetry handle.
    /// This task local can be used by our internal telemetry instrumentation to associate metrics
    /// and events with the correct node entity or the correct input/output channels.
    static NODE_TASK_CONTEXT: NodeTaskContext;
}

/// Per-task snapshot for fast lookups.
/// Separate from NodeTelemetryState to avoid RefCell borrows on hot paths during node execution.
#[derive(Clone, Debug)]
pub(crate) struct NodeTaskContext {
    telemetry_handle: Option<NodeTelemetryHandle>,

    /// Entities associated with this node task.
    entity_key: Option<EntityKey>,
    input_channel_key: Option<EntityKey>,
    output_channel_keys: Vec<(PortName, EntityKey)>,
}

impl NodeTaskContext {
    pub(crate) fn new(
        entity_key: Option<EntityKey>,
        telemetry_handle: Option<NodeTelemetryHandle>,
        input_channel_key: Option<EntityKey>,
        output_channel_keys: Vec<(PortName, EntityKey)>,
    ) -> Self {
        Self {
            entity_key,
            telemetry_handle,
            input_channel_key,
            output_channel_keys,
        }
    }
}

/// Returns the node entity key for the current task, if set.
#[inline]
#[must_use]
pub fn node_entity_key() -> Option<EntityKey> {
    NODE_TASK_CONTEXT
        .try_with(|ctx| ctx.entity_key)
        .ok()
        .flatten()
}

/// Returns the input channel entity key for the current task, if set.
#[inline]
#[must_use]
pub fn node_input_channel_key() -> Option<EntityKey> {
    NODE_TASK_CONTEXT
        .try_with(|ctx| ctx.input_channel_key)
        .ok()
        .flatten()
}

/// Returns the output channel entity key for the given port in the current task, if set.
///
/// Implementation detail: This function looks up the output channel keys stored in the
/// NodeTaskContext for the current task, searching for a matching port name and returning
/// the associated EntityKey if found. If the number of output channels becomes large, consider
/// optimizing the storage structure for faster lookups. Right now, a linear search seems a good
/// trade-off given the expected small number of output channels per node.
#[inline]
#[must_use]
pub fn node_output_channel_key(port: &str) -> Option<EntityKey> {
    NODE_TASK_CONTEXT
        .try_with(|ctx| {
            ctx.output_channel_keys
                .iter()
                .find(|(name, _)| name.as_ref() == port)
                .map(|(_, key)| *key)
        })
        .ok()
        .flatten()
}

/// Runs the given future with the provided node task context in task-local storage.
pub(crate) fn instrument_with_node_context<F, T>(
    ctx: NodeTaskContext,
    fut: F,
) -> impl Future<Output = T>
where
    F: Future<Output = T>,
{
    NODE_TASK_CONTEXT.scope(ctx, fut)
}

/// Captures the current node context for a child future before it is spawned.
///
/// Tokio tasks do not inherit task locals. Call this in the parent node task,
/// then spawn the returned future so background telemetry retains that node's
/// attribution. An unscoped caller leaves the child unscoped.
pub fn inherit_node_context<F: Future>(fut: F) -> impl Future<Output = F::Output> {
    let context = NODE_TASK_CONTEXT.try_with(Clone::clone).ok();
    async move {
        match context {
            Some(context) => instrument_with_node_context(context, fut).await,
            None => fut.await,
        }
    }
}

/// Returns the current node telemetry handle, if set.
pub(crate) fn current_node_telemetry_handle() -> Option<NodeTelemetryHandle> {
    // Runtime code uses the task-local context.
    // Build-time code uses the thread-local fallback before node tasks are spawned.
    if let Ok(handle) = NODE_TASK_CONTEXT.try_with(|ctx| ctx.telemetry_handle.clone()) {
        return handle;
    }
    BUILD_NODE_TELEMETRY_HANDLE.with(|cell| cell.borrow().clone())
}

/// Runs a closure with the provided node telemetry handle in thread-local storage.
pub(crate) fn with_node_telemetry_handle<T>(
    handle: NodeTelemetryHandle,
    f: impl FnOnce() -> T,
) -> T {
    // Build-time helper: node construction happens before task locals exist, so we scope a
    // thread-local handle to let builders access current_node_telemetry_handle().
    BUILD_NODE_TELEMETRY_HANDLE.with(|cell| {
        let _ = cell.replace(Some(handle));
        let result = f();
        let _ = cell.replace(None);
        result
    })
}

/// Scope-agnostic per-entity telemetry bookkeeping: the registered
/// `EntityKey`, metric sets tied to it, and extra entities whose lifetime is
/// bound to it. Usable for any registered entity (pipeline, node, extension,
/// channel, ...) -- the kind is determined by which attribute set was used to
/// mint the `EntityKey`.
#[derive(Clone)]
pub(crate) struct EntityTelemetryHandle {
    registry: TelemetryRegistryHandle,
    state: Rc<RefCell<EntityTelemetryState>>,
}

impl Debug for EntityTelemetryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EntityTelemetryHandle")
            .field("entity_key", &self.state.borrow().entity_key)
            .finish()
    }
}

struct EntityTelemetryState {
    entity_key: EntityKey,
    metric_keys: Vec<MetricSetKey>,
    extra_entity_keys: Vec<EntityKey>,
    cleaned: bool,
}

impl EntityTelemetryHandle {
    pub(crate) fn new(registry: TelemetryRegistryHandle, entity_key: EntityKey) -> Self {
        Self {
            registry,
            state: Rc::new(RefCell::new(EntityTelemetryState {
                entity_key,
                metric_keys: Vec::new(),
                extra_entity_keys: Vec::new(),
                cleaned: false,
            })),
        }
    }

    pub(crate) fn entity_key(&self) -> EntityKey {
        self.state.borrow().entity_key
    }

    pub(crate) fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<T> {
        let entity_key = self.state.borrow().entity_key;
        self.register_metric_set_for_entity::<T>(entity_key)
    }

    /// Registers a metric set for an arbitrary entity key and tracks the resulting
    /// metric-set key on this handle so it is unregistered as part of cleanup.
    ///
    /// Used when an extension or other host attaches metrics to a child entity
    /// (e.g. a control channel) whose lifecycle is tied to this handle.
    pub(crate) fn register_metric_set_for_entity<
        T: MetricSetHandler + Default + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
    ) -> MetricSet<T> {
        let metrics = self
            .registry
            .register_metric_set_for_entity::<T>(entity_key);
        self.track_metric_set(metrics.metric_set_key());
        metrics
    }

    /// Registers a metric set with registration attributes for an arbitrary entity and tracks it for cleanup.
    pub(crate) fn register_registration_metric_set_for_entity<
        T: RegistrationMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MetricSet<T> {
        let metrics = self
            .registry
            .register_metric_set_with_registration_attributes_for_entity::<T>(
                entity_key,
                registration_attrs,
            );
        self.track_metric_set(metrics.metric_set_key());
        metrics
    }

    /// Registers a measurement metric set for an arbitrary entity and tracks it for cleanup.
    pub(crate) fn register_measurement_metric_set_for_entity<
        T: MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
    ) -> MeasurementMetricSet<T> {
        let metrics = self
            .registry
            .register_metric_set_with_measurement_attributes_for_entity::<T>(entity_key);
        self.track_metric_set(metrics.metric_set_key());
        metrics
    }

    /// Registers a metric set with registration and measurement attributes for an
    /// arbitrary entity and tracks it for cleanup.
    pub(crate) fn register_registration_and_measurement_metric_set_for_entity<
        T: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        entity_key: EntityKey,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MeasurementMetricSet<T> {
        let metrics = self
            .registry
            .register_metric_set_with_registration_and_measurement_attributes_for_entity::<T>(
                entity_key,
                registration_attrs,
            );
        self.track_metric_set(metrics.metric_set_key());
        metrics
    }

    pub(crate) fn track_metric_set(&self, metrics_key: MetricSetKey) {
        self.state.borrow_mut().metric_keys.push(metrics_key);
    }

    pub(crate) fn track_entity(&self, entity_key: EntityKey) {
        self.state.borrow_mut().extra_entity_keys.push(entity_key);
    }

    /// Unregister tracked metric sets, extra entities, and the entity itself.
    /// Idempotent.
    pub(crate) fn cleanup(&self) {
        let mut state = self.state.borrow_mut();
        if state.cleaned {
            return;
        }
        state.cleaned = true;
        let metric_keys = std::mem::take(&mut state.metric_keys);
        let extra_entity_keys = std::mem::take(&mut state.extra_entity_keys);
        let entity_key = state.entity_key;
        drop(state);

        for key in metric_keys {
            let _ = self.registry.unregister_metric_set(key);
        }
        for key in extra_entity_keys {
            let _ = self.registry.unregister_entity(key);
        }
        let _ = self.registry.unregister_entity(entity_key);
    }
}

/// RAII guard that cleans up an `EntityTelemetryHandle` on drop. Scope-agnostic.
#[doc(hidden)]
pub struct EntityTelemetryGuard {
    handle: EntityTelemetryHandle,
}

impl EntityTelemetryGuard {
    pub(crate) const fn new(handle: EntityTelemetryHandle) -> Self {
        Self { handle }
    }

    pub(crate) const fn handle(&self) -> &EntityTelemetryHandle {
        &self.handle
    }
}

impl Drop for EntityTelemetryGuard {
    fn drop(&mut self) {
        self.handle.cleanup();
    }
}

/// Owning telemetry handle for a single extension variant instance.
///
/// Metric sets registered through this handle are associated with the extension's
/// entity and tracked so dropping the handle (on factory failure, unconsumed
/// pruning, or extension shutdown after terminal metrics handoff) unregisters
/// both every metric set and the extension entity.
pub struct ExtensionTelemetryHandle {
    variant: crate::extension::wrapper::ExtensionVariant,
    guard: Option<EntityTelemetryGuard>,
}

impl ExtensionTelemetryHandle {
    pub(crate) const fn new(
        variant: crate::extension::wrapper::ExtensionVariant,
        guard: EntityTelemetryGuard,
    ) -> Self {
        Self {
            variant,
            guard: Some(guard),
        }
    }

    fn guard(&self) -> &EntityTelemetryGuard {
        self.guard
            .as_ref()
            .expect("ExtensionTelemetryHandle guard is present until consumed")
    }

    /// Returns the entity key owned by this extension telemetry handle.
    #[must_use]
    pub fn entity_key(&self) -> EntityKey {
        self.guard().handle().entity_key()
    }

    /// Registers a metric set on this extension entity and tracks it for cleanup.
    #[must_use]
    pub fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<T> {
        self.guard().handle().register_metric_set::<T>()
    }

    /// Registers a registration-attributed metric set on this extension entity
    /// and tracks it for cleanup.
    #[must_use]
    pub fn register_registration_metric_set<
        T: RegistrationMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MetricSet<T> {
        let handle = self.guard().handle();
        handle.register_registration_metric_set_for_entity::<T>(
            handle.entity_key(),
            registration_attrs,
        )
    }

    /// Registers a measurement metric set on this extension entity and tracks it
    /// for cleanup.
    #[must_use]
    pub fn register_measurement_metric_set<T: MeasurementMetricSetHandler + Debug + Send + Sync>(
        &self,
    ) -> MeasurementMetricSet<T> {
        let handle = self.guard().handle();
        handle.register_measurement_metric_set_for_entity::<T>(handle.entity_key())
    }

    /// Registers a metric set with registration and measurement attributes on
    /// this extension entity and tracks it for cleanup.
    #[must_use]
    pub fn register_registration_and_measurement_metric_set<
        T: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MeasurementMetricSet<T> {
        let handle = self.guard().handle();
        handle.register_registration_and_measurement_metric_set_for_entity::<T>(
            handle.entity_key(),
            registration_attrs,
        )
    }

    pub(crate) fn into_guard(
        mut self,
    ) -> (
        crate::extension::wrapper::ExtensionVariant,
        EntityTelemetryGuard,
    ) {
        let guard = self
            .guard
            .take()
            .expect("ExtensionTelemetryHandle guard is present until consumed");
        (self.variant, guard)
    }
}

impl MetricSetRegistrar for ExtensionTelemetryHandle {
    fn register_metric_set<M: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<M> {
        ExtensionTelemetryHandle::register_metric_set::<M>(self)
    }

    fn register_registration_metric_set<M: RegistrationMetricSetHandler + Debug + Send + Sync>(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MetricSet<M> {
        ExtensionTelemetryHandle::register_registration_metric_set::<M>(self, registration_attrs)
    }

    fn register_measurement_metric_set<M: MeasurementMetricSetHandler + Debug + Send + Sync>(
        &self,
    ) -> MeasurementMetricSet<M> {
        ExtensionTelemetryHandle::register_measurement_metric_set::<M>(self)
    }

    fn register_registration_and_measurement_metric_set<
        M: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &M::RegistrationAttributes,
    ) -> MeasurementMetricSet<M> {
        ExtensionTelemetryHandle::register_registration_and_measurement_metric_set::<M>(
            self,
            registration_attrs,
        )
    }
}

// Per-node channel-port wiring. Node-only add-on layered on top of EntityTelemetryHandle.
#[derive(Default)]
struct NodeChannelState {
    input_channel_key: Option<EntityKey>,
    output_channel_keys: Vec<(PortName, EntityKey)>,
    control_channel_key: Option<EntityKey>,
}

/// Handle for per-node telemetry state: entity + metrics (via the embedded
/// `EntityTelemetryHandle`) plus node-only channel-port wiring.
#[derive(Clone)]
pub(crate) struct NodeTelemetryHandle {
    entity: EntityTelemetryHandle,
    channels: Rc<RefCell<NodeChannelState>>,
}

impl Debug for NodeTelemetryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeTelemetryHandle")
            .field("entity_key", &self.entity.entity_key())
            .finish()
    }
}

impl NodeTelemetryHandle {
    pub(crate) fn new(registry: TelemetryRegistryHandle, entity_key: EntityKey) -> Self {
        Self {
            entity: EntityTelemetryHandle::new(registry, entity_key),
            channels: Rc::new(RefCell::new(NodeChannelState::default())),
        }
    }

    pub(crate) fn entity_key(&self) -> EntityKey {
        self.entity.entity_key()
    }

    #[allow(dead_code)]
    pub(crate) fn entity_handle(&self) -> EntityTelemetryHandle {
        self.entity.clone()
    }

    pub(crate) fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<T> {
        self.entity.register_metric_set::<T>()
    }

    pub(crate) fn track_metric_set(&self, metrics_key: MetricSetKey) {
        self.entity.track_metric_set(metrics_key);
    }

    pub(crate) fn track_entity(&self, entity_key: EntityKey) {
        self.entity.track_entity(entity_key);
    }

    pub(crate) fn set_input_channel_key(&self, key: EntityKey) {
        let mut state = self.channels.borrow_mut();
        debug_assert!(
            state.input_channel_key.is_none(),
            "input channel key already set"
        );
        state.input_channel_key = Some(key);
    }

    pub(crate) fn add_output_channel_key(&self, port: PortName, key: EntityKey) {
        let mut state = self.channels.borrow_mut();
        if let Some((_, existing_key)) = state
            .output_channel_keys
            .iter_mut()
            .find(|(name, _)| name == &port)
        {
            *existing_key = key;
            return;
        }
        state.output_channel_keys.push((port, key));
    }

    pub(crate) fn set_control_channel_key(&self, key: EntityKey) {
        let mut state = self.channels.borrow_mut();
        debug_assert!(
            state.control_channel_key.is_none(),
            "control channel key already set"
        );
        state.control_channel_key = Some(key);
    }

    pub(crate) fn input_channel_key(&self) -> Option<EntityKey> {
        self.channels.borrow().input_channel_key
    }

    pub(crate) fn output_channel_keys(&self) -> Vec<(PortName, EntityKey)> {
        self.channels.borrow().output_channel_keys.clone()
    }

    /// Unregister channel entities, then delegate to the entity handle for
    /// metric-set + entity cleanup. Idempotent.
    pub(crate) fn cleanup(&self) {
        let (input, control, outputs) = {
            let mut state = self.channels.borrow_mut();
            (
                state.input_channel_key.take(),
                state.control_channel_key.take(),
                std::mem::take(&mut state.output_channel_keys),
            )
        };
        if let Some(key) = input {
            let _ = self.entity.registry.unregister_entity(key);
        }
        if let Some(key) = control {
            let _ = self.entity.registry.unregister_entity(key);
        }
        for (_, key) in outputs {
            let _ = self.entity.registry.unregister_entity(key);
        }
        self.entity.cleanup();
    }
}

#[doc(hidden)]
pub struct NodeTelemetryGuard {
    handle: NodeTelemetryHandle,
}

impl NodeTelemetryGuard {
    pub(crate) const fn new(handle: NodeTelemetryHandle) -> Self {
        Self { handle }
    }

    pub(crate) fn entity_key(&self) -> EntityKey {
        self.handle.entity_key()
    }

    pub(crate) fn handle(&self) -> NodeTelemetryHandle {
        self.handle.clone()
    }
}

impl Drop for NodeTelemetryGuard {
    fn drop(&mut self) {
        self.handle.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType};
    use crate::channel_metrics::{ChannelReceiverMetrics, ChannelSenderMetrics};
    use crate::context::ControllerContext;
    use crate::pipeline_metrics::PipelineMetricsMonitor;
    use otel_arrow_dfe_config::node::NodeKind;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::borrow::Cow;
    use std::collections::HashMap;

    /// Scenario: two exporter tasks spawn local background work, then their
    /// children log the same reload failure after yielding to each other.
    /// Guarantees: every child log retains its originating exporter's entity,
    /// even after the parent task's node scope has ended.
    #[test]
    fn inherited_node_context_attributes_two_exporter_background_tasks() {
        use otel_arrow_dfe_config::observed_state::SendPolicy;
        use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
        use otel_arrow_dfe_telemetry::event::{ObservedEvent, ObservedEventReporter};
        use otel_arrow_dfe_telemetry::tracing_init::{ProviderSetup, TracingSetup};

        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline = controller.pipeline_context_with("group".into(), "pipe".into(), 0, 1, 0);
        let keys: Vec<_> = ["exporter-a", "exporter-b"]
            .into_iter()
            .map(|name| {
                pipeline
                    .with_node_context(
                        name.into(),
                        "urn:otel:exporter:otlp_grpc".into(),
                        NodeKind::Exporter,
                        HashMap::new(),
                    )
                    .register_node_entity()
            })
            .collect();
        let (sender, receiver) = flume::bounded(4);
        let setup = TracingSetup::new(
            ProviderSetup::InternalAsync {
                reporter: ObservedEventReporter::new(SendPolicy::default(), sender),
            },
            LogLevel::default(),
            || node_entity_key().into_iter().collect(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        setup.with_subscriber(|| {
            runtime.block_on(tokio::task::LocalSet::new().run_until(async {
                let mut tasks = Vec::new();
                for &key in &keys {
                    instrument_with_node_context(
                        NodeTaskContext::new(Some(key), None, None, Vec::new()),
                        async {
                            tasks.push(tokio::task::spawn_local(inherit_node_context(async {
                                tokio::task::yield_now().await;
                                otel_arrow_dfe_telemetry::otel_warn!(
                                    "tls.client_reload.failed",
                                    message = "certificate/key mismatch"
                                );
                            })));
                        },
                    )
                    .await;
                }
                for task in tasks {
                    task.await.expect("background task");
                }
                assert!(node_entity_key().is_none());
            }));
        });
        let mut observed = Vec::new();
        for event in receiver.try_iter() {
            if let ObservedEvent::Log(event) = event {
                assert_eq!(event.record.context.len(), 1);
                observed.push(event.record.context[0]);
            }
        }
        assert_eq!(observed.len(), 2);
        for key in keys {
            assert_eq!(observed.iter().filter(|&&actual| actual == key).count(), 1);
        }
    }

    /// Scenario: a child future is captured outside any node task scope.
    /// Guarantees: the future runs normally without inventing node attribution.
    #[tokio::test]
    async fn inherited_node_context_allows_unscoped_callers() {
        let result = inherit_node_context(async {
            tokio::task::yield_now().await;
            assert!(node_entity_key().is_none());
            42
        })
        .await;
        assert_eq!(result, 42);
    }

    /// Scenario: A pipeline with node and channel telemetry finishes and drops every guard.
    /// Guarantees: All entities and metric sets of the instance, including measurement sets, are
    /// removed. Only the entities that the controller holds are left.
    #[test]
    fn pipeline_cleanup_unregisters_entities() {
        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry.clone());
        let mut pipeline_ctx =
            controller_ctx.pipeline_context_with("group".into(), "pipe".into(), 0, 1, 0);
        let _ = controller_ctx.engine_entity();
        let _ = controller_ctx.core_entity(0, 0);
        let controller_entities = registry.entity_count();

        let instance = crate::testing::register_test_instance(&mut pipeline_ctx).enter();
        let _pipeline_metrics = PipelineMetricsMonitor::new(pipeline_ctx.clone());

        let source_ctx = pipeline_ctx.with_node_context(
            "source".into(),
            "urn:test:receiver:example".into(),
            NodeKind::Receiver,
            HashMap::new(),
        );
        let dest_ctx = pipeline_ctx.with_node_context(
            "dest".into(),
            "urn:test:processor:example".into(),
            NodeKind::Processor,
            HashMap::new(),
        );

        let source_entity_key = source_ctx.register_node_entity();
        let dest_entity_key = dest_ctx.register_node_entity();
        let source_handle =
            NodeTelemetryHandle::new(source_ctx.metrics_registry(), source_entity_key);
        let dest_handle = NodeTelemetryHandle::new(dest_ctx.metrics_registry(), dest_entity_key);
        let source_guard = NodeTelemetryGuard::new(source_handle.clone());
        let dest_guard = NodeTelemetryGuard::new(dest_handle.clone());

        let channel_id: Cow<'static, str> = "chan:pdata".into();
        let out_key = source_ctx.register_node_channel_entity(
            channel_id.clone(),
            "out".into(),
            ChannelKind::Pdata,
            ChannelMode::Local,
            ChannelType::Mpsc,
            ChannelImplementation::Internal,
        );
        source_handle.add_output_channel_key("out".into(), out_key);
        let in_key = dest_ctx.register_node_channel_entity(
            channel_id,
            "input".into(),
            ChannelKind::Pdata,
            ChannelMode::Local,
            ChannelType::Mpsc,
            ChannelImplementation::Internal,
        );
        dest_handle.set_input_channel_key(in_key);
        let ctrl_key = source_ctx.register_node_channel_entity(
            "chan:ctrl".into(),
            "input".into(),
            ChannelKind::Control,
            ChannelMode::Local,
            ChannelType::Mpsc,
            ChannelImplementation::Internal,
        );
        source_handle.set_control_channel_key(ctrl_key);

        let out_metrics =
            source_ctx.register_measurement_metric_set_for_entity::<ChannelSenderMetrics>(out_key);
        source_handle.track_metric_set(out_metrics.metric_set_key());
        let in_metrics =
            dest_ctx.register_measurement_metric_set_for_entity::<ChannelReceiverMetrics>(in_key);
        dest_handle.track_metric_set(in_metrics.metric_set_key());
        let _ = source_handle
            .entity_handle()
            .register_measurement_metric_set_for_entity::<ChannelSenderMetrics>(source_entity_key);
        let _ = dest_handle
            .entity_handle()
            .register_measurement_metric_set_for_entity::<ChannelSenderMetrics>(dest_entity_key);

        // Group, pipeline, instance and runtime, two nodes and three channel ends.
        assert_eq!(registry.entity_count(), controller_entities + 9);
        assert_eq!(registry.metric_set_count(), 6);

        drop(dest_guard);
        drop(source_guard);
        drop(_pipeline_metrics);
        drop(instance);

        assert_eq!(registry.metric_set_count(), 0);
        assert_eq!(registry.entity_count(), controller_entities);
    }

    /// Scenario: Multiple owners request cleanup through the same node telemetry handle.
    /// Guarantees: Repeated cleanup is a no-op and never unregisters a reused entity key.
    #[test]
    fn entity_telemetry_handle_cleanup_is_idempotent() {
        // Handle state is `Rc<RefCell<...>>` so multiple paths can call
        // `cleanup`. Second call must be a no-op; otherwise we'd
        // double-unregister an entity whose key may have been reissued.
        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry.clone());
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("group".into(), "pipe".into(), 0, 1, 0);
        let ext_ctx = pipeline_ctx.extension_context();

        let baseline_entities = registry.entity_count();
        let baseline_metric_sets = registry.metric_set_count();

        let entity_key = ext_ctx.register_extension_entity(
            "idem".into(),
            crate::extension::wrapper::ExtensionVariant::Local,
        );
        let handle = EntityTelemetryHandle::new(ext_ctx.metrics_registry(), entity_key);

        let extra_entity = ext_ctx.register_extension_channel_entity(
            "idem".into(),
            crate::extension::wrapper::ExtensionVariant::Local,
            "ctrl".into(),
            ChannelMode::Local,
            ChannelImplementation::Internal,
        );
        handle.track_entity(extra_entity);
        let _metrics =
            handle.register_measurement_metric_set_for_entity::<ChannelSenderMetrics>(entity_key);

        assert_eq!(registry.entity_count(), baseline_entities + 2);
        assert_eq!(registry.metric_set_count(), baseline_metric_sets + 1);

        let clone = handle.clone();
        clone.cleanup();
        assert_eq!(registry.entity_count(), baseline_entities);
        assert_eq!(registry.metric_set_count(), baseline_metric_sets);

        // Re-register to expose any latent double-unregister.
        let resurrected = ext_ctx.register_extension_entity(
            "resurrected".into(),
            crate::extension::wrapper::ExtensionVariant::Local,
        );
        assert_eq!(registry.entity_count(), baseline_entities + 1);

        let guard = EntityTelemetryGuard::new(handle);
        drop(guard);
        assert_eq!(
            registry.entity_count(),
            baseline_entities + 1,
            "second cleanup must not unregister the resurrected entity"
        );

        let _ = registry.unregister_entity(resurrected);
    }
}
