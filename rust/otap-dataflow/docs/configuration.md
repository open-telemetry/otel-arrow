# Configuration

This guide is the practical starting point for OTel Arrow Dataflow Engine
configuration. It walks from the file loaded by `df_engine` to the root
structure, runtime defaults, pipeline topology, node configuration, policies,
topics, observability, and validation workflow.

Read it sequentially if you are configuring the engine for the first time, or
use the section headings as a checklist when reviewing YAML. For exact field
semantics, defaults, precedence rules, and validation behavior, use the
[configuration model reference](configuration-model.md); for node-specific
config payloads, use the [core node catalog](../crates/core-nodes/README.md),
[development node catalog](../crates/dev-nodes/README.md), and
[contrib node catalog](../crates/contrib-nodes/README.md).

> [!WARNING]
> This project is experimental. The configuration format is not yet stable and
> can change at any moment, including incompatible changes between releases.

## Configuration Location

The `df_engine` binary reads one root configuration through `--config`.
If you need to build or run `df_engine` locally first, start with the
[Development Setup](../README.md#development-setup) section in the main README.

If `--config` is omitted, the engine looks for `config.yaml` in the current
working directory.

Supported config sources:

<!-- markdownlint-disable MD013 -->

| Source                      | Description                                                                                |
| --------------------------- | ------------------------------------------------------------------------------------------ |
| `/path/to/config.yaml`      | Bare local path. Treated the same as `file:`.                                              |
| `file:/path/to/config.yaml` | Local file path. `.json` files parse as JSON; other files parse as YAML.                   |
| `env:MY_VAR`                | Environment variable containing the full configuration text.                               |
| `yaml:<content>`            | Inline YAML. `::` expands nested keys for small test fragments.                            |
| `http://host/path`          | Unauthenticated HTTP GET. JSON is detected from `Content-Type`; otherwise YAML is assumed. |
| `https://host/path`         | Verified, unauthenticated HTTPS GET. Same format detection as HTTP.                        |

<!-- markdownlint-enable MD013 -->

HTTP and HTTPS requests have a 30-second timeout per request. Failed fetches,
including TLS failures and non-2xx responses, retry with exponential backoff
starting at 500ms and capped at 60 seconds between attempts. By default, startup
waits indefinitely for a successful fetch. Validation (`--validate-and-exit`)
defaults to one attempt. Use `--config-max-attempts COUNT` to override either
default. The first retry failure is reported immediately; subsequent retry
diagnostics are limited to one every 30 seconds.

Remote response bodies are limited to 5 MiB (5,242,880 bytes), even when
`Content-Length` is absent. Oversized responses fail without retrying.
Use `--config-max-bytes BYTES` to increase the limit. Both limits must be nonzero.
Local configuration sources do not initialize HTTP clients or TLS.

HTTPS verifies the server certificate and hostname using the default TLS trust
configuration and the binary's selected `crypto-*` backend. Certificate
verification is never disabled. HTTPS redirects are followed up to 10 hops;
redirects to plaintext HTTP are rejected. No Authorization header or client
certificate is configured. URL credentials are rejected, including in redirect
targets, and automatic Referer headers are disabled. Diagnostics and validation
output replace supplied usernames, passwords, queries, and fragments with
`[REDACTED]` markers so their presence remains visible. Query names and values are
both hidden; signed queries remain intact in actual requests. Authenticated config
sources, custom CA options, and multi-file merge are not implemented.

Fetch a remote configuration over HTTPS, or validate it without starting
pipelines:

```bash
df_engine --config https://config.example.com/pipeline.yaml
df_engine --config https://config.example.com/pipeline.json --validate-and-exit
df_engine --config https://config.example.com/pipeline.yaml --config-max-attempts 3 --config-max-bytes 10485760
```

Run with a config file:

```bash
cargo run -- --config configs/otlp-otlp.yaml
```

Validate a file before running it:

```bash
cargo run -- --config configs/otlp-otlp.yaml --validate-and-exit
```

Validation parses YAML or JSON, validates the root model, checks graph
references, checks that every node type is registered in the binary, and runs
node-specific config validation when the component provides it. It also compiles
context bindings, including qualified propagation selectors.

After loading, the CLI can override selected engine-level settings:

- `--num-cores`
- `--core-id-range`
- `--http-admin-bind`

Raw configuration text supports environment substitution before parsing:

- `${env:VAR}`: replace with `$VAR`; error if the variable is unset.
- `${env:VAR:-default}`: replace with `$VAR`, or `default` when unset.
- `${env:VAR:-}`: replace with `$VAR`, or the empty string when unset.
- `$$`: literal `$`; use it only when escaping a sequence that would otherwise
  be treated as environment substitution, such as `$${env:VAR}`.

## Configuration Structure

Every runtime file is a single root document that describes the engine process:

```yaml
version: otel_dataflow/v1
policies: {}
codecs: {}
topics: {}
extensions: {}
engine: {}
groups:
    default:
        topics: {}
        policies: {}
        codecs: {}
        extensions: {}
        pipelines:
            main:
                type: otap
                policies: {}
                codecs: {}
                extensions: {}
                nodes: {}
                connections: []
```

Required root fields:

- `version`: must be `otel_dataflow/v1`.
- `groups`: pipeline groups keyed by group id. A single engine can run many
  groups, and each group can run many pipelines.

Optional root fields:

- `policies`: top-level policy defaults.
- `codecs`: optional codec bindings and named configurations inherited by pipelines.
- `topics`: global topic declarations.
- `extensions`: providers shared by regular pipelines across groups.
- `engine`: engine-wide settings.

Most simple configurations only need `version` and `groups`.

Minimal OTLP receive, batch, and export pipeline:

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

                    batch:
                        type: processor:batch
                        config: {}

                    otlp/export:
                        type: exporter:otlp_grpc
                        config:
                            grpc_endpoint: "http://192.0.2.10:4317"

                connections:
                    - from: otlp/ingest
                      to: batch
                    - from: batch
                      to: otlp/export
```

## Codec Defaults

Codecs convert encoded telemetry to and from native OTAP records on demand.
Use `codecs.bindings.otlp-bytes.decode.validation: strict` to validate complete
OTLP batches when decoding. Without codec declarations, all registered encodings
use their distribution defaults. Bindings can select inline settings or reusable
named configurations. The section can appear at root, group, pipeline, or
observability-pipeline scope, alongside `policies`.

Matching forwarding and borrowed encoded views do not run a decoder. See
[PData codecs](codecs.md) for names, inheritance, validation costs, and examples.

## Receivers, Processors, and Exporters

Receivers, processors, and exporters are configured as pipeline `nodes`. Each
node has a pipeline-local id, such as `otlp/ingest`, `batch`, or `otlp/export`
in the example below, and a `type`:

```yaml
nodes:
    otlp/ingest:
        type: receiver:otlp
        config: {}
    batch:
        type: processor:batch
        config: {}
    otlp/export:
        type: exporter:otlp_grpc
        config: {}
```

The `type` can use either the OTel shortcut form or the full URN:

```yaml
type: receiver:otlp
```

```yaml
type: urn:otel:receiver:otlp
```

The node kind is inferred from the `type`. The engine does not use separate
Collector-style `receivers`, `processors`, and `exporters` maps.

Common node fields:

- `type`: required node implementation URN or shortcut.
- `description`: optional human-readable description.
- `config`: node-specific configuration owned by the selected component.
- `outputs`: optional declared output ports for multi-output receivers or
  processors.
- `default_output`: optional default output port used by nodes that emit without
  selecting a port.
- `capabilities`: optional bindings from capability names to visible extensions.
- `entity`: optional node entity enrichment metadata.
- `header_capture`: receiver-only transport header capture override.
- `header_propagation`: exporter-only transport header propagation override.

Core node types are listed in the
[core-node catalog](../crates/core-nodes/README.md). Each node links to a
README beside its implementation with node-specific configuration examples,
limits, stability, and telemetry.

Optional contrib nodes are listed in the
[contrib-node catalog](../crates/contrib-nodes/README.md). They are registered
only when the corresponding crate features are enabled in the binary you run.

## Pipeline Groups and Pipelines

The engine is designed to run and manage many pipelines in parallel inside one
process. Groups are logical containers for related pipelines and can be mapped
to operational boundaries such as a team, project, tenant, environment, or
deployment slice.

```yaml
groups:
    ingest:
        policies: {}
        topics: {}
        pipelines:
            traces:
                nodes: {}
                connections: []
```

A pipeline is an executable graph:

- `type`: pipeline data type. Defaults to `otap`.
- `nodes`: receivers, processors, and exporters in the data path.
- `extensions`: long-lived components available to nodes through capabilities.
- `connections`: explicit graph wiring.
- `policies`: optional pipeline-level policy overrides.

An `otap` pipeline is multi-signal by default. Logs, metrics, and traces can
move through the same pipeline graph, unlike the Collector model where
pipelines are usually split by signal type. You do not need a connector just to
move data from a traces path into a metrics path; model the routing or
conversion you need with nodes and explicit connections.

The engine does not infer pipeline order from node roles. If data should flow
between two nodes, add a `connections` entry.

Policies are scoped by hierarchy. For regular pipelines, precedence is:

1. Pipeline-level `policies`
2. Group-level `policies`
3. Top-level `policies`

Policy overrides apply by policy family rather than by deep-merging every
nested field. The process-wide memory limiter is only supported at top-level
`policies.resources.memory_limiter`.

### Extension Scopes

Choose where to declare an extension based on which nodes should share it:

- Root `extensions`: one instance for all regular pipelines.
- `groups.<group>.extensions`: one instance for pipelines in that group only.
- Pipeline `extensions`: a separate instance per pipeline core, even for a
  shared provider. Local-only providers must use this scope.

Root and group extensions must support shared execution. A node's `capabilities`
binding selects the nearest declaration by id: pipeline, then group, then root.
The entire declaration wins. If it lacks the requested capability, binding
fails validation instead of falling back to a broader scope. Group IDs
must be unique within the engine, and pipeline IDs within each group.
An OTLP HTTP or gRPC exporter can bind only one authentication provider,
even when the providers are declared at different scopes.

For example, with the [OAuth 2.0 extension](../crates/contrib-extensions/src/oauth2_client_auth/README.md)
enabled, the `ingest` group can share one token cache across its exporters:

```yaml
version: otel_dataflow/v1
groups:
    ingest:
        extensions:
            auth:
                type: extension:oauth2_client_auth
                config:
                    grant_type: client_credentials
                    token_url: https://idp.example.com/oauth2/token
                    client_id: ingest
                    client_secret_file: /etc/secrets/oauth2_client_secret
                    scopes: [telemetry.write]
        pipelines:
            main:
                nodes:
                    input:
                        type: receiver:otlp
                        config:
                            protocols:
                                grpc:
                                    listening_addr: "127.0.0.1:4317"
                    output:
                        type: exporter:otlp_grpc
                        capabilities:
                            bearer_token_provider: auth
                        config:
                            grpc_endpoint: https://otlp.example.com:4317
                connections:
                    - from: input
                      to: output
```

To share `auth` across groups, move the `extensions` block to the root,
alongside `groups`. The exporter binding stays the same.

The engine starts root extensions, then group extensions, then regular
pipelines. At each step it waits for providers that signal readiness. For
example, `auth` must obtain its first token before pipelines start. A timeout
fails startup. Graceful shutdown reverses this order.

If a root or group extension fails at runtime, the engine shuts down all
pipelines, including those in other groups. Pipeline recovery cannot replace
a shared provider that other pipelines still use.

Changing a root or group declaration requires an engine restart. Pipeline
declarations can change through [live replacement](admin/live-reconfiguration.md).

### Conditional Transport Header Propagation

Composite context entries can conditionally select a captured transport header
for exporter propagation:

```yaml
policies:
    context:
        entries:
            tenant:
                - type: transport_header
                  name: workspace
                  store_as: workspace_id
                - type: transport_header_match
                  name: environment
                  value: production
    transport_headers:
        header_capture:
            headers:
                - match_names: [x-workspace]
                  store_as: workspace
                - match_names: [x-environment]
                  store_as: environment
        header_propagation:
            default:
                selector:
                    type: named
                    named: [tenant:workspace_id]
                name: stored_name
```

The selected `workspace` header is emitted as `workspace_id` only when the
whole composite is present at the receiver boundary. Every value-bearing
member must be available and every configured match condition must pass.
Header names are ASCII case-insensitive; values are exact byte matches. The
selected source and every condition header must be captured; the example
stores `x-workspace` as `workspace` and `x-environment` as `environment`.

Qualified selectors can also propagate configured `constant` and `randomness`
members. These members have no original wire name, so `name: preserve` uses
their configured member name. Authorized-identity members cannot be propagated
as transport headers.

Qualified composite selectors cannot share a primitive source with another
qualified or unqualified entry. Repeated unqualified entries, including ASCII
case variants, are accepted as equivalent. Unknown composites, unknown members,
authorized-identity members, and conflicting source bindings are rejected
during startup. Exporter overrides retain precedence and can independently
select the primitive header. See
[Transport header policies](transport-headers.md#composite-members)
for complete matching, naming, and override semantics.

### Pipeline Core Allocation

Use `policies.resources.core_allocation` to select the worker cores assigned to
each regular pipeline. The policy can be set at the top-level, group, or
pipeline scope using the policy precedence described above. The default is
`all_cores`.

Use every process-visible core:

```yaml
policies:
    resources:
        core_allocation:
            type: all_cores
```

Have the controller select a fixed number of cores:

```yaml
policies:
    resources:
        core_allocation:
            type: core_count
            count: 4
```

Or assign explicit inclusive core ranges:

```yaml
policies:
    resources:
        core_allocation:
            type: core_set
            set:
                - start: 0
                  end: 1
                - start: 4
                  end: 5
```

The allocation strategies have different sharing behavior:

- `all_cores` uses every core visible to the process. It neither reserves cores
  from other pipelines nor observes their reservations.
- `core_count` is controller-selected and exclusive. The controller excludes
  cores assigned to `core_count` and `core_set` pipelines and rejects the
  configuration if the requested positive count cannot be satisfied. A count
  of `0`, or an omitted count accepted from programmatic configuration, means
  all currently unreserved visible cores and fails if none remain.
- `core_set` uses exactly the configured ranges. Core IDs must be visible to
  the process, ranges must be valid and non-overlapping within the allocation,
  and the set cannot be empty. Explicit `core_set` allocations may overlap one
  another, but their cores are unavailable to controller-selected
  `core_count` allocations.

On Linux, the controller discovers the CPUs available through process affinity
and cgroup restrictions and their NUMA topology. For `core_count`, it
deterministically prefers enough cores from one NUMA node, then falls back to
ascending visible core IDs when one node cannot satisfy the request. On
platforms where NUMA topology is unavailable, selection remains deterministic
by ascending visible core ID.

The controller resolves and validates all regular-pipeline placements before
starting pipeline workers. Resource policies on the system observability
pipeline are rejected. Its worker runs on one core that is not reserved and may
overlap any regular-pipeline allocation.

For detailed policy guides, see:

- [Node and flow metrics](node-and-flow-metrics.md)
- [Transport header policies](transport-headers.md)
- [Memory limiter policy](memory-limiter-phase1.md)

## Connections and Output Ports

Connections define the pipeline graph:

```yaml
connections:
    - from: otlp/ingest
      to: batch
    - from: batch
      to: otlp/export
```

Connection sources must be receivers or processors. Exporters are sinks and
cannot be used as `from` endpoints.

Because connections are explicit, the configuration can describe topologies
beyond a simple receiver-processor-exporter chain, including fan-in, fan-out,
named output ports, competing consumers, topic bridges, and observability
pipelines.

Fan-in and fan-out are explicit:

```yaml
connections:
    - from: [ingest/a, ingest/b]
      to: batch
    - from: batch
      to: [worker/a, worker/b]
      policies:
          dispatch: one_of
```

`dispatch: one_of` sends each item to one destination. With multiple
destinations, the destinations act as competing consumers. The `broadcast`
dispatch policy is parsed but is not currently supported for multi-destination
connections.

Most nodes use the default output. Multi-output processors can expose named
ports:

```yaml
nodes:
    router:
        type: processor:type_router
        outputs: ["logs", "metrics", "traces"]
        config: {}

connections:
    - from: router["logs"]
      to: logs/export
    - from: router["metrics"]
      to: metrics/export
    - from: router["traces"]
      to: traces/export
```

If `from` omits a port selector, the engine selects the `default` output. When
a node declares `outputs`, any selected source port must be listed there.

For details, see [Output Ports](configuration-model.md#output-ports).

## Topics

Topics are named in-process communication points. Use them when one pipeline
should publish data that another pipeline consumes without direct
pipeline-to-pipeline wiring.

Declare a global topic:

```yaml
topics:
    raw_signals:
        description: "raw ingest stream"
        backend: in_memory
```

Declare a group-local topic:

```yaml
groups:
    ingest:
        topics:
            raw_signals:
                description: "ingest-local raw stream"
```

For a pipeline in a group, group-local topics override global topics with the
same local name.

Publish to a topic with `exporter:topic`:

```yaml
type: exporter:topic
config:
    topic: raw_signals
```

Consume from a topic with `receiver:topic`:

```yaml
type: receiver:topic
config:
    topic: raw_signals
```

Use `backend: in_memory` for current runtime configurations. The `quiver`
backend is reserved in the schema and rejected by the current runtime.

Topic policies control balanced queue capacity, broadcast lag behavior, and
Ack/Nack propagation across topic hops. For exact topic policy fields and
limits, see [Topic Declarations](configuration-model.md#topic-declarations).

## Engine Section

The optional `engine` section controls engine-wide settings:

- `http_admin`: HTTP admin server enablement and bind address.
- `telemetry`: telemetry backend configuration shared across pipelines.
- `observed_state`: observed-state store settings.
- `topics`: engine-wide topic runtime defaults.
- `observability`: dedicated internal observability pipeline.
- `custom`: ignored by the engine and reserved for embedding applications.

HTTP admin bind example:

```yaml
engine:
    http_admin:
        enabled: true
        bind_address: "127.0.0.1:8080"
```

The HTTP admin server is enabled by default, including when `http_admin` is
omitted, and binds to `127.0.0.1:8080` unless configured otherwise. To run
without an admin listener, disable it explicitly:

```yaml
engine:
    http_admin:
        enabled: false
```

Disabling the server makes all of its endpoints unavailable, including health
checks, the dashboard, and Prometheus metrics at `/api/v1/metrics`. Internal telemetry
and the observability pipeline continue to run. The `--http-admin-bind` CLI flag
only overrides `bind_address`; it does not re-enable a disabled server.

Disabling the server also removes `POST /api/v1/groups/shutdown`. The
`df_engine` binary still shuts down gracefully on SIGINT or SIGTERM (Ctrl-C on
Windows). `Controller::run_forever` does not handle OS signals by default and
keeps running after the last pipeline stops, so embedding applications that
disable the server need another shutdown path: set
`ControllerRunOptions::handle_os_signals` and call `run_forever_with_options`,
or call `shutdown_all` from a controller extension.

The `controller.start` event reports the configured value as
`http_admin_enabled`. When the server is enabled, `endpoint.start` confirms
that it is listening on `bind_address`. If the bind fails,
`endpoint.bind_failed` is logged instead and the engine keeps running without
the admin server.

An observability pipeline reads internal telemetry and exports it like any other
pipeline. The engine installs one by default: metrics use the noop exporter,
and logs explicitly configured to use `its` use the console exporter. Global
and engine logs retain their `console_async` defaults and therefore bypass this
pipeline unless configured otherwise. Override it to send either signal
elsewhere:

```yaml
engine:
    observability:
        pipeline:
            nodes:
                internal:
                    type: receiver:internal_telemetry
                    config: {}
                otlp:
                    type: exporter:otlp_grpc
                    capabilities:
                        bearer_token_provider: auth
                    config: {}
            extensions:
                auth:
                    type: extension:oauth2_client_auth
                    config: {}
            connections:
                - from: internal
                  to: otlp
```

Observability pipelines use the same node and connection model as regular
pipelines. Observability nodes can bind only to extensions declared in their
own pipeline, not to root or group extensions. Observability pipelines support
`channel_capacity`, `health`, and `telemetry` policies, but resource policies
are intentionally not supported there. The pipeline is mandatory and must
contain exactly one connected internal telemetry receiver. The receiver
defaults to `signals: [logs, metrics]`, while either signal can be selected
independently. Logs must remain enabled
when a log provider uses `its`. Optional `metrics.interval` and `metrics.views`
fields customize periodic export when metrics are selected. A logs-only
receiver drains the private ITS metric accumulator without converting or
emitting OTLP metrics, preserving registry cleanup and admin endpoint data.

The previous `engine.telemetry.metrics` SDK configuration is no longer
supported. For Prometheus scraping, bind `engine.http_admin` and use the fixed
`/api/v1/metrics` path. This endpoint does not apply receiver views and does not
reset the independent ITS export accumulator.

### Migrating Internal Metrics from the Rust OpenTelemetry SDK

Move periodic export and views from `engine.telemetry.metrics` into the engine
observability pipeline. For example, this former SDK configuration exported
viewed metrics over OTLP/gRPC and exposed the unviewed metrics to Prometheus:

```yaml
engine:
    telemetry:
        metrics:
            readers:
                - periodic:
                    interval: 60s
                    exporter:
                        type: otlp
                        config:
                            protocol: grpc/protobuf
                            endpoint: http://localhost:50066
                            temporality: delta
                - pull:
                    exporter:
                        type: prometheus
                        config:
                            host: 0.0.0.0
                            port: 9091
                            path: /metrics
            views:
                - selector:
                    scope_name: engine
                    instrument_name: memory.rss
                  stream:
                    name: process_memory_usage
                    description: Process resident memory usage.
```

The equivalent native ITS configuration is:

```yaml
engine:
    http_admin:
        bind_address: "0.0.0.0:9091"
    observability:
        pipeline:
            nodes:
                internal:
                    type: receiver:internal_telemetry
                    config:
                        signals: [metrics]
                        metrics:
                            interval: 60s
                            views:
                                - selector:
                                    scope_name: engine
                                    instrument_name: memory.rss
                                  stream:
                                    name: process_memory_usage
                                    description: Process resident memory usage.
                otlp:
                    type: exporter:otlp_grpc
                    config:
                        grpc_endpoint: http://localhost:50066
            connections:
                - from: internal
                  to: otlp
```

On Windows, the engine also reports `memory.commit` for private committed memory,
including paged-out private memory. Select it separately from `memory.rss`, which
continues to report resident memory on every platform.

Apply these mappings when migrating:

- Remove `metrics.provider`; ITS is now the only internal metrics path.
- Move `periodic.interval` to the receiver's `metrics.interval`. The receiver
  has one emission interval, so multiple periodic readers must share a cadence.
  Set it explicitly to `6s` if the former periodic-reader default was required.
- Move `metrics.views` unchanged to the receiver's `metrics.views` list.
- Replace a `grpc/protobuf` SDK exporter with `exporter:otlp_grpc`, changing
  `endpoint` to `grpc_endpoint`.
- Replace an `http/protobuf` SDK exporter with `exporter:otlp_http`. The native
  exporter accepts a base `endpoint` and optional full signal-specific endpoint
  overrides. The native exporter does not support the former `http/json` mode.
- Remove exporter `temporality`. Native ITS currently emits its canonical
  low-memory representation: synchronous counters and histograms are delta,
  while up-down and observed counters are cumulative. Instrument types describe
  how component code records measurements; they do not select a
  consumer-specific export preference. The pipeline cannot yet convert this
  representation to another temporality, and `processor:temporal_reaggregation`
  does not perform that conversion. Consequently, a former explicit
  `cumulative` or `delta` preference has no exact native equivalent yet. This
  limitation is tracked in
  [#3543](https://github.com/open-telemetry/otel-arrow/issues/3543).
- Replace a console reader with an `exporter:console` node. Fan out the internal
  receiver to multiple exporters when they share the same emission interval.
- Replace a Prometheus pull reader with `engine.http_admin.bind_address` and
  scrape `/api/v1/metrics`. The path is fixed, receiver views are not applied,
  and the bind address exposes the complete admin API rather than a dedicated
  metrics-only server.
- Use `signals: [metrics]` while log providers retain their defaults. Omit
  `signals`, or include `logs`, when a global, engine, or admin log provider
  uses `its`. To suppress metric conversion and export, select only `logs` and
  route that signal to a sink.

If `engine.telemetry.metrics` was omitted and no internal metrics were exported,
no migration is required: the built-in observability pipeline consumes metrics
with a noop exporter.

For exact engine-level fields, see
[Engine Section](configuration-model.md#engine-section). For the embedded
debugging UI, admin telemetry endpoints, Prometheus mapping rules, and the
engine and runtime metrics reference, see
[Self-observability](self-observability.md).

## Other Information

Useful adjacent docs:

- [Self-observability](self-observability.md): embedded debugging UI, admin
  telemetry endpoints, and engine and runtime metrics reference.
- [Core-node catalog](../crates/core-nodes/README.md): node list and links to
  per-node configuration docs beside the implementation.
- [Contrib-node catalog](../crates/contrib-nodes/README.md): optional
  feature-gated node implementations.
- [Configuration model reference](configuration-model.md): exact field
  semantics, defaults, precedence, and validation behavior.
- [Node and flow metrics](node-and-flow-metrics.md): configure and interpret
  node item metrics and processor flow metrics.
- [URN reference](urns.md): node type and extension type syntax.
- [Processor behavior taxonomy](processors.md): processor behavior categories.
- [Transport header policies](transport-headers.md): inbound header capture and
  outbound header propagation.
- [TLS examples](../configs/README.md): `test-tls-only.yaml` and
  `test-mtls.yaml`.
- [Proxy support](proxy-support.md): outbound proxy behavior.

For agent consumption, start from this page, then follow the core-node and
contrib-node catalogs. Per-node READMEs use predictable headings such as
`Metadata`, `Overview`, `Configuration`, `Examples`, `Telemetry`, `Limits`, and
`Related Docs`.

## Validate and Troubleshoot

Configuration parsing is strict. Unknown fields are rejected so typos fail
early.

Common validation checks include:

- `version` must be `otel_dataflow/v1`.
- Connections must reference existing nodes.
- Connection sources must be receivers or processors.
- Graphs must not contain cycles.
- Referenced output ports must exist when `outputs` is declared.
- Channel and topic capacities must be non-zero.
- `groups.system` is reserved for engine-managed pipelines.
- `backend: quiver` topics are rejected by the current runtime.
- Node `config` fields must match the selected node type.
- Node types must be registered in the `df_engine` binary.
- Node-level `header_capture` is receiver-only.
- Node-level `header_propagation` is exporter-only.

Use `--validate-and-exit` while editing:

```bash
cargo run -- --config path/to/config.yaml --validate-and-exit
```

`--validate-and-exit` compiles context bindings and rejects qualified
propagation selectors that reference unknown composites, unknown or unsupported
members, or conflicting primitive transport-header sources.

If validation fails inside a node config, open that node's README from the
[core-node catalog](../crates/core-nodes/README.md) or
[contrib-node catalog](../crates/contrib-nodes/README.md). If validation fails
in the root model, use the
[configuration model reference](configuration-model.md).

## Reference

- [Runnable examples](../configs/README.md)
- [Self-observability](self-observability.md)
- [Core-node catalog](../crates/core-nodes/README.md)
- [Contrib-node catalog](../crates/contrib-nodes/README.md)
- [Configuration model reference](configuration-model.md)
- [URN reference](urns.md)
- [Processor behavior taxonomy](processors.md)
- [Transport header policies](transport-headers.md)
- [Memory limiter policy](memory-limiter-phase1.md)
