// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Thread/task-local storage for entity keys used by our internal telemetry instrumentation
//! to associate metrics and events with the correct pipeline instance, node or extension entity.

use crate::entities::InstanceOwner;
use otel_arrow_dfe_config::PortName;
use otel_arrow_dfe_telemetry::metrics::{
    MeasurementMetricSet, MeasurementMetricSetHandler, MetricSet, MetricSetHandler,
    MetricSetRegistrar, RegistrationMetricSetHandler,
};
use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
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
    /// Task-local context for nodes and extensions, including entity keys and telemetry handle.
    /// This task local can be used by our internal telemetry instrumentation to associate metrics
    /// and events with the correct entity. Extensions only set the entity.
    static NODE_TASK_CONTEXT: NodeTaskContext;
}

/// Per-task snapshot for fast lookups.
/// Separate from NodeTelemetryState to avoid RefCell borrows on hot paths during node execution.
#[derive(Clone, Debug)]
pub(crate) struct NodeTaskContext {
    telemetry_handle: Option<NodeTelemetryHandle>,

    /// Entity of this node or extension task.
    entity_key: Option<EntityKey>,
}

impl NodeTaskContext {
    pub(crate) const fn new(
        entity_key: Option<EntityKey>,
        telemetry_handle: Option<NodeTelemetryHandle>,
    ) -> Self {
        Self {
            entity_key,
            telemetry_handle,
        }
    }
}

/// Returns the entity key of the node or extension that runs the current task, if set.
#[inline]
#[must_use]
pub fn task_entity_key() -> Option<EntityKey> {
    NODE_TASK_CONTEXT
        .try_with(|ctx| ctx.entity_key)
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

/// Runs the given future with the entity of an extension as the context of its logs.
pub fn instrument_with_extension_entity<F: Future>(
    entity_key: EntityKey,
    fut: F,
) -> impl Future<Output = F::Output> {
    instrument_with_node_context(NodeTaskContext::new(Some(entity_key), None), fut)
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

/// Telemetry handle for a single extension variant instance.
///
/// Metric sets registered through this handle belong to the extension's entity, and are
/// removed together with it.
#[derive(Debug)]
pub struct ExtensionTelemetryHandle {
    registry: TelemetryRegistryHandle,
    entity_key: EntityKey,
}

impl ExtensionTelemetryHandle {
    pub(crate) const fn new(registry: TelemetryRegistryHandle, entity_key: EntityKey) -> Self {
        Self {
            registry,
            entity_key,
        }
    }

    /// Returns the entity key of the extension.
    #[must_use]
    pub const fn entity_key(&self) -> EntityKey {
        self.entity_key
    }

    /// Registers a metric set on this extension entity.
    #[must_use]
    pub fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<T> {
        self.registry
            .register_metric_set_for_entity::<T>(self.entity_key)
    }

    /// Registers a registration-attributed metric set on this extension entity.
    #[must_use]
    pub fn register_registration_metric_set<
        T: RegistrationMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MetricSet<T> {
        self.registry
            .register_metric_set_with_registration_attributes_for_entity::<T>(
                self.entity_key,
                registration_attrs,
            )
    }

    /// Registers a measurement metric set on this extension entity.
    #[must_use]
    pub fn register_measurement_metric_set<T: MeasurementMetricSetHandler + Debug + Send + Sync>(
        &self,
    ) -> MeasurementMetricSet<T> {
        self.registry
            .register_metric_set_with_measurement_attributes_for_entity::<T>(self.entity_key)
    }

    /// Registers a metric set with registration and measurement attributes on
    /// this extension entity.
    #[must_use]
    pub fn register_registration_and_measurement_metric_set<
        T: RegistrationMetricSetHandler + MeasurementMetricSetHandler + Debug + Send + Sync,
    >(
        &self,
        registration_attrs: &T::RegistrationAttributes,
    ) -> MeasurementMetricSet<T> {
        self.registry
            .register_metric_set_with_registration_and_measurement_attributes_for_entity::<T>(
                self.entity_key,
                registration_attrs,
            )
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

/// The connected ports of a node.
#[derive(Default)]
struct NodePorts {
    has_input: bool,
    outputs: Vec<PortName>,
}

/// Handle for per-node telemetry state: the entity and the connected ports of the node.
#[doc(hidden)]
#[derive(Clone)]
pub struct NodeTelemetryHandle {
    registry: TelemetryRegistryHandle,
    entity_key: EntityKey,
    ports: Rc<RefCell<NodePorts>>,
}

impl Debug for NodeTelemetryHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeTelemetryHandle")
            .field("entity_key", &self.entity_key)
            .finish()
    }
}

impl NodeTelemetryHandle {
    pub(crate) fn new(registry: TelemetryRegistryHandle, entity_key: EntityKey) -> Self {
        Self {
            registry,
            entity_key,
            ports: Rc::new(RefCell::new(NodePorts::default())),
        }
    }

    pub(crate) fn entity_key(&self) -> EntityKey {
        self.entity_key
    }

    pub(crate) fn register_metric_set<T: MetricSetHandler + Default + Debug + Send + Sync>(
        &self,
    ) -> MetricSet<T> {
        self.registry
            .register_metric_set_for_entity::<T>(self.entity_key)
    }

    /// Marks the input of the node as connected, by however many channels.
    pub(crate) fn connect_input(&self) {
        self.ports.borrow_mut().has_input = true;
    }

    /// Adds a connected output port. Every port is added once.
    pub(crate) fn connect_output(&self, port: PortName) {
        self.ports.borrow_mut().outputs.push(port);
    }

    pub(crate) fn has_connected_input(&self) -> bool {
        self.ports.borrow().has_input
    }

    pub(crate) fn connected_outputs(&self) -> Vec<PortName> {
        self.ports.borrow().outputs.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType};
    use crate::channel_metrics::{ChannelQueueMetrics, ChannelSenderMetrics};
    use crate::context::ControllerContext;
    use crate::pipeline_metrics::PipelineMetricsMonitor;
    use otel_arrow_dfe_config::node::NodeKind;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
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
            || task_entity_key().into_iter().collect(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        setup.with_subscriber(|| {
            runtime.block_on(tokio::task::LocalSet::new().run_until(async {
                let mut tasks = Vec::new();
                for &key in &keys {
                    instrument_with_node_context(NodeTaskContext::new(Some(key), None), async {
                        tasks.push(tokio::task::spawn_local(inherit_node_context(async {
                            tokio::task::yield_now().await;
                            otel_arrow_dfe_telemetry::otel_warn!(
                                "tls.client_reload.failed",
                                message = "certificate/key mismatch"
                            );
                        })));
                    })
                    .await;
                }
                for task in tasks {
                    task.await.expect("background task");
                }
                assert!(task_entity_key().is_none());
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
            assert!(task_entity_key().is_none());
            42
        })
        .await;
        assert_eq!(result, 42);
    }

    /// Scenario: A pipeline instance with node and channel telemetry is dropped while its metrics
    /// monitor still exists.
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

        let channel = |id: &str, kind, destinations| {
            pipeline_ctx.register_channel_entity(
                id.into(),
                kind,
                ChannelMode::Local,
                ChannelType::Mpsc,
                ChannelImplementation::Internal,
                destinations,
            )
        };
        let _ = channel(
            "node:source:control",
            ChannelKind::Control,
            vec![source_entity_key],
        );
        let input = pipeline_ctx.register_port_entity("input", dest_entity_key, None);
        let pdata = channel("pdata", ChannelKind::Pdata, vec![input]);
        let _ = pipeline_ctx.register_port_entity("out", source_entity_key, Some(pdata));
        let _ = pipeline_ctx.register_metric_set_for_entity::<ChannelQueueMetrics>(pdata);
        for node in [source_entity_key, dest_entity_key] {
            let _ = registry
                .register_metric_set_with_measurement_attributes_for_entity::<ChannelSenderMetrics>(
                    node,
                );
        }

        // Group, pipeline, instance and runtime, two nodes, two ports and two channels.
        assert_eq!(registry.entity_count(), controller_entities + 10);
        assert_eq!(registry.metric_set_count(), 5);

        // The components keep their metric sets, which does not keep the entities.
        drop(instance);

        assert_eq!(registry.metric_set_count(), 0);
        assert_eq!(registry.entity_count(), controller_entities);
    }
}
