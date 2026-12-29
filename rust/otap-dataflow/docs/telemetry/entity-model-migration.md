# Migrating to entity scopes

This guide is for operators who use the engine's internal telemetry in
dashboards, alerts, metric views, or scripts.

Internal metrics and logs are moving to a model in which each of them belongs to
one *entity*, such as a node or a channel. This changes attributes and some
metric names. Old names are not exported in parallel.

For all metrics and their attributes, see
[Self-observability](../self-observability.md#metrics-reference).

## Renamed metrics

All other metric names stay the same.

| Before | After |
| --- | --- |
| `channel.receiver.queue.depth` | `channel.queue.depth` |
| `channel.receiver.capacity` | `channel.capacity` |
| `otap.processor.batch.*` | `processor.batch.*` |

The scope name, and the `otel_scope_name` label in Prometheus, changed in the
same way, such as from `channel.receiver` to `channel`.

`channel.queue.depth` and `channel.capacity` are reported once per channel.
Before, every receiver of a channel reported them, so sums over a channel with
several receivers counted its queue several times.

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
| `channel.*` of extension control channels | `channel.kind` (`control`) and `channel.type` (`mpsc`) on the scope | `otel_scope_channel_kind`, `otel_scope_channel_type` |

The engine generates `pipeline.uid`. It changes when the engine starts and when
a pipeline is deleted and created again, so every series with it starts anew at
that point. Leave it out of `by` clauses to aggregate across restarts.

### Changed values

- The `channel.id` of a node's control channel changed from `<node>:control` to
  `node:<node>:control`.
- The `channel.id` of an extension's control channel changed from
  `<extension>:control` to `extension:<extension>:control`.
- `controller.monitor.telemetry.entities` is different, because it also counts
  entities without metrics, such as ports, cores, and pipeline groups.

## Views

The `scope_attributes` of a view selector have to use the new scope attributes,
and its `scope_name` the new names in [Renamed metrics](#renamed-metrics).
Views cannot select on attributes that [moved to the data
points](#attributes-that-moved-to-the-data-points). For `topic` and `protocol`,
select the node by `node.id` instead.

## Logs

Internal logs keep their scope name, which is the log target. Their scope
attributes describe the entity that the log comes from. These changed:

| Logs of | Attributes before | Attributes after |
| --- | --- | --- |
| Everything in a pipeline | `pipeline.group.id`, `numa.node.id`, `deployment.generation` | `pipeline_group.id`, `numa_node.id`, `pipeline_instance.deployment_generation` |
| Everything in a pipeline | None | `pipeline.uid` |
| Nodes | `node.type` | `node.kind` |

## Admin API and dfctl

The JSON, compact JSON, and line protocol formats of `/api/v1/telemetry/metrics`
keep their structure. What changes:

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
| Pipelines, outside of nodes | `pipeline.attrs` | `pipeline_instance` |

`dfctl` relies on these names. Use it with an engine of the same version.
