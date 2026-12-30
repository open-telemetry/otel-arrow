# OTAP dataflow engine entity model

## Introduction

This document describes the entity model used by this project to organize and
categorize the collected telemetry data.

As a reminder, an entity is a stable, identifiable subject of observation to
which telemetry signals relate. OpenTelemetry SDKs and protocols do not define
a first-class Entity object. Instead, entities are implicitly modeled through
sets of attributes. OpenTelemetry Semantic Conventions can be used to define the
entities that exist for a given project. A single signal can involve multiple
entities.

Every metric set belongs to one entity. OTLP metrics are exported in one
instrumentation scope per entity. Its name is the entity type, such as `node`,
and its attributes are the entity attributes below.

| Concept    | Role                                          |
|------------|-----------------------------------------------|
| Entity     | The observed thing                            |
| Signal     | The observation                               |
| Attributes | Properties describing the entity or the event |

Note: This document will be replaced by formal OpenTelemetry Semantic
Conventions in the future. For now, it serves as an internal reference for the
project.

## Related guides

- Attribute policy: [attributes-guide.md](attributes-guide.md)
- Stability
  rules: [stability-compatibility-guide.md](stability-compatibility-guide.md)
- Implementation status: [implementation-gaps.md](implementation-gaps.md)

## Attribute ownership

- Resource attributes describe the producing service/process/host/container and
  MUST be attached at the resource level.
- Entity attributes identify in-process entities (pipelines, nodes, channels)
  and MUST be stable for the entity lifetime.
- Signal-specific attributes (when used) MUST be bounded and documented
  alongside the signal.

Project-specific entity attributes use the stable namespace of the entity they
describe, such as `pipeline.*`, `node.*`, or `channel.*`. They reuse upstream
OpenTelemetry attributes when the semantics match and do not require a
universal project prefix.

## Project entities

### Service

The logical service representing the OTAP Engine.

Attributes (resource level):

- `service.name`: The name of the service (e.g. "otap_engine").
- `service.instance.id`: A unique identifier for the service instance.

### Host

The physical or virtual machine where the OTAP Engine is running.

Attributes (resource level):

- `host.id`: A unique identifier for the host machine.
- `host.name`: The hostname of the machine.

### Container

The container instance where the OTAP Engine is running (if applicable).

Attributes (resource level):

- `container.id`

### Process

The process instance of the OTAP Engine running on the host or in the container.

Attributes (resource level):

- `process.pid`
- `process.creation.time`

### NUMA node

A NUMA node of the host.

Attributes:

- `numa_node.id`: NUMA node identifier, or 0 when it is unknown.

### Core

A CPU core that pipeline instances are placed on.

Attributes:

- `core.id`: Core CPU identifier, unique across the host.

### Engine

The OTAP Dataflow Engine running in the process. It is described by the
resource, so the scope of its metrics has no attributes.

Attributes (resource level):

- `engine.uid`: Generated when the engine starts. A configured or detected value
  is ignored with a warning.

### Pipeline group

A configured group of pipelines.

Attributes:

- `pipeline_group.id`: Pipeline group unique identifier.

### Pipeline

A configured pipeline, whichever instances currently run it.

Attributes:

- `pipeline.id`: Pipeline identifier (in scope of the pipeline group).
- `pipeline.uid`: Generated when the pipeline is created. It tells a pipeline
  apart from an earlier one with the same group and id.

### Pipeline instance

One run of a pipeline on one core. The `pipeline`, `pipeline.completion`, and
`pipeline.runtime_control` metric sets belong to it.

Attributes:

- `pipeline_instance.deployment_generation`: Deployment generation of the
  instance.

### Runtime

The Tokio runtime of a pipeline instance. It has no attributes of its own. The
`tokio.runtime` metric set belongs to it.

### Node

A processing unit within a pipeline. There are three types of nodes:

- Receiver: Ingests and translates data from external sources
- Processor: Transforms, filters, batches, or enriches data
- Exporter: Delivers processed data to external systems

Attributes:

- `node.id`: Node unique identifier (in scope of the pipeline).
- `node.urn`: Node plugin URN.
- `node.kind`: Node kind ("receiver", "processor", or "exporter").
- `custom`: Map of the attributes that the user configured for the node. Left out
  if there are none.

Metrics that measure one output port of a node have its id in the `port.id` data
point attribute.

For events, the tracing target and exported `InstrumentationScope.name` identify
the static component type that produced the event. They do not identify a
configured node instance. A component scope is derived from its canonical URN by
removing the `urn:` prefix and replacing colons with dots. Component events use
the target convention defined in the [telemetry crate
README](../../crates/telemetry/README.md#logging-macros), while `node.id`
identifies the runtime instance and `node.urn` carries the complete canonical
component identity.

### Port

An input or output of a node. Ports have no metrics. They describe how nodes are
connected.

Attributes:

- `port.id`: Port identifier (in scope of the node).

### Pipeline extension

An extension in a pipeline. The local and the shared variant of an extension are
separate entities. If no node uses a variant, it is dropped while the pipeline is
built, along with its entity. Background extensions are always kept.

Attributes:

- `pipeline_extension.id`: Extension unique identifier (in scope of the
  pipeline).
- `pipeline_extension.variant`: Variant of the extension ("local" or "shared").

### Channels

Channels connect nodes within a pipeline. There are two types of channels:

- Control Channel: Used for orchestration commands (e.g. config_update, ack,
  timer_tick, shutdown)
- PData Channel: Used for ingesting batches of telemetry signals (metrics, logs,
  events, spans)

Every queue is one `channel` entity, however many nodes send to it or receive
from it. Its metrics are:

- `channel.sender` and `channel.receiver`: the messages that pass each end of
  the channel. On PData channels, the `node.id` and `port.id` datapoint
  attributes name the connected port.
- `channel`: the depth and capacity of the queue, once per channel.

The control channel of an extension has the `pipeline_extension.id` and
`pipeline_extension.variant` datapoint attributes on all of these metrics.

Attributes:

- `channel.id`: Channel identifier (in scope of the pipeline instance).
- `channel.kind`: Channel payload kind ("control" or "pdata").
- `channel.mode`: Concurrency mode of the channel ("local" or "shared").
- `channel.type`: Channel type ("mpsc" or "mpmc").
- `channel.impl`: Channel implementation ("tokio", "flume", "internal").

The `channel.id` format depends on the channel kind:

- Control Channel: `node:{node.id}:control` for a node, and
  `extension:{pipeline_extension.id}:control` for an extension.
- PData Channel: `hyperedge:<hash>`, where the stable hash covers the complete
  source, destination, and dispatch-policy signature.

### Flow

A configured range of processors in a pipeline instance, see
[Node and flow metrics](../node-and-flow-metrics.md).

Attributes:

- `flow.id`: Flow identifier (in scope of the pipeline).
- `flow.start_node`: Identifier of the node where the flow starts.
- `flow.end_node`: Identifier of the node where the flow ends.
- `flow.purpose`: Configured purpose of the flow, or an empty value.

### Controller extension

An extension of the controller. It runs outside of pipelines.

Attributes:

- `controller_extension.id`: Extension unique identifier.

## Stability and identity guarantees

Unless noted otherwise, identifiers are stable for the lifetime of their entity
and may change on restart or reconfiguration.

- `service.instance.id`: Unique per process start (changes on restart).
- `service.name`: Stable per deployment; not guaranteed unique.
- `host.name`: Human-readable hostname; not guaranteed globally unique and may
  change if the host is renamed.
- `container.id`: Stable for the container lifetime.
- `process.pid`, `process.creation.time`: Stable for the process lifetime.
- `numa_node.id`, `core.id`: Stable for a host boot; may change with CPU or NUMA
  reconfiguration.
- `engine.uid`: Unique per engine start.
- `pipeline.uid`: Unique per created pipeline. It stays the same when a pipeline
  is reconfigured, and changes when the pipeline is deleted and created again or
  the engine restarts.
- `pipeline_instance.deployment_generation`: Changes when a pipeline is deployed
  again.
- `pipeline_group.id`, `pipeline.id`, `node.id`: Stable across configuration
  reloads; intended to remain consistent for the same logical pipeline graph.
- `channel.id`: Stable across configuration reloads while its owner or complete
  PData hyperedge signature remains unchanged.
- `port.id`: Stable across configuration reloads for a given pipeline graph.

## Entity relationships

Each entity refers to the entities it is related to:

| Relationship | From | To |
| --- | --- | --- |
| `part_of` | `core` | `numa_node` |
| `part_of` | `pipeline_group`, `controller_extension` | `engine` |
| `part_of` | `pipeline` | `pipeline_group` |
| `part_of` | `pipeline_instance` | `pipeline` |
| `part_of` | `node`, `channel`, `flow`, `runtime`, `pipeline_extension` | `pipeline_instance` |
| `part_of` | `port` | `node` |
| `runs_on` | `pipeline_instance` | `core` |
| `connected_to` | output `port` | `channel` |
| `connected_to` | PData `channel` | input `port` |
| `connected_to` | control `channel` | `node` or `pipeline_extension` |

The scope of a signal has the attributes of its entity and of every entity that
it is part of or runs on. The scope of a node therefore also has the attributes
of its pipeline instance, pipeline, pipeline group, core, and NUMA node. The
engine is the exception: its attributes are on the resource. Relationships of
type `connected_to` add no attributes.

The admin endpoint `/api/v1/entities` returns every entity with its attributes
and relationships, see
[Self-observability](../self-observability.md#admin-http-endpoints).

Metrics name the ends of a channel as well:

- `channel.id` identifies one control-channel owner or one complete PData
  hyperedge; all ends of a PData hyperedge share the same `channel.id`.
- The connected nodes are the `node.id` datapoint attributes of `channel.sender`
  and `channel.receiver`.
- Endpoint role is implied by the metric set (e.g. `channel.sender` vs
  `channel.receiver`), not by a channel attribute.

## Entity lifetimes

The engine, core, and NUMA node entities stay until the engine exits. Pipeline
groups, pipelines, pipeline instances, and controller extensions are removed
some time after they stop, together with everything that is part of them. For
example, a pipeline instance and all its nodes, ports, channels, and metric sets
are removed at once.

A stopped entity stays visible for at least
`engine.telemetry.metric_unregister_grace_period`. After that, the next export
of the internal telemetry receiver collects its final metrics and removes it.
Without such a receiver, the engine removes it shortly after the grace period.
At most 1,024 stopped entities with their parts are kept. Above that, the oldest
are removed early, with a warning.

If an export is cancelled, the next one contains the final metrics of entities
that were removed in the meantime. At most 10,000 of these metric sets are kept,
counting one with measurement attributes once per exported combination. Above
that, the oldest are dropped, with a warning.
