# System events guide

This guide defines how to add **system events** for the OTAP engine. It
complements the [semantic conventions guide](semantic-conventions-guide.md) and
the [entity model](entity-model.md).

## Related guides

- Attribute policy (including attributes vs event body guidance):
  [Attributes Guide](attributes-guide.md)
- Stability model and compatibility rules for event schemas:
  [Stability and Compatibility Guide](stability-compatibility-guide.md)
- Sensitive data and stacktrace gating:
  [Security and Privacy Guide](security-privacy-guide.md)

## What events are for

Events are discrete occurrences that benefit from context and correlation but do
not need to be aggregated as metrics. In OTLP, the event name MUST be carried in
the LogRecord `event_name` field. Do not introduce new telemetry that sets
`event.name` as an attribute.

Use events to record:

- Controller/Pipeline actions (config reload, shutdown, ack, timer ticks).
- State transitions (batch flush, backpressure, queue full).
- Exceptional outcomes (errors, retries, drops).

If the signal is high-volume or needs aggregation, prefer metrics. If the
event is part of a dataflow trace, use a regular event with a trace ID, not a
span event record, as span events are
becoming [deprecated](https://github.com/open-telemetry/opentelemetry-specification/blob/main/oteps/4430-span-event-api-deprecation-plan.md).

Exception rule (traces):

- If you are recording an actual exception on a span, the regular event name
  MUST be `exception` and the standard exception attributes MUST be used.

## How to emit events in code

All events MUST be emitted using the `otel_*` macros from the
`otel_arrow_dfe_telemetry` crate. **Do not** use `tracing::info!`,
`log::info!`, or `println!` directly. This rule is enforced by
`scripts/check-direct-telemetry-macros.sh` (run in CI).

**Why wrappers instead of raw `tracing` macros?**

- **Mandatory event name.** The first argument to every `otel_*!` macro is the
  event name. Raw `tracing` macros do not require one, and their default name
  includes the file path and line number -- which is not durable and breaks
  filtering, alerting, and dashboards whenever code is moved or reformatted.
- **Automatic `target`.** Registered components use
  `<namespace>.<kind>.<name>`, derived from their registered URN; other code
  uses the Cargo package name. When exported via OTLP, this becomes
  `InstrumentationScope.name`.

### Available macros

| Macro | Severity |
| --- | --- |
| `otel_debug!` | DEBUG |
| `otel_info!` | INFO |
| `otel_warn!` | WARN |
| `otel_error!` | ERROR |

Registered components declare `otel_component_scope!` at their root module to
apply the component target to the module subtree. See the
[telemetry crate README](../../crates/telemetry/README.md#logging-macros).

### Basic usage

The first argument is always the **event name** (a string literal). Optional
key-value pairs follow as structured attributes.

```rust
use otel_arrow_dfe_telemetry::otel_info;

// Event name only (no attributes):
otel_info!("pipeline.run.start");

// Event name with attributes:
otel_info!("receiver.grpc.start",
    endpoint = %addr,
);
```

### The `message` attribute

Use an attribute named **`message`** when the event name alone is not sufficient
to convey what happened. This value is mapped to the OTel LogRecord **body**,
making it the primary text shown in log viewers, consoles, and observability UIs.

Not every event needs a `message` -- if the event name is self-explanatory,
omit it. Avoid messages that just restate the event name; they add no value.

```rust
// Bad -- message just restates the event name:
otel_info!("pipeline.run.start",
    message = "Pipeline run started",
);

// Good -- event name says it all, no message needed:
otel_info!("pipeline.run.start");

// Good -- message explains consequences beyond what the event name conveys:
otel_warn!("core_affinity.set_failed",
    message = "Failed to set core affinity for pipeline thread. \
        Performance may be less predictable.",
);
```

### Attribute formatting

The macros support `tracing`-style formatting hints:

- `%value` -- Display formatting (`fmt::Display`)
- `?value` -- Debug formatting (`fmt::Debug`)
- `value` -- passed directly (integers, booleans, etc.)

Avoid Debug-formatting (`?`) large or deeply nested structs at info/warn/error
severity -- break them into individual meaningful fields instead. For **error
values**, prefer `%` (Display) when the type has a well-crafted `Display` impl
(especially first-party `thiserror` types); `?` (Debug) is acceptable when
`Display` is too terse or unavailable. For **simple types** (enums, paths,
durations), either sigil is fine at any level.

```rust
otel_info!("node.connect",
    endpoint = %addr,
    count    = 42,
);

// BAD -- Debug-dumping a large nested struct at info level:
otel_info!("state.observed_event", observed_event = ?observed_event);

// GOOD -- break the struct into individual fields:
otel_info!("state.observed_event",
    pipeline_group_id = %observed_event.key.pipeline_group_id,
    pipeline_id = %observed_event.key.pipeline_id,
    core_id = observed_event.key.core_id,
    event_type = ?req,
    message = observed_event.message.as_deref().unwrap_or(""),
);

// Debug on simple enums or types without Display is fine at any level:
otel_info!("durable_buffer.shutdown.start", deadline = ?deadline);

// Full Debug formatting for complex types is best at debug level:
otel_debug!("node.connect",
    config = ?node_config,
);
```

## Consolidating events

Every `otel_*!` callsite adds to the binary's static metadata. Avoid
proliferating near-identical events that differ only by one attribute -- use a
single event with a distinguishing **attribute** instead.

### Use attributes for variation, not separate event names

When several code paths represent the same *kind* of occurrence and differ only
in a categorical dimension (status code, credential type, error class, etc.),
emit **one event** with that dimension as an attribute rather than creating a
separate event for each value.

```rust
// BAD -- four callsites for the same conceptual event:
otel_warn!("receiver.grpc.unauthenticated", status_code = 16, message = %msg);
otel_warn!("receiver.grpc.permission_denied", status_code = 7, message = %msg);
otel_warn!("receiver.grpc.unavailable", status_code = 14, message = %msg);
otel_warn!("receiver.grpc.resource_exhausted", status_code = 8, message = %msg);

// GOOD -- one callsite, status_code as an attribute:
otel_warn!("receiver.grpc.error",
    status_code = code,
    message = %msg,
);
```

### Consolidate one-time startup information

Informational events emitted once during initialization (e.g. credential type,
listening address, feature flags) SHOULD be folded into a single startup event
rather than emitted as dedicated events per field.

```rust
// BAD -- separate events for each piece of startup info:
otel_info!("exporter.start");
otel_info!("exporter.endpoint", endpoint = %endpoint);
otel_info!("exporter.auth_type", auth_type = %auth_type);

// GOOD -- single startup event with all relevant attributes:
otel_info!("exporter.start",
    endpoint = %endpoint,
    auth_type = %auth_type,
);
```

## Event naming

Event names MUST be low-cardinality and stable. Follow the
[semantic conventions guide](semantic-conventions-guide.md#event-naming) for
naming:

- Lowercase and dot-separated. It identifies a class of event, not an instance.
- Keep the name stable and "type-like". Treat it as a schema identifier.
- Use verbs for actions (e.g. `pipeline.config.reload`).
- Avoid embedding IDs or dynamic values in the name. Encode variability as
  attributes.
- Avoid synonyms that fragment cardinality across names (`finish` vs `complete`,
  `error` vs `fail`). Pick one verb set and stick to it.
- Use **distinct event names** for different outcomes of the same operation
  (e.g. `otlp.exporter.start.complete` and `otlp.exporter.start.fail`). Do not rely
  solely on severity to distinguish success from failure.

In this project, event names SHOULD use an established, stable namespace and
follow this general pattern:
`<namespace>.<entity>[.<thing>].<event>`

Where:

- `<namespace>` identifies the subsystem or protocol that owns the event (for
  example, `otlp`, `tls`, `pipeline`, or `node`). A universal project prefix is
  not required.
- `<entity>` is the primary entity involved (e.g. `pipeline`, `node`,
  `channel`). See the [entity model](entity-model.md) for the list of entities.
- `<thing>` is an optional sub-entity, subject, or stage (e.g. `build`, `run`,
  `receiver`, `exporter`).
- `<event>` is the action or occurrence (e.g. `start`, `complete`, `fail`,
  `reload`, `shutdown`, or an established compound event such as
  `export_error`).

Note: OpenTelemetry Events are represented as LogRecords with an
[event name](https://github.com/open-telemetry/opentelemetry-specification/blob/v1.50.0/specification/logs/data-model.md#field-eventname).
In OTLP, this is carried in the LogRecord `event_name` field (not in the body).

## Attributes and context

Always attach the relevant entity attributes (stable context):

- Pipeline attributes for pipeline-level events.
- Node attributes for node-level events.
- Channel attributes for channel-related events.

Optionally, add occurrence-specific attributes (dynamic context):

- Prefer enums or stable categorical values whenever possible.
- Use standard exception attributes for errors (`exception.type`,
  `exception.message`). Stacktrace gating rules are in
  [Security and Privacy Guide](security-privacy-guide.md).
- Follow [Security and Privacy Guide](security-privacy-guide.md) to avoid
  sensitive data.

## Severity and placement

When events are exported as logs, set an appropriate severity.

Regarding severity, choose the log level that best reflects the significance of
the event. For example, `node.shutdown.complete` at INFO for a graceful
shutdown and `node.shutdown.fail` at ERROR for a critical failure -- these are
distinct events, not the same event at different severity levels.

## Stages

The following stages are recommended for event names:

- `pipeline`:
  - `build`: Pipeline construction phase.
  - `run`: Pipeline execution phase.
  - `report`: Pipeline metrics reporting phase.
- `node`:
  - `build`: Node construction phase.
  - `run`: Node execution phase.
- `channel`:
  - `send`: Channel send phase.
  - `recv`: Channel receive phase.

This list is not exhaustive. Choose stages that best describe the context while
maintaining clarity and consistency.

## Verbs

The following verbs are recommended for event names:

- `create`: The creation of an entity or resource.
- `init`: The initialization of an entity or resource.
- `start`: The beginning of an operation or process.
- `complete`: The successful end of an operation or process.
- `fail`: An operation or process that ended with an error.
- `stop`: The beginning of a stop or shutdown process.
- `pause`: The pausing of an operation or process.
- `resume`: The resumption of an operation or process.
- `apply`: An application of configuration or state.
- `flush`: A batch or buffer flush.
- `drop`: A drop occurrence.
- `backpressure`: A backpressure occurrence.
- `retry`: A retry attempt.
- `ack`: An acknowledgment occurrence.
- `nack`: A negative acknowledgment occurrence.
- `tick`: A timer tick occurrence.
- `sleep`: A sleep occurrence.
- `cancel`: An operation was intentionally stopped by an external decision
  before it finished. Triggered by a caller, operator, controller, or policy.
  Usually expected and often benign. Not an error in itself.
- `abort`: An operation was forced to stop due to an internal safety condition
  or unrecoverable state. Triggered inside the system. Indicates something went
  wrong or became unsafe. Usually unexpected.
- `timeout`: A timeout occurrence.

This list is not exhaustive. Choose verbs that best describe the action while
maintaining clarity and consistency. Avoid synonyms that fragment cardinality
across names. Don't introduce alternatives such as `finish` or `error`. Use
one success verb `complete`, one failure verb `fail`, one external
termination verb `cancel`, and one internal safety verb `abort`.

## Checklist for new events

- The event name follows the semantic conventions guide and the
  `<namespace>.<entity>[.<thing>].<event>` pattern.
- The event name is stable, low-cardinality, and contains no IDs or dynamic
  values.
- The event represents a discrete occurrence; use metrics instead for
  high-volume signals.
- Relevant entity attributes are included (pipeline/node/channel/etc).
- Dynamic attributes are bounded and avoid sensitive or high-cardinality data.
- Error events use standard exception attributes; stacktraces only at debug or
  lower.
- Severity is appropriate and consistent with the event meaning.
- No `format!` calls in attribute values; use `%`/`?` formatting or raw values.
- Near-identical events have been consolidated into a single event with a
  distinguishing attribute (see [Consolidating events](#consolidating-events)).
- The number of new callsites is minimized; each callsite adds static memory
  overhead.

## Repeated operation failures

This shared policy supports recurring operation failures across exporters,
receivers, and processors. Each integration documents its concrete event
contract alongside the component that owns it.

The node-independent `diagnostics` helper reports observed operation
behavior before events reach ITS, console providers, or the retained log tap.
This policy is independent of metric collection and does not change retries,
Ack/Nack routing, backpressure, or readiness.

### Choosing the reporting behavior

Each integration owns its event names, bounded error classifications, and
operation completion boundaries. Choose recovery reporting only when success
provides meaningful evidence about the operation that failed.

- Receiver scraping, polling, or checkpointing: failure episodes, summaries,
  and confirmed recovery.
- Processor storage writes or external service calls: failure episodes,
  summaries, and confirmed recovery.
- Payload parsing, validation, or transformation errors: bounded failure
  summaries, because other valid payloads do not establish recovery.
- Ack/Nack notification failures: independent bounded failure summaries.

`EpisodeSampler` observes successes and failures before the WARN/INFO callsites.
`IntervalSampler` observes failures without retaining a log record when recovery
has no useful meaning. With failure-only observations, totals span the tracker's
lifetime and successful-attempt counts remain zero. For example, host metrics
scrapes and journald checkpoint commits could use recovery reporting, while
repeated payload conversion errors could use summaries alone. These are future
adoption examples, not current integrations. Startup/configuration failures
and terminal errors retain immediate diagnostics.

### Reference implementation

The [OTLP HTTP exporter diagnostics](../../crates/core-nodes/src/exporters/otlp_http_exporter/README.md#bounded-failure-diagnostics)
are the first integration of this policy. Its component documentation defines
the concrete event names, reporting intervals, recovery evidence, attributes,
and scope.

### Operation failure episodes

An episode begins with the first failed operation and ends with confirmed
recovery. The diagram illustrates the model for one bounded operation scope.

```mermaid
stateDiagram-v2
    [*] --> Unknown

    Unknown --> Healthy: Success / no log
    Unknown --> Degraded: First failure / open episode, WARN
    Healthy --> Degraded: First failure / open episode, WARN

    Degraded --> Degraded: Completion without confirmed recovery
    Degraded --> Healthy: Confirmed recovery / INFO, clear episode

    note right of Degraded
        Count every completion in interval + episode totals.
        First failure or summary due: WARN, reset interval only.
        Otherwise: no log; count suppressed failures.
        Episode totals remain until recovery.
    end note
```

- **Bounded volume:** the first failure emits a WARN. Further WARN summaries
  require a completion, unreported failures, and the reporting interval to
  elapse. Recovery takes priority over a due summary. Suppression happens before
  log subscribers receive events.
- **Accurate counts:** while an episode is active, every success or failure is
  counted before reporting in both interval counters and episode totals.
  Failures also update error-category counts and, when no warning is emitted,
  suppressed counts. Each report resets interval counters only; recovery
  includes its triggering success in the final totals, then clears the episode.
- **Recovery:** every failure restarts the failure-free window. Recovery also
  requires a successful attempt started after the latest failure. Idle time
  alone produces no reports or state changes.

### Scope and boundaries

Each tracker observes one operation in a bounded scope local to a node/core.
Keep distinct operations separate: a successful enqueue cannot clear failing
storage writes. Signal and configured destination are additional dimensions
where relevant. Use one sampler for an operation without telemetry signals,
or `SignalSet` for a fixed set of signal scopes.
Never create unbounded state keyed by client, payload, tenant, or error text.

For a `SignalSet<IntervalSampler<_>>`, use `logger(signal, category)` as the
logging macro's `logger:` argument. For a `SignalSet<EpisodeSampler<_>>`, call
`observe(signal, result, started_at)` before choosing WARN or INFO. These helpers
supply the current time and carry the signal into the record; do not repeat
`signal` as an event field.

Integrations SHOULD identify the operation boundary with stable, bounded
attributes such as `stage` or `signal` when relevant. Preparation, delivery,
and notification are distinct operations and generally require independent
trackers; success at one boundary must not mark another boundary recovered.

### Report fields

Selected reports keep the component's instrumentation target and pipeline/node
context. Ordinary `otel_warn!` and `otel_info!` calls pass the selected observation
as `logger:`; the sampler appends common interval and episode fields. Each
integration supplies its event names and operation-specific attributes.
Counts describe attempts at the observed operation boundary, not unique batches
or data loss:

| Field | Meaning |
| --- | --- |
| `diagnostic_kind` | `first_failure`, `summary`, or `recovery` |
| `episode_seconds` | Time since the initial observed failure |
| `interval_seconds` | Time since the previous selected report |
| `successful_attempts`, `failed_attempts` | Counts since last selected report |
| `suppressed_diagnostics` | Failures not individually logged in that interval |
| `total_successful_attempts`, `total_failed_attempts` | Episode counts |
| `total_suppressed_diagnostics` | Suppressed failures for the episode |
| `error_counts`, `total_error_counts` | Bounded `category=count` lists |
| `episode.start_event` | First failure as a map, when available on recovery |

Integrations may add bounded fields such as `signal`, `stage`, `message`, or a
retry decision. Component documentation must define whether those fields
describe the selected failure or the whole interval.

The first report includes its triggering failure. Later reports include the
current observation and exclude observations already covered by earlier reports.
Error fields are evaluated only when a warning is selected and enabled. When
that first warning is emitted, its encoded body and attributes are retained
without formatting the record into a string; later warnings do not replace this
start snapshot. Success-triggered summaries keep the current callsite and
context, replaying those saved error fields if captured or emitting only the
current callsite and counts if the initial warning was filtered out. Recovery is
a separate INFO statement.

The recovery attribute `episode.start_event` contains `event_name`, `scope`,
`body`, `attributes`, and `dropped_attributes_count`.
It is an OTLP map-valued AnyValue, converted to CBOR by the ordinary OTAP map
encoding. The body's and attributes' values are read through borrowed views;
`episode.start_event` gets at most half the remaining space as a top-level
attribute, and its nested map entries and array elements share that allowance
instead of being escaped as log text.

Each diagnostic is bounded to 2048 encoded body/attribute bytes. Ordinary
fields get at most half; counters and `episode.start_event` share the
remainder. Within `episode.start_event`'s top-level allowance, nested map
entries and array elements share the parent's remaining budget, with a separate
16-level recursive container depth limit. A partial snapshot counts as one
dropped top-level attribute; its own `dropped_attributes_count` describes losses
in the original warning. Encoding never emits a partial protobuf field or
invalid UTF-8 string.

Observe delivery completions before choosing either log statement. INFO filtering
must not prevent episode recovery or release of the snapshot. Runtime filtering
can suppress either record independently; if the first warning was filtered out,
no snapshot is invented later. A compile-time guard may skip observation when
both WARN and INFO are compiled out.
Callers must still redact sensitive data before supplying diagnostic text.

Log frequency intentionally decreases; use component attempt and failure
metrics for rates and impact. The sampler emits common fields with the event
name and severity chosen by the integration. Component-owned
error categories, metric counts, and retry/permanent decisions remain
unchanged. One process may emit several reports for an incident because
operation scopes and cores are independent.
