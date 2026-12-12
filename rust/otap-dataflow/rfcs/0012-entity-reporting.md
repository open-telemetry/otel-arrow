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

### DFE entity model

The DFE keeps a registry of every entity it knows about. Each entity is
described by a small set of common fields. Every other representation in this
RFC (signal resources and scopes, data point attributes, entity events, and the
`/api/v1/entities` API) is a projection of these fields.

#### Entity fields

| Field           | Description                                                                                                |
| --------------- | ---------------------------------------------------------------------------------------------------------- |
| `type`          | The kind of entity, e.g. `node`. Multi-word types are joined with an underscore, e.g. `pipeline_instance`. |
| `uid`           | A [UUID v7][uuid-v7] assigned when the entity is created. The engine's only identity for the entity.       |
| `attributes`    | Key/value pairs that never change during the lifetime of the entity.                                       |
| `relationships` | Typed, directed edges to other entities, referenced by `uid`.                                              |

Entities are always referenced by `uid` and never looked up by their attribute
values. Since UUID v7 embeds a millisecond timestamp, consumers can also order
entities by creation time without an extra attribute.

Note: The existing telemetry registry deduplicates entities by their attribute
values, so two distinct entities with equal attributes silently merge into one.
Identifying entities by `uid` removes this hazard.

How the `uid` maps onto the OpenTelemetry notion of entity identity is an
[unresolved question](#unresolved-questions).

#### Attributes

Each attribute is marked as one of:

- `scope` - Placed on the instrumentation scope of every signal belonging to the
  entity or to an entity it contains (see [Scope](#scope)).
- `metadata` - Descriptive information reported only in entity events and
  `/api/v1/entities`. Example: the `deployment.generation` of a pipeline
  instance.

By convention, most entities have a human-friendly name `<type>.id` marked
`scope`. It is only unique within the containing entity.

An entity may be registered with additional scope attributes, such as
user-configured node attributes. They are carried on the scope like any other
scope attribute.

Status that changes over time, such as the lifecycle phase of a pipeline
instance, its conditions, or its last heartbeat time, is not an entity
attribute. It is reported through [Entity Events](#entity-events) and
`/api/v1/status`.

#### Lifetime

Every entity type has a lifetime of `stable` or `ephemeral`:

- `stable` - The entity cannot be recreated under the same name while its
  containing entity exists, so its name is unambiguous within the containing
  entity.
- `ephemeral` - The entity can be deleted and recreated under the same name
  while its containing entity exists, or it has no name. Its `uid` is placed on
  the scope next to its scope attributes.

For example, if a pipeline is deleted and recreated under the same name in the
same pipeline group, these are different entities and need to be distinguished
from each other (but note that it is a common and valid spatial re-aggregation
to treat them as the same!). `pipeline` is therefore `ephemeral`, while a
`node`, which lives exactly as long as its pipeline instance, is `stable`.

#### Relationships

Relationships never change during the lifetime of an entity. When they would
change, a new entity is created instead (e.g. a pipeline instance is replaced).
Each relationship type has a fixed cardinality and a fixed projection onto
signals:

| Relationship   | Targets     | Projected onto        | Meaning                                      |
| -------------- | ----------- | --------------------- | -------------------------------------------- |
| `part_of`      | Exactly one | Scope attributes      | The source is contained by the target.       |
| `runs_on`      | Exactly one | Data point attributes | The source is placed on the target resource. |
| `member_of`    | Exactly one | Data point attributes | The source is a member of the target group.  |
| `connected_to` | Any number  | Not projected         | Data flows from the source to the target.    |

Projections are inherited through `part_of`: whatever an entity's relationships
project onto signals also applies to the signals of every entity it contains.
For example, a node's metrics carry `core.id` because its pipeline instance
`runs_on` that core.

A relationship type is only projected onto signals if every signal of the entity
could reasonably be grouped by it. `connected_to` fails this test and is never
projected. Metric sets that measure a connection add the peer themselves (see
[Data point attributes](#data-point-attributes)).

#### Ambient and internal entities

The DFE distinguishes between two kinds of entities:

- Ambient - Entities that define the environment the DFE runs in: the host,
  container, process, service instance, NUMA nodes, cores, and so on. The DFE
  does not create or own them. They are discovered by resource detectors or the
  engine, provided through [entity propagation][otel-entity-propagation]
  (`OTEL_ENTITIES`), or configured explicitly under `engine.telemetry.resource`.
- Internal - Entities that are created, owned, and deleted by the DFE: the
  engine, pipeline groups, pipelines, pipeline instances, nodes, ports,
  channels, and extensions.

#### Entity types

An entity model is an abstraction like any other and care must be exercised in
choosing what to model and what not to.

| Type                   | Lifetime    | On scope                                  | `part_of`           | Other relationships                                    | Description                                                                                    |
| ---------------------- | ----------- | ----------------------------------------- | ------------------- | ------------------------------------------------------ | ---------------------------------------------------------------------------------------------- |
| `engine`               | `ephemeral` | `engine.uid`                              | Ambient entities    |                                                        | The DFE instance running inside a process. Root of all internal entities.                      |
| `controller_extension` | `stable`    | `controller_extension.id`                 | `engine`            |                                                        | An extension run by the engine's controller.                                                   |
| `pipeline_group`       | `ephemeral` | `pipeline_group.uid`, `pipeline_group.id` | `engine`            |                                                        | A named group of pipelines.                                                                    |
| `pipeline`             | `ephemeral` | `pipeline.uid`, `pipeline.id`             | `pipeline_group`    |                                                        | A logical pipeline as defined in configuration. Survives rollouts, resizes, and replacements.  |
| `pipeline_instance`    | `ephemeral` | `pipeline_instance.uid`                   | `pipeline`          | `runs_on` `core`                                       | A runtime instance of a logical pipeline. Replaced on every rollout that changes the pipeline. |
| `pipeline_extension`   | `stable`    | `pipeline_extension.id`                   | `pipeline_instance` |                                                        | An extension running inside a pipeline instance.                                               |
| `node`                 | `stable`    | `node.id`                                 | `pipeline_instance` |                                                        | A receiver, processor, or exporter running inside a pipeline instance.                         |
| `port`                 | `stable`    | `port.id`                                 | `node`              | `connected_to` `channel` (output ports)                | An output port of a node, or its single input port named `input`.                              |
| `channel`              | `stable`    | `channel.id`                              | `pipeline_instance` | `connected_to` `port`, `node`, or `pipeline_extension` | A resolved runtime channel (one queue).                                                        |
| `numa_node` (ambient)  | `stable`    |                                           | `host`              |                                                        | A NUMA node of the host.                                                                       |
| `core` (ambient)       | `stable`    | `core.id`                                 | `numa_node`         |                                                        | A CPU core that pipeline instances are placed on.                                              |

The internal entities form a containment tree rooted at the engine:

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

Pdata flows from a node's output port, through a channel, to the input port of
each destination node:

```text
port (output) --connected_to--> channel --connected_to--> port (input)
```

Ports exist only to carry these connections; no signals belong to a port. A
control channel has no sending port. It is fed by the pipeline instance's
runtime controller and is `connected_to` the node or extension it controls.

### Signal modeling

Every signal belongs to exactly one entity. Its resource, scope, and data point
attributes are derived from that entity.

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
resource down to the entity. Each entity in the chain contributes its `uid` if
it is `ephemeral`, and its scope attributes. Together these make up the entity's
[telescoping identity][otel-telescoping].

For example, a metric from any of a node's metric sets carries:

```text
InstrumentationScope:
  name: node
  attributes:
    # pipeline_group (ephemeral)
    pipeline_group.uid: 0193a1c2-...
    pipeline_group.id: ingest

    # pipeline (ephemeral)
    pipeline.uid: 0193a1c3-...
    pipeline.id: otlp_to_kafka

    # pipeline_instance (ephemeral, no name)
    pipeline_instance.uid: 0193a1d7-...

    # node (stable)
    node.id: batch
```

Status is never placed on the scope. Scopes identify the entity attached to a
signal, and in the case of metrics, the scope attributes are a part of the
identity of the metric stream.

#### Data point attributes

Data point attributes come from three sources:

- Entity relationships - The scope attributes of each `runs_on` or `member_of`
  target of the entity or of any entity in its containment chain. Example:
  `core.id`.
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
    pipeline_instance.uid: 0193a1d7-...
    channel.id: c1
Metric: channel.sender.messages
  DataPoint attributes:
    core.id: 3            # pipeline_instance runs_on core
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
      deployment.generation: 2       # metadata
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

A new `/api/v1/entities` admin endpoint returns the full list of entities in the
registry. Each entity is reported as a flat record of its
[entity fields](#entity-fields), with attributes grouped by their marking and
relationships referencing their target by `uid`. Status is not included and
remains available through `/api/v1/status`.

For a pipeline `main` with a receiver `recv` connected to an exporter `exp`:

```json
{
  "generatedAt": "2026-12-11T18:02:06.017451374+00:00",
  "entities": [
    {
      "type": "engine",
      "uid": "0193a1c0-...",
      "attributes": {},
      "relationships": []
    },
    {
      "type": "numa_node",
      "uid": "0193a1c1-...",
      "attributes": {
        "metadata": { "numa_node.id": 0 }
      },
      "relationships": []
    },
    {
      "type": "core",
      "uid": "0193a1c2-...",
      "attributes": {
        "scope": { "core.id": 3 }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c1-..." }]
    },
    {
      "type": "pipeline_group",
      "uid": "0193a1c3-...",
      "attributes": {
        "scope": { "pipeline_group.id": "default" }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c0-..." }]
    },
    {
      "type": "pipeline",
      "uid": "0193a1c4-...",
      "attributes": {
        "scope": { "pipeline.id": "main" }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c3-..." }]
    },
    {
      "type": "pipeline_instance",
      "uid": "0193a1c5-...",
      "attributes": {
        "metadata": { "deployment.generation": 2 }
      },
      "relationships": [
        { "type": "part_of", "uid": "0193a1c4-..." },
        { "type": "runs_on", "uid": "0193a1c2-..." }
      ]
    },
    {
      "type": "node",
      "uid": "0193a1c6-...",
      "attributes": {
        "scope": { "node.id": "recv" },
        "metadata": { "node.urn": "urn:otel:receiver:otlp" }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c5-..." }]
    },
    {
      "type": "port",
      "uid": "0193a1c7-...",
      "attributes": {
        "scope": { "port.id": "default" }
      },
      "relationships": [
        { "type": "part_of", "uid": "0193a1c6-..." },
        { "type": "connected_to", "uid": "0193a1ca-..." }
      ]
    },
    {
      "type": "node",
      "uid": "0193a1c8-...",
      "attributes": {
        "scope": { "node.id": "exp" },
        "metadata": { "node.urn": "urn:otel:exporter:otlp_grpc" }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c5-..." }]
    },
    {
      "type": "port",
      "uid": "0193a1c9-...",
      "attributes": {
        "scope": { "port.id": "input" }
      },
      "relationships": [{ "type": "part_of", "uid": "0193a1c8-..." }]
    },
    {
      "type": "channel",
      "uid": "0193a1ca-...",
      "attributes": {
        "scope": { "channel.id": "c1" }
      },
      "relationships": [
        { "type": "part_of", "uid": "0193a1c5-..." },
        { "type": "connected_to", "uid": "0193a1c9-..." }
      ]
    }
  ]
}
```

A hierarchical view is derived by grouping entities on their `part_of`
relationships.

### `/api/v1/status`

- TODO: Explain how we're going to represent status. Should we change the shape
  of engine status to be aligned to the entity model more explicitly? This could
  maybe be in the "unresolved questions" or "future possibilities" section

## Reference-level explanation

### Changes to existing entities and metric sets

Proposed changes to specific entities and metric sets have been removed from
this RFC as an orthogonal concern, each of which can be evaluated independently.

### Entity declarations

Entity types are declared with an `#[entity]` attribute macro. Fields are either
attributes, marked `#[scope]` or `#[metadata]`, or relationships, marked with
their relationship type and holding the target's `Uid`. The `uid` itself is not
declared; it is assigned by the registry.

```rust
#[entity(type = "engine", lifetime = "ephemeral")]
struct Engine {}

#[entity(type = "numa_node", lifetime = "stable")]
struct NumaNode {
    #[metadata]
    id: u32,
}

#[entity(type = "core", lifetime = "stable")]
struct Core {
    #[scope]
    id: u32,
    #[part_of(NumaNode)]
    numa_node: Uid,
}

#[entity(type = "pipeline_group", lifetime = "ephemeral")]
struct PipelineGroup {
    #[scope]
    id: String,
    #[part_of(Engine)]
    engine: Uid,
}

#[entity(type = "pipeline", lifetime = "ephemeral")]
struct Pipeline {
    #[scope]
    id: String,
    #[part_of(PipelineGroup)]
    pipeline_group: Uid,
}

#[entity(type = "pipeline_instance", lifetime = "ephemeral")]
struct PipelineInstance {
    #[metadata]
    deployment_generation: u64,
    #[part_of(Pipeline)]
    pipeline: Uid,
    #[runs_on(Core)]
    core: Uid,
}

#[entity(type = "node", lifetime = "stable")]
struct Node {
    #[scope]
    id: String,
    #[metadata]
    urn: String,
    #[part_of(PipelineInstance)]
    pipeline_instance: Uid,
}

#[entity(type = "port", lifetime = "stable")]
struct Port {
    #[scope]
    id: String,
    #[part_of(Node)]
    node: Uid,
    /// Set for output ports; input ports are the target of a channel.
    #[connected_to(Channel)]
    channel: Option<Uid>,
}

#[entity(type = "channel", lifetime = "stable")]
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
  chain) and the projected data point attributes (from `runs_on` and
  `member_of`) are computed once at registration and cached.
- `extra_scope` carries additional scope attributes, such as user-configured
  node attributes, which are kept in their existing form.

### Metric sets

Metric sets are registered against an entity handle. Registration attributes are
declared with the existing `#[attribute_set(item, registration)]` mechanism.
Registration rejects any registration or measurement attribute key that collides
with a scope attribute or a projected data point attribute of the entity.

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
- Scope names change to entity types, and some attributes move between the scope
  and data points (e.g. `core.id`). This is a breaking change for existing
  dashboards and alerts on every internal metric.
- With `report_interval: 0`, where we don't report events, there's not a good
  interval for the consumer to use to expire an entity. So if the delete event
  is lost it's not clear how the consumer will expire it.

## Rationale and alternatives

### Hierarchical `/api/v1/entities`

`/api/v1/entities` could instead nest entities under their containing entity.
This duplicates the containment relationships in the document structure and
cannot express relationships outside the containment tree, such as
`connected_to` and `runs_on`. A flat list keeps one representation for every
relationship type.

### Other considerations

- We should consider prefixing our entities with `dfe.` or some other prefix
  based on the final name given to the engine. There is a compelling reason in a
  lot of systems where a dfe and an otc, both with "pipelines" exists.
- This RFC places every scope attribute of the containment chain on the scope. A
  deployment could instead choose to send only the `uid` of the entity and rely
  on entity events to join the remaining attributes back in. That would mean
  moving toward the UUID-only end of the [telescoping
  identity][otel-telescoping] spectrum. Should this be configurable, and at what
  granularity?

## Prior art

Discuss prior art, both good and bad. What can we learn from how other projects
(Rust, OpenDAL, the OpenTelemetry Collector, etc.) solved this? If there is no
prior art, say so -- new ideas are welcome.

## Unresolved questions

- How does an entity's `uid` and attributes map onto the OpenTelemetry
  `entity.id` and `entity.description` of entity events? Whatever the mapping,
  an entity event must be joinable from the scope attributes of the entity's
  signals, which for `stable` entities do not include their `uid`.
- Where should an entity's name (`<type>.id`) appear in entity events and
  `/api/v1/entities` output?
- Do contained entities (nodes, channels) get their own delete events when their
  pipeline instance is deleted, or do consumers infer their deletion through the
  containment relationship?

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
