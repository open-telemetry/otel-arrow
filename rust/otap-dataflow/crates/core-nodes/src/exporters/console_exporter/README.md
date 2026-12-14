# Console Exporter

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `exporter:console` (`urn:otel:exporter:console`)
- Feature gate: Always enabled
- Stability: Experimental

## Overview

The console exporter prints logs and metrics to standard output. It supports a
human-readable hierarchical `pretty` format for interactive inspection and a
newline-delimited, logs-only `record_json` format for structured logging
pipelines.

This node is intended for local inspection, demos, and debugging pipelines. It
is not a production exporter, durable export path, or stable machine-readable
storage path.

## Acknowledgment Semantics

The console exporter is best-effort. It ACKs each payload after its export
attempt, including when the signal is unsupported or when formatting or the
handoff to the process-wide console writer fails, so an ACK does not guarantee
that the message was written to the console. For stronger delivery guarantees,
use the experimental [file exporter](../file_exporter/README.md), which writes
separate files per signal, core, and deployment generation and ACKs after
`write` or `sync_data`.

## Console Output Serialization

Console exporters can run concurrently on multiple engine cores, but stdout and
stderr are shared by the entire process. To prevent output from different cores
from being interleaved, cooperating engine writers use a process-wide output
service.

```text
producer -->   bounded queue -->  dedicated writer
complete frame  -->  stdout queue  ------>  lock stdout, write, flush
complete frame  -->  stderr queue  ------>  lock stderr, write, flush
```

Each producer formats a complete frame before submitting it. A frame may contain
one pretty-printed payload or several newline-terminated `record_json` records.
The writer holds the stream lock while writing the entire frame, so another
producer cannot insert bytes into it. Ordering is preserved for each producer,
but output from different cores is not globally ordered.

The queues bound both the number of frames and the number of bytes waiting to be
written, because a frame owns its payload and payloads vary in size. Console
exporters wait when either limit is reached, applying backpressure to the
pipeline. Internal diagnostics use a best-effort path instead: they are dropped
when the stderr queue is full so logging cannot stall an engine core. By default
stdout holds up to 1024 frames or 64 MiB, and stderr up to 256 frames or 16 MiB.
A frame larger than the whole byte budget is rejected rather than queued, since
draining could never make room for it.

Human-readable engine diagnostics always go to stderr. When the accepted
configuration contains a `record_json` console exporter, stdout is reserved for
structured records and any pretty console exporter also writes to stderr. The
standard engine binary applies this policy before starting its pipelines.
Applications embedding `Controller` directly must call
`claim_structured_stdout` on the validated configuration before starting it.
Any process that did not preclaim stdout rejects a `record_json` exporter,
including one with no console exporter configured, so live control cannot
introduce the first `record_json` exporter into such a process.

At the end of an engine run, the controller waits up to five seconds for
detached pipeline and live-control workers to finish their cleanup and for
accepted frames to be written and flushed, sharing the same deadline. A worker
that outlives that deadline fails the run rather than silently losing its logs.
The process-wide writer threads
remain available for later runs in the same process. On final process shutdown,
the engine attempts to drain and join them. Writer failures and incomplete
drains are reported with the number of frames still pending. Frames refused
when the queues close and async submissions still waiting for capacity also
make the final process exit unsuccessful, even if all accepted frames drained.
Tracing callbacks never fall back to blocking console writes after shutdown.

Only output submitted through this service receives the frame-integrity
guarantee. Direct file-descriptor writes, child-process output, standalone
binaries, and the debug processor's console fallback remain outside it.

## Getting Started

Use the console exporter when you want to inspect pdata directly from the
engine process:

```yaml
type: exporter:console
config:
  format: pretty
  color: true
  unicode: true
```

## Configuration

```yaml
type: exporter:console
config:
  # Output format: "pretty" (default) or logs-only "record_json".
  format: pretty

  # Enables ANSI color output (default: true).
  # Applies only to pretty output.
  color: true

  # Enables Unicode box-drawing output (default: true).
  # Applies only to pretty output.
  unicode: true

  # Format-specific pretty options.
  pretty:
    # "compact" (default) or "raw".
    histogram: compact

  # Format-specific record_json options.
  record_json:
    # "rfc3339" (default) or "unix_nano".
    timestamp_format: rfc3339

    # "body" (default) or "message".
    body_field: body

    # "number" (default) or "string".
    int64_format: number

    # Include resource attributes (default: false).
    resource: false

    # Include scope context (default: true).
    scope: true

    # Include OpenTelemetry bookkeeping fields (default: false).
    otel: false
```

Structured formats use named configuration blocks. A future `otlp_json` format
can therefore add an `otlp_json` block without changing `record_json` options.
The existing pretty-only `color` and `unicode` fields remain at the top level for
compatibility. Options belonging to an unselected format are accepted but
ignored.

## Examples

### ASCII-only pretty output

```yaml
type: exporter:console
config:
  format: pretty
  color: false
  unicode: false
```

### Pretty metrics output

The `pretty` format accepts metrics from both OTLP protobuf bytes and OTAP Arrow
records. It renders resources, scopes, metric metadata, aggregation properties,
data points, attributes, exact nanosecond timestamps, values, exemplars, flags,
compact histogram statistics, and summary quantiles.

```yaml
type: exporter:console
config:
  format: pretty
  color: false
  unicode: false
```

Representative output:

```text
RESOURCE [service.name=checkout]
| +- SCOPE name=checkout.metrics version=1.0.0
| | +- METRIC name=requests unit={request}
| | | +- SUM temporality=cumulative monotonic=true
| | | | +- DATA_POINT start_time_unix_nano=100 time_unix_nano=200 value_int=42
```

Aggregation temporality and monotonicity are printed before data points.
Histograms default to compact `count`, `sum`, `avg`, `min`, and `max`
statistics plus approximate `p50`, `p90`, and `p99` values estimated from
available bucket data. Approximate values use the `~=` marker. `avg` is emitted
only when both `sum` is present and `count` is non-zero. Percentiles are omitted
for empty or bucketless histograms. If an explicit percentile lands in an
unbounded extreme bucket without the corresponding `min` or `max`, only that
percentile is omitted.

To inspect the complete histogram representation, including explicit bounds,
bucket counts, exponential scale, offsets, zero count, and zero threshold,
select raw histogram output:

```yaml
type: exporter:console
config:
  format: pretty
  pretty:
    histogram: raw
```

### Record JSON output

`record_json` writes one compact JSON object followed by `\n` for each log
record. It does not render metrics or traces. It uses logging-oriented
snake_case fields and native JSON values. Enabled resource and scope context
are added as sibling objects.

The following outputs use the engine's `otlp.receiver.grpc.start` internal
event as a representative record.

With the default context configuration (`resource: false`, `scope: true`):

```yaml
type: exporter:console
config:
  format: record_json
```

```json
{"timestamp":"2025-01-15T10:30:00.000000000Z","severity_number":9,"body":"Starting OTLP gRPC receiver","event_name":"otlp.receiver.grpc.start","attributes":{"endpoint":"0.0.0.0:4317"},"scope":{"name":"otel-arrow-dfe-core-nodes","attributes":{}}}
```

With both resource and scope context disabled:

```yaml
type: exporter:console
config:
  format: record_json
  record_json:
    resource: false
    scope: false
```

```json
{"timestamp":"2025-01-15T10:30:00.000000000Z","severity_number":9,"body":"Starting OTLP gRPC receiver","event_name":"otlp.receiver.grpc.start","attributes":{"endpoint":"0.0.0.0:4317"}}
```

With both resource and scope context enabled:

```yaml
type: exporter:console
config:
  format: record_json
  record_json:
    resource: true
    scope: true
```

```json
{"timestamp":"2025-01-15T10:30:00.000000000Z","severity_number":9,"body":"Starting OTLP gRPC receiver","event_name":"otlp.receiver.grpc.start","attributes":{"endpoint":"0.0.0.0:4317"},"resource":{"service.name":"otap_engine"},"scope":{"name":"otel-arrow-dfe-core-nodes","attributes":{}}}
```

The top-level `attributes` object is always present. Enabled resource and scope
context also have stable empty-object representations. Other unavailable fields
are omitted.

`record_json` is designed for logging agents that treat each line as an
independent event. It is intentionally not a top-level OTLP JSON document.

### Compact value encoding

Bodies and attributes use native JSON values. Strings, booleans, finite
doubles, arrays, and key-value lists map directly to their JSON equivalents.
Bytes use standard base64 strings. Empty values and non-finite doubles use
`null`.

Int64 values are JSON integers by default. Set `int64_format: string` to emit
decimal strings instead. Duplicate attribute keys use the final occurrence;
if that occurrence has no value, the key is omitted.

`timestamp_format: rfc3339` emits UTC timestamps with exactly nine fractional
digits. Set it to `unix_nano` for decimal-string nanoseconds since the Unix
epoch. `body_field: message` emits the body only as `message` instead of
`body`.

When `otel: true`, each record includes an `otel` object with
`dropped_attributes_count` and any available `resource_schema_url` and
`scope_schema_url`.

## Record JSON and OTLP JSON

OpenTelemetry's
[file-exporter specification](https://github.com/open-telemetry/opentelemetry-specification/blob/main/specification/protocol/file-exporter.md)
defines JSON Lines containing complete top-level `LogsData` objects. A single
standard line may therefore contain multiple resources, scopes, and log
records.

That standard format and `record_json` have different framing:

| Format | JSON value written per line | Availability |
| --- | --- | --- |
| `record_json` | One log record with optional repeated context | Supported |
| `otlp_json` | One complete OTLP signal batch | Planned for a separate cross-signal implementation |

`otlp_json` is reserved for a future implementation and is not currently an
accepted configuration value.

## Telemetry

These tables list telemetry emitted directly by this node. Common engine
runtime metric sets may also be attached by the pipeline telemetry policy.

### Metric Sets

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.exports.messages` | `{message}` | `signal`, `outcome` | PData messages whose console export reached a terminal outcome. A successful outcome means formatting and the stdout write completed without an error. |
| `exporter.exports.duration` | `s` | `signal`, `outcome` | Time from dequeuing PData through the terminal formatting and stdout write result, excluding Ack notification. |
| `exporter.console.failures.messages` | `{message}` | `format`, `signal`, `error.type` | Failed console exports classified by selected output format and actionable error type. |

`error.type` is one of `otlp_view_creation`, `otap_view_creation`,
`unsupported_signal`, `formatting`, or `write`. The `format` attribute is fixed
when the metric set is registered; `signal` and `error.type` are bounded
per-measurement attributes.

Console output remains best effort. The exporter ACKs a message after the
attempt even when `outcome="failure"`, so `node.input.messages`
describes pipeline completion while `exporter.exports.messages` describes
the actual console export result.

### Events

| Event | Severity | Description |
| --- | --- | --- |
| `console.logs_view.otlp_create_failed` | `error` | Failed to create an OTLP logs view for console output. |
| `console.logs_view.otap_create_failed` | `error` | Failed to create an OTAP logs view for console output. |
| `console.metrics_view.otlp_create_failed` | `warn` | Failed to create an OTLP metrics view for pretty console output. |
| `console.metrics_view.otap_create_failed` | `warn` | Failed to create an OTAP metrics view for pretty console output. |
| `console.message.unsupported_signal` | `warn` | The selected format does not support the signal. Traces are always unsupported; metrics are unsupported by `record_json`. |
| `console.format_failed` | `error` | Failed to format a payload for console output. |
| `console.write_failed` | `error` | Failed to write rendered output to stdout. |

## Limits

- Output is written to the process console and is not persisted.
- Large or high-rate telemetry streams can produce substantial console output.
- Formatting and writes are best effort. Payloads are ACKed after the export
  attempt, including when formatting or writing fails.
- Traces are not currently rendered in either format. To inspect traces, use
  `processor:debug` and terminate the pipeline with `exporter:noop`.
- Metrics are rendered only by `pretty`. `record_json` remains logs-only.
- Pretty histogram output is compact by default. Select
  `pretty.histogram: raw` for complete bucket details.
- OTAP views do not currently expose every scope field. In particular, scope
  name and version can be absent from `record_json` after conversion to OTAP,
  while scope attributes remain available.
- OTAP log views do not currently expose resource or scope schema URLs.
- `record_json` is a machine-readable debugging format, not the standardized
  OpenTelemetry file-exporter representation.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Core node catalog](../../../README.md)
