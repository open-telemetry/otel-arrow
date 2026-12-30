# System metrics guide

This guide defines how to add and evolve system metrics for the OTAP dataflow
engine. It complements
the [semantic conventions guide](semantic-conventions-guide.md)
and the [entity model](entity-model.md).

System metrics are intended to describe the behavior of stable entities over
time. This document summarizes the patterns we follow when instrumenting system
metrics in the engine.

In this documentation, core system metrics/telemetry refers to telemetry used
to operate a system in a reliable way and to understand the behavior of the
main entities or nodes of the observed system. It is not for product
analytics or business telemetry.

## Related guides

- Attribute policy: [attributes-guide.md](attributes-guide.md)
- Stability
  rules: [stability-compatibility-guide.md](stability-compatibility-guide.md)
- Implementation status: [implementation-gaps.md](implementation-gaps.md)

## Entity-centric modeling

Start by naming the entity the metric describes. A metric set should map to a
single entity type (pipeline, node, channel sender, channel receiver, runtime
thread, and so on). Metric identity should remain stable while values evolve.

Examples of stable entities:

- CPU core, NUMA node, runtime thread
- Pipeline, node, channel endpoint (sender or receiver)
- Queue, buffer, connection pool

### Entity vs event vs request

Metrics are for entity behavior, not request identity.

- Events such as reloads, errors, or state changes are better captured as
  events and can be counted with metrics only when attributes stay stable.
- Requests and transactions are high-cardinality and short-lived. Use traces,
  events, or exemplars instead of encoding request identifiers in metrics.
- Prefer metrics when the signal is high volume or when trends matter more than
  individual occurrences. Use events or traces for discrete, low-volume
  occurrences.

## Metric and metric set

*Metrics* in this project use the instrument types supported by our internal
telemetry SDK (see [crates/telemetry](../../crates/telemetry/README.md) for details):

- Counter: monotonic counts of events or outcomes, recorded as deltas.
- UpDownCounter: signed deltas that can increase or decrease over time.
- ObserveCounter: monotonic counts recorded as observed cumulative values.
- ObserveUpDownCounter: observed values that may go up or down.
- Gauge: instantaneous measurements (last-value), used for capacity,
  utilization, queue depth.
- MMSC: a compact distribution summary retaining exact minimum, maximum, sum,
  and count.
- HistogramNormal: an exponential histogram retaining a normal-resolution
  bucket distribution.
- HistogramDetailed: an exponential histogram retaining a higher-resolution
  bucket distribution.

### Choosing counters and distribution tiers

To choose between OpenTelemetry metric instrument types, it is useful to
consider what you want to observe:

| Instrument           | Useful for calculating                    | Size          | Update cost |
|----------------------|-------------------------------------------|---------------|-------------|
| Counter              | Rate                                      | 8 bytes       | 0.2 ns      |
| UpDownCounter        | Total                                     | 8 bytes       | 0.2 ns      |
| Gauge                | Average                                   | 8 bytes       | 0.2 ns      |
| MinMaxSumCount       | Total, Rate, Average, Extremes            | 32 bytes      | 0.9 ns      |
| ExponentialHistogram | Total, Rate, Average, Extremes, Quantiles | 128-256 bytes | 5-7 ns      |

To choose between MinMaxSumCount and ExponentialHistogram, ask whether
detailed information about quantiles will be used or is useful for
observability. Histogram resolution is not currently configurable, see
the implementation gaps.

All distribution instruments accept the same observations, so a field can
move between them without changing what a shipped binary records. Values must
be non-negative and finite. A negative, NaN, or infinite value trips a debug
assertion; in a release build a non-finite one is dropped, so a stray NaN
cannot poison a sum for the rest of the reporting interval. That check is
most of what MinMaxSumCount costs above a plain counter; the histogram tiers
get it for free, since they already decompose the value to find its bucket.

The tiers differ on one point, and only in debug builds. Negative zero
compares equal to zero, and `Mmsc` counts it as one, while the histogram tiers
assert on it because the type behind them declares a non-negative domain and
tests the sign bit. Every tier reports a plain positive zero for it, so the
difference never reaches an export.

### Recording semantics and export temporality

Instrument types describe how node code records measurements, independently
of how a downstream consumer prefers to receive them. ITS uses the OpenTelemetry
`lowmemory` temporality mapping as its canonical representation:

- Counter and histogram/MMSC aggregates are delta.
- UpDownCounter, ObserveCounter, and ObserveUpDownCounter aggregates are
  cumulative.
- Gauge values have no aggregation temporality.

Node authors should therefore choose an instrument from the meaning and
recording form of the measurement, not from an exporter requirement. The native
pipeline currently emits the canonical representation unchanged; it cannot yet
produce a different cumulative or delta preference for each consumer. A
downstream conversion mechanism is tracked in
[#3543](https://github.com/open-telemetry/otel-arrow/issues/3543).

ObserveUpDownCounter and Gauge both report values that can rise or fall, but
they aggregate differently.

- A Gauge uses last-value aggregation,
- An ObserveUpDownCounter is a sampled cumulative value that aggregates by
  summing deltas over time.

In this project, ObserveUpDownCounter is used for observed totals like
`pipeline.memory.usage` and
`tokio.runtime.task.active.count`, while Gauge is used for instantaneous
values like `pipeline.cpu.utilization` and
`channel.receiver.capacity` or `channel.receiver.queue.depth`.

Guideline:

- Use Gauge for point-in-time levels (queue depth, active tasks, memory in use).
- Use (Observe)Counter for counts (items processed, drops).
- Use ObserveUpDownCounter only when you have a strong reason to preserve the
  "observed cumulative" interpretation across collection intervals.

A *metric set* is a collection of metrics related to a single entity being
observed. That entity often belongs to a larger system of entities, so metric
set attributes are usually a composition of multiple entity attributes (for
example, resource + engine + pipeline + node + channel). All metrics in a set
share the same attribute set, which contains only entity-related attributes. In
this project, core metrics prioritize entity identity. However, bounded
signal-specific attributes MAY be used when they are necessary to interpret the
measurement (for example, a small enum such as a "state" dimension). When used,
signal-specific attributes MUST be:

- bounded and documented as a closed set
- meaningful under aggregation
- preferably namespaced under the metric namespace as recommended by OTel naming
  guidance

Bounded enum attributes are supported as registration-time attributes or
per-measurement attributes. See
[Item Attributes for Metrics](item-attributes.md) for the
declaration and recording APIs.

### Minimal metric declarations

The north-star design is a minimal set of metric declarations that describes an
entity's behavior without creating a separate counter for each signal, outcome,
or other bounded dimension. Model those dimensions as attributes on one metric
set when they are needed to interpret the measurement.

For example, prefer one `lost_items` counter with bounded `signal` and `outcome`
attributes over distinct `dropped_logs`, `dropped_metrics`, `expired_logs`, and
similar counters. Do not introduce signal-specific or outcome-specific counters
when a bounded attribute set expresses the same meaning.

This follows the OpenTelemetry Collector's
[component universal telemetry RFC](https://github.com/open-telemetry/opentelemetry-collector/blob/main/docs/rfcs/component-universal-telemetry.md).

For more information, see [issue #3300](https://github.com/open-telemetry/otel-arrow/issues/3300).

Metric naming must follow the
[semantic conventions guide](semantic-conventions-guide.md). Descriptions and
units are mandatory. Units must follow UCUM conventions and use braces notation
only for annotation units (e.g. `{batch}`, `{signal}`). See the [Units](#units)
section below for details.

### Metric naming

Metric names MUST be stable, low-cardinality, and describe what is measured,
not how the SDK records or aggregates it. Reuse an OpenTelemetry semantic
convention when its meaning and attributes match.

Project-defined metrics SHOULD use an established, stable namespace and follow
this general pattern:
`<namespace>[.<entity>[.<thing>]].<measurement>`

Where:

- `<namespace>` identifies the standard domain, subsystem, or component kind
  that owns the metric (for example, `system`, `process`, `pipeline`,
  `receiver`, or `exporter`). A universal project prefix is not required.
- `<entity>` optionally identifies the primary entity or operation when the
  namespace alone does not already identify it.
- `<thing>` optionally narrows the entity, operation, or stage.
- `<measurement>` names the measured quantity with a precise noun or noun
  phrase.

Use dots to express the hierarchy and underscores only within one segment.
Choose the namespace from the metric's semantics, not from the crate or module
that happens to implement it.

Do not append an instrument or aggregation label such as `counter`, `gauge`,
`histogram`, or `total`. Avoid a generic `count` suffix merely because the
instrument records a count. Name the discrete occurrences instead, such as
`operations`, `attempts`, `failures`, or `messages`. Use `count` when population
size is itself the semantic measurement and the noun alone would be ambiguous,
such as `system.process.count`.

Examples:

| Prefer | Avoid | Reason |
| --- | --- | --- |
| `exporter.parquet.file.operations` | `exporter.parquet.files.count` | Names the operations being counted instead of the aggregation. |
| `exporter.attempted.messages` | `exporter.attempted.message_counter` | The instrument type is metadata, not metric identity. |
| `system.process.count` | `system.processes` | `count` distinguishes a population measurement from process behavior. |

Metric-set namespaces identify the entity or operation shared by their metrics.
Examples include `pipeline`, `node`, `channel.sender`, `receiver.journald`,
`exporter.azure_monitor`, and `exporter.attempted`.

## Attributes and entity context

Metric attributes MUST follow the project-wide attribute policy in
[Attributes Guide](attributes-guide.md).

Metric-specific rule: attributes attached to core system metrics MUST remain
meaningful under aggregation.

Normalization patterns are documented in
[Attributes Guide](attributes-guide.md).

## Units

Units must be specified for every metric as part of its metadata. They must
follow UCUM conventions and use braces notation only for annotation units.

The most common units in this project are:

- Named units:
  - `By`: bytes
  - `s`: seconds (preferred over `ms` for time durations)
- Annotation units:
  - `{batch}`: batches of telemetry signals
  - `{signal}`: individual telemetry signals (metrics, logs, traces)
  - `{metric}`: individual metric data points
  - `{log}`: individual log records
  - `{event}`: individual event records (log with an event name)
  - `{span}`: individual trace spans

## Shared receiver and exporter boundary metrics

Receiver and exporter implementations should use the shared node-boundary
metric contract in addition to the engine-owned `node.input` and `node.output`
metrics.

| Metric | Node expectation |
| --- | --- |
| `receiver.received.messages` | Record one external message when receiver-local handling reaches its terminal local outcome, including refusals and failures before its signal is known. |
| `receiver.received.payload.size` | Record the encoded application payload bytes observed at the receiver boundary. |
| `receiver.processing.duration` | Measure one receiver-local message-processing or collection operation, ending before batching or downstream handoff. |
| `receiver.pulled.attempts` | Record one accepted collection attempt when it reaches its terminal local outcome. |
| `exporter.attempted.messages` | Record each node-local delivery attempt, including preparation failures and retries represented as attempts. |
| `exporter.attempted.duration` | Measure from attempt start through the terminal local or backend result, excluding Ack/Nack notification delivery. |
| `exporter.attempted.payload.size` | Record the encoded application payload bytes produced or submitted by the attempt when available. |
| `exporter.attempted.items` | Record the signal items handled by the attempt. |

### Error types

Every shared boundary instrument carries an optional `error.type` from one
closed taxonomy (`ErrorType`), so one query grouped by `signal`, `outcome`, and
`error.type` breaks down failures across all adopting nodes. `error.type` is
absent on success and on failures or refusals that a node has not classified.
This follows the OpenTelemetry
[`error.type` attribute](https://opentelemetry.io/docs/specs/semconv/registry/attributes/error/)
and [recording errors](https://opentelemetry.io/docs/specs/semconv/general/recording-errors/)
conventions: values are low-cardinality, and `_OTHER` is the fallback.

Each category has a fixed outcome. `refused` means another party said no: the
destination, the downstream pipeline, or an admission or validation policy.
`failure` means the operation failed without such a decision, including
problems local to the node.

| `outcome` | `error.type` | Use for |
| --- | --- | --- |
| `refused` | `authentication` | Missing, unusable, or rejected credentials. |
| `refused` | `authorization` | The authenticated caller is not permitted. |
| `refused` | `resource_exhausted` | A rate, concurrency, memory, queue, or capacity limit refused the work. |
| `refused` | `rejected` | The work was refused as invalid or unacceptable, such as a decoded request that fails validation or a size limit. |
| `failure` | `encoding` | The node could not encode or convert data for output. |
| `failure` | `decoding` | The node could not parse, deserialize, or decompress data. |
| `failure` | `timeout` | The operation exceeded its deadline. |
| `failure` | `unavailable` | The destination or a required dependency was temporarily unavailable. |
| `failure` | `transport` | Connection, name resolution, or TLS transport failed. |
| `failure` | `server_error` | The destination reported a server-side failure. |
| `failure` | `configuration` | Node configuration does not allow the operation, such as an unsupported signal. |
| `failure` | `io` | A local file, storage, or stream read or write failed. |
| `failure` | `internal` | An unexpected node-local condition. |
| `failure` | `_OTHER` | Anything else. |

Map each node-specific failure reason to one category by who said no, not by
the transport status alone. For example, an exporter that exceeds a URL length
it built itself records `encoding`, not `rejected`. A receiver records a request
it cannot parse, deserialize, or decompress as `decoding`, and one that decodes
but fails validation as `rejected`. Each category should point to a distinct
investigation or remediation; keep finer reasons in node-specific
diagnostics. Retryability is a separate concern and is not
encoded in `error.type`.

### Choose the boundary from the work being measured

Choose the receiver contract by the source work, not by whether the
implementation uses polling, timers, or callbacks:

| Receiver work | Contract | Unit counted |
| --- | --- | --- |
| Independently classifiable external messages | `receiver.received` | One external message. |
| Receiver-initiated source collection | `receiver.pulled` | One accepted bounded collection attempt, including a valid empty result. |
| Synthetic generation | Node-specific diagnostics | No external-message or source-collection count. |

All three use `node.output` for emitted PData. Polling does not turn message
ingress into collection; producing a batch does not turn a scrape into ingress.

Do not assume that one PData message corresponds to one external request or
collection attempt. For message ingress and export delivery, identify how
external work maps to PData:

```text
receiver ratio: external messages : emitted PData messages
exporter ratio: input PData messages : node-local export attempts

1:1   one input maps to one output
1:N   one input fans out to several outputs
N:1   several inputs aggregate into one output
N:M   inputs and outputs are regrouped across independently owned batches
```

Do not force external-work and PData cardinalities to match. The following
table describes message ingress and export delivery; collection has its own
[attempt population](#receiver-initiated-collection).

| Work shape | Receiver boundary | Exporter boundary |
| --- | --- | --- |
| `1:1` | Record one `receiver.received` observation for the external message. | Record one `exporter.attempted` observation for the node-local delivery attempt, including a preparation-only terminal outcome. |
| `1:N` fan-out | Record one terminal local outcome for the external message; `node.output` records each emitted PData message. | Record one attempt per external submission when fan-out succeeds. A failure before a submission starts (i.e. during encoding or compression) records one preparation-only attempt. |
| `N:1` aggregation | Record each external message independently; the later aggregate PData emission belongs to `node.output`. | Record one attempt for the external batch, using batch-level items and payload size rather than repeating an input PData count. |
| `N:M` regrouping | Track external messages and PData emissions independently. Maintain explicit ownership when one external message contributes to several outputs or one output combines several messages. | Track logical batch ownership independently from attempts. ACK/NACK follows the PData-to-batch mapping; record each submission and retry when physical submission is the attempt boundary. |

Document stable external, PData, and batch identities where ownership is not
1:1. Receiver duration excludes batching and handoff wait. Exporter duration
covers attempt-owned preparation and backend work, but excludes batch buildup,
retry backoff, and Ack/Nack notification.

Existing ingress and exporter helpers own optional-measurement policy checks.
`runtime_metrics: detailed` enables all optional measurements; per-node
`policies.telemetry` flags enable them individually. Compose the helper under a
`boundary` field when the node also has diagnostic metrics.

### Receiver metrics

Both receiver contracts measure local work, not downstream delivery:

```text
external message --> receiver.received --+
                                        +--> batching/handoff --> node.output
source collection --> receiver.pulled ---+
```

Both use `receiver.processing.duration`: one sample per local operation,
without `signal` or `outcome` attributes, and with `error.type` when the
operation failed or was refused with a classified error type. An operation may
yield zero, one, or several signals; duration includes failures before signal
classification. Node entity context is preserved.

> [!IMPORTANT]
> An outcome reports whether the work owned by that metric completed.
> `receiver.received` success means the external message was locally accepted;
> `receiver.pulled` success means collection and required preparation completed.
> Neither guarantees handoff, downstream delivery, or checkpoint advancement.
> Record the outcome before handoff to avoid duplicating `node.output` or
> retaining per-message metric state through batching. Channel handoff can
> still fail after local success; use node-specific diagnostics for that failure.
> `node.output` covers emitted PData.

#### External-message ingress

Use `receiver.received` for independently classifiable external messages.

##### Ingress metrics

| Metric | Kind | Unit | Attributes |
| --- | --- | --- | --- |
| `receiver.received.messages` | Counter | `{message}` | `signal` (conditional), `outcome`, `error.type` (conditional) |
| `receiver.received.payload.size` | Counter | `By` | `signal` (conditional), `outcome`, `error.type` (conditional) |
| `receiver.processing.duration` | Distribution | `s` | `error.type` (conditional) |

Payload size counts encoded application bytes observed before decoding.

##### Ingress outcomes

| `outcome` | Terminal ingress meaning |
| --- | --- |
| `success` | Classification, processing, and local admission completed; the message is eligible for handoff. |
| `failure` | Decoding or other receiver-local processing failed. |
| `refused` | Validation, policy, admission, or capacity explicitly rejected the message. |

For request protocols, classify by protocol semantics, not status-code class
alone. Refusals and failures before signal classification, such as admission,
authentication, or undecodable requests, record `receiver.received` and
duration without `signal`; classify them through
`processing.unclassified_error` to add `error.type`. Per-receiver rejection
metrics are therefore unnecessary.

##### Ingress population and timing

Record one terminal outcome per classified external message, before downstream
handoff. Measure the documented local processing boundary in seconds, excluding
batch buildup and channel wait. With asynchronous batching, record success when
the message enters the node-owned batch, not when it flushes. Later handoff
failures remain node-specific diagnostics.

##### Ingress instrumentation

The shared `ReceiverMetrics` helper records completed observations:

```rust
let completed = self.metrics.boundary.processing().run(|processing| {
    // Node-specific: classify, decode, validate, or otherwise process the request.
    processing.set_payload_size_with(|| request.encoded_len());
    let decoded = self
        .decode(request)
        .map_err(|error| processing.unclassified_error(ErrorType::Decoding, error))?;
    let signal = decoded.signal_type();
    match self.process(decoded) {
        Ok(value) => Ok((signal, value)), // success
        // The outcome follows the shared error type.
        Err(error) => Err(processing.error(signal, error.error_type(), error)),
    }
});

// Shared instrumentation: records the terminal local outcome before handoff
// and returns the node result.
let result = self.metrics.boundary.record(completed);

// Node-specific: propagate the result and hand accepted data downstream.
let decoded = result?;
effect_handler.send_message(decoded).await?;
```

#### Receiver-initiated collection

Use `receiver.pulled` for one accepted, bounded source-collection attempt,
independent of rows, signals, or emitted PData. A valid empty result still
counts.

##### Collection metrics

| Metric | Kind | Unit | Attributes |
| --- | --- | --- | --- |
| `receiver.pulled.attempts` | Counter | `{attempt}` | `outcome`, `error.type` (conditional) |
| `receiver.processing.duration` | Distribution | `s` | `error.type` (conditional) |

Reuse node entity context; do not add dynamic source labels or a required
`signal` dimension, since attempts may fail before classification or yield
several signals.

##### Collection outcomes

| `outcome` | Terminal collection meaning |
| --- | --- |
| `success` | Source work and required preparation completed, including valid empty or policy-permitted partial results. |
| `failure` | Accepted work did not complete: source/preparation error, worker loss, timeout, or cancellation. |
| `refused` | The source refused accepted work, for example with an `authorization` error type. Pre-acceptance rejection is outside the attempt population. |

Classify terminal errors with `attempt.fail(error_type)` or
`cancellation.cancel_with(error_type)`; a dropped attempt or plain `cancel()`
records `failure` without `error.type`. Keep skips and finer reasons in source
diagnostics.

##### Collection population and timing

```text
accept bounded slot --> dispatch/read/query --> validate/convert/encode
|<--------------- duration in seconds ------------------------------>|
                                                    terminal outcome
                                                          |
                                                  batching/handoff
```

Acceptance reserves a bounded slot before attempt-owned setup or source work.
Record exactly one terminal outcome, including during controlled drain:
over the lifecycle, `accepted = success + failure + in_flight`, not necessarily
within one reporting interval. Pre-acceptance waits, skips, and worker-start
errors are outside this population.

Measure with a monotonic clock, ending at local readiness or the
failure/timeout/cancellation decision. Exclude scheduling delay, batching,
channel wait, Ack/Nack, checkpoints, and retry backoff. Enabled duration records
the same terminal population as counts.

Late results after timeout/cancellation MUST NOT record again or emit abandoned
data. Logical termination does not prove native work stopped; preserve worker
bounds and cleanup. Downstream full/closed channels cannot change collection
success, nor does success authorize a
[checkpoint](../source-receiver-shared-contract.md). A new query, including
replay, is a new attempt.

##### Collection instrumentation

Register `ReceiverPullMetrics::register(&pipeline)` as the node's `boundary`
helper; it owns count/duration policy checks and duration-tier selection:

```rust
// Node-specific: accept bounded work before starting the attempt.
let output = self.metrics.boundary.processing()
    .run(async |attempt| {
        // Node-specific: collect, validate, and encode while servicing controls.
        self.collect_with_controls(attempt.cancellation_handle()).await
    })
    .await?; // Ok records success; Err or a dropped future records failure.

// Node-specific: handoff cannot change the collection outcome.
effect_handler.send_message(output).await?;
```

When controls can terminate collection, retain `attempt.cancellation_handle()`
in the node's control handler and end accounting before cleanup:

```rust
cancellation.cancel(); // This attempt only; late completion cannot recount.
self.cancel_and_join_source_work().await?; // Discard abandoned output; retain capacity until joined.
```

The handle ends metric accounting; it is not a cancellation token and does not
expose `is_cancelled()`. Use receiver-owned cancellation state to skip expensive
validation/encoding and suppress abandoned output. Metric accounting state is
absent when instrumentation is disabled, so it must not drive receiver behavior.

For externally driven work, retain the guard from `processing()` and call `success()`
before handoff instead of using `run()`.

Before final snapshots, stop admission and finish, cancel, or drop **all**
outstanding attempts, including owning `run()` futures (not just pinned
references). Return expressions run before locals drop; an unfinished guard
would record failure too late to export.

```rust
attempt.cancellation_handle().cancel(); // Before cleanup.
self.cancel_and_join_source_work().await?;
drop(attempt);
let snapshots = self.metrics.boundary.terminal_snapshots();
Ok(TerminalState::new(deadline, snapshots))
```

### Exporter implementation

Every exporter implementation should follow this shape:

```rust
let signal = data.signal_type();

let completed = self
    .metrics
    .boundary
    .attempt(signal)
    .run(async |attempt| {
        // Node-specific: encode and submit one attempt.
        attempt.set_item_count_with(|| data.num_items() as u64);
        let encoded = self
            .encode(data.payload_ref())
            .map_err(|error| attempt.error(ErrorType::Encoding, error))?;
        attempt.set_payload_size_with(|| encoded.len());
        self.submit(encoded)
            .await
            // The outcome follows the shared error type.
            .map_err(|error| attempt.error(error.error_type(), error))
    })
    .await;

// Shared instrumentation: records one terminal attempt and returns its result.
let result = self.metrics.boundary.record(completed);

// Node-specific: record diagnostics and apply Ack/Nack policy.
match result {
    Ok(_) => effect_handler.notify_ack(AckMsg::new(data)).await?,
    Err(error_type) => {
        self.metrics.record_error(signal, error_type);
        effect_handler
            .notify_nack(NackMsg::new("export attempt failed", data))
            .await?;
    }
}
```

Record payload size when encoded bytes are available. Classify errors with
`attempt.error(error_type, error)` so the outcome follows the shared
[error type](#error-types). `attempt.failed` and `attempt.refused` remain for
nodes that have not mapped their errors yet and record no `error.type`.

`exporter.attempted.messages` counts node-local delivery attempts,
including attempts that fail before a backend call. Each physical retry starts
a new attempt when physical submission is the node's documented attempt
boundary. Use `node.input.messages` to count PData messages entering the
exporter; do not use the attempt metric as a duplicate input-message count.

> [!IMPORTANT]
> `exporter.attempted` outcomes describe one node-local attempt. Success means
> that attempt reached its documented completion boundary; it does not imply
> that sibling attempts succeeded or that the contributing PData was ACKed.
> Use `node.input` for the PData lifecycle.

Additional exporter rules:

- Logical batches own PData ACK/NACK mapping; attempts own submissions and
  retries. Fan-out siblings have independent measurements and outcomes.
- For asynchronous buffering, document whether completion means acceptance
  into a node-owned writer or completion of a physical sink operation. If the
  writer acceptance is the attempt boundary, later background flush, retry,
  synchronization, file closure, or object-store operations are node-specific
  and do not create shared attempts. If physical sink completion is the attempt
  boundary, record each submission and retry while retaining the ownership
  needed to complete the contributing PData. Omit payload size when encoded
  bytes cannot be attributed naturally to the attempt.
- Record one failed or refused attempt when preparation fails before a
  submission exists. Record a successful no-op when the node accepts and
  completes the work without a submission.
- Give every retry recorded as a shared attempt a fresh timing origin. Reusing
  the original timing origin incorrectly includes earlier attempts and backoff.

## Performance considerations

Metric sets are optimized for low overhead:

- The same attribute set is shared across all metrics in a metric set.
- A metric set instance registers its attributes once during setup, and the
  collection phase reports only scalar values.
- On the hot path, we increment or set values in pre-allocated non-atomic slots,
  avoiding dynamic lookups and allocations.
- Metric sets are per-core to avoid cross-core contention, and the cold path
  (flush, aggregate, encode) is NUMA-aware and batch-oriented.
- Reset-on-flush and sparse enumeration minimize work by touching only non-zero
  fields and dirty counters.

More details about the telemetry SDK implementation are in
[crates/telemetry](../../crates/telemetry/README.md).

## Metric stability and compatibility

Metrics and metric sets MUST follow the stability model in
[stability-compatibility-guide.md](stability-compatibility-guide.md).

### Checklist for new metrics

- The metric name follows the semantic conventions guide.
- The instrument type matches the intended meaning.
- Units are specified and valid.
- Attributes are stable and cardinality is bounded.
- The metric can be interpreted using the entity model attributes.
- Failure-oriented metrics SHOULD include a low-cardinality error classifier
  when applicable (`error.type`).
