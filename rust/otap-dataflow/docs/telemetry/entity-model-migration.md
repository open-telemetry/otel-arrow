# Migrating to entity scopes

This guide is for operators who use the engine's internal telemetry in
dashboards, alerts, metric views, or scripts.

Internal metrics used to be exported in one instrumentation scope per metric
set, such as `node.input` and `node.output`. They are now exported in one scope
per *entity*, such as a node or a channel. This changes scope names, many
attributes, and nearly all Prometheus metric names. Old names are not exported
in parallel. Most OTLP metric names, and the values and units of all metrics,
stay the same.

For the entity types and their attributes, see the
[entity model](entity-model.md). For all metrics, see
[Self-observability](../self-observability.md#metrics-reference).

## What to update

| You use | Update |
| --- | --- |
| Prometheus dashboards and alerts | [Metric names](#prometheus-metric-names) and [labels](#attributes-and-labels) |
| OTLP metrics in a backend | [Scope names](#scope-names), [renamed metrics](#renamed-metrics), and [attributes](#attributes-and-labels) |
| Metric views | [`scope_name`, `scope_attributes`, and `instrument_name`](#views) |
| Internal logs in a backend | [Scope attributes](#logs) |
| Admin JSON, line protocol, or `dfctl` | [Admin API](#admin-api-and-dfctl) |

## Before and after

The messages that a receiver `gen` sends to a channel, in OTLP:

```text
# Before
InstrumentationScope:
  name: channel.sender
  attributes:
    pipeline.group.id: default
    pipeline.id: main
    deployment.generation: 0
    core.id: 0
    numa.node.id: 0
    channel.id: hyperedge:050b1a602c8311f9
    channel.kind: pdata
    channel.mode: local
    channel.type: mpsc
    channel.impl: internal
    node.id: gen
    node.port: default
    node.type: receiver
    node.urn: urn:otel:receiver:traffic_generator
Metric: channel.sender.messages
  DataPoint attributes:
    signal: logs
    outcome: success

# After
InstrumentationScope:
  name: channel
  attributes:
    pipeline_group.id: default
    pipeline.id: main
    pipeline.uid: 01a2bb23-81ce-72c0-a0de-b0089cca379e
    pipeline_instance.deployment_generation: 0
    core.id: 0
    numa_node.id: 0
    channel.id: hyperedge:050b1a602c8311f9
    channel.kind: pdata
    channel.mode: local
    channel.type: mpsc
    channel.impl: internal
Metric: channel.sender.messages
  DataPoint attributes:
    node.id: gen
    port.id: default
    signal: logs
    outcome: success
```

## Scope names

The scope name of a metric, and its `otel_scope_name` label in Prometheus, is
now the entity type:

| Before (metric set name) | After (entity type) |
| --- | --- |
| `node.*`, `receiver.*`, `processor.*`, `otap.processor.batch`, `exporter.*`, `admission.rate_limiter` | `node` |
| `channel.sender`, `channel.receiver` | `channel` |
| `flow.input`, `flow.output`, `flow.compute`, `flow.dropped` | `flow` |
| `pipeline`, `pipeline.completion`, `pipeline.runtime_control` | `pipeline_instance` |
| `tokio.runtime` | `runtime` |
| `extension.auth`, `extension.lifecycle` | `pipeline_extension` |
| `controller.monitor` | `controller_extension` |
| `engine`, `engine.console_output` | `engine` |

## Renamed metrics

All other OTLP metric names stay the same.

| Before | After |
| --- | --- |
| `channel.receiver.queue.depth` | `channel.queue.depth` |
| `channel.receiver.capacity` | `channel.capacity` |
| `otap.processor.batch.*` | `processor.batch.*` |

`channel.queue.depth` and `channel.capacity` are reported once per channel.
Before, every receiver of a channel reported them, so sums over a channel with
several receivers counted its queue several times.

## Prometheus metric names

Names now start with the metric set name, so they match the OTLP names. Units
and the `_total`, `_min`, `_max`, `_sum`, and `_count` suffixes stay the same:

```text
<name>{otel_scope_name="<metric set>"}
  -> <metric set>_<name>{otel_scope_name="<entity type>"}
```

Dots in the metric set name become underscores. This applies to every metric
except those in [Renamed metrics](#renamed-metrics), which use their new name.
Examples:

| Before | `otel_scope_name` before | After | `otel_scope_name` after |
| --- | --- | --- | --- |
| `messages_total` | `channel.sender` | `channel_sender_messages_total` | `channel` |
| `failures_total` | `channel.sender` | `channel_sender_failures_total` | `channel` |
| `messages_total` | `channel.receiver` | `channel_receiver_messages_total` | `channel` |
| `queue_depth` | `channel.receiver` | `channel_queue_depth` | `channel` |
| `capacity` | `channel.receiver` | `channel_capacity` | `channel` |
| `messages_total` | `node.input` | `node_input_messages_total` | `node` |
| `messages_total` | `node.output` | `node_output_messages_total` | `node` |
| `duration_seconds_sum` | `node.completion` | `node_completion_duration_seconds_sum` | `node` |
| `messages_total` | `receiver.received` | `receiver_received_messages_total` | `node` |
| `messages_total` | `exporter.attempted` | `exporter_attempted_messages_total` | `node` |
| `flushes_size_total` | `otap.processor.batch` | `processor_batch_flushes_size_total` | `node` |
| `items_total` | `flow.dropped` | `flow_dropped_items_total` | `flow` |
| `uptime` | `pipeline` | `pipeline_uptime` | `pipeline_instance` |
| `task_active_count` | `tokio.runtime` | `tokio_runtime_task_active_count` | `runtime` |
| `spawned_total` | `extension.lifecycle` | `extension_lifecycle_spawned_total` | `pipeline_extension` |
| `memory_rss` | `engine` | `engine_memory_rss` | `engine` |

A metric name now identifies one metric, so queries no longer need
`otel_scope_name`.

## Attributes and labels

In Prometheus, scope attributes have the `otel_scope_` prefix and data point
attributes do not. Attributes that moved from the scope to the data points
therefore lose the prefix.

### Renamed scope attributes

| Metrics | Attribute before | Attribute after | Label before | Label after |
| --- | --- | --- | --- | --- |
| All in a pipeline | `pipeline.group.id` | `pipeline_group.id` | `otel_scope_pipeline_group_id` | Unchanged |
| All in a pipeline | `numa.node.id` | `numa_node.id` | `otel_scope_numa_node_id` | Unchanged |
| All in a pipeline | `deployment.generation` | `pipeline_instance.deployment_generation` | `otel_scope_deployment_generation` | `otel_scope_pipeline_instance_deployment_generation` |
| All of a node | `node.type` | `node.kind` | `otel_scope_node_type` | `otel_scope_node_kind` |
| `flow.*` | `flow.node.start` | `flow.start_node` | `otel_scope_flow_node_start` | `otel_scope_flow_start_node` |
| `flow.*` | `flow.node.end` | `flow.end_node` | `otel_scope_flow_node_end` | `otel_scope_flow_end_node` |
| `extension.*` | `extension.id` | `pipeline_extension.id` | `otel_scope_extension_id` | `otel_scope_pipeline_extension_id` |
| `extension.*` | `extension.variant` | `pipeline_extension.variant` | `otel_scope_extension_variant` | `otel_scope_pipeline_extension_variant` |
| `controller.monitor.*` | `extension.id` | `controller_extension.id` | `otel_scope_extension_id` | `otel_scope_controller_extension_id` |

### Attributes that moved to the data points

| Metrics | Scope attribute before | Data point attribute after | Label before | Label after |
| --- | --- | --- | --- | --- |
| `channel.sender.*` and `channel.receiver.messages` of PData channels | `node.id` | `node.id` | `otel_scope_node_id` | `node_id` |
| `channel.sender.*` and `channel.receiver.messages` of PData channels | `node.port` | `port.id` | `otel_scope_node_port` | `port_id` |
| `node.output.*`, and `node.completion.*` of receivers | `node.port` | `port.id` | `otel_scope_node_port` | `port_id` |
| `flow.dropped.*` | `flow.node.decision` | `node.id` | `otel_scope_flow_node_decision` | `node_id` |
| `channel.*` of extension control channels | `extension.id` | `pipeline_extension.id` | `otel_scope_extension_id` | `pipeline_extension_id` |
| `channel.*` of extension control channels | `extension.variant` | `pipeline_extension.variant` | `otel_scope_extension_variant` | `pipeline_extension_variant` |
| `receiver.topic.*`, `receiver.received.*`, `receiver.processing.*`, `exporter.topic.*`, and `exporter.attempted.*` of topic nodes | `topic` | `topic` | `otel_scope_topic` | `topic` |
| `receiver.received.*` and `receiver.processing.*` of syslog receivers | `protocol` | `protocol` | `otel_scope_protocol` | `protocol` |

One data point attribute was renamed: `destination` on
`processor.fanout.timed.out` is now `port.id`. Its label changed from
`destination` to `port_id`.

### Removed scope attributes

| Metrics | Attributes | Labels |
| --- | --- | --- |
| `channel.*` | `node.type`, `node.urn`, `custom` | `otel_scope_node_type`, `otel_scope_node_urn`, `otel_scope_custom` |
| `channel.queue.depth`, `channel.capacity`, and all metrics of node control channels | `node.id`, `node.port` | `otel_scope_node_id`, `otel_scope_node_port` |
| `node.input.*`, `node.output.*`, `node.completion.*` | `channel.id`, `channel.kind`, `channel.mode`, `channel.type`, `channel.impl` | `otel_scope_channel_id`, `otel_scope_channel_kind`, `otel_scope_channel_mode`, `otel_scope_channel_type`, `otel_scope_channel_impl` |
| `node.input.*`, and `node.completion.*` of processors and exporters | `node.port` | `otel_scope_node_port` |
| `flow.input.*`, `flow.output.*`, `flow.compute.*` | `flow.node.decision`, which was always empty | `otel_scope_flow_node_decision` |
| `extension.*`, and `channel.*` of extension control channels | `scope.kind` | `otel_scope_scope_kind` |

The control channel of a node still names it: its `channel.id` is
`node:<node>:control`.

### New attributes

| Metrics | Attribute | Label |
| --- | --- | --- |
| All in a pipeline | `pipeline.uid` on the scope | `otel_scope_pipeline_uid` |
| All, and logs | `engine.uid` on the resource | `engine_uid` on `target_info` |
| `channel.*` of extension control channels | `channel.kind` (`control`) and `channel.type` (`mpsc`) on the scope | `otel_scope_channel_kind`, `otel_scope_channel_type` |

The engine generates both uids. `pipeline.uid` changes when the engine starts
and when a pipeline is deleted and created again, so every series of a pipeline
starts anew at that point. Leave it out of `by` clauses to aggregate across
restarts.

A configured or detected `engine.uid` resource attribute is ignored. The engine
then logs the warning `controller.configured_engine_uid_ignored` at startup.

### Changed values

- The `channel.id` of a node's control channel changed from `<node>:control` to
  `node:<node>:control`.
- The `channel.id` of an extension's control channel changed from
  `<extension>:control` to `extension:<extension>:control`.
- `controller.monitor.telemetry.entities` is different, because it also counts
  entities without metrics, such as ports, cores, and pipeline groups.

## PromQL examples

Messages sent per node:

```promql
# Before
sum by (otel_scope_node_id) (
  rate(messages_total{otel_scope_name="channel.sender", otel_scope_channel_kind="pdata"}[5m])
)

# After
sum by (node_id) (
  rate(channel_sender_messages_total{otel_scope_channel_kind="pdata"}[5m])
)
```

Messages sent per output port of a node:

```promql
# Before
sum by (otel_scope_node_port) (
  rate(messages_total{otel_scope_name="node.output", otel_scope_node_id="router"}[5m])
)

# After
sum by (port_id) (
  rate(node_output_messages_total{otel_scope_node_id="router"}[5m])
)
```

How full the input channel of a node is. The queue no longer names its
receivers, so the query finds the channel through
`channel_receiver_messages_total`:

```promql
# Before
queue_depth{otel_scope_name="channel.receiver", otel_scope_channel_kind="pdata", otel_scope_node_id="router"}
  / capacity{otel_scope_name="channel.receiver", otel_scope_channel_kind="pdata", otel_scope_node_id="router"}

# After
channel_queue_depth / channel_capacity
  and on (otel_scope_pipeline_uid, otel_scope_pipeline_instance_deployment_generation, otel_scope_core_id, otel_scope_channel_id)
  channel_receiver_messages_total{node_id="router"}
```

Messages received per topic:

```promql
# Before
sum by (otel_scope_topic) (
  rate(messages_total{otel_scope_name="receiver.received", otel_scope_topic!=""}[5m])
)

# After
sum by (topic) (
  rate(receiver_received_messages_total{topic!=""}[5m])
)
```

## Views

View selectors match what is exported, so they have to be updated:

- `scope_name` has to be an entity type. With any other value the view has no
  effect, and the internal telemetry receiver logs the warning
  `internal_telemetry_receiver.view.unknown_scope_name` at startup.
- `instrument_name` has to be the full metric name. The short name, such as
  `messages`, no longer matches.
- `scope_attributes` has to use the new scope attributes.

```yaml
# Before
views:
  - selector:
      scope_name: receiver.received
      scope_attributes:
        pipeline.group.id: default
      instrument_name: messages
    stream:
      name: received_messages

# After
views:
  - selector:
      scope_name: node
      scope_attributes:
        pipeline_group.id: default
      instrument_name: receiver.received.messages
    stream:
      name: received_messages
```

A full metric name identifies one metric, so `scope_name` is optional when
`instrument_name` is given.

Some views are no longer possible:

- Views cannot select on attributes that
  [moved to the data points](#attributes-that-moved-to-the-data-points). For
  `topic` and `protocol`, select the node by `node.id` instead.
- Two metrics of one entity cannot be renamed to the same name, such as
  `node.input.messages` and `node.output.messages` to `messages`. This is an
  error that stops the internal telemetry receiver.
- A metric set cannot be selected as a whole. List its metrics instead.

## Logs

Internal logs keep their scope name, which is the log target. Their scope
attributes describe the entity that the log comes from. These changed:

| Logs of | Attributes before | Attributes after |
| --- | --- | --- |
| Everything in a pipeline | `pipeline.group.id`, `numa.node.id`, `deployment.generation` | `pipeline_group.id`, `numa_node.id`, `pipeline_instance.deployment_generation` |
| Everything in a pipeline | None | `pipeline.uid` |
| Nodes | `node.type` | `node.kind` |
| Pipeline extension tasks | None | `pipeline_extension.id`, `pipeline_extension.variant` |
| Controller extension tasks | None | `controller_extension.id` |

Logs of pipeline extension tasks only had the attributes of their pipeline
before. Logs of controller extension tasks had no scope attributes.

## Admin API and dfctl

The JSON, compact JSON, and line protocol formats of
`/api/v1/telemetry/metrics` keep their structure. They still have one entry per
metric set, with short metric names. What changes:

- The attribute keys, as listed in [Attributes and
  labels](#attributes-and-labels).
- `otap.processor.batch` is now `processor.batch`.
- Attributes that [moved to the data
  points](#attributes-that-moved-to-the-data-points) also moved in the JSON
  formats, from `.metric_sets[].attributes` to:
  - `.metric_sets[].metrics[].attributes` in `json`
  - `.metric_sets[].data_point_attributes` in `json_compact`

  The line protocol writes both kinds as tags, so only renamed keys matter
  there.
- `queue.depth` and `capacity` moved from the metric set `channel.receiver` to
  the new metric set `channel`.
- In `json` and `json_compact`, each metric set has the new fields `entity_type`
  and `entity_uid`. They are the `type` and `uid` of its entity in
  `/api/v1/entities`.

The queue depth of all PData channels, from the JSON format:

```bash
# Before
curl -s 'http://127.0.0.1:8080/api/v1/telemetry/metrics?format=json&keep_all_zeroes=true' |
  jq -r '.metric_sets[]
    | select(.name == "channel.receiver" and .attributes["channel.kind"].String == "pdata")
    | .attributes["channel.id"].String as $channel
    | .metrics[] | select(.name == "queue.depth")
    | [$channel, .value] | @tsv'

# After
curl -s 'http://127.0.0.1:8080/api/v1/telemetry/metrics?format=json&keep_all_zeroes=true' |
  jq -r '.metric_sets[]
    | select(.name == "channel" and .attributes["channel.kind"].String == "pdata")
    | .attributes["channel.id"].String as $channel
    | .metrics[] | select(.name == "queue.depth")
    | [$channel, .value] | @tsv'
```

The messages sent per node of the pipeline `main`. `node.id` moved to the data
points:

```bash
# Before
curl -s 'http://127.0.0.1:8080/api/v1/telemetry/metrics?format=json&keep_all_zeroes=true' |
  jq -r '[.metric_sets[]
    | select(.name == "channel.sender" and .attributes["channel.kind"].String == "pdata"
        and .attributes["pipeline.id"].String == "main")
    | .attributes["node.id"].String as $node
    | .metrics[] | select(.name == "messages") | {node: $node, value}]
    | group_by(.node)[] | [.[0].node, (map(.value) | add)] | @tsv'

# After
curl -s 'http://127.0.0.1:8080/api/v1/telemetry/metrics?format=json&keep_all_zeroes=true' |
  jq -r '[.metric_sets[]
    | select(.name == "channel.sender" and .attributes["channel.kind"].String == "pdata"
        and .attributes["pipeline.id"].String == "main")
    | .metrics[] | select(.name == "messages")
    | {node: .attributes["node.id"].String, value}]
    | group_by(.node)[] | [.[0].node, (map(.value) | add)] | @tsv'
```

The `attrs` parameter of `/api/v1/telemetry/metrics/aggregate` needs the new
keys, such as `attrs=pipeline_group.id`. It only matches scope attributes. Keys
that moved to the data points, such as `topic`, no longer split its results.

In `/api/v1/telemetry/logs` and `/api/v1/telemetry/logs/stream`, the
`attributes` of each entry in `contexts` changed as described in [Logs](#logs).
Its `schema_name` is now the entity type:

| Logs of | `schema_name` before | `schema_name` after |
| --- | --- | --- |
| Nodes | `node.attrs` | `node` |
| Nodes with custom attributes | `node.custom.attrs` | `node` |
| Pipelines, outside of nodes and extensions | `pipeline.attrs` | `pipeline_instance` |
| Pipeline extension tasks | `pipeline.attrs` | `pipeline_extension` |
| Controller extension tasks | No context | `controller_extension` |

The `console_async` log provider prints the same names, such as `entity/node:`
instead of `entity/node.attrs:`.

`dfctl` relies on these names. Use it with an engine of the same version.

The new endpoint `/api/v1/entities` returns every entity as one JSON object per
line, with its attributes and its relationships to other entities. For example,
the kind and id of all nodes:

```bash
curl -s http://127.0.0.1:8080/api/v1/entities |
  jq -r 'select(.type == "node") | [.attributes.kind, .attributes.id] | @tsv'
```

## Repeated scopes and data points

The export no longer adds up metric sets with equal attributes:

- A metric set that is registered twice on one entity is exported as separate
  data points of the same metric.
- Two entities with equal attributes are exported as two scopes with equal names
  and attributes. This happens for a short time when a new pipeline instance
  replaces one with the same deployment generation on the same core, such as
  after a rollback or a quick resize down and up. It lasts until the first
  export that starts after
  `engine.telemetry.metric_unregister_grace_period` is over. This time always
  applies, also without an internal telemetry receiver.
