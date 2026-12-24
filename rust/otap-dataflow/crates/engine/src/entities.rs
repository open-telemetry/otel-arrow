// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The entity types that describe a running engine, and an owner that releases them.

use crate::attributes::{ChannelImplementation, ChannelKind, ChannelMode, ChannelType};
use crate::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_config::node::NodeKind;
use otel_arrow_dfe_telemetry::entity::Entity;
use otel_arrow_dfe_telemetry::registry::{EntityKey, TelemetryRegistryHandle};
use otel_arrow_dfe_telemetry_macros::entity;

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

/// Owns a registered entity and releases it on drop.
///
/// The entity stays registered while metric sets or other entities still refer to it.
#[derive(Debug)]
pub struct EntityOwner {
    registry: TelemetryRegistryHandle,
    key: EntityKey,
}

impl EntityOwner {
    /// Registers a new entity.
    #[must_use]
    pub fn register<E: Entity>(registry: TelemetryRegistryHandle, entity: E) -> Self {
        let key = registry.register_typed_entity(entity, &[]);
        Self { registry, key }
    }

    /// Returns the handle of the entity.
    #[must_use]
    pub const fn key(&self) -> EntityKey {
        self.key
    }
}

impl Drop for EntityOwner {
    fn drop(&mut self) {
        let _ = self.registry.unregister_entity(self.key);
    }
}
