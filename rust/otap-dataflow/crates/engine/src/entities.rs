// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The entity types that describe a running engine, and an owner that releases them.

use crate::attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType};
use crate::entity_context::InstanceScope;
use crate::entity_delete_queue::EntityDeleteQueue;
use crate::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_config::node::NodeKind;
use otel_arrow_dfe_telemetry::entity::Entity;
use otel_arrow_dfe_telemetry::registry::EntityKey;
use otel_arrow_dfe_telemetry_macros::entity;
use std::sync::Arc;

/// The engine process. It is described by the signal resource.
#[entity(type = "engine", resource)]
pub struct Engine {}

/// A NUMA node of the host.
#[entity(type = "numa_node")]
pub struct NumaNode {
    /// NUMA node id, or 0 when it is unknown.
    pub id: u32,
}

/// A CPU core that pipeline instances are placed on.
#[entity(type = "core")]
pub struct Core {
    /// Core id, unique across the host.
    pub id: u32,
    /// The NUMA node of the core.
    #[part_of(NumaNode)]
    pub numa_node: EntityKey,
}

/// A configured group of pipelines.
#[entity(type = "pipeline_group")]
pub struct PipelineGroup {
    /// Pipeline group id.
    pub id: String,
    /// The engine that runs the group.
    #[part_of(Engine)]
    pub engine: EntityKey,
}

/// A configured pipeline, whichever instances currently run it.
#[entity(type = "pipeline", scope_uid)]
pub struct Pipeline {
    /// Pipeline id.
    pub id: String,
    /// The group of the pipeline.
    #[part_of(PipelineGroup)]
    pub pipeline_group: EntityKey,
}

/// One run of a pipeline on one core.
#[entity(type = "pipeline_instance")]
pub struct PipelineInstance {
    /// Deployment generation of the instance.
    pub deployment_generation: u64,
    /// The pipeline that the instance runs.
    #[part_of(Pipeline)]
    pub pipeline: EntityKey,
    /// The core that the instance is placed on.
    #[runs_on(Core)]
    pub core: EntityKey,
}

/// A node of a pipeline instance.
#[entity(type = "node")]
pub struct Node {
    /// Node id.
    pub id: String,
    /// Node URN.
    pub urn: String,
    /// `receiver`, `processor`, or `exporter`.
    pub kind: NodeKind,
    /// The instance that contains the node.
    #[part_of(PipelineInstance)]
    pub pipeline_instance: EntityKey,
}

/// An input or output of a node.
#[entity(type = "port")]
pub struct Port {
    /// Port id.
    pub id: String,
    /// The node of the port.
    #[part_of(Node)]
    pub node: EntityKey,
    /// Set for output ports. Input ports are the target of a channel.
    #[connected_to(Channel)]
    pub channel: Option<EntityKey>,
}

/// A queue between nodes, or the control queue of a node or extension.
#[entity(type = "channel")]
pub struct Channel {
    /// Channel id.
    pub id: String,
    /// `pdata` or `control`.
    pub kind: ChannelKind,
    /// `local` or `shared`.
    pub mode: ChannelMode,
    /// `mpsc` or `mpmc`.
    pub r#type: ChannelType,
    /// `internal`, `tokio`, or `flume`.
    pub r#impl: ChannelImplementation,
    /// The instance that contains the channel.
    #[part_of(PipelineInstance)]
    pub pipeline_instance: EntityKey,
    /// Input ports for pdata channels. Control channels have a single destination,
    /// which is a node or a pipeline extension.
    #[connected_to(Port, Node, PipelineExtension)]
    pub destinations: Vec<EntityKey>,
}

/// A measured section of a pipeline instance.
#[entity(type = "flow")]
pub struct Flow {
    /// Flow id.
    pub id: String,
    /// Id of the node where the flow starts.
    pub start_node: String,
    /// Id of the node where the flow ends.
    pub end_node: String,
    /// Configured purpose of the flow.
    pub purpose: String,
    /// The instance that contains the flow.
    #[part_of(PipelineInstance)]
    pub pipeline_instance: EntityKey,
}

/// The Tokio runtime of a pipeline instance. Each instance creates its own.
#[entity(type = "runtime")]
pub struct Runtime {
    /// The instance that the runtime executes.
    #[part_of(PipelineInstance)]
    pub pipeline_instance: EntityKey,
}

/// An extension of a pipeline instance.
#[entity(type = "pipeline_extension")]
pub struct PipelineExtension {
    /// Extension id.
    pub id: String,
    /// `local` or `shared`. An extension that provides both variants is registered as
    /// two entities.
    pub variant: ExtensionVariant,
    /// The instance that contains the extension.
    #[part_of(PipelineInstance)]
    pub pipeline_instance: EntityKey,
}

/// An extension of the controller.
#[entity(type = "controller_extension")]
pub struct ControllerExtension {
    /// Extension id.
    pub id: String,
    /// The engine that runs the extension.
    #[part_of(Engine)]
    pub engine: EntityKey,
}

/// Every entity type of the engine. These are the scope names of its metrics.
pub const ENTITY_TYPES: &[&str] = &[
    Engine::TYPE,
    NumaNode::TYPE,
    Core::TYPE,
    PipelineGroup::TYPE,
    Pipeline::TYPE,
    PipelineInstance::TYPE,
    Node::TYPE,
    Port::TYPE,
    Channel::TYPE,
    Flow::TYPE,
    Runtime::TYPE,
    PipelineExtension::TYPE,
    ControllerExtension::TYPE,
];

/// Owns a registered entity and queues it for deletion on drop, with everything that is
/// part of it.
///
/// See [`EntityDeleteQueue`] for when it is deleted.
#[derive(Debug)]
pub struct EntityOwner {
    delete_queue: Arc<EntityDeleteQueue>,
    key: EntityKey,
    /// Released after this entity is queued, so that it is deleted later.
    parent: Option<Arc<EntityOwner>>,
}

impl EntityOwner {
    /// Registers a new entity.
    #[must_use]
    pub fn register<E: Entity>(
        delete_queue: Arc<EntityDeleteQueue>,
        entity: E,
        parent: Option<Arc<EntityOwner>>,
    ) -> Self {
        let key = delete_queue.registry().register_entity(entity, &[]);
        Self {
            delete_queue,
            key,
            parent,
        }
    }

    /// Returns the handle of the entity.
    #[must_use]
    pub const fn key(&self) -> EntityKey {
        self.key
    }

    /// Returns the owner of the entity that this one is part of, if it was given.
    #[must_use]
    pub const fn parent(&self) -> Option<&Arc<EntityOwner>> {
        self.parent.as_ref()
    }
}

impl Drop for EntityOwner {
    fn drop(&mut self) {
        self.delete_queue.push(self.key);
    }
}

/// The entities of a pipeline instance that its engine-level metric sets belong to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstanceEntities {
    /// The `pipeline_instance` itself.
    pub instance: EntityKey,
    /// The `runtime` that executes the instance.
    pub runtime: EntityKey,
}

/// Owns the entity of one pipeline instance and queues it for deletion on drop, with
/// everything that is part of it.
///
/// The controller creates it before it spawns the thread of the instance, which then takes
/// it over with [`Self::enter`]. It keeps the owner of the pipeline, so the pipeline and its
/// group stay registered however late the thread starts, and are deleted after the instance.
#[derive(Debug)]
#[must_use = "dropping the owner releases the entities"]
pub struct InstanceOwner {
    instance: EntityOwner,
    runtime: EntityKey,
}

impl InstanceOwner {
    pub(crate) fn register(
        delete_queue: Arc<EntityDeleteQueue>,
        instance: PipelineInstance,
        pipeline: Arc<EntityOwner>,
    ) -> Self {
        let registry = delete_queue.registry().clone();
        let instance = EntityOwner::register(delete_queue, instance, Some(pipeline));
        let runtime = registry.register_entity(
            Runtime {
                pipeline_instance: instance.key(),
            },
            &[],
        );
        Self { instance, runtime }
    }

    /// Returns the handles of the owned entities.
    #[must_use]
    pub const fn entities(&self) -> InstanceEntities {
        InstanceEntities {
            instance: self.instance.key(),
            runtime: self.runtime,
        }
    }

    /// Attributes the telemetry of the current thread to the instance until the returned
    /// scope is dropped, which also releases the entities.
    pub fn enter(self) -> InstanceScope {
        InstanceScope::new(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ControllerContext;
    use crate::control_plane_metrics::{
        PipelineCompletionMetricsState, RuntimeControlMetricsState,
    };
    use crate::engine_metrics::EngineMetricsMonitor;
    use crate::entity_context::instance_entity_key;
    use crate::pipeline_metrics::PipelineMetricsMonitor;
    use otel_arrow_dfe_config::policy::MetricLevel;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use std::collections::BTreeMap;
    use std::sync::mpsc;
    use std::time::Duration;

    const INSTANCE_SCOPE: &[&str] = &[
        "core.id=3",
        "numa_node.id=1",
        "pipeline.id=pipe",
        "pipeline.uid=<uid>",
        "pipeline_group.id=group",
        "pipeline_instance.deployment_generation=7",
    ];

    /// The sorted scope attributes of every registered metric set, without the random uid.
    fn metric_set_scopes(
        registry: &TelemetryRegistryHandle,
    ) -> BTreeMap<&'static str, Vec<String>> {
        let mut scopes = BTreeMap::new();
        registry.visit_current_metrics_with_zeroes(
            |descriptor, attributes, _| {
                let mut scope: Vec<_> = attributes
                    .iter_attributes()
                    .map(|(key, value)| match key {
                        "pipeline.uid" => format!("{key}=<uid>"),
                        _ => format!("{key}={}", value.to_string_value()),
                    })
                    .collect();
                scope.sort();
                let _ = scopes.insert(descriptor.name, scope);
            },
            true,
        );
        scopes
    }

    fn pipeline_context(controller: &ControllerContext) -> crate::context::PipelineContext {
        controller.pipeline_context_with_placement("group".into(), "pipe".into(), 3, 1, 0, 7, 1)
    }

    /// Scenario: the engine and pipeline monitors register their metric sets.
    /// Guarantees: engine sets have an empty scope, and the sets of the instance and of its
    /// runtime carry the identity of the instance and of everything it is part of or runs on.
    #[test]
    fn engine_level_metric_sets_have_the_scope_of_their_entity() {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry.clone());
        let (_metrics_rx, reporter) = MetricsReporter::create_new_and_receiver(16);
        let _engine = EngineMetricsMonitor::new(
            registry.clone(),
            controller.engine_entity(),
            reporter.clone(),
            controller.memory_pressure_state(),
        );
        let mut context = pipeline_context(&controller);
        let _instance = crate::testing::register_test_instance(&mut context);
        let _control =
            RuntimeControlMetricsState::new(&context, reporter.clone(), MetricLevel::Basic, 0, 0);
        let _completion =
            PipelineCompletionMetricsState::new(&context, reporter, MetricLevel::Basic);
        let _pipeline = PipelineMetricsMonitor::new(context);

        let scopes = metric_set_scopes(&registry);

        for set in ["engine", "engine.console_output"] {
            assert!(scopes[set].is_empty(), "{set}: {:?}", scopes[set]);
        }
        for set in [
            "pipeline",
            "pipeline.completion",
            "pipeline.runtime_control",
            "tokio.runtime",
        ] {
            assert_eq!(scopes[set], INSTANCE_SCOPE, "{set}");
        }
    }

    /// Scenario: the pipeline entity is released, as after a failed create, before the thread
    /// of the instance starts to run.
    /// Guarantees: the thread still registers metric sets with the full scope, its logs are
    /// attributed to the instance, and leaving the scope releases every entity.
    #[test]
    fn instance_of_a_late_thread_outlives_the_pipeline_owner() {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry.clone());
        // The controller keeps the engine and core entities, so register them before counting.
        let _ = controller.engine_entity();
        let core = controller.core_entity(3, 1);
        let before = registry.entity_count();
        let mut context = pipeline_context(&controller);
        let (start_tx, start_rx) = mpsc::channel::<InstanceOwner>();
        let thread_registry = registry.clone();

        // Releases its parents before it returns.
        let instance = crate::testing::register_test_instance(&mut context);
        let key = instance.entities().instance;
        let thread = std::thread::spawn(move || {
            let instance = start_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("the instance should be handed over")
                .enter();
            let monitor = PipelineMetricsMonitor::new(context);
            assert_eq!(instance_entity_key(), Some(key));
            let scopes = metric_set_scopes(&thread_registry);
            drop(monitor);
            drop(instance);
            assert_eq!(instance_entity_key(), None);
            scopes
        });
        start_tx.send(instance).expect("the thread should wait");
        let scopes = thread.join().expect("the thread should not panic");

        assert_eq!(scopes["pipeline"], INSTANCE_SCOPE);
        assert_eq!(registry.entity_count(), before);
        assert!(registry.entity(core).is_some());
    }
}
