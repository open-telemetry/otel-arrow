# Log Parser Processor

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `processor:log_parser` (`urn:otel:processor:log_parser`)
- Feature gate: Default
- Stability: Experimental

## Overview

The log parser interprets already-framed string log bodies using regex,
JSON Pointers, or headerless CSV. Mappings update body, event time, severity,
and optional log attributes atomically per record. Malformed records retain
their original logical contents and order; valid neighbors are still parsed.
Byte/map bodies and non-log signals pass through unchanged.

This processor does not discover files, assemble multiline records, infer CSV
headers, retry delivery, or advance checkpoints. Framing belongs upstream.
Connect the default output to a transform processor for OPL filtering,
enrichment, or routing. Parsing inside OPL/query-engine is future work; no
scoped or scalar parsing syntax is committed by this component.

## Configuration

Put parser fields directly under `config`, without a `parse_logs` wrapper.
The examples below are complete node bodies; add graph connections to
the default output. Unknown fields, query settings, and routing request-capacity
settings are rejected at construction. Patterns and selectors are validated and
compiled before records arrive.

`skip_sanitize_result` is an optional boolean, defaulting to `false`. Keep the
default when parsing removes sensitive data: unused Arrow buffer values are
sanitized after parsing. Setting it to `true` permits unused values to remain.
Channel capacity and pipeline resource policies provide runtime backpressure;
single-batch forwarding allocates no completion slots, while oversized
(> 65,536-row) batches that must assign u16 log IDs for attribute extraction
are split into ordered chunks with bounded internal Ack/Nack completion
tracking.

## Examples

### Regex

```yaml
type: processor:log_parser
config:
  format: regex
  pattern: '(?s)^START: (?P<ts>\S+) (?P<sev>\S+) (?P<message>.*)$'
  timestamp: {source: ts, format: rfc3339, on_missing: observed}
  severity: {source: sev, mapping: {ERROR: 17, INFO: 9}}
  on_error: preserve
  limits:
    max_input_bytes: 1048576
    max_scratch_bytes: 8388608
    max_pattern_bytes: 4096
    max_compiled_regex_bytes: 1048576
    max_json_depth: 32
    max_entries: 4096
```

Regex matches the entire record. Use explicit dot-all `(?s)` for multiline text.
Optional unmatched captures are missing values. Omitting `body` retains markers
and internal newlines. Each receiver fragment is parsed independently; parsing
does not reassemble fragments or remove provenance attributes.

#### Extracting Regex Captures to Log Attributes (glog example)

Use the optional `attributes` section to map named captures to specific OTAP log
attribute keys (`mapping`) or emit all non-consumed named captures (`unpack_all: true`).
Because regex captures are always strings, OpenTelemetry semantic-convention
attributes that require integer values (such as `code.line.number` and
`process.pid`) should be cast downstream in a `processor:transform` stage:

```yaml
nodes:
  parse:
    type: processor:log_parser
    config:
      format: regex
      pattern: '(?s)(?P<sev>[IWEF])(?P<glog_ts>\d{4} \d{2}:\d{2}:\d{2}\.\d+)\s+(?P<pid>\d+)\s+(?P<source_file>[^:\s]+):(?P<source_line>\d+)\]\s+(?P<message>.*)'
      body: {source: message}
      severity: {source: sev, mapping: {I: 9, W: 13, E: 17, F: 21}}
      attributes:
        mapping:
          source_file: code.file.path
          source_line: code.line.number
          pid: process.pid
      on_error: preserve
      limits:
        max_input_bytes: 1048576
        max_scratch_bytes: 8388608
        max_pattern_bytes: 4096
        max_compiled_regex_bytes: 1048576
        max_json_depth: 32
        max_entries: 4096
  cast_ints:
    type: processor:transform
    config:
      opl_query: |
        logs
        | if (attributes["code.line.number"] != null) {
            set attributes["code.line.number"] = attributes["code.line.number"] as Integer
          }
        | if (attributes["process.pid"] != null) {
            set attributes["process.pid"] = attributes["process.pid"] as Integer
          }
```

Regex-extracted attributes are always strings, and unmatched optional captures
are omitted. Guarding the downstream `as Integer` casts with `!= null` keeps
preserved malformed records unchanged without inserting empty attributes. With
`unpack_all: true`, `exclude` accepts named capture names to omit,
`skip_consumed` (default `true`) omits captures used by `body`, `timestamp`, or
`severity`, and `mapping` source and target names take precedence over
`unpack_all`. `exclude` and explicit `skip_consumed` require `unpack_all: true`.
Existing log attributes (such as `log.file.path`) are preserved on key
collisions under `unpack_all`, while explicit `mapping` entries overwrite
existing attributes.

### JSON

```yaml
type: processor:log_parser
config:
  format: json
  body: {source: /raw-data}
  timestamp: {source: /ts, format: rfc3339, on_missing: observed}
  severity: {source: /sev, mapping: {ERROR: 17, INFO: 9}}
  on_error: preserve
  limits:
    max_input_bytes: 1048576
    max_scratch_bytes: 8388608
    max_pattern_bytes: 4096
    max_compiled_regex_bytes: 1048576
    max_json_depth: 32
    max_entries: 4096
```

JSON requires one complete object with no duplicate keys or trailing data.
Sources are RFC 6901 JSON Pointers: `/a~1b` selects `a/b`, and `/nested/0/value`
selects an array element's field. Present mapped values for `body`, `timestamp`,
and `severity` must be strings, not numbers or objects. JSON null is missing for
timestamp mapping.

#### Unpacking JSON Fields to Log Attributes

For structured JSON logs, configure `attributes` with `unpack_all: true` and/or
RFC 6901 pointer `mapping` entries:

```yaml
type: processor:log_parser
config:
  format: json
  body: {source: /message}
  timestamp: {source: /ts, format: rfc3339, on_missing: observed}
  severity: {source: /sev, mapping: {ERROR: 17, INFO: 9}}
  attributes:
    unpack_all: true
    exclude: [/secret]
    skip_consumed: true
    mapping:
      /http/method: http.request.method
  on_error: preserve
  limits:
    max_input_bytes: 1048576
    max_scratch_bytes: 8388608
    max_pattern_bytes: 4096
    max_compiled_regex_bytes: 1048576
    max_json_depth: 32
    max_entries: 4096
```

JSON unpacking preserves scalar types (`string`, `int64`, `float64`, `bool`),
falls back to `string` for unsigned integers larger than `i64::MAX`, preserves
nested objects and arrays as native OTAP `Map` and `Slice` values (so
downstream queries retain structured access), and omits top-level JSON `null`
values and empty top-level keys. With `unpack_all: true`, `exclude` accepts
top-level RFC 6901 JSON Pointers (such as `[/secret]`), `skip_consumed`
(default `true`) omits top-level keys selected by `body`, `timestamp`, or
`severity`, and `mapping` top-level sources and target keys take precedence
over `unpack_all`. `exclude` and explicit `skip_consumed` require
`unpack_all: true`. Existing log attributes on each record (such as
`log.file.path`) are preserved on key collisions under `unpack_all`, while
explicit `mapping` entries overwrite existing attributes. All JSON entries
remain bounded by `limits.max_entries` and `limits.max_json_depth`.

### CSV

```yaml
type: processor:log_parser
config:
  format: csv
  columns: [ts, sev, raw-data]
  delimiter: ','
  header: none
  body: {source: raw-data}
  timestamp: {source: ts, format: rfc3339, on_missing: observed}
  severity: {source: sev, mapping: {ERROR: 17, INFO: 9}}
  on_error: preserve
  limits:
    max_input_bytes: 1048576
    max_scratch_bytes: 8388608
    max_pattern_bytes: 4096
    max_compiled_regex_bytes: 1048576
    max_json_depth: 32
    max_entries: 4096
```

CSV requires exactly the configured number of fields, a one-byte ASCII delimiter,
double-quote quoting, doubled-quote escaping, and no embedded CR/LF. Values are not
trimmed. Empty fields are present empty strings. `header: none` is required;
a header-looking row is ordinary data and no header state survives between rows.

### Mapping And Errors

- A body mapping requires a present string; an empty string is allowed.
- Timestamp strings must be RFC 3339 with an explicit offset and at most nine
  fractional digits. Pre-epoch, overflow, leap-second, empty and malformed values
  are errors, not missing values. Successful parsing replaces event time.
- A missing timestamp preserves existing nonzero event time. Otherwise
  `on_missing: observed` uses nonzero observed time or reports an error;
  `on_missing: preserve` leaves event time untouched. Observed time never changes.
- Severity matching is exact and case-sensitive. Mapped numbers must be in
  `1..=24`; text and number are updated together. Unknown/missing severity is an error.
- `on_error: preserve` is the only policy. Any configured mapping failure leaves
  the entire record unchanged, while valid neighbors transform. No diagnostic
  attributes are added. Error priority is input/type limit, extraction, body,
  timestamp, severity. A fallback is counted only after its batch updates commit.
- Internal update failures abort the operation without a partial output.
  Local parsing success never generates an early upstream Ack. Downstream
  completion uses the original inbound context. Failed sends return an error
  without a successful Ack. An empty logs result completes locally with an Ack
  instead of emitting empty data.

All six positive limits are required, including limits unused by the selected
format. An optional `max_batch_attribute_bytes` limit (default `67108864`, 64 MiB)
bounds batch-level staged attribute memory (interned attribute keys/values plus
distinct staged attribute list capacities); records whose staged attributes would
exceed it are preserved unchanged under `on_error: preserve` and counted as limit
errors, while records that fit within the remaining budget still transform.
`max_entries` counts JSON members and array elements or CSV fields;
the JSON root container has depth one. JSON configuration caps `max_json_depth`
at 64 to bound the recursive parser stack; deeper limits fail configuration.
Input and conservative scratch reservations
are checked before extraction allocations. Exceeding a runtime limit preserves the
record. Regex compilation limits reject configuration. Scratch reservations include
library temporary storage but exclude staged batch output and allocator overhead;
they are not an RSS guarantee. Compilation/storage and normal batch output remain
subject to processor resource limits.

JSON duplicate-key checks index decoded names within each object without copying
key strings. Small key sets remain inline; larger sets use a hash table that
grows with parsed keys, so long values do not allocate unused key buckets.
Hash-table entries cache their hashes, so resizing does not rehash decoded keys.
The conservative scratch reservation includes cached hashes, the maximum index
size and both tables during resizing.
Tightly sized `max_scratch_bytes` limits may need increasing to accommodate this
reservation; lazy allocation does not bypass the configured limit.

CSV readers and output/offset buffers, and regex cache/capture storage, are
reused within one processor. CSV state resets for each framed record; retained
CSV capacity is included in the scratch reservation before further growth.
Regex workspace stays tied to its compiled pattern and its conservative bound.
Workspace is initialized lazily after the per-record limit checks.

Staged successful updates share equal body, severity, and extracted attribute
strings (keys and string values) and serialized nested values within the batch,
retaining one shared copy per distinct value plus per-row references. Parsing still runs per record;
timestamp fallback, errors and counters remain row-specific. Rebuilt body and
severity-text columns preserve dictionary sharing instead of expanding unchanged
strings per row. Output string and `LogAttrs` byte columns are checked against
Arrow's signed 32-bit offset limit before values are appended or allocated. Dictionary updates
retain the input key width, promoting 8-bit keys to 16-bit keys when needed;
more than 65,536 distinct output values are rejected rather than expanded into
plain strings. These representation failures abort the batch as internal update
errors, without partial output. They are not a configurable batch memory quota.

Staging, column rebuilding and default dictionary sanitization cooperate with
other local tasks after 128 items or 256 KiB of accounted work. No partial output
is sent, and record counters are published only after these phases finish.
Sanitization errors abort the operation before output is sent or record counters
are published.
Cancellation while those phases are pending emits no partial result or early Ack.
This is a work quantum, not a wall-clock deadline: one record or dictionary value,
payload conversion, transport-ID decoding, Arrow constructors and allocator calls
remain indivisible. The processor's own control messages still wait for its
current operation; yielding lets other ready tasks on the core make progress.

### Qualification

Run the isolated allocation and throughput harness from the Rust workspace:

```sh
cargo bench -p otel-arrow-dfe-core-nodes --features bench --bench parse_logs --profile dev
```

It compiles configurations outside measurement, checks requested-heap peaks with
`dhat`, then times 10,000 record parses with profiling disabled. Each format uses
either all-valid records or 25% malformed records. It also probes escaped JSON
strings and increasing regex capture counts. This is record-local extraction and
mapping. A separate native-batch measurement includes transport-ID decoding,
record parsing, candidate staging, native OTAP updates and sanitization. Neither
measurement includes engine scheduling, output-channel delivery or receiver work.

A separate current-thread scheduling probe processes 32 and 128 records, each
at its configured input limit (about 64 KiB), plus a high-cardinality JSON
attribute extraction case that crosses the 16-bit dictionary limit into native
UTF-8 storage alongside repeated large values. It asserts another ready task makes
progress and reports the longest processing poll and total batch time for each
workload. It includes transport-ID decoding, parser updates and sanitization, but
not receiver or output-channel work. These measurements do not establish a
hard latency bound. Processor tests separately cover atomic output and cancellation.

A JSON-width probe covers 8, 64, 512 and 4096 distinct fields, verifies requested
allocation at the exact scratch reservation and allocation-free rejection one
byte below it, and reports time per field. Run only this probe by appending
`-- --json-width-only` to the benchmark command. These debug-profile figures
describe scaling, not production capacity or a wall-clock scheduling guarantee.

Historical Windows debug-profile measurements before workspace reuse and
cooperative updates (not current performance or production capacity estimates):

| Format | Input Bytes | Malformed | Peak Requested Bytes | Reserved Bytes | Records/s |
| --- | ---: | ---: | ---: | ---: | ---: |
| JSON | 60 | 0% | 3000 | 3740 | 168565 |
| JSON | 60 | 25% | 3000 | 3740 | 211703 |
| Regex | 34 | 0% | 8044 | 14596 | 30470 |
| Regex | 34 | 25% | 8044 | 14596 | 33596 |
| CSV | 34 | 0% | 78 | 134 | 7239 |
| CSV | 34 | 25% | 78 | 134 | 7376 |

The native-batch measurement uses prebuilt batches of 128 and 1024 records.
The 25% error distribution puts malformed text at every fourth record, with two
interleaved file-path attributes. Full logical output and error counts are checked
before timing. Fixture creation and OTLP conversion are excluded; input batch
cloning and output destruction are included. Each workload runs 100 timed batches
with profiling disabled, after a separate `dhat` peak-allocation measurement.

Historical Windows debug-profile native-batch results from that qualification run:

| Format | Records/Batch | Malformed | Batch Peak Requested Bytes | Records/s |
| --- | ---: | ---: | ---: | ---: |
| JSON | 128 | 0% | 21197 | 127210 |
| JSON | 128 | 25% | 21053 | 137967 |
| JSON | 1024 | 0% | 143277 | 112137 |
| JSON | 1024 | 25% | 136477 | 156423 |
| Regex | 128 | 0% | 21197 | 27432 |
| Regex | 128 | 25% | 21053 | 31044 |
| Regex | 1024 | 0% | 143277 | 27784 |
| Regex | 1024 | 25% | 136477 | 32942 |
| CSV | 128 | 0% | 21197 | 7276 |
| CSV | 128 | 25% | 21053 | 7102 |
| CSV | 1024 | 0% | 143277 | 7349 |
| CSV | 1024 | 25% | 136477 | 7259 |

Batch peaks include candidate staging, rebuilt columns and sanitization, but not
the prebuilt input. They are not per-record scratch measurements and are not
compared to `max_scratch_bytes`. That run's record-local requested peaks were 3000 bytes
for JSON, 8044 for regex and 78 for CSV in these workloads, below their respective
reservations of 3740, 14596 and 134 bytes. These results are not production capacity
estimates or a bound on process RSS.

With retained workspace, the first measurement includes lazy initialization and
later measurements reuse it. Requested peaks from a fresh `dhat` measurement do
not include workspace allocated before that measurement. Compare cold and warm
results separately, and do not treat lower warm peaks as total retained memory.

Receiver START boundaries, idle flush, limits, restart/replay and recovery require
separate filelog integration qualification. These processor tests do not establish
receiver checkpoint safety.

### Compose With Transform

For a pipeline receiving `{"message":"keep"}` in the log body, the parsing node
below extracts `keep`; the downstream query then filters that extracted value.
Malformed JSON remains available to the downstream query unchanged. These node
definitions are a pipeline fragment: connect an upstream receiver to `parse`,
connect `parse` to `filter`, and connect `filter` to an exporter.

```yaml
nodes:
  parse:
    type: processor:log_parser
    config:
      format: json
      body: {source: /message}
      on_error: preserve
      limits:
        max_input_bytes: 1048576
        max_scratch_bytes: 8388608
        max_pattern_bytes: 4096
        max_compiled_regex_bytes: 1048576
        max_json_depth: 32
        max_entries: 4096
  filter:
    type: processor:transform
    config:
      opl_query: 'logs | where body != "drop"'
```

## Telemetry

The primary metric set is `processor.log_parser`. Common engine telemetry also
provides traffic, channel send failures, and downstream completion outcomes.

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `processor.log_parser.operations` | `{operation}` | `signal`, `outcome` | Local parsing operations, counted after dispatch or local empty-result completion. |
| `processor.log_parser.failures` | `{operation}` | `signal`, `error.type` | Local failures grouped by bounded reason. |
| `processor.log_parser.records` | `{record}` | `format`, `reason` | Preserved malformed records or committed observed-time fallbacks. |

`signal` is `logs`; non-log pass-through does not record a parsing operation.
`outcome` is `success` or `failure`. Success means the immediate output send or
local completion notification succeeded, not that a downstream exporter Acked.
`error.type` is `payload_conversion`, `id_decode`, `output_send`, `internal`, or
`sanitization`.

`format` is `regex`, `json`, or `csv`. Record `reason` is `limit`, `extraction`,
`body`, `timestamp`, `severity`, `unsupported_body`, or `observed_fallback`.
Fallbacks count only after batch updates commit; an internal staging failure
emits neither fallback nor malformed-record counts. Input text, file paths,
customer keys, and error strings are never metric labels. No node-specific
events are emitted.

## Related Docs

- [Transform processor](../transform_processor/README.md)
- [Runtime configuration](../../../../../docs/configuration.md)
