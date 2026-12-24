# Migrating to entity scopes

This guide is for operators who use the engine's internal telemetry in
dashboards, alerts, metric views, or scripts.

Internal metrics and logs are moving to a model in which each of them belongs to
one *entity*, such as a node or a channel. This changes attributes. Old names
are not exported in parallel.

For all metrics and their attributes, see
[Self-observability](../self-observability.md#metrics-reference).

The metrics of nodes, channels, flows, and pipeline extensions still use the old
attributes.

## Attributes and labels

In Prometheus, scope attributes have the `otel_scope_` prefix.

### Renamed scope attributes

| Metrics | Attribute before | Attribute after | Label before | Label after |
| --- | --- | --- | --- | --- |
| `pipeline`, `pipeline.completion`, `pipeline.runtime_control`, and `tokio.runtime` | `pipeline.group.id` | `pipeline_group.id` | `otel_scope_pipeline_group_id` | Unchanged |
| `pipeline`, `pipeline.completion`, `pipeline.runtime_control`, and `tokio.runtime` | `numa.node.id` | `numa_node.id` | `otel_scope_numa_node_id` | Unchanged |
| `pipeline`, `pipeline.completion`, `pipeline.runtime_control`, and `tokio.runtime` | `deployment.generation` | `pipeline_instance.deployment_generation` | `otel_scope_deployment_generation` | `otel_scope_pipeline_instance_deployment_generation` |
| `controller.monitor.*` | `extension.id` | `controller_extension.id` | `otel_scope_extension_id` | `otel_scope_controller_extension_id` |

### New attributes

| Metrics | Attribute | Label |
| --- | --- | --- |
| `pipeline`, `pipeline.completion`, `pipeline.runtime_control`, and `tokio.runtime` | `pipeline.uid` on the scope | `otel_scope_pipeline_uid` |

The engine generates `pipeline.uid`. It changes when the engine starts and when
a pipeline is deleted and created again, so every series with it starts anew at
that point. Leave it out of `by` clauses to aggregate across restarts.

### Changed values

- `controller.monitor.telemetry.entities` is different, because it also counts
  entities without metrics, such as cores and pipeline groups.

## Views

The `scope_attributes` of a view selector have to use the new scope attributes,
and its `scope_name` the new names in [Renamed metrics](#renamed-metrics).

## Logs

Internal logs keep their scope name, which is the log target. Their scope
attributes describe the entity that the log comes from. These changed:

| Logs of | Attributes before | Attributes after |
| --- | --- | --- |
| Pipelines, outside of nodes | `pipeline.group.id`, `numa.node.id`, `deployment.generation` | `pipeline_group.id`, `numa_node.id`, `pipeline_instance.deployment_generation` |
| Pipelines, outside of nodes | None | `pipeline.uid` |

## Admin API and dfctl

The JSON, compact JSON, and line protocol formats of `/api/v1/telemetry/metrics`
keep their structure. What changes:

- The attribute keys, as listed in [Attributes and
  labels](#attributes-and-labels).

The `attrs` parameter of `/api/v1/telemetry/metrics/aggregate` needs the new
keys, such as `attrs=pipeline_group.id`. Metrics that still use the old
attributes need the old keys.

In `/api/v1/telemetry/logs` and `/api/v1/telemetry/logs/stream`, the
`attributes` of each entry in `contexts` changed as described in [Logs](#logs).
Its `schema_name` is now the entity type:

| Logs of | `schema_name` before | `schema_name` after |
| --- | --- | --- |
| Pipelines, outside of nodes | `pipeline.attrs` | `pipeline_instance` |

`dfctl` relies on these names. Use it with an engine of the same version.
