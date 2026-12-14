---
Proposal Name: entity-reporting
Start Date: 2026-11-12
RFC PR: open-telemetry/otel-arrow#0000
Tracking Issue: open-telemetry/otel-arrow#0000
---

# RFC 0012: Entity Reporting

## Summary

The Dataflow Engine (DFE) is made of runtime components such as pipelines,
nodes, and channels that are naturally described as entities. This RFC defines a
DFE entity model and how the DFE communicates it through OpenTelemetry signals
and its admin API.

For the sake of completeness, this RFC consolidates some information already
present about entities in the following documents:

- DFE: [Entity model][dfe-entity-model], [Attributes
  guide][dfe-attributes-guide], [Events guide][dfe-events-guide], and
  [Implementation gaps][dfe-implementation-gaps]
- OpenTelemetry: [Entity data model][otel-entity-data-model], [Entity
  events][otel-entity-events], and [Entity propagation][otel-entity-propagation]

## Motivation

DFE entities have status information that is valuable for monitoring and
troubleshooting. That status is available through the `/api/v1/status` admin
endpoint, but in a bespoke format, and it is not exported through the Internal
Telemetry System (ITS).

This entity information is also incomplete. While it does describe pipelines and
pipeline groups in some detail, it omits information about other entities such
as nodes, channels, and ports as well as their relationships.

We want full entity information to be available to DFE telemetry consumers like
any other internal telemetry. This includes:

- The current state of each entity
- Lifecycle events, including creation and deletion
- Relationships between entities
- Signals belonging to an entity

The natural approach is to align with the OpenTelemetry Entity model, but that
model and its representation in OTel Signals is still in the process of being
defined.

Under those conditions, this RFC:

- Defines an internal DFE entity model
- Defines how signals, entity events, and the admin API are derived from that
  model, aligned with OpenTelemetry where possible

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
  channels, and extensions.

### DFE entity model

The DFE entity model describes internal entities, along with the ambient
entities they have relationships with, such as cores. The DFE keeps a registry
of these entities. Each entity is described by a small set of common fields.
Every other representation in this RFC (signal resources and scopes, data point
attributes, entity events, and the `/api/v1/entities` API) is a projection of
these fields.

#### Entity fields

| Field           | Description                                                                                                |
| --------------- | ---------------------------------------------------------------------------------------------------------- |
| `type`          | The kind of entity, e.g. `node`. Multi-word types are joined with an underscore, e.g. `pipeline_instance`. |
| `uid`           | A [UUID v7][uuid-v7] assigned when the entity is created. The engine's only identity for the entity.       |
| `attributes`    | Key/value pairs that never change during the lifetime of the entity.                                       |
| `relationships` | Typed, directed edges to other entities, referenced by `uid`.                                              |

Since UUID v7 embeds a millisecond timestamp, consumers can also approximately
order entities by creation time.

TODO(jakedern): Resolve the below statement

How the `uid` maps onto the OpenTelemetry notion of entity identity is an
[unresolved question](#unresolved-questions).

#### Attributes

Attributes are immutable properties about entities defined per entity type. For
example, most entities have a navigational `id` attribute. How attributes are
presented in OpenTelemetry signals is described in
[Signal modeling](#signal-modeling).

A status that changes over time, such as the lifecycle phase of a pipeline
instance, its conditions, or its last heartbeat time, is not an entity
attribute. It is reported through [Entity Events](#entity-events) and
`/api/v1/status`.

#### Containment

Internal entities form a hierarchy of containment where each entity is
`part_of` exactly one containing entity. This containment tree is rooted at the
engine:

```text
engine
  +-- controller_extension
  +-- pipeline_group
        +-- pipeline
              +-- pipeline_instance
                    +-- node
                    |     +-- port
                    +-- channel
                    +-- pipeline_extension
```

The **containment chain** of an entity is the path from the engine to that
entity. For example the containment chain for a node is
`engine -> pipeline_group -> pipeline -> pipeline_instance -> node`.

An entity's name is only unique within its containing entity.

#### Signal identity

The scope attributes of an entity's signals must identify it among the entities
that are live at the same time. Names alone do this, because a name is unique
within its containing entity.

Names cannot tell an entity apart from an earlier one that had the same name in
the same place. Where consumers must not merge the signals of the two, the
entity type declares `scope_uid`, and its `uid` is placed on the scope next to
its scope attributes. Every entity it contains inherits the `uid` through the
containment chain, so the contained entities do not need their own.

- `pipeline` declares `scope_uid`. A pipeline that is deleted and recreated
  under the same name can have a different configuration, so its signals are a
  different series (but note that it is a common and valid spatial
  re-aggregation to treat them as the same!).
- `pipeline_group` does not. A group can be deleted and recreated, but it has
  no signals of its own, and every signal beneath it carries `pipeline.uid`.
- `pipeline_instance` does not. Among the live instances of a pipeline, its
  `deployment_generation` and its core identify it. A resize or a restart after
  a failure re-creates an instance in the same generation on the same core, and
  its signals continue the previous instance's series, which consumers see as a
  counter reset.
- `node`, `port`, `channel`, and the extensions do not. They live exactly as
  long as their container.

#### Relationships

Relationships never change during the lifetime of an entity. When they would
change, a new entity is created instead (e.g. a pipeline instance is replaced).
Each relationship type has a fixed cardinality and a fixed projection onto
signals:

| Relationship   | Targets     | Projected onto   | Meaning                                      |
| -------------- | ----------- | ---------------- | -------------------------------------------- |
| `part_of`      | Exactly one | Scope attributes | The source is contained by the target.       |
| `runs_on`      | Exactly one | Scope attributes | The source is placed on the target resource. |
| `member_of`    | Exactly one | Scope attributes | The source is a member of the target group.  |
| `connected_to` | Any number  | Not projected    | Data flows from the source to the target.    |

Projections are inherited through `part_of`: whatever an entity's relationships
project onto signals also applies to the signals of every entity it contains.
For example, a node's scope carries `core.id` because its pipeline instance
`runs_on` that core.

A `runs_on` or `member_of` relationship projects the scope attributes the
target would have on its own signals, which include its containment chain
below the resource. Since a core is `part_of` a NUMA node, a pipeline instance that
`runs_on` a core carries both `numa_node.id` and `core.id`.

A relationship type is only projected onto signals if every signal of the entity
could reasonably be grouped by it. A relationship that passes this test has a
single target that is common to every metric set of the entity, so it belongs
on the scope. `connected_to` fails this test and is never projected. Metric
sets that measure a connection add the peer themselves (see
[Data point attributes](#data-point-attributes)).

#### Entity types

This section contains a sample of engine entity types.

| Type                   | Uid on scope | `part_of`           | Other relationships                                    | Description                                                                                    |
| ---------------------- | ------------ | ------------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| `engine`               | resource     | Ambient entities    |                                                        | The DFE instance running inside a process. Root of all internal entities.                      |
| `controller_extension` | no           | `engine`            |                                                        | An extension run by the engine's controller.                                                   |
| `pipeline_group`       | no           | `engine`            |                                                        | A named group of pipelines.                                                                    |
| `pipeline`             | yes          | `pipeline_group`    |                                                        | A logical pipeline as defined in configuration. Survives rollouts, resizes, and replacements.  |
| `pipeline_instance`    | no           | `pipeline`          | `runs_on` `core`                                       | A runtime instance of a logical pipeline. Replaced on every rollout that changes the pipeline. |
| `pipeline_extension`   | no           | `pipeline_instance` |                                                        | An extension running inside a pipeline instance.                                               |
| `node`                 | no           | `pipeline_instance` |                                                        | A receiver, processor, or exporter running inside a pipeline instance.                         |
| `port`                 | no           | `node`              | `connected_to` `channel` (output ports)                | An output port of a node, or its single input port named `input`.                              |
| `channel`              | no           | `pipeline_instance` | `connected_to` `port`, `node`, or `pipeline_extension` | A resolved runtime channel (one queue).                                                        |
| `numa_node` (ambient)  | no           | `host`              |                                                        | A NUMA node of the host.                                                                       |
| `core` (ambient)       | no           | `numa_node`         |                                                        | A CPU core that pipeline instances are placed on.                                              |

### Signal modeling

Every signal belongs to exactly one entity. Its resource, scope, and data point
attributes are derived from that entity.

Entity attribute keys are prefixed with the entity type when projected onto
signals, and an entity's `uid` is projected as `<type>.uid`. For example, the
`id` attribute of a `port` becomes `port.id`.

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

The scope name is the type of the entity the signal belongs to, and all metric
sets registered to an entity are merged under one scope when reported.

The scope attributes are built by walking the containment chain from below the
resource down to the entity. Each entity in the chain contributes:

1. its `uid`, if its type declares `scope_uid`,
2. its scope attributes, and
3. the scope attributes of its `runs_on` and `member_of` targets, as described
   in [Relationships](#relationships).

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

    # pipeline_instance (no name)
    pipeline_instance.deployment_generation: 2
    numa_node.id: 0       # pipeline_instance runs_on core, part_of numa_node
    core.id: 3            # pipeline_instance runs_on core

    # node
    node.id: batch
```

#### Data point attributes

Data point attributes come from two sources:

- Registration attributes - Fixed when a metric set is registered. These are
  used when a metric measures one end of a connection, to identify the peer.
- Measurement attributes - Chosen per recording, e.g. `signal` or `outcome`.

An attribute key may only come from one source, and may not repeat a scope
attribute. Conflicts are rejected when the metric set is registered.

For example, a channel owns its queue state and the send and receive metrics of
each of its ports. Queue depth and capacity are reported once per channel. Each
sending port registers the channel's sender metrics with its `node.id` and
`port.id` as registration attributes:

```text
InstrumentationScope:
  name: channel
  attributes:
    ...
    pipeline_instance.deployment_generation: 2
    numa_node.id: 0       # pipeline_instance runs_on core, part_of numa_node
    core.id: 3            # pipeline_instance runs_on core
    channel.id: c1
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

Topics follow the same pattern. The metrics of a topic exporter or receiver
belong to its node, and the topic is a registration attribute.

### Entity Events

Signals give each internal entity's scope attributes, but they do not handle:

- Metadata attributes and status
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

The relationships in [Entity types](#entity-types) always follow this rule: a
contained entity never outlives its container, a pipeline instance never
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

For a pipeline `main` with a receiver `recv` connected to an exporter `exp`:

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
    "urn": "urn:otel:receiver:otlp"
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
    "urn": "urn:otel:exporter:otlp_grpc"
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
    "id": "c1"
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

### Changes to existing entities and metric sets

Proposed changes to specific entities and metric sets have been removed from
this RFC as an orthogonal concern, each of which can be evaluated independently.

### Entity declarations

Entity types are declared with an `#[entity]` attribute macro. Fields are either
attributes or relationships, marked with their relationship type and holding the
target's `Uid`. Attributes are tagged `#[scope]` or `#[metadata]`; the tags only
determine how an attribute maps onto OTel signals and are not part of the
entity itself. The `uid` itself is not declared; it is assigned by the registry.
The `scope_uid` flag places the `uid` on scopes (see
[Signal identity](#signal-identity)), and the `resource` flag places an entity on
the signal resource instead of scopes.

```rust
#[entity(type = "engine", resource)]
struct Engine {}

#[entity(type = "numa_node")]
struct NumaNode {
    #[scope]
    id: u32,
}

#[entity(type = "core")]
struct Core {
    #[scope]
    id: u32,
    #[part_of(NumaNode)]
    numa_node: Uid,
}

#[entity(type = "pipeline_group")]
struct PipelineGroup {
    #[scope]
    id: String,
    #[part_of(Engine)]
    engine: Uid,
}

#[entity(type = "pipeline", scope_uid)]
struct Pipeline {
    #[scope]
    id: String,
    #[part_of(PipelineGroup)]
    pipeline_group: Uid,
}

#[entity(type = "pipeline_instance")]
struct PipelineInstance {
    #[scope]
    deployment_generation: u64,
    #[part_of(Pipeline)]
    pipeline: Uid,
    #[runs_on(Core)]
    core: Uid,
}

#[entity(type = "node")]
struct Node {
    #[scope]
    id: String,
    #[metadata]
    urn: String,
    #[part_of(PipelineInstance)]
    pipeline_instance: Uid,
}

#[entity(type = "port")]
struct Port {
    #[scope]
    id: String,
    #[part_of(Node)]
    node: Uid,
    /// Set for output ports; input ports are the target of a channel.
    #[connected_to(Channel)]
    channel: Option<Uid>,
}

#[entity(type = "channel")]
struct Channel {
    #[scope]
    id: String,
    #[part_of(PipelineInstance)]
    pipeline_instance: Uid,
    #[connected_to(Port)]
    destinations: Vec<Uid>,
}
```

The macro enforces the cardinality rules in [Relationships](#relationships):
`part_of`, `runs_on`, and `member_of` fields must be a single `Uid`, and only
`connected_to` fields may hold an `Option` or a `Vec`.

### Entity registry

```rust
impl EntityRegistry {
    /// Registers a new entity and returns its handle.
    ///
    /// Every call creates a distinct entity with a fresh uid. Entities are
    /// never deduplicated or looked up by attribute values.
    pub fn register<E: Entity>(&self, entity: E, extra_scope: &[KeyValue]) -> EntityKey;

    /// Removes an entity. Its children must already be unregistered.
    pub fn unregister(&self, key: EntityKey);
}
```

- Relationship targets must be registered before the entities that reference
  them. A registered entity holds a reference on its `part_of` parent so the
  parent cannot be unregistered first.
- Since relationships never change, the scope attributes (from the containment
  chain and the `runs_on` and `member_of` targets along it, including the
  targets' own containment chains) are computed once at registration and
  cached.
- `extra_scope` carries additional scope attributes, such as user-configured
  node attributes, which are kept in their existing form.

### Metric sets

Metric sets are registered against an entity handle. Registration attributes are
declared with the existing `#[attribute_set(item, registration)]` mechanism.
Registration rejects any registration or measurement attribute key that collides
with a scope attribute of the entity, including those projected from `runs_on`
and `member_of`.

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

### Channel wiring

The engine resolves each connection in the pipeline configuration into one
runtime channel. At that point it has the channel, every source port, and every
destination node, and it:

1. Registers one `channel` entity, `part_of` the pipeline instance.
2. Registers `ChannelQueueMetrics` once on the channel.
3. For each source port, sets the port's `connected_to` to the channel and
   registers `ChannelSenderMetrics` on the channel with that port's
   `ChannelPortAttributes`.
4. For each destination node, adds its `input` port to the channel's
   `connected_to` targets and registers the receiver metrics on the channel with
   that port's `ChannelPortAttributes`.

This replaces the per-endpoint channel entities of the existing implementation.

### Topics

Topics are declared in configuration and referenced by name from the config of
topic exporter and receiver nodes. Topics are not modeled as entities in this
RFC. Topic exporter and receiver metrics are registered on their node with the
topic name as a registration attribute.

The admin UI derives the links between pipelines connected through a topic by
joining topic exporter and receiver metric sets on the topic name. It keeps
doing so as a special case for this exporter/receiver pair. The controller
already resolves which nodes publish to and subscribe from each topic, so these
could later be reported as relationships if topics become entities.

## Drawbacks

- The reporting methods of ambient and internal entities are different and
  consumers have to interpret events to get internal DFE entities.
- Scopes still contain some amount of redundant information that could be
  communicated by relationships instead, though it's not clear how to do this
  using existing signals.
- Scopes do not distinguish identifying attributes from additional scope
  attributes. Consumers must consult entity events or `/api/v1/entities`.
- Using scope name as the entity is our own invention and undocumented
- Scope names change to entity types, and some attributes move off the scope
  (e.g. descriptive attributes such as `node.urn`) or onto data points (e.g. the
  `node.id` and `port.id` of a channel endpoint). This is a breaking change for
  existing dashboards and alerts on internal metrics.
- A pipeline instance that is re-created in the same generation on the same
  core (a resize or a restart after a failure) continues the series of the
  previous instance, which consumers see as a counter reset. Telling the two
  instances apart requires entity events or `/api/v1/entities`.
- With `report_interval: 0`, where we don't report events, there's not a good
  interval for the consumer to use to expire an entity. So if the delete event
  is lost it's not clear how the consumer will expire it.


### Unresolved questions

- How does an entity's `uid` and attributes map onto the OpenTelemetry
  `entity.id` and `entity.description` of entity events? Whatever the mapping,
  an entity event must be joinable from the scope attributes of the entity's
  signals, which include a `uid` only for entities that declare `scope_uid`.
- Where should an entity's name (`<type>.id`) appear in entity events and
  `/api/v1/entities` output?
- Where should descriptive attributes that do not identify a timeseries, such as
  a node's `urn`, be placed on signals? They are tracked on the DFE entity
  either way. Possibilities:
  - Scope attributes - Determined by the entity's identity, so they do not
    change stream cardinality, but they are not identifying.
  - `Metric.metadata` - Intended for non-identifying metadata, but repeated on
    every metric of the entity and only available for metrics.
  - Data point attributes - Also cardinality neutral, but repeated on every
    data point.
- Do contained entities (nodes, channels) get their own delete events when their
  pipeline instance is deleted, or do consumers infer their deletion through the
  containment relationship?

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
- 


[dfe-entity-model]: ../docs/telemetry/entity-model.md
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
