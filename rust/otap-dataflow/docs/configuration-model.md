# OTAP Dataflow Configuration Model Reference (v1)

This reference describes the exact runtime configuration model used by the OTAP
Dataflow Engine.

If you are learning how to write an engine configuration, start with
[Configuration](configuration.md). Use this document when you need field
semantics, defaults, precedence rules, validation behavior, and reference
details.

If you want background on why this model is structured this way, see
`Design Principles` and `Design Decisions` below.

If you implement receivers/processors/exporters and need crate-level API
details plus custom node config guidance, see:

- [crates/config/README.md](../crates/config/README.md)
- [crates/core-nodes/README.md](../crates/core-nodes/README.md)

## Related Documentation

- Progressive configuration guide: [configuration.md](configuration.md).
- Runtime configuration reference: this document.
- Core node catalog:
  [crates/core-nodes/README.md](../crates/core-nodes/README.md).
- Node URN syntax: [docs/urns.md](urns.md).
- Processor behavior taxonomy: [docs/processors.md](processors.md).
- Runnable configuration examples: [configs/README.md](../configs/README.md).
- Transport header policies: [docs/transport-headers.md](transport-headers.md).
- Codec configuration and validation boundaries: [docs/codecs.md](codecs.md).
- Memory limiter policy: [docs/memory-limiter-phase1.md](memory-limiter-phase1.md).
- Admin live pipeline reconfiguration:
  [docs/admin/live-reconfiguration.md](admin/live-reconfiguration.md).

Per-node documentation lives next to the node implementation under
`crates/core-nodes/src`. Each node README uses predictable headings such as
`Metadata`, `Configuration`, `Examples`, `Telemetry`, and `Limits`, so it can
be read directly by humans and discovered by agents.

## Design Principles

The configuration model is intentionally different from the OpenTelemetry
Collector YAML model. The OTel Arrow Dataflow Engine can interoperate with
Collector protocols and concepts, but its configuration is shaped around the
engine's runtime model rather than YAML shape parity.

The main configuration principles are:

- **Explicit topology**: dataflow edges are declared as `connections`, not
  inferred from ordered receiver, processor, and exporter lists.
- **Predictable runtime shape**: the resolved config should make it clear which
  graph runs in each pipeline, which policies apply, and which topic bindings
  exist.
- **Bounded resources by construction**: channel capacities, topic queues,
  runtime metrics levels, core allocation, and memory limiter behavior are
  modeled as explicit policies.
- **Node-local configuration ownership**: each node owns its `config` payload,
  validation, limits, telemetry, and compatibility notes.
- **Strict validation over permissive loading**: unknown fields and invalid graph
  references are rejected early to catch operator mistakes before startup.
- **Composable advanced topology**: fan-in, fan-out, named output ports, topics,
  and observability pipelines are first-class concepts rather than special cases.
- **Operational debuggability**: stable group, pipeline, node, topic, and output
  identifiers are visible in configuration and can be correlated with runtime
  telemetry.

For broader project-level principles, see
[design-principles.md](design-principles.md).

## Design Decisions

This section records the intentional choices behind the v1 model.

### Root Config, Groups, and Pipelines

The engine accepts a single root spec with `version`, optional defaults, and
`groups`. A group scopes related pipelines and group-level policies. A pipeline
is an executable graph identified by `(group_id, pipeline_id)`.

This hierarchy gives the controller a stable unit for deployment,
observability, resource assignment, and live reconfiguration. It also keeps room
for multiple related pipelines in one engine process without flattening every
runtime concern into one global namespace.

### Nodes and Explicit Connections

Nodes are declared separately from graph wiring. Connections define the DAG.
This is a deliberate difference from Collector pipelines, where a pipeline lists
receivers, processors, and exporters in order.

Explicit connections make branching, fan-in, fan-out, fallback paths, route
outputs, and test topologies visible in one graph. They also let validation
reject missing nodes, invalid output ports, and cycles before the runtime starts.

### Node Types and Node-Local Config

Each node has a `type` expressed as a URN or OTel shortcut, such as
`receiver:otlp`. The `type` selects the implementation and implies the node
kind. The `config` object is then owned by that implementation.

This keeps the common engine schema small while letting each receiver,
processor, and exporter evolve its own configuration and documentation close to
the code that validates it.

### Output Port Semantics

Every receiver and processor has a default output. Multi-output processors can
declare named `outputs`, and connections can select them with syntax such as
`router["logs"]`.

This makes route semantics explicit. It avoids hiding branches inside an
ordered processor chain and lets the engine validate output selectors.

### Policies

Policies are scoped runtime controls. Top-level policies provide defaults,
group policies override those defaults for a group, and pipeline policies
override them for a single pipeline.

Precedence normally applies by policy family instead of deep-merging nested
fragments. The `resources` family is the deliberate exception: its
`core_allocation`, `memory_limiter`, and `rate_limiters` members resolve
independently, while the named `rate_limiters` map resolves as one member rather
than being merged entry by entry. Some policies are intentionally constrained
to specific scopes; for example, the memory limiter is process-wide and only
supported at top-level `policies.resources`.

### Topics

Topics are the supported way to decouple pipelines in the same process. A topic
is declared once, then used by `exporter:topic` and `receiver:topic` nodes.

This keeps direct pipeline wiring local and understandable while still
supporting worker-pool delivery, fan-out, taps, and staged ingest/processing/
egress designs. Topic validation happens during startup so same-pipeline and
cross-pipeline loops through topics are rejected early.

### Internal Observability Pipeline

The internal observability pipeline is configured under
`engine.observability.pipeline`. It uses the same node and connection model as a
regular pipeline, but it has constrained policy support. The engine installs a
default pipeline when the field is omitted, and the pipeline cannot be disabled.

This makes internal telemetry routing explicit without treating observability as
ordinary user dataflow. Resource policies are rejected there because the
observability pipeline is part of engine operation, not an independent workload.

### Strict Loading and Validation

The model favors fail-fast loading and early, actionable errors because a
permissive configuration loader can hide mistakes until traffic flows.
Configuration issues such as unknown fields, invalid schema versions, missing
connection endpoints, graph cycles, invalid output selectors, unsupported policy
placements, and invalid node configs are rejected before startup.

## Configuration File Spec

At startup, the engine runtime accepts a single root configuration file format
(v1).

- `version`: required schema version (`otel_dataflow/v1`)
- `policies`: optional top-level defaults
- `codecs`: optional codec bindings and named configurations inherited by pipelines
- `topics`: optional top-level topic declarations
- `engine`: optional engine-wide settings
- `groups`: pipeline groups map

The engine binary loads this configuration file via `--config`. The
argument accepts a URI that selects the config source:

| URI form | Behavior |
| --- | --- |
| `file:/path/to/config.yaml` | Read from a local file |
| `env:MY_VAR` | Read the full config from an environment variable |
| `yaml:<content>` | Read inline YAML; `::` expands nested key paths |
| `http://host/path` | Read via unauthenticated HTTP GET with retry |
| `https://host/path` | Read via verified, unauthenticated HTTPS GET with retry |
| `/path/to/config.yaml` | Bare path, same as `file:` |

If `--config` is omitted, the engine falls back to `config.yaml` in
the current working directory.

HTTP and HTTPS share content-type detection, a 30-second request timeout, and
exponential retry backoff. HTTPS verifies server certificates and hostnames and
rejects plaintext redirects and URL credentials. Remote bodies default to a 5 MiB
limit. Startup retries indefinitely, while `--validate-and-exit` defaults to one
attempt; both limits have CLI overrides. See
[Configuration Location](configuration.md#configuration-location)
for examples, retry diagnostics, and URL-redaction details.

Standalone pipeline files are not a startup root format.

After startup, the admin API supports live pipeline reconfiguration. A live
reconfigure request submits a pipeline-level config, not a second root file, and
targets exactly one existing `(group_id, pipeline_id)` address. The controller
patches the candidate pipeline into the current in-memory root spec, validates
the resulting full engine snapshot, and then creates, replaces, resizes, or
noops the logical pipeline through a rollout operation.

Live reconfiguration is intentionally narrower than root-file loading:

- The startup YAML file is not rewritten.
- The target pipeline group must already exist.
- Pipeline topology, node configuration, and pipeline-level policy changes are
  supported for the target pipeline.
- Scale-only changes use the same pipeline update path when the effective
  runtime change is `policies.resources.core_allocation`.
- Group-level, engine-level, and topic-broker mutation are out of scope for the
  current live reconfiguration API.

For the API flow, rollout behavior, rollback handling, and current limits, see
[admin/live-reconfiguration.md](admin/live-reconfiguration.md).

`https:`, authenticated config sources, and multi-file merge are not
implemented.

Contributor note: this top-level model is represented in code as
`OtelDataflowSpec`.

Minimal configuration example:

```yaml
version: otel_dataflow/v1
groups:
  default:
    pipelines:
      main:
        nodes:
          otlp/ingest:
            type: receiver:otlp
            config:
              protocols:
                grpc:
                  listening_addr: "127.0.0.1:4317"
          batcher:
            type: processor:batch
            config: {}
          otlp/export:
            type: exporter:otlp_grpc
            config:
              grpc_endpoint: "http://192.0.2.10:4317"
        connections:
          - from: otlp/ingest
            to: batcher
          - from: batcher
            to: otlp/export
```

## Pipeline Groups and Pipelines

The runtime model is hierarchical:

- top-level configuration (root)
- top-level `topics` (optional global topic declarations)
- `groups` (map of pipeline groups)
- group-local `topics` (optional topic declarations inside a group)
- `pipelines` (map of pipelines inside each group)

A **pipeline group** is a logical container for related pipelines.

- It scopes a set of pipelines under one group id.
- It can define group-level `policies` applied to pipelines in that group.
- It can define codec bindings and named configurations inherited by that group.
- It can define group-local `topics` that override top-level topics with the
  same local name for pipelines in that group.
- It is the intermediate level between root defaults and
  pipeline-specific overrides.

A **pipeline** is an executable dataflow graph.

- It contains `nodes`, optional `extensions`, `connections`, and optional
  pipeline-level `policies`.
- It is identified by `(group_id, pipeline_id)`.
- Pipeline ids must be unique within their group.

Example:

```yaml
version: otel_dataflow/v1
groups:
  ingest:
    policies:
      channel_capacity:
          control:
            node: 256
            pipeline: 256
          pdata: 128
    pipelines:
      traces:
        nodes: { ... }
        connections: [ ... ]
      metrics:
        nodes: { ... }
        connections: [ ... ]

  egress:
    pipelines:
      otlp_out:
        nodes: { ... }
        connections: [ ... ]
```

Policy precedence for regular pipelines follows the hierarchy:

- pipeline-level `policies`
- group-level `policies`
- top-level `policies`

Topic declaration precedence for a pipeline in a given group:

- `groups.<group>.topics.<topic>`
- `topics.<topic>`

## Pipeline Structure

At pipeline level:

- `type`: pipeline data type, defaulting to `otap`
- `policies` (optional)
- `codecs` (optional inherited codec settings)
- `nodes`: map of node id -> node declaration
- `extensions`: optional map of extension id -> extension declaration
- `connections`: explicit graph wiring

At node level:

- `type`: `NodeUrn` (`urn:<namespace>:<kind>:<id>` or `<kind>:<id>` for `otel`)
- `config`: node-specific payload
- `outputs` (optional): named output ports for multi-output nodes
- `default_output` (optional): explicit default output port for implicit sends
- `capabilities` (optional): capability bindings to pipeline extensions
- `entity` (optional): node entity enrichment metadata
- `header_capture` (optional): receiver-only transport header capture override
- `header_propagation` (optional): exporter-only transport header propagation
  override
- `rate_limiters` (optional): select one named admission limiter with `[name]`;
  omit the field or use `[]` to leave the node unbound

At connection level:

- `from`: source node id, source selector, or source array (fan-in)
- `to`: destination node id or destination array (fan-out)
- `policies.dispatch` (optional)

Important behavior:

- Graph topology is explicit via `connections`.
- `kind` is inferred from node `type`.
- For single-output nodes, you do not need `outputs` or `default_output`.
- Parsing is strict: unknown fields are rejected to catch typos and mistakes
  early. Applications that embed the engine can place their own engine-level
  configuration under `engine.custom` (see below).

## Engine Section

`engine` is the home for engine-wide settings:

- `state_dir`
- `topics`
- `http_admin`
- `telemetry`
- `runtime`
- `observed_state`
- `observability`
- `controller/extensions`
- `custom`

### Engine State Directory

`engine.state_dir` is an optional explicit absolute path, provisioned before
pipelines start on Linux. It has no default and cannot be added, removed, or
changed during live reconfiguration. Existing journald and scraper checkpoints
are not automatically migrated. See [Engine state directory](state-directory.md)
for permission, durability, platform, and consumer-adoption requirements.

### Engine Topic Settings

Engine-wide topic runtime defaults are declared at `engine.topics`.

- `engine.topics.impl_selection`:
  - `auto` (default): infer the most efficient runtime variant from topology
  - `force_mixed`: disable topology-based optimization and always use the
    mixed implementation

Per-topic `topics.*.impl_selection` overrides this engine-wide default when set.

### Advanced Tokio Runtime Settings

`engine.runtime.tokio` configures the Tokio runtime of **every pipeline
instance** when the engine starts. Changing these settings requires an engine
restart. Leave this block unset to use Tokio's scheduler defaults with task
poll timing disabled.

| Setting | Meaning and tradeoff |
| --- | --- |
| `event_interval` | How often a busy scheduler checks timers and I/O, in scheduler ticks (roughly one task poll), **not milliseconds**. Smaller values check more often; larger values can reduce polling overhead but delay readiness. This is not a latency guarantee. |
| `max_io_events_per_tick` | Maximum number of I/O readiness events returned by one driver poll, not pipeline records or requests. Larger batches can drain bursts faster; smaller ones return control to runnable tasks sooner. Applies to all polls unless a separate busy limit is set. |
| `max_io_events_per_busy_tick` | Overrides the batch size only for nonblocking driver polls. "Busy" means the poll does not wait, not that CPU utilization crossed a threshold. A smaller batch can improve task responsiveness at the cost of more driver polls. If omitted, the regular limit applies. |
| `task_poll_time_histogram` | Diagnostic switch, off by default. Measures time spent inside each task poll, not I/O wait, time waiting to be scheduled, or pipeline latency. Timing adds two clock reads per task poll. Use temporarily to investigate long-running polls. |

`event_interval` must be positive. The two I/O limits each accept `1` through
`4096`, inclusive: each pipeline reserves one event buffer and, when a separate
busy limit is configured, a second buffer.

Enabling task poll timing requires a binary built with
`RUSTFLAGS="--cfg tokio_unstable"`; startup and `--validate-and-exit` reject it
on other builds. The effective `policies.telemetry.tokio_metrics` setting
controls **reporting**, not timing: turning reporting off does not remove the
measurement overhead. See [self-observability](self-observability.md) for the
exported bucket ranges.

Example experiment, **not a recommended default**: compare this setting against
an omitted block under the same load and CPU placement. Measure both throughput
and tail latency before keeping the override.

```yaml
engine:
  runtime:
    tokio:
      event_interval: 127
```

### Engine Telemetry

Internal telemetry settings are declared at `engine.telemetry`. The
`reporting_interval` controls the metric-set snapshot cadence and supplies the
internal telemetry receiver's default registry drain and export interval.
`metrics_sampling_interval` (minimum `100ms`, default `5s`) controls how often
the engine samples process metrics and console output counters. Use `20s` to
sample three times per minute. CPU utilization is averaged over the sampling
window. This startup setting does not change pipeline reporting, metrics
export, or memory limiter checks.
`metric_unregister_grace_period` (default `0s`) keeps the metric sets of
components that shut down visible to metric readers, such as the admin metrics
endpoint, for that long, so a scraper can observe their final values.
`process_metrics` (default `true`) enables the process-wide `engine` metric
set (memory, CPU utilization, and memory limiter state); set it to `false` to
skip sampling and reporting those metrics. Console output metrics are reported
regardless. This switch is separate from the `policies.telemetry` controls
(`pipeline_metrics`, `tokio_metrics`, `runtime_metrics`; see
[Policy Hierarchy](#policy-hierarchy)), which scope pipeline and runtime
metrics and can be set per group or pipeline; `process_metrics` covers the
whole process and is only configurable here. The engine reads it at startup,
so changing it requires a restart. Disabling it only stops reporting: the
memory limiter configured in `policies.resources.memory_limiter` still samples
memory and enforces its limits.

The internal telemetry receiver's `signals` field defaults to `[logs,
metrics]`. A custom receiver may select either `[logs]` or `[metrics]`; logs
must remain enabled whenever the global, engine, or admin log provider uses
`its`. When metrics are selected, the optional `metrics.interval` overrides the
receiver's cold-path interval, and `metrics.views` defines supported name and
description transformations.
When metrics are not selected, the receiver still drains their private ITS
export accumulator without converting or emitting OTLP data. This preserves
registry cleanup and does not consume the admin endpoint's metric view.

The Prometheus replacement is the admin endpoint at `/api/v1/metrics`; its bind
address comes from `engine.http_admin`. The path is fixed, receiver views are
not applied, and reading it does not reset or consume snapshots waiting for ITS
export.

The ITS bridge projects each multivariate metric set into standard univariate
OTLP metrics, which normal OTLP and OTAP exporters can consume. This projection
is transitional pending native multivariate metric-set support in OTAP.

### Observability Pipeline

Engine observability pipeline wiring is declared at
`engine.observability.pipeline`. The field cannot be null. When it is omitted,
the engine installs the following topology: metrics are continuously consumed
by the noop exporter, while logs explicitly configured to use ITS are rendered
by the console exporter. The default `console_async` log path bypasses this
pipeline.

```yaml
engine:
  observability:
    pipeline:
      nodes:
        internal:
          type: "urn:otel:receiver:internal_telemetry"
          config: {}
        router:
          type: "urn:otel:processor:type_router"
          outputs: [logs, metrics]
          config: {}
        logs_console:
          type: "urn:otel:exporter:console"
          config: {}
        metrics_noop:
          type: "urn:otel:exporter:noop"
          config: {}
      connections:
        - from: internal
          to: router
        - from: router["logs"]
          to: logs_console
        - from: router["metrics"]
          to: metrics_noop
```

A custom pipeline replaces this default and must retain exactly one connected
`receiver:internal_telemetry`.

Optional observability policies are supported at:
`engine.observability.pipeline.policies` for:

- `channel_capacity`
- `health`
- `telemetry`

`resources` is intentionally not supported for observability and is rejected.

### Controller Extensions

Trusted in-process controller extensions can be declared at
`engine.controller.extensions`. Each entry uses a standard extension envelope
with a `type` URN and optional extension-specific `config`. These extensions
run with controller-level handles and are not exposed to pipeline nodes as
extension capabilities.

Controller extension implementations are discovered from statically linked Rust
factories registered with `linkme` distributed slices. Custom distributions can
add proprietary controller extensions by depending on the extension crate and
linking it with a side-effect import. See
[Developing Controller Extensions](../README.md#developing-controller-extensions)
for implementation guidance.

Each controller extension factory provides static config validation, so
`--validate-and-exit` rejects unknown controller extension types and invalid
extension-specific config without starting the extension.

The built-in read-only controller monitor is available in the stock
`df_engine` binary:

```yaml
engine:
  controller:
    extensions:
      controller_monitor:
        type: "urn:otel:extension:controller_monitor"
        config:
          interval: "30s"
          log_snapshots: true
```

The monitor periodically records controller-level metrics under
`controller.monitor` and can emit compact internal snapshot logs. It only reads
observed state and telemetry registry state; it does not reconfigure or shut
down pipelines.

### Custom Embedder Configuration

`engine.custom` is an optional map for applications that embed the dataflow
engine as a library. The engine ignores this field entirely -- embedding
binaries can read namespaced keys for their own engine-level concerns.

```yaml
engine:
  custom:
    remote_management:
      server_url: "ws://mgmt.example.com/v1"
      heartbeat_interval_secs: 10
    custom_auth:
      provider: "oidc"
      token_endpoint: "https://auth.example.com/token"
```

## Codec Configuration

The optional `codecs` section defines `bindings` keyed by encoding and reusable
named `configurations`. Omitted bindings use discovered distribution defaults;
this is not an allowlist. A binding contains inline settings or a configuration
reference, never both. Exactly one configuration applies per encoding per pipeline.

Map entries inherit from pipeline, group, then root, with whole-entry replacement
rather than deep option merging. Observability inherits its own declaration and
root only. Empty sections inherit; an empty binding resets that encoding to its
distribution default. Named definitions require an implementation ID. Missing
names, incompatible implementations, and invalid options fail startup.

`codecs.bindings.otlp-bytes.decode.validation` selects `best_effort` or `strict`
for OTLP decoding; built-in defaults remain best effort. Strict decoding does not
validate pass-through or borrowed encoded views. Selected settings participate
in redeployment equality, independent of their scope or reference names. See the
[codec guide](codecs.md) for examples and extension boundaries.

## Policy Hierarchy

Policies include channel capacity, health, runtime telemetry, resources
controls, runtime recovery, transport headers, and authorized identity claim
capture:

```yaml
policies:
  channel_capacity:
      control:
        node: 256
        pipeline: 256
        completion: 512
      pdata: 128
  health:
    # optional overrides; defaults are applied when omitted
  telemetry:
    pipeline_metrics: true
    tokio_metrics: true
    runtime_metrics: basic
  resources:
    core_allocation:
      type: all_cores
    memory_limiter:
      mode: observe_only
      source: auto
      soft_limit: 7 GiB
      hard_limit: 8 GiB
    rate_limiters:
      ingress:
        enforcement: enforce
        aggregation: receiver_instance
        unit: request_bytes
        pressure: soft
        token_bucket:
          allow: 10485760
          interval: 1s
          burst: 10485760
  runtime_recovery:
    enabled: true
    max_restarts: 5
    initial_backoff: 250ms
    max_backoff: 30s
    startup_timeout: 30s
    reset_after: 60s
  transport_headers:
    header_capture:
      headers:
        - match_names: ["x-tenant-id"]
          store_as: tenant_id
    header_propagation:
      default:
        selector:
          type: all_captured
  authorized_identity:
    - claim: sub
      store_as: customer_id
    - claim: groups
      store_as: access_groups
```

For full transport header policy documentation, see
[transport-headers.md](transport-headers.md).

`authorized_identity` selects verified authorization claims for storage in
pdata context. It can be configured at top-level, group, or pipeline policy
scope. The nearest configured scope replaces the complete broader policy list;
entries are not merged across scopes. An empty list at a narrower scope
disables inherited identity capture.

Only OTLP HTTP and gRPC receivers currently produce authorized identity
entries, and only when the receiver binds a `bearer_token_authorizer`
capability. Configuring the policy on another receiver, or on an OTLP receiver
without an authorizer, captures no entries. Missing claims are omitted without
rejecting the request. Single- and multi-valued claims retain their original
cardinality.

Authorized identity entries remain distinct from transport headers. The
current policy does not propagate claims as outbound headers or provide
routing, predicates, composites, required-entry enforcement, or generic
context consumers. See the
[OTLP receiver documentation](../crates/core-nodes/src/receivers/otlp_receiver/README.md)
for the supported authorization path.

Resolution order:

- regular pipelines:
  `groups.<group>.pipelines.<pipeline>.policies` -> `groups.<group>.policies` ->
  top-level `policies`
- observability pipeline:
  `engine.observability.pipeline.policies` -> top-level `policies`

Defaults at top-level:

- `channel_capacity.control.node = 256`
- `channel_capacity.control.pipeline = 256`
- `channel_capacity.control.completion = 512`
- `channel_capacity.pdata = 128`
- `telemetry.pipeline_metrics = true`
- `telemetry.tokio_metrics = true`
- `telemetry.runtime_metrics = basic`
- `resources.core_allocation = all_cores`
- `runtime_recovery.enabled = true`
- `runtime_recovery.max_restarts = 5`
- `runtime_recovery.initial_backoff = 250ms`
- `runtime_recovery.max_backoff = 30s`
- `runtime_recovery.startup_timeout = 30s`
- `runtime_recovery.reset_after = 60s`
- `transport_headers = not set` (opt-in; no headers captured or propagated)
- `authorized_identity = not set` (opt-in; no verified claims captured)

### Core Allocation

`resources.core_allocation` controls the worker cores assigned to each regular
pipeline. It resolves independently at pipeline, group, and top-level policy
scope. The default is:

```yaml
resources:
  core_allocation:
    type: all_cores
```

The supported forms are:

```yaml
# Shared: use every process-visible core.
core_allocation:
  type: all_cores
```

```yaml
# Exclusive: select four cores through the controller's placement strategy.
core_allocation:
  type: core_count
  count: 4
```

```yaml
# Explicit: use inclusive ranges 0-1 and 4-5.
core_allocation:
  type: core_set
  set:
    - start: 0
      end: 1
    - start: 4
      end: 5
```

- `all_cores`: accepts no `count`, `set`, or `pool`. Uses every process-visible
  core and does not reserve cores from other pipelines.
- `core_count`: requires `count`. Selects the requested number of
  unreserved process-visible cores and reserves them against other `core_count`
  allocations. Explicit `core_set` cores are also excluded.
- `core_set`: specify exactly one of `set` (non-empty inclusive ranges) or
  `pool` (a named pool or `auto`). Every member pipeline runs one worker on
  **each** CPU in its set. Explicit sets may overlap other explicit sets.

To share two CPUs without hard-coding host CPU IDs, declare a pool at root
scope and reference it from any pipeline, group, or root allocation:

```yaml
policies:
  resources:
    cpu_pools:
      telemetry: { size: 2 }
    core_allocation: { type: core_set, pool: telemetry }
```

The nearest allocation wins. Only pools selected by regular pipelines reserve
CPUs. Startup honors explicit ranges first, then selects each active fixed-size
pool once in pool-name order using the `core_count` placement strategy. Distinct
pools are disjoint. A fixed pool's `size` must be a positive integer; if its
exact size cannot fit, startup fails before launching pipeline workers.

Use `{ type: core_set, pool: auto }` to share all CPUs left after explicit
sets, fixed pools, and positive `core_count` requests. All `auto` members use
the same remainder, including across groups. An active `auto` pool must have
at least one CPU and cannot coexist with `{ type: core_count, count: 0 }`.
Do not declare a pool named `auto`. Its selection is fixed for the run: CPUs
freed by an unrelated live update do not automatically join it.

Live reconciliation can rename or grow one active fixed-size pool at a time
with the same members. For example, growing `telemetry` from two CPUs to three
needs only **one** free CPU, even if ten pipelines share the pool. Renaming
alone does not restart healthy workers. Use a separate reconciliation for each
pool you want to grow or rename. Shrinking a pool, adding or removing
members, or redistributing `auto` requires a restart. Stopping a member does
not free its reservation. On restart, pools select from the CPUs visible then.
`all_cores` and the system observability worker can still overlap reserved CPUs.

Pipelines with a [Basic work coordinator](work-coordinator.md) cannot use named
pools or `pool: auto`. Recovery can require deleting and recreating the
pipeline, which would change pool membership. Use an explicit `core_set` to
keep those workers on specific CPUs.

Pipeline details report `effectiveCoreAllocation` separately from the editable
pipeline configuration. The TUI uses it to explain how to scale a pool even
when a pipeline inherits its allocation from the group or engine.

For `core_count`, a positive count fails if there are too few unreserved
visible cores. Set `count: 0` to select all currently unreserved visible
cores; this fails if that set is empty.

Each `core_set` range requires `start <= end`; ranges in one allocation cannot
overlap, every requested core must be process-visible, and the set cannot be
empty. `count` is invalid for `all_cores` and `core_set`, while `set` is invalid
for `all_cores` and `core_count`.

On Linux, visible cores reflect the process affinity and cgroup constraints.
The default `core_count` strategy deterministically prefers a single NUMA node
that can satisfy the complete request. If no one node can do so, it selects by
ascending visible core ID across nodes. When NUMA topology is unavailable,
ascending visible core ID provides the deterministic fallback.

Live updates account for committed and accepted in-flight placements. An
explicit `core_set` cannot claim a CPU reserved by a pool. Resource policies
are rejected on the system observability pipeline. Its worker does not make
a reservation and may overlap any regular-pipeline allocation.

Runtime recovery notes:

- `runtime_recovery` applies to regular pipelines and inherits through the
  pipeline, group, and top-level policy scopes. It is not supported by the
  system observability pipeline.
- A panic or ordinary runtime error on a serving core starts a per-core
  recovery streak. Clean runtime exits are not restarted.
- Replacements use newer deployment generations and exponential backoff capped
  by `max_backoff`. A replacement must become admitted and ready within
  `startup_timeout` before it can serve.
- A healthy replacement keeps the streak count until it has remained ready for
  `reset_after`. A later failure after that window starts a fresh streak.
- Exhausting `max_restarts`, or setting `enabled: false`, converts the runtime
  failure into a fatal engine error and requests coordinated process shutdown.

Memory limiter configuration:

- `policies.resources.memory_limiter` is optional and process-wide.
- If configured, `mode` must be explicitly set to `enforce` or `observe_only`.
- The policy is supported only at top-level `policies.resources`.
  Group, pipeline, and observability-pipeline resource placements are rejected.
- In Phase 1, `Soft` remains informational; `Hard` is the ingress-shedding
  threshold.
- Detailed runtime behavior and rollout guidance are documented in
  [memory-limiter-phase1.md](memory-limiter-phase1.md).

Rate limiter configuration:

- Named limiters are declared under `policies.resources.rate_limiters`.
- Any non-empty rate-limiter declaration requires a top-level
  `policies.resources.memory_limiter`, which supplies the process pressure
  signal that activates enforcement.
- A declaration may appear at top-level, group, or pipeline policy scope. The
  nearest declared map replaces the broader map; entries are not deep-merged.
- `rate_limiters: {}` at a narrower policy scope disables an inherited map.
- A node selects one effective limiter with `rate_limiters: [name]` and opts out
  with `rate_limiters: []`.
- Omitting the node field leaves the node unbound, regardless of how many
  limiters are effective.
- An unknown or dimension-incompatible selection fails startup.
- V1 creates one bucket per bound receiver instance. Reusing a declaration does
  not aggregate rate state across receivers or pipelines.
- OTLP supports `request_bytes`; Syslog / CEF supports `messages`.
- Detailed runtime behavior and limits are documented in
  [memory-limiter-phase1.md](memory-limiter-phase1.md).

Control channel keys:

- `node`: per-node control inboxes
- `pipeline`: shared pipeline-runtime orchestration channel
- `completion`: shared Ack/Nack completion channel

Telemetry policy notes:

- `telemetry.runtime_metrics` accepts `none`, `basic`, `normal`, or `detailed`
- this level now gates:
  - channel endpoint transport metrics
  - per-node input/output outcome metrics
  - shared pipeline control-plane metrics such as `pipeline.runtime_control`
    and `pipeline.completion`
- `basic` exports gauges and transport counters
- `normal` adds message and phase counters
- `detailed` adds latency/duration summaries and completion unwind-depth
  distribution
- node-local `telemetry.duration_distribution` accepts `basic`, `normal`, or
  `detailed` and defaults to `normal`
- shared receiver and exporter local duration instruments use the selected
  node-local distribution tier when `duration: true`
- See [Node and Flow Metrics](node-and-flow-metrics.md) to configure and
  interpret node item metrics and processor flow metrics.

Resolution semantics:

- precedence is applied at policy-family level (`channel_capacity`, `health`,
  `telemetry`, and others)
- selected lower scope replaces upper scope for that family
- no cross-scope deep merge of nested fields
- `resources` is the exception: `core_allocation`, `memory_limiter`, and
  `rate_limiters` resolve independently across scopes; the selected
  `rate_limiters` map still replaces the broader map as a whole
- policy objects are default-filled: if a lower-scope `policies` block exists,
  omitted families are populated with defaults at that scope (they do not
  inherit from upper scopes)

## Topic Declarations

Topics are named in-process communication points used to decouple pipelines.
Producers publish to a topic name, and consumers subscribe to that topic name
without direct pipeline-to-pipeline wiring.

Common use cases:

- Fan-out distribution where multiple downstream pipelines consume the same
  stream.
- Worker-pool style processing where multiple consumers share one input stream.
- Isolation between ingest, transform, and egress stages while keeping dataflow
  composition flexible.

Topics are declared in two places:

- global scope: `topics.<name>`
- group scope: `groups.<group>.topics.<name>`

General topic capabilities:

- Inter-pipeline decoupling between ingest, transform, and egress stages.
- Balanced worker-pool processing with one logical stream per subscription
  group.
- Broadcast fan-out / tap pipelines where multiple downstream consumers
  observe the same stream.
- Mixed topologies where one topic serves both balanced and broadcast consumers.

Topic wiring must remain acyclic across topic hops. During startup, the
controller rejects feedback loops that involve declared topics, including:

- same-pipeline loops such as `receiver:topic -> ... -> exporter:topic`
- cross-pipeline loops where one pipeline eventually routes back into an
  earlier topic

Current topic declaration shape:

```yaml
topics:
  raw_signals:
    description: "raw ingest stream"
    backend: in_memory
    impl_selection: auto
    policies:
      balanced:
        queue_capacity: 1000
        on_full: drop_newest
      broadcast:
        queue_capacity: 1000
        on_lag: disconnect
        ack_mode: all
      ack_propagation:
        mode: auto
        max_in_flight: 1024
        timeout: 30s
```

Supported `backend` values:

- `in_memory` (default, currently implemented)
- `quiver` (reserved in the schema and rejected by the current runtime)

Unsupported backend or policy combinations are rejected during startup topic
declaration with explicit errors.

Supported `impl_selection` values:

- `auto`
- `force_mixed`

Supported `balanced.on_full` values:

- `block`
- `drop_newest`

Supported `broadcast.on_lag` values:

- `drop_oldest`
- `disconnect`

Supported `broadcast.ack_mode` values:

- `first` (default): the first subscriber Ack/Nack resolves upstream
- `all`: all subscribers eligible at publish time must Ack; requires
  `on_lag: disconnect` and `ack_propagation.mode: auto`

Supported `ack_propagation` fields:

- `mode`:
  - `disabled`
  - `auto`
- `max_in_flight` (default: `1024`, must be > 0)
- `timeout` (default: `30s`)

`balanced.on_full` applies to balanced delivery paths. `broadcast.on_lag`
applies to broadcast delivery paths. `ack_propagation.mode` applies to the
topic hop as a whole and controls whether Ack/Nack can be bridged across
pipelines. `ack_propagation.max_in_flight` and `ack_propagation.timeout`
govern tracked publish outcomes per publisher handle when Ack/Nack propagation
is enabled.

Processor-local NACKs follow the same rule. For example, when
`content_router` or `signal_type_router` emits a route-local NACK because a
selected route is full, closed, or being drained during shutdown, that
rejection stays local when `ack_propagation.mode: disabled` and is bridged
upstream when `ack_propagation.mode: auto`. See the
[`content_router`](../crates/core-nodes/src/processors/content_router/README.md)
and
[`signal_type_router`](../crates/core-nodes/src/processors/signal_type_router/README.md)
processor docs.

With `ack_propagation.mode: auto`, `broadcast.ack_mode: all` resolves upstream
as Ack only after every subscriber eligible at publish time Acks. Any required
Nack, or a required subscriber disappearing before Acking, resolves upstream
as Nack. Subscribers added after publish are not required. `all` requires
`on_lag: disconnect`, `ack_propagation.mode: auto`, and a broadcast-only
inferred topic mode; startup rejects other combinations.

If no subscribers are eligible at publish time, the empty consensus resolves
immediately as Nack. This prevents a producer from reporting successful
delivery before topic receivers subscribe during startup or live
reconfiguration. The upstream source must retry or durably buffer Nacked
messages for recovery.

Choose the branch topology based on the required Ack boundary:

```text
export completion:  receiver -> retry          -> exporter
durable acceptance: receiver -> durable buffer -> exporter
```

Retry branches keep aggregate topic completion pending until every exporter
reaches a terminal outcome. Durable-buffer branches persist before Acking the
topic and retry exporters independently from branch-local storage. Configure
`ack_propagation.timeout` to exceed the retry budget or expected durable write
latency, respectively.

`ack_mode: all` provides aggregate outcome reporting, not atomic commit or
rollback. A destination that already succeeded keeps the data even if another
destination later fails. Once every branch durably accepts the message, export
completion is owned by the branch-local durable buffers.

Topic defaults:

- `backend = in_memory`
- `impl_selection = engine.topics.impl_selection` (whose default is `auto`)
- `policies.balanced.queue_capacity = 128`
- `policies.balanced.on_full = block`
- `policies.broadcast.queue_capacity = 128`
- `policies.broadcast.on_lag = drop_oldest`
- `policies.broadcast.ack_mode = first`
- `policies.ack_propagation.mode = disabled`
- `policies.ack_propagation.max_in_flight = 1024`
- `policies.ack_propagation.timeout = 30s`

`exporter:topic` may locally override full-queue behavior:

```yaml
nodes:
  publish/raw:
    type: exporter:topic
    config:
      topic: raw_signals
      queue_on_full: drop_newest
```

Exporter-local `queue_on_full` behavior:

- optional (`block` or `drop_newest`)
- precedence: exporter `config.queue_on_full` ->
  topic `policies.balanced.on_full` -> default `block`
- queue capacities remain topic-declaration-only (no exporter-local override)
- broadcast lag handling remains topic-declaration-only via
  `policies.broadcast.on_lag`
- broadcast Ack aggregation remains topic-declaration-only via
  `policies.broadcast.ack_mode`
- Ack/Nack tracking limits remain topic-declaration-only via
  `policies.ack_propagation`

## Output Ports

Terminology:

- In YAML, we use `outputs` and `default_output` for succinctness.
- Conceptually, these fields define output ports.

Node behavior:

- Receivers and processors emit data through output ports.
- Connections without an explicit selector use an output port named `default`.
- Nodes can explicitly declare named output ports with `outputs`.
- If a node declares `outputs`, each selected source port must be listed there;
  this includes `default` when a connection omits a selector.
- Exporters are sinks and do not expose output ports.

## Multi-Output Example

```yaml
version: otel_dataflow/v1
groups:
  default:
    pipelines:
      main:
        nodes:
          otlp/ingest:
            type: receiver:otlp
            config:
              protocols:
                grpc:
                  listening_addr: "127.0.0.1:4317"

          router:
            type: processor:type_router
            outputs: ["logs", "metrics", "traces"]
            config: {}

          logs_exporter:
            type: exporter:otlp_grpc
            config:
              grpc_endpoint: "http://192.0.2.10:4317"

          metrics_exporter:
            type: exporter:noop
            config: {}

          traces_exporter:
            type: exporter:noop
            config: {}

        connections:
          - from: otlp/ingest
            to: router
          - from: router["logs"]
            to: logs_exporter
          - from: router["metrics"]
            to: metrics_exporter
          - from: router["traces"]
            to: traces_exporter
```

Port selection rules:

- If a source uses `router["logs"]`, that named output port is used.
- If `from` omits selector, output port `"default"` is used.
- If `outputs` is declared on a node, referenced source ports must belong to
  that list.

Dispatch policy rules:

- If `policies.dispatch` is omitted, behavior defaults to `one_of`.
- `dispatch: one_of` sends each item to exactly one destination.
- With multiple destinations, `one_of` uses competing consumers on the same
  channel.
- Destination selection is runtime-driven and best-effort balanced, not strict
  deterministic round-robin.
- `dispatch: broadcast` is parsed but not yet supported when `to` has multiple
  destinations.
- For single-destination connections, `policies.dispatch` is accepted but has no
  runtime effect.

## Validation Behavior

Config loading validates:

- Missing source/destination nodes in connections.
- Graph cycles.
- Source output selector validity when node `outputs` is declared.
- Non-zero channel capacities (`control.node`, `control.pipeline`,
  `control.completion`, `pdata`).
- Non-zero topic queue capacities
  (`topics.*.policies.balanced.queue_capacity`,
  `topics.*.policies.broadcast.queue_capacity`).
- Root schema version compatibility (`version: otel_dataflow/v1`).
- Observability constraints (`engine.observability.pipeline.policies.resources`
  is rejected).

## Core Node Catalog

Core nodes are provided by the `otel-arrow-dfe-core-nodes` crate. Use the shortcut
form in YAML, such as `receiver:otlp`, or the full `urn:otel:<kind>:<id>` form.

The authoritative catalog is
[crates/core-nodes/README.md](../crates/core-nodes/README.md). Each catalog row
links to a README beside the node implementation with node-specific
configuration, examples, telemetry, limits, and stability.

## Relationship to the OpenTelemetry Collector

OpenTelemetry Collector compatibility is an important goal, but YAML shape
compatibility is not the goal of this model. The engine uses OTel concepts and
protocols, and many components have Collector analogs, but the runtime has a
different execution model: explicit DAGs, bounded channels, per-core pipeline
instances, explicit Ack/Nack paths, and topics for cross-pipeline decoupling.

The configuration model therefore preserves familiar concepts while making
runtime topology and resource behavior more explicit.

### Conceptual Mapping

- Collector `receivers/processors/exporters` -> `nodes`
- Collector pipeline lists (`receivers -> processors -> exporters`) -> explicit
  `connections`
- Collector component instance id -> node id key under `nodes`
- Collector branch routing patterns -> node `outputs` +
  `from: node["output_port_name"]`

### Key Differences from Collector YAML

- Wiring is explicit in a DAG, not implicit from ordered arrays.
- A single pipeline can express richer fan-in/fan-out relationships directly.
- Node type is a URN with kind suffix (`receiver:otlp`, `processor:batch`,
  etc.).
- Complex topologies (branching, routing, fallback patterns) are modeled through
  graph shape and node semantics.
- Topics are explicit cross-pipeline transports, not implicit component reuse.
- Policy precedence is resolved by engine scope and policy family, not by
  Collector component merge conventions.
- Strict parsing rejects unknown fields and invalid topology early.

## Rationale Summary

The core rationale is:

- Make topology explicit.
- Avoid implicit behaviors that hide fan-in/fan-out semantics.
- Support hyper-edge instead of just point-to-point connections to enable richer
  topologies.
- Separate node declaration from graph wiring.
- Keep node config payloads isolated and owned by node implementations.
- Allow named output ports for advanced topologies.

Issue reference:

- Issue [#1970](https://github.com/open-telemetry/otel-arrow/issues/1970)

## Future Extensions (Not Implemented in v1)

The following ideas are discussed and intentionally left for later steps:

- Additional reserved metadata maps:
  - node-level `attributes`
  - connection-level `attributes`
  - policy-level `attributes`
- Global defaults section (for example edge policy defaults).
- Node-level lifecycle/tenancy/telemetry policies.
- Additional topic policy families, such as slow consumer handling,
  persistence, and delivery guarantees.

## URN Reference

See `docs/urns.md` for the canonical URN format and examples.
