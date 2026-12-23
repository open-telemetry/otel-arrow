---
Proposal Name: entity-modeling
Start Date: 2026-11-12
RFC PR: open-telemetry/otel-arrow#4798
Tracking Issue: open-telemetry/otel-arrow#0000
---

# RFC 0012: Entity Modeling

## Summary

The Dataflow Engine (DFE) is made of runtime components such as pipelines,
nodes, and channels that are naturally described as entities. This RFC defines a
DFE entity model and how the DFE communicates it through OpenTelemetry signals
and its admin APIs.

For the sake of completeness, this RFC consolidates some information already
present about entities in the following documents:

- DFE: [Entity model][dfe-entity-model], [Attributes
  guide][dfe-attributes-guide], [Events guide][dfe-events-guide], and
  [Implementation gaps][dfe-implementation-gaps]
- OpenTelemetry: [Entity data model][otel-entity-data-model], [Entity
  events][otel-entity-events], and [Entity propagation][otel-entity-propagation]

## Motivation

### Context

The DFE observability model centers around two key ideas - Entities and
multivariate metric sets. All telemetry signals are associated with an entity
which is a projection of some runtime component of the DFE, collectively
referred to as the DFE Entity Model. Some entities have status information
available through the `/api/v1/status` admin endpoint. Metrics are multivariate
and grouped into sets with common attributes. Today, these metrics sets are
mapped to opentelemetry instrumentation scopes.

This model works well, but the current implementation is not without some
shortcomings:

- Relationships between entities are often modeled as new entities entirely,
  such as in the case of `NodeWithTopicAttributeSet` or
  `NodeWithProtocolAttributeSet`.
- There is a missed opportunity to assign Entities rather than Metric Sets to
  scopes. When taken together with a few modeling refactors, collapsing all
  signals for a scope into each entity saves 24-42% of raw OTLP internal
  telemetry bytes (10-32% after gzip), depending on the workload, without any
  loss in fidelity
- The full list of DFE Entities are not explicitly communicated by existing APIs
  and can only be rebuilt from telemetry signals combined with a priori
  knowledge of the DFE's Entity Model. This also extends to identifying the
  entity associated with a Signal.
- Entity status information is available in a bespoke format and not exported
  through the Internal Telemetry System (ITS).
- Entity lifecycle information (creates, deletes) is unaccounted for.
- Some entities are lacking necessary identifying information, for example a
  pipeline which is deleted and recreated under the same group and name shares
  all identifiers with the previous pipeline, even if it's completely different.

Additionally, OpenTelemetry is in the process of defining entities. The natural
thing to do is to align the DFE model with the OTel model as much as possible.

### Goals

Define an efficient, simple entity model and corresponding entity APIs for the
DFE with the following characteristics:

- Entity types and their relationships are explicitly modeled and exposed for
  consumption
- Scope and data point attributes for signals are derived via simple rules on
  the model in a way that minimizes telemetry volume while maintaining fidelity
  of information
- The Entity Model aligns with the OTel entity model as it exists (and is
  predicted to), to the extent possible

## Guide-level explanation

### Ambient and internal entities

The DFE distinguishes between two kinds of entities:

- Ambient - Entities that define the environment the DFE runs in: the host,
  container, process, service instance, NUMA nodes, cores, and so on. The DFE
  does not create or own them. They are discovered by resource detectors or the
  engine, provided through [entity propagation][otel-entity-propagation]
  (`OTEL_ENTITIES`), or configured explicitly under `engine.telemetry.resource`.
- Internal - Entities that are created, owned, and deleted by the DFE: the
  engine, pipeline groups, pipelines, pipeline instances, nodes, ports,
  channels, flows, extensions, and runtimes.

### DFE entity model

The DFE entity model describes internal entities, along with the ambient
entities they have relationships with, such as cores. The DFE keeps a registry
of these entities. Each entity is described by a small set of common fields and
every other representation in this RFC (signal resources and scopes, data point
attributes, entity events, and the `/api/v1/entities` API) is a projection of
these fields.

Example engine entity types are below, the meaning of various properties is
explained in future sections.

| Type                   | Uid on scope | `part_of`           | Other relationships                                    | Description                                                                                    |
| ---------------------- | ------------ | ------------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| `engine`               | resource     |                     |                                                        | The DFE instance running inside a process. Root of all internal entities.                      |
| `controller_extension` | no           | `engine`            |                                                        | An extension run by the engine's controller.                                                   |
| `pipeline_group`       | no           | `engine`            |                                                        | A named group of pipelines.                                                                    |
| `pipeline`             | yes          | `pipeline_group`    |                                                        | A logical pipeline as defined in configuration. Survives rollouts, resizes, and replacements.  |
| `pipeline_instance`    | no           | `pipeline`          | `runs_on` `core`                                       | A runtime instance of a logical pipeline. Replaced on every rollout that changes the pipeline. |
| `pipeline_extension`   | no           | `pipeline_instance` |                                                        | An extension running inside a pipeline instance.                                               |
| `runtime`              | no           | `pipeline_instance` |                                                        | The async runtime that executes a pipeline instance, on a thread of its own.                   |
| `node`                 | no           | `pipeline_instance` |                                                        | A receiver, processor, or exporter running inside a pipeline instance.                         |
| `port`                 | no           | `node`              | `connected_to` `channel` (output ports)                | An output port of a node, or its single input port named `input`.                              |
| `channel`              | no           | `pipeline_instance` | `connected_to` `port`, `node`, or `pipeline_extension` | A resolved runtime channel (one queue).                                                        |
| `flow`                 | no           | `pipeline_instance` |                                                        | A configured range of nodes whose input, output, and drops are measured as one unit.           |
| `numa_node` (ambient)  | no           |                     |                                                        | A NUMA node of the host.                                                                       |
| `core` (ambient)       | no           | `numa_node`         |                                                        | A CPU core that pipeline instances are placed on.                                              |

#### Containment chain

DFE Entities form a hierarchy of containment where one entity is `part_of`
another. This containment tree is rooted at the engine and every other internal
entity has exactly one containing entity.

```text
engine
  +-- controller_extension
  +-- pipeline_group
        +-- pipeline
              +-- pipeline_instance
                    +-- node
                    |     +-- port
                    +-- channel
                    +-- flow
                    +-- pipeline_extension
                    +-- runtime
```

The engine has no `part_of` relationship of its own. The ambient entities it
runs in (host, process, service instance, and so on) are described by the
[resource](#resource) instead.

The **containment chain** of an entity is the path from the engine to that
entity. For example the containment chain for a node is
`engine -> pipeline_group -> pipeline -> pipeline_instance -> node`.

#### Entity fields

All DFE entities have the following fields:

| Field           | Description                                                                                                |
| --------------- | ---------------------------------------------------------------------------------------------------------- |
| `type`          | The kind of entity, e.g. `node`. Multi-word types are joined with an underscore, e.g. `pipeline_instance`. |
| `uid`           | A [UUID v7][uuid-v7] assigned when the entity is created. The engine's only identity for the entity.       |
| `attributes`    | Key/value pairs that never change during the lifetime of the entity.                                       |
| `relationships` | Typed, directed edges to other entities, referenced by `uid`.                                              |

Since UUID v7 embeds a millisecond timestamp, consumers can also approximately
order entities by creation time.

#### Attributes

Attributes are properties about entities defined per entity type. For example,
most entities have a navigational `id` attribute.

Within the entity model, and in `/api/v1/entities`, attribute keys are not
prefixed. When projected onto a signal, a key is prefixed with the entity type:
the `id` of a `port` becomes `port.id`, and the `uid` of a `pipeline` becomes
`pipeline.uid`. See [Signal modeling](#signal-modeling).

#### Relationships

Relationships describe how one entity relates to another. Example relationships:

| Relationship   | Targets     | Projected onto   | Meaning                                      |
| -------------- | ----------- | ---------------- | -------------------------------------------- |
| `part_of`      | Exactly one | Scope attributes | The source is contained by the target.       |
| `runs_on`      | Exactly one | Scope attributes | The source is placed on the target resource. |
| `member_of`    | Exactly one | Scope attributes | The source is a member of the target group.  |
| `connected_to` | Any number  | Not projected    | Data flows from the source to the target.    |

Relationships never change during the lifetime of an entity. When a relationship
would change, the entity is replaced by a new one. For example, moving a
pipeline to a different core creates a new pipeline instance.

Projection is recursive. The source receives the target's attributes and
everything projected onto the target. For example, a pipeline instance that
`runs_on` a core carries `core.id` and, because the core is `part_of` a NUMA
node, `numa_node.id`. The following rules apply:

- Projection stops at entities on the [resource](#resource). Their attributes
  already apply to every signal, so `engine.uid` is not projected onto scopes
  even though a pipeline group is `part_of` the engine.
- A target reached through more than one path is projected once.
- Reaching two different targets of the same type is an error, because their
  keys would collide. It is rejected when the entity is registered; release
  builds then project only the first (see [Entity registry](#entity-registry)).

### Signal modeling

#### Resource

The resource carries the entities shared by every signal the DFE emits: the
ambient entities that contain the engine, plus the `engine` itself. Every signal
the DFE emits shares the same resource. Ambient entities that are not shared by
every signal, such as cores, are not on the resource.

The `Resource` contains the union of the attributes of all resource entities.
Each one is described with an [`EntityRef`][otlp-entity-ref] in
`Resource.entity_refs`. An entity ref names the entity type and lists which keys
in `Resource.attributes` are identifying and which are descriptive.

```text
Resource:
  attributes:
    host.id: 9f2c...
    host.name: edge-01
    service.name: otap-dataflow
    service.instance.id: 0b9e...
    engine.uid: 0193a1c2-...
  entity_refs:
    - type: host
      id_keys: [host.id]
      description_keys: [host.name]
    - type: service.instance
      id_keys: [service.name, service.instance.id]
    - type: engine
      id_keys: [engine.uid]
```

#### Scope

Every signal belongs to exactly one internal entity modeled on instrumentation
scope. For metrics, the scope name is the type of the entity the signal belongs
to, and all metric sets registered to an entity are merged under one scope when
reported.

The scope's attributes are derived from three places:

1. all of its `attributes`
2. its `uid`, if its type declares `scope_uid`
3. everything projected from its `part_of`, `runs_on` and `member_of` targets,
   as described in [Relationships](#relationships).

A type declares `scope_uid` when its other scope attributes cannot distinguish
an entity from an earlier, unrelated one. Only `pipeline` does so initially,
since a pipeline that is deleted and recreated under the same name may be
completely different. Entities contained in a pipeline inherit `pipeline.uid`.

For example, a metric from any of a node's metric sets carries:

```text
InstrumentationScope:
  name: node
  attributes:
    # pipeline_group
    pipeline_group.id: ingest

    # pipeline (scope_uid)
    pipeline.uid: 0193a1c3-...
    pipeline.id: otlp_to_kafka

    # pipeline_instance
    pipeline_instance.deployment_generation: 2
    numa_node.id: 0       # pipeline_instance runs_on core, part_of numa_node
    core.id: 3            # pipeline_instance runs_on core

    # node
    node.id: batch
    node.urn: urn:otel:processor:batch
    node.kind: processor
```

The engine's own metrics and all entity events use a scope named `engine`. This
scope has no attributes because the engine is described by the resource.

User-configured node attributes are reported as they are today, in a single
`custom` map attribute on the node's scope. They apply only to the node's own
signals. Contained entities do not inherit them, and channels do not carry the
custom attributes of the nodes they connect.

Scopes are never merged by comparing attributes, so two entities with equal
scope attributes are reported as two equal scopes. This is expected for a short
time when a new pipeline instance has the same `pipeline.uid`, generation, and
core as one that is still finishing, e.g. after a quick resize down and up, or
after a rollback. It lasts until the final export of the old instance, or for
about `metric_unregister_grace_period` when that is set (default `0s`).

During that time, OTLP reports both scopes. Today it merges such metric sets by
adding their counters and keeping the last gauge value. Prometheus text has no
separate scopes, so a scrape contains repeated samples with the same labels, as
it already does today.

Logs are an exception to the scope name rule. A log's scope attributes are those
of the entity it was emitted from, but its scope name remains the log target
(the emitting module) as it is today. See [Unresolved
questions](#unresolved-questions).

#### Data point attributes

Data point attributes are derived exclusively from Metric Sets including:

- Registration attributes - Fixed when a metric set is registered. These are
  used to identify the peer when a metric measures one end of a connection, or
  to describe a property that only some entities of a type have, such as the
  topic of a topic receiver.
- Measurement attributes - Chosen per recording, e.g. `signal` or `outcome`.

An attribute key may only come from one source, and may not repeat a scope
attribute. Conflicts are rejected when the metric set is registered.

A metric set can be registered more than once on the same entity, as long as
each registration has different registration attribute values. All registrations
contribute data points to the same metrics.

A registration is a duplicate, and is rejected, when the entity already has a
metric with the same full name and the same registration attribute values, since
the resulting data points would be indistinguishable. Metric names are compared
because several Rust types may share one metric set name. A metric set that is
unregistered but waiting for its last export does not count.

Rejecting a registration means a panic in debug builds and tests. Release builds
log an error and export the metric set unchanged. Duplicate metric sets are
exported separately, without being merged. A colliding key is kept in both
places, because dropping a measurement key would make distinct data points
identical.

Part of this RFC is to propose changes to metric sets by moving scope attributes
to data points which enables the merging of scopes per entity.

For example, a channel should own its queue state and the send and receive
metrics of each of its ports. Queue depth and capacity are reported once per
channel. Each sending port registers the channel's sender metrics with its
`node.id` and `port.id` as registration attributes which are placed on
datapoints rather than scope.

```text
InstrumentationScope:
  name: channel
  attributes:
    ...
    pipeline_instance.deployment_generation: 2
    numa_node.id: 0       # pipeline_instance runs_on core, part_of numa_node
    core.id: 3            # pipeline_instance runs_on core
    channel.id: hyperedge:5c1f...
Metric: channel.sender.messages
  DataPoint attributes:
    node.id: batch        # registration attribute
    port.id: default      # registration attribute
    signal: logs          # measurement attribute
    outcome: success      # measurement attribute
```

Note: The existing implementation registers each end of a channel as a separate
entity, and every receiving end reports the shared queue depth. A channel with
three destinations reports the same queue depth three times.

The same pattern applies to the other metrics that involve more than one entity:

- **Ports:** A node's input and output metrics (`node.input.*`, `node.output.*`,
  and `node.completion.duration`) belong to the node, not to its ports or
  channels. Metrics that are measured per output port have `port.id` as a
  registration attribute. Ports own no metrics; they exist to describe the
  topology.
- **Control channels:** A control channel delivers to exactly one node or
  extension, which it is `connected_to`. The `id` of a node's control channel is
  `<node>:control`, so its metrics need no registration attributes. The `id` of
  an extension's control channel is `extension:<extension>:control`. The local
  and shared variants of an extension have separate control channels, which
  share this `id` and differ in `channel.mode`. Their metrics have
  `pipeline_extension.id` and `pipeline_extension.variant` as registration
  attributes.
- **Flows:** A flow's metrics belong to the `flow`. Dropped items have the
  `node.id` of the node that dropped them as a registration attribute.

Some metric sets today are registered on an entity that combines a node with one
of its configuration properties, such as `NodeWithTopicAttributeSet` and
`NodeWithProtocolAttributeSet`. These metrics belong to the node, and the
property becomes a registration attribute:

- `topic` on the receiver and exporter metrics of topic nodes.
- `protocol` on the `receiver.received` and `receiver.processing` metrics of
  syslog receivers.

This includes metric sets whose type is shared by all receivers or exporters,
such as `receiver.received`. Only the nodes that have the property add the
attribute; it is absent everywhere else:

```text
OTLP receiver:    receiver.received.messages {signal: logs, outcome: success}
Topic receiver:   receiver.received.messages {signal: logs, outcome: success, topic: events}
Syslog receiver:  receiver.received.messages {signal: logs, outcome: success, protocol: tcp}
```

The attribute is needed on the shared metrics because the node's own metric sets
do not reliably report it. For example, `receiver.topic` counts lag and
backpressure, and is usually not exported for a healthy receiver.

### Entity Events

Signals give each internal entity's scope attributes, but they do not handle:

- Entities that have no signals of their own, such as ports
- Status
- Explicit relationships, including other than containment
- Lifecycle events such as an explicit create or delete

The DFE reports these using OpenTelemetry [entity events][otel-entity-events].
Entity events are log records with a well-known `EventName`, and they flow
through the ITS logs pipeline like any other DFE log.

Entity events are emitted for **internal entities** only. Ambient entities are
owned by other observers (the OpenTelemetry SDK, a host agent, an orchestrator),
and the internal telemetry system does not have insight into their state.

#### Entity state events

The DFE may emit an `entity.state` event for an internal entity when:

- the entity is created,
- its status changes, or
- the periodic report interval elapses (see
  [Periodic emission](#periodic-emission)).

Each event carries the complete current state of the entity:

- `entity.type` and `entity.id`,
- `entity.description`, containing the entity's attributes and its status,
- `entity.relationships`, and
- `entity.report.interval`.

For example, a pipeline instance:

```text
LogRecord:
  EventName: entity.state
  Attributes:
    entity.type: pipeline_instance
    entity.id:
      pipeline_instance.uid: 0193a1d7-...
    entity.description:
      deployment_generation: 2
      phase: Running                 # status
      conditions: [...]              # status
    entity.relationships:
      - relationship.type: part_of
        entity.type: pipeline
        entity.id:
          pipeline.uid: 0193a1c3-...
      - relationship.type: runs_on
        entity.type: core
        entity.id:
          core.uid: 0193a1b0-...
    entity.report.interval: 60
```

How an entity's `uid` and attributes map onto `entity.id` and
`entity.description` is an [unresolved question](#unresolved-questions).

Resource attributes are not represented here and entity events inherit the
resource attributes from the signal resource they are contained within.

#### Entity delete events

When an internal entity is removed, the DFE emits an `entity.delete` event with
its `entity.type`, its `entity.id`, and an `entity.delete.reason`. Possible
reasons include:

| Reason     | Example                                                                        |
| ---------- | ------------------------------------------------------------------------------ |
| `deleted`  | A pipeline or pipeline group was removed from configuration.                   |
| `replaced` | A pipeline instance was superseded by a newer deployment generation.           |
| `scaled`   | A pipeline instance was removed because the pipeline's core allocation shrank. |
| `failed`   | A pipeline instance stopped because of an unrecoverable error.                 |
| `shutdown` | The engine is shutting down.                                                   |

Deleting an entity implicitly deletes all relationships that involve it.

Note that the OpenTelemetry specification [does not
guarantee][otel-entity-delete] that delete events are delivered. For example,
they are lost if the process crashes. Consumers must also expire entities whose
state events stop arriving, using the last reported `entity.report.interval`.

#### Entity relationships

Relationships are reported in the `entity.relationships` attribute of the state
event of their source entity. OpenTelemetry recommends placing a relationship on
the entity with the [shorter lifespan or higher
churn][otel-relationship-placement], so that creating or deleting short-lived
entities does not force state events for long-lived ones.

The relationships in [DFE entity model](#dfe-entity-model) generally follow this
rule: a contained entity never outlives its container, a pipeline instance never
outlives its core, and ports and channels share the lifetime of their pipeline
instance.

Channels report the actual runtime channels after connections are merged, so
these relationships describe the topology the engine runs, not the configuration
as written.

#### Periodic emission

Periodic state events are the liveness signal for internal entities. They also
recover from lost events. The ITS configuration gets a new setting:

```yaml
engine:
  telemetry:
    entities:
      # Interval between periodic entity.state events for each entity.
      # 0 disables periodic emission; state events are then emitted only on
      # creation and state change, and delete events on removal.
      report_interval: 60s
```

The configured value is reported in each state event as
`entity.report.interval`. A value of `0` matches the OpenTelemetry meaning: no
periodic state events will be sent.

### `/api/v1/entities`

A new `/api/v1/entities` admin endpoint returns every entity in the registry as
a stream of JSON objects separated by newlines, one per entity. Each object is a
flat record of the entity's [entity fields](#entity-fields), with a single
attribute map and relationships referencing their target by `uid`. Attribute
keys are not prefixed with the entity type. Status is not included and remains
available through `/api/v1/status`.

An entity is listed until its last reference is released (see
[Entity registry](#entity-registry)). A stopped pipeline instance therefore
remains listed while its metrics wait for a last export or a grace period.

For a pipeline `main` with a receiver `recv` connected to an exporter `exp`
(abridged; the `runtime` and the control channels are omitted):

```json
{
  "type": "engine",
  "uid": "0193a1c0-...",
  "attributes": {},
  "relationships": []
}
{
  "type": "numa_node",
  "uid": "0193a1c1-...",
  "attributes": {
    "id": 0
  },
  "relationships": []
}
{
  "type": "core",
  "uid": "0193a1c2-...",
  "attributes": {
    "id": 3
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c1-..." }
  ]
}
{
  "type": "pipeline_group",
  "uid": "0193a1c3-...",
  "attributes": {
    "id": "default"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c0-..." }
  ]
}
{
  "type": "pipeline",
  "uid": "0193a1c4-...",
  "attributes": {
    "id": "main"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c3-..." }
  ]
}
{
  "type": "pipeline_instance",
  "uid": "0193a1c5-...",
  "attributes": {
    "deployment_generation": 2
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c4-..." },
    { "type": "runs_on", "uid": "0193a1c2-..." }
  ]
}
{
  "type": "node",
  "uid": "0193a1c6-...",
  "attributes": {
    "id": "recv",
    "urn": "urn:otel:receiver:otlp",
    "kind": "receiver"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c5-..." }
  ]
}
{
  "type": "port",
  "uid": "0193a1c7-...",
  "attributes": {
    "id": "default"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c6-..." },
    { "type": "connected_to", "uid": "0193a1ca-..." }
  ]
}
{
  "type": "node",
  "uid": "0193a1c8-...",
  "attributes": {
    "id": "exp",
    "urn": "urn:otel:exporter:otlp_grpc",
    "kind": "exporter"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c5-..." }
  ]
}
{
  "type": "port",
  "uid": "0193a1c9-...",
  "attributes": {
    "id": "input"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c8-..." }
  ]
}
{
  "type": "channel",
  "uid": "0193a1ca-...",
  "attributes": {
    "id": "hyperedge:5c1f...",
    "kind": "pdata",
    "mode": "local",
    "type": "mpsc",
    "impl": "internal"
  },
  "relationships": [
    { "type": "part_of", "uid": "0193a1c5-..." },
    { "type": "connected_to", "uid": "0193a1c9-..." }
  ]
}
```

A hierarchical view is derived by grouping entities on their `part_of`
relationships.

## Reference-level explanation

### Entity declarations

Entity types are declared with an `#[entity]` attribute macro. Fields are either
attributes or relationships. Relationships are marked with their relationship
type and hold the target's `EntityKey`, the handle returned when the target was
registered, which carries its `uid`. Every other field is an attribute. The
`uid` itself is not declared; it is assigned by the registry. The `scope_uid`
flag places the `uid` on scopes (see [Scope](#scope)), and the `resource` flag
places an entity on the signal resource instead of scopes.

```rust
#[entity(type = "engine", resource)]
struct Engine {}

#[entity(type = "numa_node")]
struct NumaNode {
    id: u32,
}

#[entity(type = "core")]
struct Core {
    id: u32,
    #[part_of(NumaNode)]
    numa_node: EntityKey,
}

#[entity(type = "pipeline_group")]
struct PipelineGroup {
    id: String,
    #[part_of(Engine)]
    engine: EntityKey,
}

#[entity(type = "pipeline", scope_uid)]
struct Pipeline {
    id: String,
    #[part_of(PipelineGroup)]
    pipeline_group: EntityKey,
}

#[entity(type = "pipeline_instance")]
struct PipelineInstance {
    deployment_generation: u64,
    #[part_of(Pipeline)]
    pipeline: EntityKey,
    #[runs_on(Core)]
    core: EntityKey,
}

#[entity(type = "node")]
struct Node {
    id: String,
    urn: String,
    /// `receiver`, `processor`, or `exporter`.
    kind: NodeKind,
    #[part_of(PipelineInstance)]
    pipeline_instance: EntityKey,
}

#[entity(type = "port")]
struct Port {
    id: String,
    #[part_of(Node)]
    node: EntityKey,
    /// Set for output ports; input ports are the target of a channel.
    #[connected_to(Channel)]
    channel: Option<EntityKey>,
}

#[entity(type = "channel")]
struct Channel {
    id: String,
    /// `pdata` or `control`.
    kind: ChannelKind,
    /// `local` or `shared`.
    mode: ChannelMode,
    /// `mpsc` or `mpmc`.
    r#type: ChannelType,
    /// `internal`, `tokio`, or `flume`.
    r#impl: ChannelImplementation,
    #[part_of(PipelineInstance)]
    pipeline_instance: EntityKey,
    /// Input ports for pdata channels. Control channels have a single
    /// destination, which is a node or a pipeline extension.
    #[connected_to(Port, Node, PipelineExtension)]
    destinations: Vec<EntityKey>,
}

#[entity(type = "flow")]
struct Flow {
    id: String,
    start_node: String,
    end_node: String,
    purpose: String,
    #[part_of(PipelineInstance)]
    pipeline_instance: EntityKey,
}

/// The Tokio runtime of a pipeline instance. Each instance creates its own.
#[entity(type = "runtime")]
struct Runtime {
    #[part_of(PipelineInstance)]
    pipeline_instance: EntityKey,
}

#[entity(type = "pipeline_extension")]
struct PipelineExtension {
    id: String,
    /// `local` or `shared`. An extension that provides both variants is
    /// registered as two entities.
    variant: ExtensionVariant,
    #[part_of(PipelineInstance)]
    pipeline_instance: EntityKey,
}

#[entity(type = "controller_extension")]
struct ControllerExtension {
    id: String,
    #[part_of(Engine)]
    engine: EntityKey,
}
```

The macro enforces the cardinality rules in [Relationships](#relationships):
`part_of`, `runs_on`, and `member_of` fields must be a single `EntityKey`, and
only `connected_to` fields may hold an `Option` or a `Vec`, or list more than
one target type.

### Entity registry

```rust
impl EntityRegistry {
    /// Registers a new entity and returns its handle.
    ///
    /// Every call creates a distinct entity with a fresh uid. Entities are
    /// never deduplicated or looked up by attribute values. The caller owns
    /// the entity and holds a reference on it.
    pub fn register<E: Entity>(
        &self,
        entity: E,
        extra_scope: &[ScopeAttribute],
    ) -> EntityKey;

    /// Releases the owner's reference once. Later calls with the same key do
    /// nothing. The entity is removed when its last reference is released.
    pub fn unregister(&self, key: EntityKey);
}
```

- Relationship targets must be registered before the entities that reference
  them.
- A pipeline instance is therefore registered in this order: the instance;
  its runtime, nodes, extensions, and flows; input ports; channels, with their
  destinations; and finally output ports, each with its channel.
- References on an entity are held by its owner, by every entity that has a
  relationship of any type to it, and by each metric set registered on it. A
  metric set holds its reference until it is finally removed, including while it
  waits for a last export or a grace period.
- Removing an entity releases its references on its relationship targets, which
  may remove them in turn. A target is therefore never removed before the
  entities that reference it, whatever order they are unregistered in.
- Each `core` and `numa_node` is registered once per engine, when it is first
  used, and is shared by all pipelines. It is not removed while the engine runs.
- Since relationships never change, the projected scope attributes are computed
  once at registration and cached.
- `extra_scope` carries additional scope attributes for this entity only, such
  as the `custom` map of user-configured node attributes. They are not projected
  onto other entities. Their keys are static, so names that are only known at
  runtime go inside a map value.
- A registration is rejected when it reaches two different targets of one type,
  when an `extra_scope` key collides with another scope attribute of the entity,
  when a relationship target is not registered, or when the declaration does not
  allow the target's type. Rejecting it means a panic in debug builds and tests.
  Release builds log an error and still register the entity:
  - Of two targets of one type, only the first is projected, and nothing that is
    reached only through the other one. A target of the entity's own type is not
    projected either. The relationships and their references are kept.
  - A colliding `extra_scope` key is left out.
  - A relationship to an unregistered target is dropped and holds no reference.
  - A target of a type that is not declared is kept and projected.
- The `id` of a channel is `hyperedge:<hash>` for pdata channels,
  `<node>:control` for the control channel of a node, and
  `extension:<extension>:control` for the control channel of an extension.
- Channel ids are not always unique within a pipeline instance. The local and
  shared variants of an extension share one. Node ids may contain a colon, so a
  node named `extension:auth` also shares one with an extension named `auth`;
  preventing this is left as a follow-up. In both cases the channels are
  separate entities with their own `uid`, and `pipeline_extension.id` and
  `pipeline_extension.variant` keep their data points distinct.

### Metric sets

Metric sets are registered against an entity handle. Registration attributes are
declared with the existing `#[attribute_set(item, registration)]` mechanism.
Registration rejects any registration or measurement attribute key that collides
with a scope attribute of the entity, including those projected from `runs_on`
and `member_of`. [Data point attributes](#data-point-attributes) describes what
a rejection does.

Multiple metrics sets will need to be changed to adopt this RFC. This section
walks through changes to channel metrics to illustrate the general idea and
other changes are of a similar flavor. In general places where we have a
compound attribute set like `NodeChannelAttributeSet` that represents both a
node and a channel need refactoring.

Channel metrics register once per channel for queue state, and once per port for
send and receive metrics:

```rust
#[attribute_set(item, registration)]
struct ChannelPortAttributes {
    #[attribute_key = "node.id"]
    node_id: Cow<'static, str>,
    #[attribute_key = "port.id"]
    port_id: Cow<'static, str>,
}

#[metric_set(
    name = "channel.sender",
    registration_attributes = ChannelPortAttributes,
    measurement_attributes = SignalOutcomeAttributes,
)]
struct ChannelSenderMetrics {
    /// Messages whose immediate channel send attempt terminated.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

#[metric_set(name = "channel")]
struct ChannelQueueMetrics {
    /// Current number of messages buffered in the channel.
    #[metric(unit = "{message}")]
    queue_depth: Gauge<u64>,
    /// Configured maximum number of buffered messages.
    #[metric(unit = "{message}")]
    capacity: Gauge<u64>,
}
```

The queue metrics apply to both pdata and control channels. They are owned by the
channel rather than by one of its receiving nodes, so they are reported until the
channel itself is removed.

Attributes that always apply to a metric set, such as `ChannelPortAttributes`,
are declared on the metric set. Attributes that only some nodes add to a shared
metric set are passed as an attribute set when the node registers it:

```rust
#[attribute_set(item, registration)]
struct TopicAttributes {
    topic: Cow<'static, str>,
}

let registrar = pipeline_ctx
    .metric_set_registrar()
    .with_attributes(&TopicAttributes { topic });
let metrics = ReceiverMetrics::register(&registrar);
```

### Summary of changes

#### Metric set ownership

Each metric set is registered on exactly one type of entity. The table lists the
metric sets whose owner, name, or data point attributes change, along with those
of extensions. A "channel end" is one sender or receiver of a channel, which is
registered as an entity of its own today.

| Metric set                          | Current owner                       | New owner              | New data point attributes                                                                               |
| ----------------------------------- | ----------------------------------- | ---------------------- | ------------------------------------------------------------------------------------------------------- |
| `controller.monitor`                | Controller extension                | `controller_extension` |                                                                                                         |
| `tokio.runtime`                     | Pipeline instance                   | `runtime`              |                                                                                                         |
| `channel`                           | Channel end (as `channel.receiver`) | `channel`              | `pipeline_extension.id`, `pipeline_extension.variant` (extension control)                               |
| `channel.receiver`                  | Channel end                         | `channel`              | `node.id`, `port.id` (pdata); `pipeline_extension.id`, `pipeline_extension.variant` (extension control) |
| `channel.sender`                    | Channel end                         | `channel`              | `node.id`, `port.id` (pdata); `pipeline_extension.id`, `pipeline_extension.variant` (extension control) |
| `flow.dropped`                      | Flow and decision node              | `flow`                 | `node.id`                                                                                               |
| `extension.auth`                    | Extension variant                   | `pipeline_extension`   |                                                                                                         |
| `extension.lifecycle`               | Extension variant                   | `pipeline_extension`   |                                                                                                         |
| `exporter.attempted`                | Node, with topic                    | `node`                 | `topic` (topic nodes)                                                                                   |
| `exporter.topic`                    | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `exporter.topic.rejections`         | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `exporter.topic.tracked`            | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `node.completion`                   | Channel end                         | `node`                 | `port.id` (receivers only)                                                                              |
| `node.input`                        | Channel end                         | `node`                 |                                                                                                         |
| `node.output`                       | Channel end                         | `node`                 | `port.id`                                                                                               |
| `processor.batch`                   | Node (as `otap.processor.batch`)    | `node`                 |                                                                                                         |
| `processor.fanout`                  | Node                                | `node`                 | `port.id` on `timed.out`, replacing `destination`                                                       |
| `receiver.processing`               | Node, with topic or protocol        | `node`                 | `topic` (topic nodes), `protocol` (syslog nodes)                                                        |
| `receiver.received`                 | Node, with topic or protocol        | `node`                 | `topic` (topic nodes), `protocol` (syslog nodes)                                                        |
| `receiver.topic`                    | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `receiver.topic.bridge`             | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `receiver.topic.downstream.blocked` | Node and topic                      | `node`                 | `topic`                                                                                                 |
| `receiver.topic.lag`                | Node and topic                      | `node`                 | `topic`                                                                                                 |

The `channel` metric set is new. It takes `queue.depth` and `capacity` from
`channel.receiver`, and is reported once per channel.

Metric sets that are not listed keep their owner. `pipeline`,
`pipeline.completion`, and `pipeline.runtime_control` belong to
`pipeline_instance`, not to the `pipeline` entity.

#### Names and attributes

| What                                   | Current                                                 | New                                                   |
| -------------------------------------- | ------------------------------------------------------- | ----------------------------------------------------- |
| Scope name (metrics)                   | Metric set name, e.g. `channel.sender`                  | Entity type, e.g. `channel`                           |
| Metric name                            | `channel.receiver.queue.depth`                          | `channel.queue.depth`                                 |
| Metric name                            | `channel.receiver.capacity`                             | `channel.capacity`                                    |
| Metric set name                        | `otap.processor.batch`                                  | `processor.batch`                                     |
| Scope attribute                        | `pipeline.group.id`                                     | `pipeline_group.id`                                   |
| Scope attribute                        | `deployment.generation`                                 | `pipeline_instance.deployment_generation`             |
| Scope attribute                        | `numa.node.id`                                          | `numa_node.id`                                        |
| Scope attribute                        | `node.type`                                             | `node.kind`                                           |
| Scope attribute                        | `flow.node.start`, `flow.node.end`                      | `flow.start_node`, `flow.end_node`                    |
| Scope attribute                        | `extension.id`                                          | `pipeline_extension.id` or `controller_extension.id`  |
| Scope attribute                        | `extension.variant`                                     | `pipeline_extension.variant`                          |
| Scope attribute                        | `scope.kind`                                            | Removed; replaced by the entity type                  |
| Scope attribute                        | None                                                    | `pipeline.uid` on a pipeline and everything in it     |
| Resource attribute                     | None                                                    | `engine.uid`                                          |
| Scope attribute to data point          | `node.port` on per-port metrics                         | `port.id`                                             |
| Scope attribute to data point          | `node.id` on per-port channel metrics                   | Unchanged                                             |
| Scope attribute                        | `node.port` on other metrics                            | Removed                                               |
| Scope attribute                        | `node.id` on other channel metrics                      | Removed                                               |
| Scope attribute to data point          | `flow.node.decision` on `flow.dropped`                  | `node.id`                                             |
| Scope attribute                        | `flow.node.decision` (empty) on other flow metrics      | Removed                                               |
| Scope attribute to data point          | `topic`, `protocol`                                     | Unchanged                                             |
| Scope attribute to data point          | `extension.id`, `extension.variant` on control channels | `pipeline_extension.id`, `pipeline_extension.variant` |
| Data point attribute                   | `destination` on `processor.fanout.timed.out`           | `port.id`                                             |
| Extension control channel id           | `<extension>:control`                                   | `extension:<extension>:control`                       |
| Extension control channel attributes   | No `channel.kind` or `channel.type`                     | `channel.kind: control`, `channel.type: mpsc`         |
| Channel scope attributes               | All attributes of the connected node                    | Only those of the channel and its pipeline instance   |
| Node input and output scope attributes | All attributes of the connected channel                 | Only those of the node and its pipeline instance      |
| View `scope_name` selector             | Metric set name                                         | Entity type                                           |
| View `instrument_name` selector        | Short or full metric name                               | Full metric name                                      |

The per-port metrics are `channel.sender` and `channel.receiver` of pdata
channels, `node.output`, and `node.completion` of receivers. The other metrics
that have `node.port` today are `node.input`, `node.completion` of processors
and exporters, those of node control channels, and the channel queue gauges.

`pipeline.uid` is new each time the engine starts, so every series that carries
it restarts with the engine.

#### Views

A [view][dfe-views] changes the name or description of a metric when it is
exported over OTLP. It selects metrics by `scope_name`, `scope_attributes`, and
`instrument_name`. Selectors match what is exported, so existing views have to be
updated:

- `scope_name` matches the scope name, which is now the entity type. A warning
  is logged at startup when it is not an entity type.
- `instrument_name` matches the full metric name, e.g.
  `receiver.received.messages`. Today it also matches the short name `messages`,
  but many metric sets of an entity type have a metric with that short name.
- `scope_attributes` matches the new scope attributes.

```yaml
# Current
selector:
  scope_name: receiver.received
  instrument_name: messages

# New
selector:
  scope_name: node
  instrument_name: receiver.received.messages
```

Every metric can still be selected on its own, since full metric names are
unique. `scope_name` is therefore optional when `instrument_name` is given.

Some views are no longer possible:

- Views cannot select on attributes that move to data points. For `topic` and
  `protocol`, select the node by `node.id` instead. There is no general
  replacement for `node.port`, `flow.node.decision`, or the node or extension of
  a channel.
- Two metrics of one entity cannot be given the same name, e.g. renaming both
  `node.input.messages` and `node.output.messages` to `messages`. They are in
  separate scopes today and share one after this change. Doing so is an error
  that stops the internal telemetry receiver, as it is today for two metrics of
  one metric set.
- A metric set cannot be selected as a whole. Its metrics have to be listed.

#### Prometheus

Prometheus metric names today contain only the field name, and
`otel_scope_name` tells metric sets apart. Since all metric sets of an entity
now share one scope, the metric set name moves into the metric name, which then
matches the OTLP name:

```text
<field>{otel_scope_name="<current metric set>"}
  -> <new_metric_set>_<field>{otel_scope_name="<entity type>"}
```

The new metric set differs from the current one only for `queue_depth` and
`capacity`, which move to `channel`, and for the renamed `processor.batch`.

For example:

| Current name         | Current `otel_scope_name` | New name                             | New `otel_scope_name` |
| -------------------- | ------------------------- | ------------------------------------ | --------------------- |
| `messages_total`     | `channel.sender`          | `channel_sender_messages_total`      | `channel`             |
| `failures_total`     | `channel.sender`          | `channel_sender_failures_total`      | `channel`             |
| `messages_total`     | `channel.receiver`        | `channel_receiver_messages_total`    | `channel`             |
| `queue_depth`        | `channel.receiver`        | `channel_queue_depth`                | `channel`             |
| `capacity`           | `channel.receiver`        | `channel_capacity`                   | `channel`             |
| `messages_total`     | `node.input`              | `node_input_messages_total`          | `node`                |
| `messages_total`     | `node.output`             | `node_output_messages_total`         | `node`                |
| `duration_seconds_*` | `node.completion`         | `node_completion_duration_seconds_*` | `node`                |
| `flushes_size_total` | `otap.processor.batch`    | `processor_batch_flushes_size_total` | `node`                |
| `messages_total`     | `receiver.received`       | `receiver_received_messages_total`   | `node`                |
| `messages_total`     | `exporter.attempted`      | `exporter_attempted_messages_total`  | `node`                |
| `items_total`        | `flow.input`              | `flow_input_items_total`             | `flow`                |
| `cpu_utilization`    | `pipeline`                | `pipeline_cpu_utilization`           | `pipeline_instance`   |
| `task_active_count`  | `tokio.runtime`           | `tokio_runtime_task_active_count`    | `runtime`             |
| `memory_rss`         | `engine`                  | `engine_memory_rss`                  | `engine`              |
| `spawned_total`      | `extension.lifecycle`     | `extension_lifecycle_spawned_total`  | `pipeline_extension`  |

Labels change along with the attributes they are derived from. Scope attributes
have an `otel_scope_` prefix and data point attributes do not:

| Current label                                | New label                                            | Metrics                                                            |
| -------------------------------------------- | ---------------------------------------------------- | ------------------------------------------------------------------ |
| `otel_scope_deployment_generation`           | `otel_scope_pipeline_instance_deployment_generation` | All in a pipeline instance                                         |
| `otel_scope_node_type`                       | `otel_scope_node_kind`                               | Node                                                               |
| `otel_scope_node_id`                         | `node_id`                                            | `channel_sender_*`, `channel_receiver_messages_total` (pdata)      |
| `otel_scope_node_port`                       | `port_id`                                            | `channel_sender_*`, `channel_receiver_messages_total` (pdata)      |
| `otel_scope_node_port`                       | `port_id`                                            | `node_output_*`, and `node_completion_*` of receivers              |
| `otel_scope_node_port`                       | Removed                                              | `node_input_*`, `node_completion_*` of processors and exporters    |
| `otel_scope_node_id`, `otel_scope_node_port` | Removed                                              | `channel_queue_depth`, `channel_capacity`, node control channels   |
| `otel_scope_flow_node_start`                 | `otel_scope_flow_start_node`                         | Flow                                                               |
| `otel_scope_flow_node_end`                   | `otel_scope_flow_end_node`                           | Flow                                                               |
| `otel_scope_flow_node_decision`              | `node_id`                                            | `flow_dropped_items_total`                                         |
| `otel_scope_flow_node_decision`              | Removed                                              | `flow_input_*`, `flow_output_*`, `flow_compute_*`                  |
| `otel_scope_topic`                           | `topic`                                              | Topic nodes                                                        |
| `otel_scope_protocol`                        | `protocol`                                           | `receiver_received_*`, `receiver_processing_*` of syslog receivers |
| `otel_scope_extension_id`                    | `otel_scope_pipeline_extension_id`                   | Pipeline extension                                                 |
| `otel_scope_extension_id`                    | `otel_scope_controller_extension_id`                 | Controller extension                                               |
| `otel_scope_extension_id`                    | `pipeline_extension_id`                              | Extension control channel                                          |
| `otel_scope_extension_variant`               | `otel_scope_pipeline_extension_variant`              | Pipeline extension                                                 |
| `otel_scope_extension_variant`               | `pipeline_extension_variant`                         | Extension control channel                                          |
| `otel_scope_scope_kind`                      | Removed                                              | Extension                                                          |
| `destination`                                | `port_id`                                            | `processor_fanout_timed_out_total`                                 |
| None                                         | `otel_scope_pipeline_uid`                            | All in a pipeline                                                  |
| None                                         | `otel_scope_channel_kind`, `otel_scope_channel_type` | Extension control channel                                          |
| None                                         | `engine_uid`                                         | `target_info`                                                      |

Labels that differ only in `.` versus `_` do not change, e.g.
`otel_scope_pipeline_group_id` and `otel_scope_numa_node_id`. Resource
attributes are labels of `target_info` only, without a prefix, as they are
today.

Channel metrics also lose the labels of all other node attributes, such as
`otel_scope_node_urn`, and `node_input_*`, `node_output_*`, and
`node_completion_*` lose all `otel_scope_channel_*` labels.

## Drawbacks

- This is a breaking change for dashboards, alerts, and View selectors that use
  internal metrics. Scope names, many attributes, and nearly all Prometheus
  metric names change. See [Summary of changes](#summary-of-changes).
- Periodic `entity.state` events add log volume proportional to the number of
  entities. Nodes, ports, and channels exist once per pipeline instance, so
  their count grows with the number of cores.
- The reporting methods of ambient and internal entities are different and
  consumers have to interpret events to get internal DFE entities.
- Scopes still contain some amount of redundant information that could be
  communicated by relationships instead, though it's not clear how to do this
  using existing signals.
- Scopes do not distinguish identifying attributes from additional scope
  attributes. Consumers must consult entity events or `/api/v1/entities`.

### Unresolved questions

- How does an entity's `uid` and attributes map onto the OpenTelemetry
  `entity.id` and `entity.description` of entity events? Whatever the mapping,
  an entity event must be joinable from the scope attributes of the entity's
  signals, which include a `uid` only for entities that declare `scope_uid`.
- Where should an entity's name (`<type>.id`) appear in entity events?
- Should logs also use the entity type as their scope name? The log target would
  then move to a log attribute, such as `code.namespace`.
- Do contained entities (nodes, channels) get their own delete events when their
  pipeline instance is deleted, or do consumers infer their deletion through the
  containment relationship?
- Is `entity.delete` emitted when the owner unregisters an entity, or when its
  last reference is released, which can be later?

### Future possibilities

- We can consider prefixing our entities with `dfe.` or allowing a namespace
  prefix to be configured. There is a compelling reason in a lot of systems
  where a dfe and an otc, both with "pipelines" exists.
- This RFC places every scope attribute of the containment chain on the scope. A
  deployment could instead choose to send only the `uid` of the entity and rely
  on entity events to join the remaining attributes back in. That would mean
  moving toward the UUID-only end of the [telescoping
  identity][otel-telescoping] spectrum. Should this be configurable, and at what
  granularity?
- Incorporating status information generically into the entity model and
  registry

[dfe-entity-model]: ../docs/telemetry/entity-model.md
[dfe-views]: ../crates/core-nodes/src/receivers/internal_telemetry_receiver/README.md
[dfe-attributes-guide]: ../docs/telemetry/attributes-guide.md
[dfe-events-guide]: ../docs/telemetry/events-guide.md
[dfe-implementation-gaps]: ../docs/telemetry/implementation-gaps.md
[otel-entity-data-model]:
  https://opentelemetry.io/docs/specs/otel/entities/data-model/
[otel-entity-propagation]:
  https://opentelemetry.io/docs/specs/otel/entities/entity-propagation/
[otel-entity-events]:
  https://opentelemetry.io/docs/specs/otel/entities/entity-events/
[otel-relationship-placement]:
  https://opentelemetry.io/docs/specs/otel/entities/entity-events/#relationship-placement
[otel-entity-delete]:
  https://opentelemetry.io/docs/specs/otel/entities/entity-events/#entity-delete-event
[otel-telescoping]:
  https://github.com/open-telemetry/opentelemetry-specification/blob/a4e05d9704fc5218d85a4154fb5b143ea3f5340e/specification/resource/README.md#telescoping
[otlp-entity-ref]:
  https://github.com/open-telemetry/opentelemetry-proto/blob/main/opentelemetry/proto/common/v1/common.proto
[uuid-v7]: https://www.rfc-editor.org/rfc/rfc9562#name-uuid-version-7
