# `otel-arrow-dfe-config`

This crate is currently pre-1.0. Its public API may evolve between minor
releases.

Configuration model crate for the OTAP Dataflow Engine.

If you are authoring runtime YAML, start with:

- [`docs/configuration.md`](../../docs/configuration.md)
- [PData codecs and decode validation](../../docs/codecs.md)

Use the reference model for exact field semantics:

- [`docs/configuration-model.md`](../../docs/configuration-model.md)

Design rationale and prior-art discussion:

- Issue [#1970](https://github.com/open-telemetry/otel-arrow/issues/1970)

This README focuses on crate-level model and API details.

## What This Crate Defines

Main public model types:

- `engine::OtelDataflowSpec`: runtime root spec (`version`, `policies`, `codecs`,
  `topics`, `engine`, `groups`)
- `engine::EngineConfig`: engine-wide section (`engine: ...`)
- `pipeline_group::PipelineGroupConfig`
- `pipeline::PipelineConfig`: nodes, connections, optional policies and codecs
- `codecs::CodecsConfig`: optional bindings and named configurations, resolved
  independently of policies
- `policy::Policies`: channel-capacity/health/telemetry/resources/transport
  header policy families
- `topic::TopicSpec`: named inter-pipeline topic specification
- `node::NodeUserConfig`: per-node configuration envelope
- `node_urn::NodeUrn`: parsed/canonicalized node type URN
- `engine::ResolvedOtelDataflowSpec`: deterministic resolved runtime snapshot

The model is strict (`serde(deny_unknown_fields)` on key types) and validated on
load.

The [`data_limits`](src/data_limits.rs) module provides reusable traversal-work
budgets, JSON inspection (`inspect_json`) and byte counting (`json_size`), and
limited UTF-8 configuration-text reads. It does not parse component-specific
configuration or introduce a new runtime policy. Callers translate its errors
into their component error types.

## Runtime Config Format

The runtime root config is:

- `engine::OtelDataflowSpec`

Required root field:

- `version: otel_dataflow/v1`

The engine binary loads this root spec via `--config`.

`pipeline::PipelineConfig` parsing APIs remain available for in-memory parsing
and tests, but are not a runtime root format for the engine process.

## Config URI Resolution

The engine binary resolves the `--config` argument through the
`config_provider` module before passing content to the parsing APIs
below. The resolver supports these URI forms:

| URI | Source |
| --- | --- |
| `file:/path/to/config.yaml` | Local file |
| `env:MY_VAR` | Environment variable (full config content) |
| `yaml:<content>` | Inline YAML with `::` nested-key expansion |
| `http://host/path` | Unauthenticated HTTP GET |
| `https://host/path` | Unauthenticated HTTPS GET with server verification |
| `/path/to/config.yaml` | Bare path, treated as `file:` |

When `--config` is omitted the resolver falls back to `config.yaml`
in the current working directory.

HTTP and HTTPS detect JSON from an `application/json` response content type;
otherwise they assume YAML. Each request has a 30-second timeout. Failed
requests (including TLS errors and non-2xx responses) retry with exponential
backoff, starting at 500ms and capped at 60 seconds between attempts. By default,
startup waits indefinitely for a successful fetch; `--validate-and-exit` instead
defaults to one attempt. Set `--config-max-attempts COUNT` to override either
default. Before retrying, the CLI reports the first failure immediately and
subsequent failures at most once every 30 seconds.

Remote response bodies are limited to 5 MiB (5,242,880 bytes), including streamed
bodies without `Content-Length`. Oversized responses fail without retrying.
Set `--config-max-bytes BYTES` to increase the limit. Both limits must be nonzero.
Local sources do not initialize HTTP clients or TLS.

HTTPS verifies the server certificate and hostname using the default TLS trust
configuration and the process's selected `crypto-*` backend. HTTPS redirects
are followed (up to 10 hops); redirects to plaintext HTTP are rejected.
No Authorization header or client certificate is configured. URL credentials,
including those in redirect targets, are rejected. Automatic Referer headers are
disabled. Displayed remote URLs replace supplied usernames, passwords, queries,
and fragments with `[REDACTED]` markers, showing which components were supplied.
Both query parameter names and values are hidden. Signed queries are still sent
unchanged to the requested endpoint. Authentication, custom CA options, and
multi-file merge are not implemented.

Both normal startup and validation use the same resolver:

```bash
df_engine --config https://config.example.com/pipeline.yaml
df_engine --config https://config.example.com/pipeline.json --validate-and-exit
df_engine --config https://config.example.com/pipeline.yaml --config-max-attempts 3 --config-max-bytes 10485760
```

The top-level entry point is `config_provider::resolve_config`.
`resolve_config_with_options` accepts resource limits and a retry reporter.
`ResolvedConfig` carries the original source URI, loaded content string,
and detected format (YAML vs JSON). Use `redact_config_source` when displaying
remote source URIs.

## Parsing and Validation Entry Points

Runtime/root APIs:

- `OtelDataflowSpec::from_file` (used internally; prefer
  `config_provider::resolve_config` in the binary)
- `OtelDataflowSpec::from_yaml`
- `OtelDataflowSpec::from_json`

Loading performs:

1. Deserialization (YAML/JSON)
2. Node URN canonicalization
3. Structural and policy validation

## Resolution Phase

For runtime consumption, resolve hierarchy once:

- `OtelDataflowSpec::resolve()` -> `engine::ResolvedOtelDataflowSpec`

Resolved model highlights:

- deterministic pipeline ordering for regular pipelines
  (`group_id`, `pipeline_id`)
- role-tagged resolved pipelines:
  - `ResolvedPipelineRole::Regular`
  - `ResolvedPipelineRole::ObservabilityInternal`
- helper split API:
  - `ResolvedOtelDataflowSpec::into_parts()`

## Policy Hierarchy

Policy families:

- `policies.channel_capacity.control.node`
- `policies.channel_capacity.control.pipeline`
- `policies.channel_capacity.control.completion`
- `policies.channel_capacity.pdata`
- `policies.health`
- `policies.telemetry.pipeline_metrics`
- `policies.telemetry.tokio_metrics`
- `policies.telemetry.runtime_metrics`
- `policies.resources.core_allocation`
- `policies.resources.memory_limiter`

Defaults:

- `channel_capacity.control.node = 256`
- `channel_capacity.control.pipeline = 256`
- `channel_capacity.control.completion = 512`
- `channel_capacity.pdata = 128`
- `telemetry.pipeline_metrics = true`
- `telemetry.tokio_metrics = true`
- `telemetry.runtime_metrics = basic`
- `resources.core_allocation = all_cores`

Control channel keys:

- `node`: capacity of per-node control inboxes
- `pipeline`: capacity of the shared pipeline-runtime orchestration channel
- `completion`: capacity of the shared Ack/Nack completion channel

Telemetry policy note:

- `policies.telemetry.runtime_metrics` accepts `none`, `basic`, `normal`, or
  `detailed`
- it gates channel endpoint transport metrics, per-node input/output
  outcome metrics, and the shared control-plane metric families exported on the
  pipeline entity (`pipeline.runtime_control` and `pipeline.completion`)

Resolution precedence:

- regular pipelines:
  `pipeline.policies` -> `group.policies` -> top-level `policies`
- observability pipeline:
  `engine.observability.pipeline.policies` -> top-level `policies`

Observability note:

- `engine.observability.pipeline.policies.resources` is intentionally
  unsupported and rejected.

Memory limiter policy:

- `policies.resources.memory_limiter` is an optional process-wide policy.
- If configured, `mode` must be explicitly set to either `enforce` or
  `observe_only`.
- This policy is supported only at top-level `policies.resources`.
  Group/pipeline placements are rejected.
- In Phase 1, `Soft` is informational only; `Hard` is the enforcement threshold.
- For full runtime behavior, metrics, and operational guidance, see
  [`docs/memory-limiter-phase1.md`](../../docs/memory-limiter-phase1.md).

Resolution semantics:

- precedence applies per policy family (`channel_capacity`, `health`,
  `telemetry`, `resources`)
- no cross-scope deep merge of nested fields
- policy objects are default-filled: if a lower-scope `policies` block exists,
  omitted families are populated with defaults at that scope (they do not
  inherit from upper scopes)

## Engine Runtime Settings

`engine.runtime.tokio` is advanced, startup-only configuration for **all**
pipeline instances. Omit it to keep Tokio's scheduler defaults and task poll
timing disabled. Changing it requires an engine restart.

- `event_interval` controls how often the busy scheduler checks timers and I/O,
  in scheduler ticks, not milliseconds.
- `max_io_events_per_tick` limits I/O readiness events per driver poll.
  `max_io_events_per_busy_tick` optionally sets a separate limit for polls that
  do not wait. Both limits accept `1` through `4096`, inclusive.
- `task_poll_time_histogram` measures time inside task polls and requires a
  `tokio_unstable` build. It adds overhead even if
  `policies.telemetry.tokio_metrics` disables reporting.

See [Advanced Tokio Runtime Settings](../../docs/configuration-model.md#advanced-tokio-runtime-settings)
for tuning tradeoffs and an example.

## Topic Declarations

Topics can be declared in two scopes:

- top-level: `topics.<name>`
- group-level: `groups.<group>.topics.<name>` (visible only in that group)

General topic capabilities:

- decouple pipelines through named in-memory communication points
- support balanced worker-pool delivery via subscription groups
- support broadcast fan-out / tap pipelines
- support mixed balanced + broadcast consumers on one topic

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
        queue_capacity: 4096
        on_lag: disconnect
        ack_mode: all
      ack_propagation:
        mode: auto
        max_in_flight: 1024
        timeout: 30s
```

- `backend`:
  - `in_memory` (default, currently implemented)
  - `quiver` (reserved in the schema and rejected by the current runtime)
- `impl_selection`:
  - `auto`
  - `force_mixed`

Unsupported backend or policy combinations are rejected during startup topic
declaration with explicit errors.

- `policies.balanced.queue_capacity` (default: `128`, must be > 0)
- `policies.balanced.on_full`:
  - `block` (default)
  - `drop_newest`
- `policies.broadcast.queue_capacity` (default: `128`, must be > 0)
- `policies.broadcast.on_lag`:
  - `drop_oldest` (default)
  - `disconnect`
- `policies.broadcast.ack_mode`:
  - `first` (default)
  - `all` (broadcast-only and requires `on_lag: disconnect` and
    `ack_propagation.mode: auto`)
- `policies.ack_propagation.mode`:
  - `disabled` (default)
  - `auto`
- `policies.ack_propagation.max_in_flight` (default: `1024`, must be > 0)
- `policies.ack_propagation.timeout` (default: `30s`)

`policies.balanced.on_full` applies to balanced delivery paths.
`policies.broadcast.on_lag` applies to broadcast delivery paths.
`policies.ack_propagation.mode` applies to the topic hop as a whole.
`policies.ack_propagation.max_in_flight` and
`policies.ack_propagation.timeout` apply to tracked publish outcomes when
Ack/Nack propagation is enabled.

With `ack_propagation.mode: auto`, `broadcast.ack_mode: all` waits for every
broadcast subscriber eligible at publish time. Any required Nack, or a required
subscriber disappearing before Acking, resolves upstream as Nack. Subscribers
added after publish are not required. An empty subscriber snapshot resolves
immediately as Nack, so a producer cannot report successful delivery before any
topic receiver subscribes during startup or live reconfiguration. Recovery
still requires the upstream source to retry or durably buffer Nacked messages.

Startup rejects `all` with disabled Ack propagation, `drop_oldest`,
balanced-only topics, and mixed topics.

`all + drop_oldest` has ambiguous recovery semantics. Advancing a lagging
subscriber skips required deliveries before they reach that branch's retry or
durable buffer. Replaying upstream would publish to every branch again and can
duplicate destinations that already succeeded, so the combination is rejected
rather than presenting that Nack as safely recoverable.

Choose the branch component based on what upstream Ack should mean:

```text
export completion:  receiver -> retry          -> exporter
durable acceptance: receiver -> durable buffer -> exporter
```

With retry processors, aggregate Ack means every exporter branch eventually
succeeded; terminal failure in any branch Nacks upstream. With durable buffers,
aggregate Ack means every branch persisted the message; exporters then retry
independently from branch-local storage. Set `ack_propagation.timeout` longer
than the retry budget or expected durable write latency, respectively.

`ack_mode: all` is not transactional. If exporter A succeeds and exporter B
ultimately fails, A's export is not rolled back; the tracked publish resolves
according to whether every branch durably accepted the message. Export
completion remains the responsibility of each durable buffer.

See
[`topic_broadcast_ack_all.yaml`](../../configs/engine-conf/topic_broadcast_ack_all.yaml)
for runnable `all + disconnect` scenarios contrasting retry-based export
completion with durable branch acceptance.

See
[`topic_broadcast_ack_modes.yaml`](../../configs/engine-conf/topic_broadcast_ack_modes.yaml)
for the same fast-Ack and delayed-Nack branches under `first` and `all`, and
[`topic_broadcast_disconnect.yaml`](../../configs/engine-conf/topic_broadcast_disconnect.yaml)
for a lagging subscriber terminated by the required `disconnect` policy.

Topic declaration precedence (for a pipeline in a given group):

- `groups.<group>.topics.<name>` -> `topics.<name>`

`exporter:topic` node config can optionally override `queue_on_full` locally:

- `config.queue_on_full`: `block` | `drop_newest`
- effective precedence:
  `topic:exporter.config.queue_on_full` ->
  `topic.policies.balanced.on_full` -> `block`
- queue capacities remain topic-scope only
- broadcast lag handling remains topic-scope only via
  `policies.broadcast.on_lag`
- broadcast Ack aggregation remains topic-scope only via
  `policies.broadcast.ack_mode`
- Ack/Nack tracking limits remain topic-scope only via
  `policies.ack_propagation`

## Context Entries

Context entries are stored with original source-type information to
encode the origin of transport headers, authorized data fields, and
more. Simple context entries are created using a single name entered
in configuration of the appropriate type, for example a transport
headers `header_capture` rule with a `store_as` clause creates a named
context entry (of type `transport_header`). Likewise, an
`authorized_identity` configuration `store_as` clause creates a named
context entry (of type `authorized_identity`).

Composite context entries are supported through a dedicated
`policies.context` area listing multi-field context entries that
support multiple dimensions. For example:

```yaml
policies:
  context:
    entries:
      product_user:                      # Composite name
        - type: authorized_identity      # Authorization claim
          name: customer_id              # Stored name
        - type: transport_header         # Transport header
          name: workspace_id             # Stored name of header
          store_as: othername_id         # (option) Entry name
        - type: transport_header_match   # Exact value condition
          name: environment
          value: production
```

> [!NOTE]
> Named transport-header propagation can refer to a composite member with
> `product_user:othername_id`. The composite is present only when every
> value-bearing member is present and every `transport_header_match` condition
> has an exact byte-value match. Header names match case-insensitively, and
> duplicate condition values use any-match semantics. Qualified propagation
> reads the receiver-materialized composite snapshot.
> A qualified selector cannot share its primitive source with another
> qualified or unqualified entry. Repeated unqualified selectors, including
> ASCII case variants, are accepted as equivalent.
> Primitive transport-header overrides retain precedence over composite
> conditions.
> Other composite consumers are not yet wired at runtime.

## Engine Observability Pipeline

The dedicated engine internal telemetry pipeline is configured at:

- `engine.observability.pipeline.nodes`
- `engine.observability.pipeline.extensions`
- `engine.observability.pipeline.connections`

Extensions are scoped to the observability pipeline and may provide capabilities
to its nodes. The pipeline is represented in resolved output as a role-tagged
internal pipeline.

## Node Type (`NodeUrn`)

Accepted forms:

- Full: `urn:<namespace>:<kind>:<id>`
- OTel shortcut: `<kind>:<id>` (expanded to `urn:otel:<kind>:<id>`)

See also:

- [`docs/urns.md`](../../docs/urns.md)

## `NodeUserConfig` and Custom Node Config Payloads

`NodeUserConfig` includes:

- `type: NodeUrn`
- `outputs: Vec<PortName>` (optional declaration for named output ports)
- `default_output: Option<PortName>` (optional default output port)
- `config: serde_json::Value` (node-specific payload)
- `entity: Option<NodeEntity>` (optional node entity extension, e.g.,
  identifying attributes).

`config` is intentionally untyped in this crate so node implementations can own
their own schema and compatibility policy.

Terminology:

- In configuration, `outputs` / `default_output` are short names.
- Conceptually, these are always output ports.
- Receivers and processors have a default output port and can optionally define
  additional named output ports.
- Exporters are sinks and do not emit output ports.

## Guidance for Node Implementers

When implementing a receiver/processor/exporter:

1. Define a strongly-typed config struct in your node crate.
2. Deserialize `NodeUserConfig.config` into that struct.
3. Validate semantic constraints in your factory/constructor.
4. Return clear `InvalidUserConfig` errors with actionable messages.

Example pattern:

```rust
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MyProcessorConfig {
    threshold: usize,
    mode: String,
}

fn parse_node_config(
    raw: &serde_json::Value,
) -> Result<MyProcessorConfig, String> {
    serde_json::from_value(raw.clone())
        .map_err(|e| format!("invalid my_processor config: {e}"))
}
```

Recommendations:

- Use `#[serde(deny_unknown_fields)]` on node-specific config types.
- Keep defaults explicit and documented.
- Validate cross-field constraints early (factory time), not deep in hot path.

## Connections-Oriented Graph Model

Pipeline wiring is defined at `PipelineConfig.connections` (not inside node
declarations).

Connection defaults:

- source output defaults to `"default"` when `from` has no selector
- `policies.dispatch` is optional and defaults to `one_of`
- with multiple destinations, `one_of` means each message is consumed by exactly
  one destination (competing consumers)

`outputs`/`default_output` are optional in many single-output pipelines and
mainly useful for explicit multi-output-port declaration and validation.
