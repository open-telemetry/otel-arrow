# Changelog

All notable changes to the Rust components of this project (under
`rust/otap-dataflow/`) are documented in this file.

Entries are generated from per-PR YAML fragments in
`rust/otap-dataflow/.chloggen/` using
[chloggen](https://github.com/open-telemetry/opentelemetry-go-build-tools/tree/main/chloggen).

This project is pre-1.0; minor-version releases may include breaking
changes. See [`RELEASING.md`](../../RELEASING.md) for the versioning policy.

<!-- next version -->

## v0.71.1

### :toolbox: Bug fixes :toolbox:

- `engine`: Preserve the requested Shutdown deadline in InboxCore when upstream closes after queued pdata drains. ([#4998](https://github.com/open-telemetry/otel-arrow/issues/4998))
  Prevents the eager !accept_pdata closed-channel probe from replacing a latched or queued Shutdown deadline with a 1s fallback.
- `otap`: Reload TLS server certificates after subsecond file changes, and read each certificate/key pair from one Kubernetes volume version. ([#4165](https://github.com/open-telemetry/otel-arrow/issues/4165))
  Previously, a rotation within the same second as the last accepted change was missed, and a Secret update during startup could pair a certificate with the wrong key.
- `otap`: Keep the active TLS server identity when a reload pairs a certificate with a private key that does not match. ([#4165](https://github.com/open-telemetry/otel-arrow/issues/4165))
  A mismatched pair at startup is still accepted, with a warning. Matching legacy X.509 v1/v2 server certificates keep working.
- `query-engine`: transport_header_string_value and other metadata functions can now be assigned to resource.attributes and scope.attributes ([#5185](https://github.com/open-telemetry/otel-arrow/issues/5185))
  BatchEval functions (e.g. transport_header_string_value,
  has_transport_header, is_transport_header_string) now produce a
  StaticScalar at plan time, matching their eval-time behavior. This
  allows them to be assigned to resource or scope attributes without
  triggering a cardinality validation error.

<!-- previous-version -->

## v0.71.0

### :stop_sign: Breaking changes :stop_sign:

- `observability`: Migrate background auth extensions to dimensional outcome attributes ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Use `extension.auth` (`acquisitions`, `duration` in `s`) by
  `extension.type` and `outcome`, and drop `publishes` (use `outcome="success"`).
  `/api/v1/telemetry/metrics/aggregate` sums all outcomes; query
  `/api/v1/telemetry/metrics?format=prometheus` for `outcome="failure"`.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#5091](https://github.com/open-telemetry/otel-arrow/issues/5091), [#5188](https://github.com/open-telemetry/otel-arrow/issues/5188), [#5189](https://github.com/open-telemetry/otel-arrow/issues/5189), [#5195](https://github.com/open-telemetry/otel-arrow/issues/5195))
- `engine`: Add shared discovery and fixed-fleet work assignment support for pipeline nodes. ([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))
  A failed discovery task or an overdue target release stops only the affected pipeline. Changing its configuration or core allocation requires stop/delete and create.
- `pdata`: Support decoding 16-bit CBOR floats and in-range bignum tags 2 and 3, and enforce RFC 8949 framing and depth validation in OTAP views. ([#5047](https://github.com/open-telemetry/otel-arrow/issues/5047))
- `pdata`: Reuse OTLP encoding scratch buffers up to 2 MiB and tightly size high-slack async export payloads. ([#5023](https://github.com/open-telemetry/otel-arrow/issues/5023))
  Async OTLP exporters now reuse a shared up-to-2 MiB per-encoder scratch buffer and avoid pinning oversized unused capacity on in-flight exports within that cap when slack exceeds 12.5%, cutting per-batch allocations and memory usage.
- `pipeline`: Enable nonzero framing.force_flush_period with EOF-gated idle partial flush in the experimental filelog receiver. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844), [#4896](https://github.com/open-telemetry/otel-arrow/issues/4896))
  Buffered multiline records and unterminated physical lines now flush after framing.force_flush_period of inactivity at EOF; arriving bytes cancel the timer before expiry.
- `pipeline`: Filelog can start reading newly discovered files sooner by registering independent files together without changing checkpoint durability. ([#5051](https://github.com/open-telemetry/otel-arrow/issues/5051))
- `pipeline`: Add bounded multi-in-flight batch pipelining (`batch.max_in_flight`) to `filelog_receiver` ([#5025](https://github.com/open-telemetry/otel-arrow/issues/5025))
  Allows up to `batch.max_in_flight` (1..=64, default 1) concurrent in-flight
  batches with strict ordered checkpointing and immediate Arrow payload release
  upon Ack.

- `pipeline`: The PostgreSQL receiver supports a configurable query timeout from 1s to 5m, with a 30s default. ([#5074](https://github.com/open-telemetry/otel-arrow/issues/5074))
  Set query.timeout in whole seconds to tune the deadline for each validation, reconnect, or page fetch. Changing it does not invalidate existing checkpoints.
- `pipeline`: Reduce per-record memory allocations during log parsing. ([#5024](https://github.com/open-telemetry/otel-arrow/issues/5024))
  Avoid per-record string copies when staging parsed log fields and reuse parsed results across repeated dictionary-encoded log records.
- `pipeline`: Add Unix domain stream socket (`unix_stream`) transport support to `exporter:syslog_cef`. ([#5035](https://github.com/open-telemetry/otel-arrow/issues/5035))
  Supports `protocol.unix_stream.path` with `newline` (default) or `octet_counting` framing on Unix targets, reusing existing timeout, validation, telemetry, and reconnect semantics.

- `pipeline`: The traffic generator can replay OTLP JSON files recorded by the OpenTelemetry Collector file exporter. ([#5175](https://github.com/open-telemetry/otel-arrow/issues/5175))
  Set `data_source.file_replay` with globs for logs, metrics, and traces. Recorded requests keep their original size and are sent with current timestamps.
- `pipeline`: The transform processor now accepts OTTL metric_statements to transform metrics, alongside the existing log_statements and trace_statements. ([#2736](https://github.com/open-telemetry/otel-arrow/issues/2736))
  Each statement list is scoped to its signal. Only set(...) is supported today.
- `pipeline`: Reduce repeated filelog checkpoint frontier hashing within batches. ([#5050](https://github.com/open-telemetry/otel-arrow/issues/5050))

### :toolbox: Bug fixes :toolbox:

- `engine`: The mimalloc feature now installs mimalloc on Linux and macOS too, and the reported memory allocator matches the one in use, including dhat. ([#5112](https://github.com/open-telemetry/otel-arrow/issues/5112))
- `engine`: Bound shutdown waits for shared discovery tasks and preserve ownership when cleanup times out. ([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))
  Unresponsive coordinator tasks keep their identity and host capacity reserved until termination. Cleanup failures remain observable and may require a process restart.
- `engine`: Retry shutdown for affected pipeline instances when shared discovery fails while their control queues are full. ([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))
  If the queue stays full until the shutdown deadline, the controller reports the failure and the instance can still be stopped explicitly.
- `engine`: Coordinated pipelines drain queued downstream work and can be deleted and recreated after discovery fails and cleanup succeeds. ([#4664](https://github.com/open-telemetry/otel-arrow/issues/4664))
  System observability participates in phased shutdown. Changes to selected context definitions require recreating a coordinated pipeline.
- `engine`: Correct pipeline startup and restart accounting so pending launches cannot be mistaken for stopped pipelines or inherit a previous runtime's exit. ([#4490](https://github.com/open-telemetry/otel-arrow/issues/4490))
  Shutdown waits for recovery and retries full producer queues within the original deadline. Fatal startup errors no longer hang shutdown or get masked. Rollback restores readiness. Delete waits for recovery or conflicts during launch or failed exit. Startup rejects placements with no visible CPUs.
- `observability`: Preserve instruments from shared metric scopes in `/api/v1/telemetry/metrics/aggregate`. ([#3631](https://github.com/open-telemetry/otel-arrow/issues/3631))
- `pdata`: Fix a panic when inserting resource or scope attributes into a batch that has resources or scopes with no records. ([#5147](https://github.com/open-telemetry/otel-arrow/issues/5147))
- `pipeline`: Filelog now reports and retries a file held by another local receiver instead of stopping collection from unrelated files. ([#5051](https://github.com/open-telemetry/otel-arrow/issues/5051))
- `pipeline`: Fix the filter processor dropping every log record or span in a large batch when an exclude rule on attributes matched only a few of them. ([#5180](https://github.com/open-telemetry/otel-arrow/issues/5180))
  Records that did not match the rule were dropped along with the matching ones, so the result depended on batch size: small batches were filtered correctly while large batches lost all of their records.

- `pipeline`: Fix attributes processor metric signal domain to transform exponential histogram data points and stop modifying metric metadata or exemplar filtered attributes. ([#4689](https://github.com/open-telemetry/otel-arrow/issues/4689))
  Migration: This restores Go Collector parity, but existing Rust pipelines may rely on delete or hash to scrub metric metadata, or to scrub exemplar attributes on gauges, sums, and explicit histograms. Those users should redact the affected fields upstream before upgrading.

- `pipeline`: SQL receivers resume bounded catch-up after a brief output queue stall without waiting the full polling interval. ([#4161](https://github.com/open-telemetry/otel-arrow/issues/4161))
  Recovery waits for send, ACK, and checkpoint success, then cools down for at most one second while preserving cycle budgets. Hard memory pressure and exhausted budgets still require the full interval.
- `pipeline`: When the experimental Linux filelog receiver stops during startup, discovery exits without waiting for checkpoint recovery. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
- `pipeline`: Experimental Linux Filelog drains complete records already buffered for readers whose descriptors have been evicted, without reopening paths or reading beyond the shutdown frontier. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
- `query-engine`: Fix scalar-scalar comparisons in the compare UDF returning a 1-element array instead of a scalar value. ([#5001](https://github.com/open-telemetry/otel-arrow/issues/5001))
  A query such as `logs | where contains(now() as String, "t") == contains(replace(now() as String, "x", "y"), "z") or event_name == "foo"` now works correctly when processing multiple rows, instead of failing with a length mismatch error.

<!-- previous-version -->

## v0.70.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Filelog charges more per tracked file and less per pending candidate. Defaults still fit, but some tracked-heavy configurations now exceed the unchanged 1 GiB identity/discovery budget at startup. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
  Migration: Setting limits.max_tracked_files to 11077 with other limits at defaults previously fit and now exceeds the budget. Reduce tracked, pending, or open-file limits until the reported estimate fits.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#5069](https://github.com/open-telemetry/otel-arrow/issues/5069))
- `dependencies`: Windows df_engine builds using mimalloc now run without allocator debug checks ([#5076](https://github.com/open-telemetry/otel-arrow/issues/5076))
- `pipeline`: Enable the bounded 512-byte ASCII whole-line fast path in the filelog receiver's multiline framer during scheduling. ([#5055](https://github.com/open-telemetry/otel-arrow/issues/5055))
  Multiline UTF-8 scheduling now consumes complete ASCII lines up to 512 bytes (including LF) in a single memchr step instead of decoding one byte per scheduler step, falling back to scalar decoding for non-ASCII, longer, partial, or non-UTF-8 input.
- `pipeline`: Improve experimental Linux Filelog receiver throughput for long ASCII and valid UTF-8 lines while preserving bounded scheduling and source-byte fidelity. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
- `pipeline`: Switch log_parser_processor from raw PikeVM to bounded regex_automata::meta::Regex for faster regex log parsing. ([#5054](https://github.com/open-telemetry/otel-arrow/issues/5054))
  Uses one-pass DFA and dense/lazy DFA accelerators within max_compiled_regex_bytes and max_scratch_bytes limits, falling back to PikeVM when needed.
- `pipeline`: Experimental WASM processors can discover connected ports and return multiple outputs with bounded in-flight delivery tracking and downstream backpressure. ([#2973](https://github.com/open-telemetry/otel-arrow/issues/2973))
  Rebuild experimental plugins with the updated SDK. Configure max_outputs_per_call
  (default 64) and max_inflight_inputs (default 128). Mixed success and failure
  returns a permanent Nack. Enabled flow metrics count net item drops.

- `pipeline`: Experimental Linux Filelog supports multiple files, ongoing discovery, fair reading turns, and restart from each file's acknowledged source-byte offset. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
  Supports absolute includes/globs on one core and one direct destination, with one in-flight batch. Admission-time quarantine and profile mismatches isolate files. Drain finishes processable buffered records. Rotation and automatic history retention remain unsupported.
- `pipeline`: Generate more varied syslog and CEF traffic with richer header and extension examples and short-to-long generic messages. ([#5034](https://github.com/open-telemetry/otel-arrow/issues/5034))
  The registry keeps its three-event rotation. Long audit messages are limited to plain RFC 5424; RFC 3164 examples, including wrapped CEF, fit within 1,024 bytes. Encoder benchmark workloads also change.
- `pipeline`: The transform processor now accepts OTTL trace_statements to transform spans, alongside the existing log_statements. ([#2736](https://github.com/open-telemetry/otel-arrow/issues/2736))
  Each statement list is scoped to its signal. Only set(...) is supported today; metrics are not yet supported.

### :toolbox: Bug fixes :toolbox:

- `pdata`: Check dictionary value validity in borrowed byte, string, and validity accessors so null dictionary entries are treated as null. ([#5046](https://github.com/open-telemetry/otel-arrow/issues/5046))
- `pipeline`: Native Oracle event times before 1582 fall back to observation time; database receivers share event-time configuration errors. ([#4897](https://github.com/open-telemetry/otel-arrow/issues/4897))
  The original date remains in the log body. Watermark validation is unchanged; historical leap days rejected as cursors still require a separate supported cursor column.
- `pipeline`: The Parquet exporter no longer drops metric `is_monotonic`, span and span link `flags`, and exponential histogram `zero_threshold`, and writes exemplar `double_value` as a double. ([#2361](https://github.com/open-telemetry/otel-arrow/issues/2361))
  Optional columns that a batch omits, such as log `flags` and `schema_url`, metric `description` and `unit`, number data point `id`, and exemplar values, are now written as NULL instead of 0 or an empty string.
- `pipeline`: Count matching SQL receiver NACKs received before drain during a blocked shared-output send. ([#4965](https://github.com/open-telemetry/otel-arrow/issues/4965))
  Retryable and permanent rejections record failure and refused outcomes exactly once. Drain leaves checkpoints unchanged and schedules no replay; feedback received after drain remains ignored.
- `pipeline`: Keep shared-output queue depth and successful-send metrics accurate when SQL receiver delivery is acknowledged immediately before drain. ([#4965](https://github.com/open-telemetry/otel-arrow/issues/4965))
  Ready send errors are no longer treated as successful delivery. Unresolved sends remain bounded by the existing drain cutoff.
- `pipeline`: SQL receivers begin bounded cleanup on drain without waiting for a pending page's ACK or NACK. ([#3849](https://github.com/open-telemetry/otel-arrow/issues/3849))
  ACKs observed before drain can checkpoint within the existing deadline, including during blocked shared-output sends. Unacknowledged progress may replay after restart, subject to source retention. This does not add engine support for late completions after drain.
- `pipeline`: SQL scraper retries replay retained encoded data without querying again, preserving the original page and using capped exponential backoff. ([#4161](https://github.com/open-telemetry/otel-arrow/issues/4161))
  Retryable NACKs retain at most max_batch_bytes per source, reported as retained.bytes in scope receiver.database. Hard pressure pauses new queries, not retained-page retries. Matching ACKs release payload bytes before checkpoint I/O; new queries still wait for checkpoint success.
- `query-engine`: Fix case-insensitive equals (=~) failing with an error when both sides of the comparison are fields rather than literals. ([#4963](https://github.com/open-telemetry/otel-arrow/issues/4963))
  A query such as `logs | where event_name =~ severity_text` now evaluates correctly instead of returning an "Unsupported operation for compare" error. Case-insensitive equals also folds non-ASCII letters, so values such as `Resume` and `resume` with accents match.

<!-- previous-version -->

## v0.69.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Host metrics receiver replaces legacy scrape counters and timing with shared receiver.pulled.attempts and receiver.processing.duration. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace scrapes queries with receiver.pulled.attempts by outcome, and scrape.duration.ns with receiver.processing.duration (includes preparation/cancellation). Startup and skipped ticks are not attempts. Error classification and other operational metrics remain.

- `pipeline`: Remove the deprecated OTAP receiver `compression_method` setting. ([#4390](https://github.com/open-telemetry/otel-arrow/issues/4390))
  Migration: Replace `compression_method: <value>` with both
  `request_compression: <value>` and `response_compression: <value>`.

### :rocket: New components :rocket:

- `pipeline`: Add an opt-in Linux Filelog receiver for a single stable file and a direct destination that acknowledges delivery. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
  Literal includes support parent aliases. Exclusions are rechecked on admission and reopen. Drain syncs acknowledged records. Use framing.force_flush_period of 0s. Collection continues across WAL rollover. CLI validation requires balanced-only direct topics with automatic Ack propagation.
- `pipeline`: Add a Syslog CEF exporter that encodes and forwards syslog and CEF log payloads over TCP or UDP. ([#4643](https://github.com/open-telemetry/otel-arrow/issues/4643))
  Supports native OTAP logs and syslog-batch logs with TCP (newline or octet counting) and UDP transport. TLS is not yet supported.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4968](https://github.com/open-telemetry/otel-arrow/issues/4968), [#5019](https://github.com/open-telemetry/otel-arrow/issues/5019), [#5020](https://github.com/open-telemetry/otel-arrow/issues/5020), [#5021](https://github.com/open-telemetry/otel-arrow/issues/5021), [#5022](https://github.com/open-telemetry/otel-arrow/issues/5022))
- `engine`: Allow disabling the HTTP admin server with engine.http_admin.enabled. ([#4981](https://github.com/open-telemetry/otel-arrow/issues/4981))
  The server remains enabled by default. Set enabled to false to avoid opening an admin listener. The --http-admin-bind flag changes only the address and does not re-enable a disabled server.
- `observability`: Document engine metrics, events, and their entities in a Weaver v2 registry and validate internal events against it in CI. ([#1613](https://github.com/open-telemetry/otel-arrow/issues/1613))
- `observability`: Open the interactive entity map from the Self-observability guide to explore events, metric sets, and attributes, or download the SVG for offline use. ([#1613](https://github.com/open-telemetry/otel-arrow/issues/1613))
  Search all entities or just the selected entity by signal name, metric set, or signal attribute key. Find keyboard shortcuts on the map and switch between Day and Night in the title band. To regenerate the diagram, install Weaver v0.28.0 on PATH and run cargo xtask semconv-graph.
- `pipeline`: Add Unix domain datagram socket (unix_datagram) transport support to the Syslog CEF exporter. ([#4972](https://github.com/open-telemetry/otel-arrow/issues/4972))
  Forwards encoded syslog messages one per datagram to a configurable Unix socket path such as /dev/log on Unix targets.
- `pipeline`: Allow the Geneva exporter to add identity components, such as Region, to each upload's identity so Geneva can scope by them. ([#5036](https://github.com/open-telemetry/otel-arrow/issues/5036))
  Set the ordered `extra_identity_components` list of name/value pairs. Components are appended after Tenant, Role, and RoleInstance in the source identity and blob metadata, not added to rows. Requires geneva-uploader 0.10.0.
- `pipeline`: Oracle, PostgreSQL, and SQL Server receivers can use a separate event-time column regardless of watermark mode. ([#3918](https://github.com/open-telemetry/otel-arrow/issues/3918))
  Set query.event_time_column to a timestamp result column or alias without changing the cursor or checkpoint.
- `pipeline`: Decode syslog and CEF messages selected from JSON objects or arrays with Kafka logs encoding: syslog_in_json. ([#4635](https://github.com/open-telemetry/otel-arrow/issues/4635))
  Bind syslog-in-json to otel.syslog_cef_json and configure records_path and message_path for nested or root arrays; single message objects work by default. Selected logs preserve Kafka delivery ownership and the original receipt timestamp and local year.

- `pipeline`: SQL receivers accept explicit login/schema context to reject incompatible saved progress while identifying configured database sources independently of checkpoint paths. ([#4001](https://github.com/open-telemetry/otel-arrow/issues/4001))
  Existing checkpoints remain compatible without source_context. Adding or changing context requires an explicit replay plan. Storage leases still do not coordinate equivalent sources on different paths or collectors.
- `query-engine`: Add is_transport_header_string() and transport_header_string_value() metadata functions for transform queries ([#3310](https://github.com/open-telemetry/otel-arrow/issues/3310))
  is_transport_header_string(name) returns true when the named header is a scalar string.
  transport_header_string_value(name) returns the string value or null if absent/binary/duplicate.

- `query-engine`: OTTL now supports field path expressions rooted at the record name, such as set(log.severity_text, "ERROR") ([#2736](https://github.com/open-telemetry/otel-arrow/issues/2736))
  Record-prefixed paths resolve to the same record fields as bare column names, including nested paths like log.attributes["k"]. Field names that begin with true, false, or nil, such as false_positive, now parse as identifiers.

### :toolbox: Bug fixes :toolbox:

- `otap`: When the OTAP receiver cannot form a batch's context, it returns an INTERNAL status with that batch's ID before closing the stream. ([#4815](https://github.com/open-telemetry/otel-arrow/issues/4815))
- `pdata`: RFC 5424 syslog decoding and encoding now keep the message separate from structured data when an element ID or parameter name contains `[`. ([#4773](https://github.com/open-telemetry/otel-arrow/issues/4773), [#4994](https://github.com/open-telemetry/otel-arrow/issues/4994), [#4995](https://github.com/open-telemetry/otel-arrow/issues/4995))
  Only adjacent elements belong to structured data. After a separating space, bracket-prefixed text is the message, and a trailing separator preserves an empty message. The encoder no longer adds a BOM to nonempty bracket-prefixed ASCII messages.
- `pipeline`: Bound SQL checkpoint cleanup work per write and retry stale-file removal failures without blocking committed progress. ([#4110](https://github.com/open-telemetry/otel-arrow/issues/4110))
  Cleanup errors are reported. Old revisions and abandoned temporary files may remain until later successful writes finish bounded directory sweeps. Restarting with a reused process ID does not let abandoned temporary files block the first new checkpoint.
- `pipeline`: SQL receiver checkpoints reject symlinks and non-regular files without blocking on Unix FIFOs or falling back to older progress. ([#4110](https://github.com/open-telemetry/otel-arrow/issues/4110))
- `pipeline`: Oracle query.timeout now bounds a complete query operation instead of each native call. ([#4162](https://github.com/open-telemetry/otel-arrow/issues/4162), [#4163](https://github.com/open-telemetry/otel-arrow/issues/4163))
  Oracle's 1s-5m range is unchanged. Expiry allows 5s total for confirmed cancellation and session discard before retry. Snapshot limit and local contract errors remain non-retryable after confirmed cleanup, even across expiry. Unconfirmed cleanup fails closed. Tune long-running queries.

- `pipeline`: The batch processor no longer fails when input arrives during a shutdown drain; such input stays buffered until Shutdown. ([#4915](https://github.com/open-telemetry/otel-arrow/issues/4915))
  Previously an undersized input, or a size flush that kept a remainder, failed the node with "could not set wakeup" after shutdown began, dropping that data.
- `pipeline`: SQL receivers reject incomplete empty results and partial snapshots before emitting records or advancing checkpoints. ([#4291](https://github.com/open-telemetry/otel-arrow/issues/4291))
  Oracle, PostgreSQL, and SQL Server confirm result exhaustion, including empty snapshots. Incremental pages can still defer rows within configured bounds.

<!-- previous-version -->

## v0.68.0

### :stop_sign: Breaking changes :stop_sign:

- `observability`: Qualify default OTLP internal `Metric.name` values with their metric-set name as `<metric_set>.<field>`. ([#4737](https://github.com/open-telemetry/otel-arrow/issues/4737), [#4741](https://github.com/open-telemetry/otel-arrow/issues/4741))
  Migration: Update OTLP metric queries expecting bare field names such as `messages` to match `<metric_set>.<field>` such as `receiver.received.messages`, or set `stream.name` in a metric view. `MetricViewSelector::instrument_name` accepts the declared field name or default exported name.

### :bulb: Enhancements :bulb:

- `observability`: Change a running engine's log filter with `dfctl telemetry logs set-level`, or use `--reset` to restore the startup fallback. ([#4939](https://github.com/open-telemetry/otel-arrow/issues/4939))
- `pdata`: Preserve attribute and child-record ordering when encoding OTAP batches to OTLP. ([#4688](https://github.com/open-telemetry/otel-arrow/issues/4688))
  Keeps attributes in a consistent order across sibling records to improve gzip and zstd compression of encoded OTLP batches, while avoiding redundant sorting work on already-sorted batches.

- `pdata`: Reuse a payload's record batch during concatenation when a single input supplies it unchanged. ([#4918](https://github.com/open-telemetry/otel-arrow/issues/4918))
  The batch is still copied when it pins more than 4 KiB and its live data uses less
  than a quarter of that memory, so a small slice does not keep a large buffer alive.

- `pipeline`: The Kafka exporter permanently nacks messages whose context does not meet its propagation requirements and counts them under `error.type=context`. ([#4541](https://github.com/open-telemetry/otel-arrow/issues/4541))
  Use a live pipeline update to change a signal's routing header or toggle header-based partitioning. A direct Kafka exporter config update keeps the existing settings if it would change a context read.
- `pipeline`: ETW receiver: events from process-isolated containers now carry the source container ID in the `etw.container.id` log attribute when `enable_in_containers` is true. ([#4752](https://github.com/open-telemetry/otel-arrow/issues/4752))
  Attribution is automatic with container collection and has no separate setting. Upgrade EventSource providers with in-band manifests to .NET 8 or later before enabling container collection. The value is not the runtime container ID, so `container.id` is not set.

- `pipeline`: The OTLP gRPC exporter supports opt-in hot reload of file-backed client TLS material without restarting. ([#4160](https://github.com/open-telemetry/otel-arrow/issues/4160), [#4165](https://github.com/open-telemetry/otel-arrow/issues/4165))
  Enable tls.reload with mode: poll and interval: 5m on an https:// endpoint. Omitted or disabled policies do not poll. Legacy reload_interval is accepted without a policy; combining both is rejected. Invalid updates retain working channels; backend rejection does not trigger rollback.

- `pipeline`: GUID-only ETW subscriptions now emit etw.provider.name even for unregistered providers when the event supplies a name. The event's provider name takes precedence over configured or registered names. ([#4325](https://github.com/open-telemetry/otel-arrow/issues/4325))
  Migration: If a filter expects the configured or registered spelling of etw.provider.name, update it to match the event's name or filter by etw.provider.id for a stable GUID.

- `pipeline`: ClickHouse exporter: add `auth: ssl_certificate` to log in to ClickHouse with the mTLS client certificate instead of a password. ([#4909](https://github.com/open-telemetry/otel-arrow/issues/4909))
  Lets the exporter write as a ClickHouse user defined with `ssl_certificates`. The default `auth: password` is unchanged.

- `pipeline`: PostgreSQL receivers can trust only a private CA bundle by setting connection.tls.include_system_ca_certs_pool to false with ca_file. ([#4434](https://github.com/open-telemetry/otel-arrow/issues/4434))
  Platform roots remain enabled by default. CA-only mode preserves certificate and hostname verification for sessions and cancellation requests, and rereads the CA bundle on reconnect.
- `query-engine`: Reduce processing overhead for conditional pipelines without an else branch. ([#3208](https://github.com/open-telemetry/otel-arrow/issues/3208))

### :toolbox: Bug fixes :toolbox:

- `observability`: OTLP/gRPC receivers count requests rejected during context formation in receiver.received.messages with outcome=failure, matching OTLP/HTTP. ([#4541](https://github.com/open-telemetry/otel-arrow/issues/4541))
- `pdata`: OTAP to OTLP protobuf conversion no longer moves log records, spans and metrics to the previous resource when resources in one batch share a scope id. ([#4781](https://github.com/open-telemetry/otel-arrow/issues/4781))
  Each resource keeps its own records and its own copy of a shared scope with its attributes, as sent by the Go
  otelarrow exporter. Also fixes attributes dropped when an id without child rows is visited before the largest
  populated id below it.

- `pipeline`: PostgreSQL configuration errors now identify invalid query and checkpoint limits without exposing SQL, cursor values, paths, or credentials. ([#4374](https://github.com/open-telemetry/otel-arrow/issues/4374))
- `pipeline`: PostgreSQL polling avoids redundant timestamp parsing while preserving cursor ordering checks before row or byte limit deferral. ([#4862](https://github.com/open-telemetry/otel-arrow/issues/4862))
- `pipeline`: SQL receivers avoid repeated page reallocations near normalized byte ceilings and reject overflowing memory accounting safely. ([#4374](https://github.com/open-telemetry/otel-arrow/issues/4374))
  Fitting ordered prefixes and all-or-nothing snapshot behavior are preserved. No configuration changes are required.
- `pipeline`: Oracle and SQL Server retain fitting SQL query rows without rejecting them for speculative spare capacity, while enforcing normalized row and byte ceilings. ([#4374](https://github.com/open-telemetry/otel-arrow/issues/4374))
  SQL Server no longer charges inline row headers twice or repeats timestamp ordering checks. All three SQL receivers share capacity-aware normalized-row admission; snapshots still fail instead of returning partial results.
- `pipeline`: In-process topic subscribers now receive the records selected by the publishing pipeline even when their codec settings differ. ([#4901](https://github.com/open-telemetry/otel-arrow/issues/4901))
  Topic exporters count the records selected for publication. Malformed input rejected during topic publication returns a permanent client error. During incremental decoding, exporters continue reporting telemetry, forwarding acknowledgments, and handling shutdown.
- `query-engine`: fix query-engine planning error when batch metadata function used in one side of and/or logical binary expression. ([#4715](https://github.com/open-telemetry/otel-arrow/issues/4715))

<!-- previous-version -->

## v0.67.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Oracle, PostgreSQL, and SQL Server receivers now report shared collection counts and duration, with attributed lifecycle, feedback, and checkpoint diagnostics. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530), [#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Enable counts with receiver policies.telemetry.messages: true. Replace polls with OTLP scope receiver.pulled, instrument attempts (outcome). Prometheus: attempts_total{otel_scope_name="receiver.pulled"}. Lifecycle, feedback, and checkpoint counters now use attributed sets.

- `pipeline`: Attribute processor configuration now rejects unknown processor-level and supported-action fields instead of silently ignoring them. ([#4800](https://github.com/open-telemetry/otel-arrow/issues/4800))
  Migration: Remove unsupported fields and correct misspelled actions or apply_to keys. Place apply_to alongside actions, not inside an action. Previously ignored fields now cause configuration validation to fail.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4819](https://github.com/open-telemetry/otel-arrow/issues/4819), [#4835](https://github.com/open-telemetry/otel-arrow/issues/4835), [#4836](https://github.com/open-telemetry/otel-arrow/issues/4836), [#4837](https://github.com/open-telemetry/otel-arrow/issues/4837), [#4838](https://github.com/open-telemetry/otel-arrow/issues/4838), [#4841](https://github.com/open-telemetry/otel-arrow/issues/4841), [#4843](https://github.com/open-telemetry/otel-arrow/issues/4843), [#4875](https://github.com/open-telemetry/otel-arrow/issues/4875))
- `engine`: Full-config reconcile runs up to four rollouts concurrently in shared-topic plan order. If a rollout fails, those waiting on its shared-topic chain are skipped; unrelated rollouts continue. ([#4302](https://github.com/open-telemetry/otel-arrow/issues/4302))
  Rollbacks now attempt every core instead of stopping at the first error.
  Rollback status keeps still-active instances visible.
  Live-created pipelines apply their health policy, and shutdown no longer
  waits for pipeline readiness timeouts.

- `engine`: Add the `engine.telemetry.process_metrics` setting to enable or disable process-wide engine metrics. ([#2172](https://github.com/open-telemetry/otel-arrow/issues/2172))
  Defaults to `true`. When `false`, the `engine` metric set (memory, CPU
  utilization, and memory limiter state) is neither registered nor sampled.
  Console output metrics are still reported.

- `engine`: Support unauthenticated HTTPS configuration sources for startup and --validate-and-exit, with server certificate verification and protection against plaintext redirects. ([#4561](https://github.com/open-telemetry/otel-arrow/issues/4561))
  Remote configs default to a 5 MiB limit and one validation attempt. Override with --config-max-bytes and --config-max-attempts. Startup retries indefinitely with rate-limited diagnostics. URL credentials are rejected; sensitive URL fields display [REDACTED], and redirects send no Referer.
- `engine`: Run single-threaded engine pipelines on Tokio LocalRuntime while preserving default scheduling and CPU affinity. ([#2374](https://github.com/open-telemetry/otel-arrow/issues/2374))
  No configuration changes are required. Tokio runtime task counts now include pipeline tasks previously managed by LocalSet, so counts may be higher after an upgrade even with the same workload.
- `engine`: Set `engine.telemetry.metrics_sampling_interval` to tune engine-wide sampling independently of pipeline reporting and export. The default remains 5s. ([#4806](https://github.com/open-telemetry/otel-arrow/issues/4806))
- `engine`: Allow optional pipeline scheduler and I/O batch tuning, with task-poll diagnostics available for troubleshooting. ([#2374](https://github.com/open-telemetry/otel-arrow/issues/2374))
  Configure engine.runtime.tokio at startup to tune all pipeline instances. Omit it to keep Tokio defaults. The optional task_poll_time_histogram diagnostic adds measurement overhead and requires a tokio_unstable build.
- `pdata`: OTLP produced from OTAP data now uses minimal length prefixes for attributes and log bodies. ([#4722](https://github.com/open-telemetry/otel-arrow/issues/4722))
  Attribute key/value pairs and log bodies used to have 4-byte padded length prefixes. They now
  get minimal-width prefixes, except map and array values. Raw and compressed OTLP payloads are
  smaller. The data itself is unchanged.

- `pdata`: Reduce buffer growth when encoding OTLP log, metric, and trace messages. ([#4750](https://github.com/open-telemetry/otel-arrow/issues/4750))
  Wire format and signal identity are unchanged. No measured throughput improvement is claimed.
- `pdata`: Encode structured logs as RFC 3164, RFC 5424, or CEF and generate representative data from a shared local semantic-convention registry. ([#4643](https://github.com/open-telemetry/otel-arrow/issues/4643))
  Supports configurable output profiles and representative sample data for syslog and CEF workflows.
- `pipeline`: ETW receiver: add per-provider `enable_in_containers` option to collect events from process-isolated Windows containers on the host. ([#4729](https://github.com/open-telemetry/otel-arrow/issues/4729))
  Defaults to false. Hyper-V-isolated containers are not supported, and records
  do not yet identify the source container.

- `pipeline`: The OTLP gRPC exporter rejects requests whose context it cannot propagate. ([#4541](https://github.com/open-telemetry/otel-arrow/issues/4541))
  The OTLP gRPC exporter permanently nacks a request whose materialized context
  does not match its propagation policy instead of omitting headers, and
  counts it in `exporter.otlp_grpc.failures` with `error.type` `context`.

- `pipeline`: Windows performance counters add counter operation failure diagnostics and simplify startup lifecycle. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Adds receiver.windows_perf_counters.counter.failures dimensioned by operation (collect, read) to expose per-configured-counter collection and read failures alongside shared attempt outcomes.

### :toolbox: Bug fixes :toolbox:

- `engine`: Live reconfiguration restarts pipelines when their context bindings change. ([#4611](https://github.com/open-telemetry/otel-arrow/issues/4611))
  Policy changes that enable original-header retention after starting disabled
  are rejected, this still requires restart.

- `observability`: Prevent telemetry attribute corruption when attribute sets are read repeatedly or composed. ([#4776](https://github.com/open-telemetry/otel-arrow/issues/4776))
  Attribute descriptor/value length mismatches are rejected during entity registration and iterator construction, including in release builds with unchecked indexing enabled.
- `pipeline`: Fix a panic in the exporter benchmark when generating OTAP Arrow records. ([#1278](https://github.com/open-telemetry/otel-arrow/issues/1278))
- `pipeline`: Fix filelog receiver build failure on musl targets due to missing XFS_SUPER_MAGIC constant ([#4881](https://github.com/open-telemetry/otel-arrow/issues/4881))
- `query-engine`: Fix batch-level expressions (e.g. signal-type predicates) being dropped when used as function arguments or in comparisons ([#4716](https://github.com/open-telemetry/otel-arrow/issues/4716))
  Expressions like coalesce(is Log, false) now work correctly. BatchEval nodes are routed
  through the join materialisation path instead of being silently dropped by the planner.

- `query-engine`: Sort and deduplicate metadata access declarations in the transform processor query visitor. ([#4731](https://github.com/open-telemetry/otel-arrow/issues/4731))

<!-- previous-version -->

## v0.66.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Windows performance counters replace legacy scrape counters and timing with shared receiver.pulled.attempts and receiver.processing.duration. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530), [#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Replace scrapes/scrape.failures queries with receiver.pulled.attempts by outcome, and scrape.duration with receiver.processing.duration (includes preparation/cancellation). Startup and skipped ticks are not attempts; usable partial results succeed. Other diagnostics remain.

### :rocket: New components :rocket:

- `pipeline`: Add experimental `urn:otel:receiver:prometheus` receiver powered by `prometheus/scrape.rs` for zero-copy OTAP Arrow metric decoding. ([#3277](https://github.com/open-telemetry/otel-arrow/issues/3277))
  Scrapes Prometheus text (`0.0.4` / `1.0.0`) and OpenMetrics (`1.0.0`) endpoints
  in a one-core source pipeline and decodes counters, gauges, classic histograms,
  summaries, and exemplars directly into OTAP Arrow record batches with decoder reuse.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4710](https://github.com/open-telemetry/otel-arrow/issues/4710), [#4736](https://github.com/open-telemetry/otel-arrow/issues/4736), [#4745](https://github.com/open-telemetry/otel-arrow/issues/4745))
- `pdata`: OTLP logs produced from OTAP data now use a protobuf field order that compresses better. ([#4720](https://github.com/open-telemetry/otel-arrow/issues/4720))
  Attribute values are now written before their keys, and log record timestamps are written last.
  Compressed OTLP logs are smaller. The data itself is unchanged.

- `pipeline`: Database receivers support broader native queries, including joins and datetime filters, while retaining explicit checkpoint predicates and existing checkpoint compatibility. ([#4695](https://github.com/open-telemetry/otel-arrow/issues/4695))
  Existing supported SQL, cursor parameters, and unchanged checkpoint identities continue to work.
  Keep the required keyset predicate and ascending ORDER BY; combine business filters with AND.
  Authored null filtering and ordering are preserved; returned null or non-advancing cursors fail.

- `query-engine`: Add has_transport_header() function for inspecting batch metadata in transform processor queries ([#4713](https://github.com/open-telemetry/otel-arrow/issues/4713), [#3310](https://github.com/open-telemetry/otel-arrow/issues/3310))

### :toolbox: Bug fixes :toolbox:

- `dependencies`: Temporarily restore roaring 0.11.5 to avoid the unconditional SIMD dependency introduced in 0.12.0. ([#4671](https://github.com/open-telemetry/otel-arrow/issues/4671))
  Intended to address downstream Windows x86_64 Microsoft Rust UTC compilation failures. Verification with the affected compiler is pending.
- `pipeline`: Filter processor config validation now rejects unknown fields instead of silently ignoring them. ([#3568](https://github.com/open-telemetry/otel-arrow/issues/3568))
  Filter configurations containing typos or unsupported keys now fail validation with an explicit error.

<!-- previous-version -->

## v0.65.0

### :stop_sign: Breaking changes :stop_sign:

- `observability`: Migrate user_events receiver drop metrics to enum attributes ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace flat `dropped_{memory_pressure,no_subscription,pending_overflow,send_error}` with unified `receiver.user_events.drops.samples` counter keyed by `reason` attribute enum.

### :rocket: New components :rocket:

- `pipeline`: Add `urn:otel:extension:gcp_auth` extension providing `BearerTokenProvider` backed by the Google Cloud (GCE/GKE) compute metadata server. ([#4650](https://github.com/open-telemetry/otel-arrow/issues/4650))
  Feature `gcp-auth`, URN `urn:otel:extension:gcp_auth`. Acquires and refreshes
  OAuth 2.0 access tokens from `/computeMetadata/v1/instance/service-accounts/{service_account}/token`
  with `Metadata-Flavor: Google` and exposes them via the `bearer_token_provider` capability.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4666](https://github.com/open-telemetry/otel-arrow/issues/4666))
- `engine`: Live updates require unchanged context declarations and selected composite definitions for deployed pipelines. ([#4541](https://github.com/open-telemetry/otel-arrow/issues/4541))
  This conservative restriction now also rejects declaration changes that compile to equivalent policies, such as capture header casing changes. Original-header-name retention checks remain unchanged.
- `engine`: Adds the engine.telemetry.metric_unregister_grace_period setting ([#2731](https://github.com/open-telemetry/otel-arrow/issues/2731))
  Adds the engine.telemetry.metric_unregister_grace_period setting which delays
  unregistering metrics from the engine to give scrapers the opportunity to read
  final values.

- `pdata`: Configure codecs independently with optional pipeline bindings and reusable named configurations. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  Omitted codecs use registered defaults. Bindings inherit by encoding and can select implementations and decode validation. Strict OTLP decoding adds CPU and memory cost; unchanged encoded forwarding does not decode.

### :toolbox: Bug fixes :toolbox:

- `pipeline`: The retry processor now returns a `cannot requeue` NACK to the upstream sender when its pending-retry queue is full, instead of routing the NACK back into itself. ([#3630](https://github.com/open-telemetry/otel-arrow/issues/3630))
  These messages are counted in `processor.retry.messages.terminated` with the new `reason="scheduling_failure"` value.

<!-- previous-version -->

## v0.64.0

### :bulb: Enhancements :bulb:

- `all`: Lower the minimum supported Rust version from 1.98.1 to 1.96.1. ([#4013](https://github.com/open-telemetry/otel-arrow/issues/4013))
- `dependencies`: Upgrade various Rust dependencies. ([#4616](https://github.com/open-telemetry/otel-arrow/issues/4616))
- `pipeline`: Allow the Geneva exporter to consume Entra tokens from Azure Identity Auth. ([#4457](https://github.com/open-telemetry/otel-arrow/issues/4457))
  Azure Identity Auth owns token acquisition, caching, refresh, and readiness. Token lookups time out after five seconds and keep failure causes. In-progress managed identity acquisition can delay pipeline shutdown. Requires geneva-uploader 0.9.0.

<!-- previous-version -->

## v0.63.0

### :stop_sign: Breaking changes :stop_sign:

- `observability`: Migrate clickhouse exporter metrics to enum attributes ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace `otap.exporter.clickhouse.{log,trace}_rows_written` with `exporter.clickhouse.rows.written` (by `signal`). Replace `otap.exporter.clickhouse.*_batches` with `batches.transformed` (by `path`). Replace `exporter.exports.*` with `exporter.attempted.*` boundary metrics.

- `observability`: `receiver.processing.duration` no longer includes the `signal` dimension. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Remove signal filters and grouping from receiver.processing.duration queries. Use receiver.received counters for signal-specific counts; duration now measures each local operation once.

- `pipeline`: Migrated ETW receiver telemetry from flat counters to dimensioned metric populations with enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update dashboards to use the restructured metrics: receiver.etw.events (received, forwarded), receiver.etw.drops (events, by reason), receiver.etw.decode (errors), and receiver.etw.session (events.lost, buffers.written, buffers.lost by delivery).
- `query-engine`: OTAP query-engine now validates fields in expressions are valid for signal type ([#4070](https://github.com/open-telemetry/otel-arrow/issues/4070))
  Transform/partition OPL/KQL now rejects fields invalid for the signal type. Partition processor
  accepts `signal_type` for validation and batch selection.
  Migration: Fix invalid field references and set `signal_type` for signal-specific partitions.

### :rocket: New components :rocket:

- `pipeline`: Add an opt-in Windows performance-counter receiver with experimental stability. ([#4074](https://github.com/open-telemetry/otel-arrow/issues/4074))
  Enable windows-perf-counters and configure receiver:windows_perf_counters in a one-core source pipeline. Collect local counters by English name, with exact, wildcard or pattern instances, as Gauges or Sums.

- `pipeline`: Add an Azure Key Vault SASL credential extension that retrieves both username and password at startup. ([#4336](https://github.com/open-telemetry/otel-arrow/issues/4336))
  Enable azure-key-vault-sasl-auth and grant the selected Azure identity secret-read access. Optional version pins select a coordinated pair. Credentials are fixed after startup; restart to adopt changed secrets. Kafka receiver binding is separate.
- `pipeline`: Add opt-in Azure Key Vault Basic Auth credentials for Oracle, PostgreSQL, and SQL Server receivers. ([#4533](https://github.com/open-telemetry/otel-arrow/issues/4533))
  Both secrets are validated before startup readiness and cached until restart. Invalid credentials identify which secret to fix. Bind basic_auth_provider to azure_key_vault_user_pass_auth; no inline/file fallback or automatic rotation is provided.
- `pipeline`: Add an opt-in SQL Server query-polling receiver with verified native TLS by default and acknowledged file checkpoints. ([#3918](https://github.com/open-telemetry/otel-arrow/issues/3918), [#4361](https://github.com/open-telemetry/otel-arrow/issues/4361))
  Enable sql-server and bind basic_auth_provider. Linux needs OpenSSL libraries
  and roots; Windows uses Schannel. Run one poller per range. Unconfirmed cleanup
  can quarantine the source. Driver allocation bounds and deployment
  qualification remain outstanding.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade weaver to v0.28.0. This allows the traffic generator to parse semantic conventions registries that use `unref`. ([#4405](https://github.com/open-telemetry/otel-arrow/issues/4405))
  Weaver v0.28.0 adds support for the `unref` signal refinement now used by the
  upstream semantic-conventions registry. Weaver's git transport no longer picks
  a rustls crypto provider, so one must be installed before loading a remote
  registry.

- `dependencies`: Upgrade various Rust dependencies. ([#4444](https://github.com/open-telemetry/otel-arrow/issues/4444), [#4529](https://github.com/open-telemetry/otel-arrow/issues/4529), [#4531](https://github.com/open-telemetry/otel-arrow/issues/4531), [#4600](https://github.com/open-telemetry/otel-arrow/issues/4600), [#4601](https://github.com/open-telemetry/otel-arrow/issues/4601))
- `engine`: The admin dashboard displays Windows private committed memory alongside RSS, with a separate MiB value and history chart. ([#4572](https://github.com/open-telemetry/otel-arrow/issues/4572))
  The Private Commit card is shown only when the engine reports memory.commit. RSS reporting remains unchanged.
- `engine`: Windows engine memory telemetry now reports private committed memory as memory.commit alongside the existing memory.rss metric. ([#4540](https://github.com/open-telemetry/otel-arrow/issues/4540))
  Use memory.commit to monitor private committed bytes, including paged-out private memory. Resident memory reporting and existing memory.rss dashboards remain unchanged on every platform.
- `engine`: Propagate materialized constant and UUID v7 context members as outbound transport headers. ([#3919](https://github.com/open-telemetry/otel-arrow/issues/3919), [#4202](https://github.com/open-telemetry/otel-arrow/issues/4202))
  Qualified selectors use receiver-materialized composite snapshots, preserving presence conditions, header names, value kinds, duplicates, and ordering.
- `observability`: `receiver.processing.duration` now includes receiver-local processing failures before signal classification. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  When receiver-local timing is enabled, failures before a signal is known contribute duration without adding receiver.received counters.

- `pdata`: Decode large syslog batches cooperatively and support up to 8,192 messages or 2 MiB per batch while keeping small batches synchronous. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  The receiver still defaults to 100 messages. Large batches yield during decoding; Arrow finalization remains synchronous. Batch buffers retain less excess memory; TCP ingestion and Arrow conversion use less CPU. Review queue capacities when increasing batch sizes.
- `pdata`: Support encoded telemetry through pluggable codecs, preserving OTLP pass-through and lazy conversion to OTAP. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  OTLP/OTAP exporters and record-mutating processors retain original input for permanent Nacks when decoding fails, instead of stopping the pipeline.
- `pipeline`: Enable verified TLS by default for the PostgreSQL receiver, with optional private CA files and an explicit plaintext opt-out. ([#4166](https://github.com/open-telemetry/otel-arrow/issues/4166))
  Build with one crypto-* feature. Platform roots and connection.tls.ca_file are verified; transient TLS I/O retries without advancing checkpoints.
  Set connection.tls.enabled=false only for isolated development databases that do not support TLS.

- `pipeline`: Add scalar and snapshot watermark modes to the PostgreSQL receiver. ([#4166](https://github.com/open-telemetry/otel-arrow/issues/4166))
  Scalar mode resumes from one unique integer or timestamp key. Snapshot mode emits each complete query result on every polling interval.

- `pipeline`: Add TLS and mTLS support to the ClickHouse exporter via a new `tls` config block. ([#4505](https://github.com/open-telemetry/otel-arrow/issues/4505))
  The ClickHouse exporter now accepts an optional `tls` configuration block for custom CA
  certificates and client certificate authentication (mTLS). The config uses the same
  shared TlsClientConfig as other exporters.

- `pipeline`: Add an experimental Rust SDK for authoring WASM processor plugins with typed configuration, host services, and existing data kernels. ([#4454](https://github.com/open-telemetry/otel-arrow/issues/4454))
  The SDK is available in the repository and is not published to crates.io. The existing reference and test plugins now use it.
- `pipeline`: Syslog receiver preserves original messages in encoded pdata until native processing is required. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  RFC 3164 retains its receipt year. Syslog batches are capped at 256 messages/256 KiB. With format: preserve, move downstream batching limits from otap to config.codecs.syslog-batch (items only). See the syslog receiver README for migration examples.
- `pipeline`: Reduce CPU usage when receiving syslog messages and converting RFC 3164 timestamps, including wrapped CEF. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  Use fixed-format timestamp parsing and avoid unnecessary local-time conversion when capturing receipt years, without timestamp caching. Existing timestamp, receipt-year, timezone, and DST behavior is preserved.
- `query-engine`: OTAP query-engine now supports metric data point fields as target (LHS) of assignment operations. ([#4070](https://github.com/open-telemetry/otel-arrow/issues/4070))
- `query-engine`: OTAP query-engine now supports if/else conditional branches inside `apply data_points` pipelines. ([#3722](https://github.com/open-telemetry/otel-arrow/issues/3722))

### :toolbox: Bug fixes :toolbox:

- `dependencies`: Fix a potential cryptographic timing side channel by updating ctutils to 0.4.4 (RUSTSEC-2026-0385). ([#4517](https://github.com/open-telemetry/otel-arrow/issues/4517))
- `engine`: Reject full-config reconciliation while any pipeline has an in-flight rollout. ([#3865](https://github.com/open-telemetry/otel-arrow/issues/3865))
  Previously a full-config reconcile that omitted a pipeline with an active rollout (delete_missing false) could overwrite the recorded config with a stale snapshot once the rollout completed. Such requests now fail with a rollout-conflict error instead.
- `engine`: Reject full-config changes that cannot be applied to the running process. ([#3847](https://github.com/open-telemetry/otel-arrow/issues/3847))
  Mixed requests are rejected before planning. Error messages distinguish restart-required settings from mutations that callers must move to pipeline scope.
- `engine`: Prevent senders of local MSPC channel becoming blocked under condition of channel at capacity and multiple senders. ([#4568](https://github.com/open-telemetry/otel-arrow/issues/4568))
- `engine`: Prevent competing pipeline inputs from repeatedly losing available queue capacity while reducing sender scheduling overhead under contention. ([#4568](https://github.com/open-telemetry/otel-arrow/issues/4568))
  Canceled waiting sends pass available capacity to another input.
- `pipeline`: SQL Server polling recovers from transient connection deadlines, unreachable networks, and DNS failures without restarting the receiver. ([#4460](https://github.com/open-telemetry/otel-arrow/issues/4460))
  Recovery uses bounded backoff and resumes from acknowledged progress. Invalid credentials, configuration, and certificate failures remain terminal. Unconfirmed connection cleanup still prevents retries.
- `pipeline`: Backpressure admission policy now pauses pdata intake as soon as any route is blocked, preventing unexpected NACKs. ([#4535](https://github.com/open-telemetry/otel-arrow/issues/4535))
  Routers with on_full: backpressure previously waited until every
  selectable route was blocked before pausing intake, so a second message
  to an already-parked port could still be NACKed. The router now pauses
  as soon as any route parks a message, eliminating those NACKs.

- `query-engine`: `coalesce` now falls back to later arguments when an earlier argument is absent from every record in a batch, instead of returning null for every record. ([#4300](https://github.com/open-telemetry/otel-arrow/issues/4300))
  This includes `coalesce(attributes["x"], "default")` and `coalesce(body, "default")` when no record has `x` or a body. Equality comparisons (`==`, `!=`) between two values that are both absent from a batch no longer fail with a join error.

<!-- previous-version -->

## v0.62.0

### :stop_sign: Breaking changes :stop_sign:

- `pdata`: The otap::filter log, trace and metric filter types are no longer deserializable and are now built from precompiled matchers. ([#4368](https://github.com/open-telemetry/otel-arrow/issues/4368))
  MatchType, AnyValue and KeyValue were removed, and LogFilter::new no longer takes log_record.
  Migration: Deserialize your own config types and build filters from Pattern, AttrMatcher and ValueMatcher.

- `pipeline`: Migrated parquet exporter telemetry from flat counters to dimensioned metric populations with enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update queries: flat file metrics -> file.operations{operation}, rows_written -> rows.written.

- `pipeline`: Filter processor now rejects array and key-value match values and invalid regexp patterns when the config is validated. ([#4368](https://github.com/open-telemetry/otel-arrow/issues/4368))
  Array and key-value match values and log_record were previously accepted but ignored; invalid regexp patterns previously panicked on the first batch.
  Migration: Remove log_record, array, and key-value match values and fix invalid regexp patterns in filter processor configs.

### :triangular_flag_on_post: Deprecations :triangular_flag_on_post:

- `pipeline`: The OTAP receiver `compression_method` setting is deprecated in favor of `request_compression` and `response_compression`. ([#4379](https://github.com/open-telemetry/otel-arrow/issues/4379))
  `compression_method` still works and applies a single method (or "none") to both directions, but it cannot be combined with `request_compression` or `response_compression`. Replace it with those fields.

### :rocket: New components :rocket:

- `pipeline`: Add an opt-in, development-only PostgreSQL receiver with automatic result metadata, configurable page budgets, shared credentials, and acknowledged composite polling. ([#4166](https://github.com/open-telemetry/otel-arrow/issues/4166), [#3918](https://github.com/open-telemetry/otel-arrow/issues/3918))
  Enable postgresql and bind basic_auth_provider. Set query.max_rows_per_poll and query.max_batch_bytes. Unencrypted TCP: trusted development only.
  Operations use a fixed 30s timeout. Initial timestamps normalize to UTC. Schema must remain stable across restarts.

- `pipeline`: Add opt-in flat_file_sasl_auth credentials with an inline username and a periodically refreshed local password file. ([#4310](https://github.com/open-telemetry/otel-arrow/issues/4310))
  Configure username and password_secret_file; password_secret_file_refresh defaults to 1h (10s-365d). startup_timeout defaults to 30s for initial retries. Failed refreshes retain last-good credentials. Live Kafka connection rotation remains separate (#4276).

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4349](https://github.com/open-telemetry/otel-arrow/issues/4349), [#4351](https://github.com/open-telemetry/otel-arrow/issues/4351), [#4387](https://github.com/open-telemetry/otel-arrow/issues/4387), [#4438](https://github.com/open-telemetry/otel-arrow/issues/4438))
- `engine`: Materialize selected constant and UUID v7 context members once per pdata context. ([#4202](https://github.com/open-telemetry/otel-arrow/issues/4202))
  Values retain their composite presence gates and remain stable across detached context clones.
- `engine`: Engine startup avoids unnecessary system discovery. New release-perf and release-size profiles reduce binary size while retaining function names for diagnostics. ([#2674](https://github.com/open-telemetry/otel-arrow/issues/2674))
  Select optimized builds with --profile and package their output without stripping function symbols. Custom release profiles retain panic recovery; source file/line details require debug information. The default release settings are unchanged.
- `pdata`: Optimize record_batch_logical bytes by avoiding to_data calls ([#4426](https://github.com/open-telemetry/otel-arrow/issues/4426))
- `pdata`: Optimize concatenation kernel `same_values` function to avoid to_data calls ([#4427](https://github.com/open-telemetry/otel-arrow/issues/4427))
- `pipeline`: OTAP receiver now accepts the shared gRPC server settings: request/response compression, concurrency limits, message size, HTTP/2 stream limit, and TCP/HTTP2 tuning. ([#4379](https://github.com/open-telemetry/otel-arrow/issues/4379))
  `max_concurrent_requests` now defaults to the downstream pdata channel capacity instead of 1000, and larger values are clamped to it. Omitted request compression accepts zstd, gzip, and deflate. `max_concurrent_streams` is uncapped by default to avoid stalling long-lived OTAP streams.

- `pipeline`: Kafka receiver supports UTF-8 plaintext records and emits each record as an OpenTelemetry log body. ([#4297](https://github.com/open-telemetry/otel-arrow/issues/4297))
- `pipeline`: Batch data using registered codecs, with configurable output encoding and OTAP fallback when encoded batching is unavailable. ([#3452](https://github.com/open-telemetry/otel-arrow/issues/3452))
  Preserve mode retains the input encoding when its codec supports batching. Existing OTAP/OTLP settings remain supported. Split and merged batches preserve delivery acknowledgements and permanent rejections, with output metrics reflecting the emitted encoding. Large batch limits no longer wrap.
- `pipeline`: Support username_file in flat_file_sasl_auth so both SASL credentials can remain outside pipeline configuration. ([#4310](https://github.com/open-telemetry/otel-arrow/issues/4310))
  Inline usernames remain supported. username_file takes precedence with no fallback on file failure. password_secret_file_refresh refreshes both files; failed acquisition retains the last good pair. Coordinate rotation because separate files are not an atomic snapshot.
- `pipeline`: Allow Kafka receivers to acquire initial PLAIN and SCRAM credentials from a bound SASL credential provider. ([#4276](https://github.com/open-telemetry/otel-arrow/issues/4276))
  Set auth.sasl.credential_source to capability and bind sasl_credential_provider. Runtime credential rotation is not yet supported.
- `pipeline`: WASM processors enforce host-owned deadlines for guest initialization and processing, in addition to fuel and resource limits. ([#2973](https://github.com/open-telemetry/otel-arrow/issues/2973), [#3227](https://github.com/open-telemetry/otel-arrow/issues/3227))
  Experimental wasm uses Wasmtime 49 (Rust 1.96+), the component model, initialization, bounded execution time and resources, host services, inert WASI CLI, and real clock reads. Future clock waits fail.

- `pipeline`: Compile filter processor regex patterns once at startup instead of once per batch, improving throughput for small batches. ([#4329](https://github.com/open-telemetry/otel-arrow/issues/4329))
  LargeUtf8 and Utf8View string columns are now accepted for regexp matching.

- `pipeline`: Add full-result snapshot polling to the Oracle receiver without watermark columns or cursor binds. ([#4206](https://github.com/open-telemetry/otel-arrow/issues/4206))
- `pipeline`: Add best-effort etw.provider.name attributes for ETW providers configured by GUID. ([#4325](https://github.com/open-telemetry/otel-arrow/issues/4325))
  Names come from configuration or the registered-provider database at startup. Event-metadata name discovery is not yet supported; unregistered GUID-only providers omit the name. Capture continues when name discovery is unavailable.
- `query-engine`: Compile regex patterns used by matches() once per pipeline instead of once per batch, improving throughput for small batches. ([#4329](https://github.com/open-telemetry/otel-arrow/issues/4329))

### :toolbox: Bug fixes :toolbox:

- `engine`: Correct live rollout rollback failure classification and record rollback telemetry for create rollouts. ([#4400](https://github.com/open-telemetry/otel-arrow/issues/4400))
  Rollback succeeds when undesired runtimes stop within the shutdown completion window, regardless of exit status, and restored runtimes reach readiness before their startup deadline. Create rollouts now report operation-level and per-core rollback progress.

- `engine`: Wait for network receivers to finish binding listeners before marking pipelines ready. ([#4049](https://github.com/open-telemetry/otel-arrow/issues/4049))
  Startup and live rollouts now preserve listener initialization errors instead of committing a pipeline before its receiver can accept traffic.
- `observability`: Allow internal log event encoding to grow beyond its initial 256-byte capacity, up to 2KiB, before truncating. ([#1746](https://github.com/open-telemetry/otel-arrow/issues/1746))
  Previously the encoding buffer had a hard 256-byte cap with no growth, so
  oversized log events were truncated far more often than necessary. The
  buffer now starts at 256 bytes but can grow up to 2KiB, matching the common
  case's single-allocation cost while still truncating safely past 2KiB.

- `otap`: Watched mTLS client CA files now reload whenever their contents change, fixing missed CA rotations on Windows when the file timestamp did not change. ([#4313](https://github.com/open-telemetry/otel-arrow/issues/4313))
- `otap`: Reject empty or malformed custom CA bundles during OTLP exporter client TLS setup. ([#4025](https://github.com/open-telemetry/otel-arrow/issues/4025), [#4160](https://github.com/open-telemetry/otel-arrow/issues/4160))
- `pdata`: Arrow offset overflow returns errors instead of panicking during attribute updates, batch range selection, query projections, and dictionary sanitization. ([#4085](https://github.com/open-telemetry/otel-arrow/issues/4085))
  Transform and log parser processors report sanitization failures before emitting output.
- `pipeline`: Kafka receiver no longer stalls during a consumer-group rebalance; the commit-before-revoke is now asynchronous instead of blocking the pipeline. ([#4104](https://github.com/open-telemetry/otel-arrow/issues/4104))
  Previously a rebalance could pause ingestion for the broker commit round-trip. Commit-before-revoke is still attempted; a commit that loses the race with reassignment only causes at-least-once redelivery, never data loss.

- `pipeline`: Parquet export now permanently rejects malformed telemetry batches without stopping the exporter. ([#4042](https://github.com/open-telemetry/otel-arrow/issues/4042))
- `pipeline`: Pin the traffic generator default semantic conventions registry to a fixed tag. ([#4405](https://github.com/open-telemetry/otel-arrow/issues/4405))
  The default registry previously tracked semantic-conventions main, which could
  adopt schema features the bundled weaver version cannot parse. Set registry_path
  to override the pinned default.

<!-- previous-version -->

## v0.61.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Topic node metric names and boundaries now follow the shared receiver and exporter contracts. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530), [#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Count receiver delivery via receiver.received.messages and exporter admission via exporter.attempted.*. Use reason/result attributes for rejections and tracked outcomes. Replace blocked-ms totals with receiver.topic.downstream.blocked.duration, a per-wait seconds distribution.

- `pipeline`: Migrated traffic generator receiver telemetry from flat counters to dimensioned metric populations with enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Use `smooth.runs.terminations{outcome}` and `smooth.payload.sends.attempts{attempt, outcome}`. Replace `*_produced` with `node.output.items{signal, outcome}` and `completion.*` with `node.output.messages{signal, outcome}`.

### :bulb: Enhancements :bulb:

- `pdata`: Implement single-pass allocation-free views for calculating num_items() for Logs, Traces and Metrics. ([#2883](https://github.com/open-telemetry/otel-arrow/issues/2883))
- `pipeline`: Console output is now serialized by one process-wide writer per stream, so concurrent exporters can no longer interleave bytes inside a record. ([#3624](https://github.com/open-telemetry/otel-arrow/issues/3624))
  Every record_json line now parses independently. The startup banner and engine
  diagnostics now go to stderr. Queued output is bounded by bytes as well as frames,
  so a slow console cannot retain unbounded memory. Console export stays
  best-effort: an ACK does not guarantee a console write.

- `pipeline`: Add typed scalar watermarks to the Oracle receiver and shared database polling, supporting signed and unsigned integers, strings, and timestamps. ([#4193](https://github.com/open-telemetry/otel-arrow/issues/4193))
- `pipeline`: OAuth 2.0 JWT-bearer authentication now uses the Rustls crypto provider selected for TLS. ([#3002](https://github.com/open-telemetry/otel-arrow/issues/3002))
  Ring, AWS-LC, OpenSSL, and SymCrypt builds sign and verify RS256, RS384, and RS512 client assertions through one provider-neutral adapter.
- `query-engine`: Read resource and scope attributes in expressions applied to metric data points, so data point attributes can be set or filtered from them. ([#3722](https://github.com/open-telemetry/otel-arrow/issues/3722))
  Resource and scope struct fields, and mutation of resource and scope attributes, remain unsupported for data points.

### :toolbox: Bug fixes :toolbox:

- `observability`: Fix silent loss of internal log message bodies when they overflow the encoding buffer. ([#1746](https://github.com/open-telemetry/otel-arrow/issues/1746))
  A bare &str log message body that overflowed the encoding buffer was
  silently dropped in full with no truncation marker. It now truncates with
  a "[...]" suffix, like Debug-formatted bodies and attribute fields already
  did.

- `pipeline`: OTAP exporter now emits a permanent NACK for a permanently rejected batch (e.g. a gRPC INVALID_ARGUMENT batch status), so a retry processor no longer resends data the server cannot accept ([#1921](https://github.com/open-telemetry/otel-arrow/issues/1921))
  The OTLP gRPC exporter now reports OUT_OF_RANGE failures as `unavailable` instead of `rejected`, matching its retryable handling.
- `query-engine`: Prevent conditional pipelines from duplicating shared scope and resource attributes. ([#4277](https://github.com/open-telemetry/otel-arrow/issues/4277))
  Conditional branches retain unchanged shared metadata once and split parent groups when scope or resource attributes diverge.
- `query-engine`: Query engine execution now validates the signal type of the batch it receives. ([#4070](https://github.com/open-telemetry/otel-arrow/issues/4070))

<!-- previous-version -->

## v0.60.0

### :rocket: New components :rocket:

- `pipeline`: Add an opt-in Oracle receiver that polls a composite watermark and checkpoints acknowledged OTLP logs. ([#4163](https://github.com/open-telemetry/otel-arrow/issues/4163), [#3918](https://github.com/open-telemetry/otel-arrow/issues/3918))
  Enable the oracle build feature. Requires retained immutable rows and a unique, commit-visible timestamp/integer cursor.
  Polling binds the discovered Oracle cursor type; use a matching composite index.
  Transient failures retry locally; permanent downstream rejection pauses by default.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4256](https://github.com/open-telemetry/otel-arrow/issues/4256), [#4257](https://github.com/open-telemetry/otel-arrow/issues/4257), [#4259](https://github.com/open-telemetry/otel-arrow/issues/4259), [#4260](https://github.com/open-telemetry/otel-arrow/issues/4260), [#4266](https://github.com/open-telemetry/otel-arrow/issues/4266))
- `engine`: Add a SASL credential provider capability for username and password authentication. ([#4157](https://github.com/open-telemetry/otel-arrow/issues/4157))
- `pipeline`: The batch processor now forwards requests already between min_size and max_size unchanged instead of re-batching them, and accepts min_size 0. ([#2115](https://github.com/open-telemetry/otel-arrow/issues/2115))
  An unset min_size still defaults to max_size. Requests of at least min_size are
  no longer merged with smaller buffered data and may be sent ahead of it. Set
  min_size equal to max_size for uniform batches, or min_size 0 to only split
  oversized requests. New metric: passthrough.batches.

- `query-engine`: Rename and delete attribute operations now work inside `apply data_points { ... }` metric pipelines. ([#4213](https://github.com/open-telemetry/otel-arrow/issues/4213))
- `query-engine`: Support assigning to nested attribute paths on metric data points ([#4215](https://github.com/open-telemetry/otel-arrow/issues/4215))

### :toolbox: Bug fixes :toolbox:

- `engine`: Cancel pending processor work when the shutdown deadline expires, preventing delayed sends to closed downstream channels. ([#4141](https://github.com/open-telemetry/otel-arrow/issues/4141))
  Graceful processing continues until the deadline. Forced shutdown may discard unfinished batches and final processor metrics; it does not wait for asynchronous processor handlers to complete.
- `pipeline`: Geneva exporter now marks NACKs permanent for errors a retry can never fix, so retry processors stop retrying them ([#4238](https://github.com/open-telemetry/otel-arrow/issues/4238))
  Malformed payloads and non-retryable rejections fail fast. Request timeouts,
  throttling, and missing agent-fed account groups remain retryable. Mixed
  upload failures retain retries if any failure is transient. Exporter
  credential and routing failures are not reported as invalid incoming telemetry.

- `pipeline`: Fix Geneva On Behalf Of processing so log and span fields remain top-level and Azure Monitor resource logs route correctly ([#4238](https://github.com/open-telemetry/otel-arrow/issues/4238))
  Updates geneva-uploader from 0.8.0 to 0.8.1. No configuration changes are required.
- `query-engine`: Fixes possible execution error when processing OTAP attributes due to optional columns causing the column order to change between batches. ([#4152](https://github.com/open-telemetry/otel-arrow/issues/4152))

<!-- previous-version -->

## v0.59.0

### :rocket: New components :rocket:

- `pipeline`: Add the `flat_file_api_key_auth` extension, an `ApiKeyProvider` backed by a flat file. ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  Feature `flat-file-api-key-auth`, URN
  `urn:otel:extension:flat_file_api_key_auth`. The extension supports inline or
  file-backed API keys, configurable attributes, and periodic file rotation.

### :bulb: Enhancements :bulb:

- `observability`: The OTLP HTTP exporter reports degradation, periodic failure summaries, and confirmed recovery instead of logging each failed export. ([#4148](https://github.com/open-telemetry/otel-arrow/issues/4148))
  Existing OTLP HTTP error event names are preserved, with 60-second summaries and a recovery event after 30 failure-free seconds. Log frequency decreases; use failure metrics for rates. Retry behavior is unchanged.
- `otap`: Validate that an OTLP exporter mTLS client certificate and private key match, failing fast on a mismatch ([#4160](https://github.com/open-telemetry/otel-arrow/issues/4160))
  Applies to both the OTLP/gRPC and OTLP/HTTP exporters. A configured client
  certificate and key that come from different key pairs are now rejected when
  the client is built, instead of failing later at connection time.

- `pdata`: Optimize OTAP batch concatenation by fusing reindexing, casting, and concatenation together. ([#4170](https://github.com/open-telemetry/otel-arrow/issues/4170))
  Speeds up OTAP batch concatenation by up to 78% by fusing reindexing, casting, and
  concatenation together which allows for constructing the final column data for a
  batch in place and in one pass.

- `pipeline`: Add a dimensional counter for input metric records observed by the temporal reaggregation processor. ([#2942](https://github.com/open-telemetry/otel-arrow/issues/2942))
  The counter reports metric type, temporality, and whether each record is aggregable. Records without metric data are excluded.
- `query-engine`: Adds support for filtering metric data points by attribute and assigning data point attributes. ([#3722](https://github.com/open-telemetry/otel-arrow/issues/3722))
- `query-engine`: Supports reading scalar leaves from nested serialized map and array attributes in transform expressions. ([#4043](https://github.com/open-telemetry/otel-arrow/issues/4043))
- `query-engine`: Add scale_metric to multiply metric values by a positive factor and optionally update units. ([#4203](https://github.com/open-telemetry/otel-arrow/issues/4203))
  Exponential histograms return an unsupported error because arbitrary scaling cannot be represented exactly.

### :toolbox: Bug fixes :toolbox:

- `engine`: Return 200 immediately on shutdown when observed state store has no pipelines ([#3465](https://github.com/open-telemetry/otel-arrow/issues/3465))
  Fix `POST /api/v1/groups/shutdown?wait=true` incorrectly timing out with 504 when the observed state store is empty. An empty snapshot is now treated as all-terminated while verifying no controller lifecycle operations are pending.
- `observability`: Replace OTLP exporter auth refresh-failure counters with authentication readiness up/down counters. ([#4077](https://github.com/open-telemetry/otel-arrow/issues/4077))
  The new counters report 0 when authenticated progress is unavailable and 1
  when it is possible. HTTP 401 and gRPC UNAUTHENTICATED message failures
  remain reported by the existing exporter failure metrics.
- `otap`: Return an error from the OTAP decoder when a payload decodes to no record batch, instead of silently dropping it while the batch still reports success ([#4212](https://github.com/open-telemetry/otel-arrow/issues/4212))
  consume_bar now returns RecordBatchNotFound for such a payload, which previously fell into an empty else arm that dropped the record and still returned success
- `pipeline`: The batch processor no longer acknowledges a request before all of its data is sent when part of it is held back for the next batch. ([#4187](https://github.com/open-telemetry/otel-arrow/issues/4187))
  A downstream failure of the held-back data is now reported back to the
  original request instead of being lost.

<!-- previous-version -->

## v0.58.0

### :stop_sign: Breaking changes :stop_sign:

- `engine`: `AgentFedCredentialProvider` capability now supports a stream API for fetching
credentials, allowing for more efficient and continuous credential retrieval
in scenarios where credentials may change over time.
 ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  Migration: Implementation of this change requires updating any existing usage
  of the `AgentFedCredentialProvider` to utilize the new `credential_stream`
  API.

- `pipeline`: Replace resource validator outcome counters with a validation failure metric partitioned by error.type. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Use engine-owned node.input metrics for success, refusal, and failure counts. Use processor.resource_validator.failures for validation failure reasons.

### :rocket: New components :rocket:

- `pipeline`: Add the `flat_file_user_pass_auth` extension, a `BasicAuthProvider` backed by flat files. ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  Feature `flat-file-user-pass-auth`, URN
  `urn:otel:extension:flat_file_user_pass_auth`. This extension provides a
  `BasicAuthProvider` that can be used in pipelines to authenticate users based
  on a configured username and an inline or file-backed password.

- `pipeline`: Add a dedicated log parser processor for configurable regex, JSON, and headerless CSV parsing of framed log bodies. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
  Map body, RFC 3339 event time, and severity atomically while preserving malformed records, provenance, and delivery completion. Bound input and scratch memory, avoid duplicate storage for repeated values, reject capacity overflows without partial output, and keep large batches responsive.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4120](https://github.com/open-telemetry/otel-arrow/issues/4120), [#4173](https://github.com/open-telemetry/otel-arrow/issues/4173), [#4174](https://github.com/open-telemetry/otel-arrow/issues/4174), [#4175](https://github.com/open-telemetry/otel-arrow/issues/4175), [#4176](https://github.com/open-telemetry/otel-arrow/issues/4176), [#4184](https://github.com/open-telemetry/otel-arrow/issues/4184))
- `engine`: Support conditional composite entries in named transport header propagation. ([#4135](https://github.com/open-telemetry/otel-arrow/issues/4135))
  Composite header bindings now propagate only when every configured transport_header_match condition has an exact matching captured value.

- `engine`: Add policies.context.entries configuration for composite context entries. ([#3925](https://github.com/open-telemetry/otel-arrow/issues/3925))
- `engine`: Add optional engine.state_dir for a secure, durable absolute state root on Linux. ([#2844](https://github.com/open-telemetry/otel-arrow/issues/2844))
  The setting has no default and requires restart to change. Configuring it on other platforms fails startup. Legacy journald and scraper checkpoints are not automatically migrated or relocated.

- `observability`: Allow receiver and exporter local duration metrics to select basic, normal, or detailed aggregation per node. ([#3670](https://github.com/open-telemetry/otel-arrow/issues/3670))
- `pdata`: OTAP timestamp columns are now required to be in nanoseconds with a time zone
set to either 'UTC', '+00:00', or no timezone. In the future no timezone will also be rejected.
 ([#2369](https://github.com/open-telemetry/otel-arrow/issues/2369))
  Timestamps remain nanoseconds since the Unix epoch; only the time zone
  annotation changes. Received data that omits the time zone is still accepted
  and read as UTC, so upgrading senders and receivers in any order is safe.

- `pdata`: Optimize the schema selection part of the otap concatenation kernel. ([#4150](https://github.com/open-telemetry/otel-arrow/issues/4150))
  Optimize the schema selection part of the otap concatenation kernel by making it
  schema aware and reducing a few sources of allocations e.g. replacing BTreeMaps
  with fixed size slices to hold field index information.

- `pipeline`: Support `BasicAuthProvider` and `ApiKeyProvider` capabilities in OTLP exporters. Support `AgentFedCredentialProvider` capability in gRPC OTLP exporter. ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  Adds support for the `BasicAuthProvider` and `ApiKeyProvider` capabilities in
  OTLP exporters (HTTP & gRPC). Adds support for `AgentFedCredentialProvider`
  capability in gRPC OTLP exporter (already supported by HTTP).

- `pipeline`: Allow the Syslog CEF receiver to ingest RFC 6587 octet-counted TCP messages. ([#4098](https://github.com/open-telemetry/otel-arrow/issues/4098))
  Configure TCP framing as `newline` or `octet_counting`. Existing configurations continue to use newline framing by default.
- `query-engine`: Adds basic support for filtering metric datapoints to transform processor. ([#3722](https://github.com/open-telemetry/otel-arrow/issues/3722))

### :toolbox: Bug fixes :toolbox:

- `engine`: Fix Quiver silently skipping new telemetry after completed segments were cleaned up and the process restarted. ([#4024](https://github.com/open-telemetry/otel-arrow/issues/4024))
  On restart, new segments are now numbered above every segment still referenced by saved subscriber progress, so stale acknowledgements can no longer mark new data as delivered.

- `otap`: Decode Map and Slice attributes in the OTAP views. The `ser` column is now read as CBOR, so `as_kvlist` and `as_array` return the real entries instead of an empty value. ([#4117](https://github.com/open-telemetry/otel-arrow/issues/4117))
  The reader walks the CBOR buffer zero-copy, mirroring the OTLP RawAnyValue byte view, and handles both indefinite and definite-length maps and arrays.

- `otap`: Reload receiver client CA files mounted from Kubernetes Secrets and ConfigMaps when `watch_client_ca` is enabled. ([#4165](https://github.com/open-telemetry/otel-arrow/issues/4165))
  The watcher now rechecks the configured path on any change in its directory, and retries
  reloads that were deferred, failed, or found the path missing, even without a new file event.

- `otap`: Decode omitted scalar attribute columns as their type default, so int, double, bool, string and bytes read back as 0, 0.0, false, empty string and empty bytes instead of Empty ([#4111](https://github.com/open-telemetry/otel-arrow/issues/4111))
- `otap`: Read the span id column optionally so a spans-only OTAP batch that omits the id column ingests instead of failing the whole view build ([#4115](https://github.com/open-telemetry/otel-arrow/issues/4115))
- `otap`: Decode Map and Slice log record bodies from the CBOR ser column instead of returning Empty, so structured log bodies are no longer silently dropped in the OTAP views. ([#4106](https://github.com/open-telemetry/otel-arrow/issues/4106))
- `otap`: Produce the smallest valid OTAP parent ID column type for the decoded parent_id, sizing the dictionary key to its cardinality and using a primitive array only when the IDs overflow a u16 key ([#4143](https://github.com/open-telemetry/otel-arrow/issues/4143))

<!-- previous-version -->

## v0.57.0

### :stop_sign: Breaking changes :stop_sign:

- `observability`: Replace OTLP receiver and exporter telemetry with shared node-boundary metrics. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Update dashboards and alerts from `receiver.otlp.requests.started/completed/payload_size`, `receiver.otlp.rejections.requests`, and `exporter.exports.*` to `receiver.otlp.requests.accepted/rejected`, `receiver.received.*`, `receiver.processing.duration`, and `exporter.attempted.*`.

- `observability`: Align Azure Monitor exporter metrics with shared per-attempt telemetry and outcome-partitioned terminal batch metrics. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: `exports.{items,messages,bytes}` become per-attempt `exporter.attempted.{items,messages,payload.size,duration}`. `exports.batches` becomes `exporter.azure_monitor.batches`; exporter batch sizes are partitioned by `signal`/`outcome`; 4xx are `refused`.

- `observability`: Align filter processor metrics with universal node telemetry ([#3053](https://github.com/open-telemetry/otel-arrow/issues/3053), [#3649](https://github.com/open-telemetry/otel-arrow/issues/3649))
  Migration: Rename `processor.filter.pdata.dropped.items` to
  `processor.filter.dropped.items`. Use `node.input.messages` for received
  batches and `node.output.items` for kept items.

- `pipeline`: Modernize Geneva exporter metrics with shared attempt telemetry and bounded signal, outcome, error, and skip attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530), [#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Replace `otap.exporter.geneva` queries with `exporter.attempted` and `exporter.geneva.*`. Use `runtime_metrics: normal` or `detailed`, or opt in per node with `policies.telemetry`. Durations now use seconds.

- `pipeline`: Migrated journald receiver telemetry from flat counters to dimensioned metric populations with enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update dashboards to use dimensioned metrics: lifecycle.transitions, acknowledgements.responses, checkpoints.commits, source.events, and output.*.
- `pipeline`: Add Cargo features that group related core and contrib nodes while preserving the complete default build. ([#4085](https://github.com/open-telemetry/otel-arrow/issues/4085))
  Migration: Consumers using `otel-arrow-dfe-core-nodes` with `default-features = false` must enable `core-nodes` for the previous complete set or select features such as `otlp`, `durable-buffer`, and `parquet`.
- `pipeline`: Replace Syslog CEF component counters with shared receiver lifecycle metrics. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Replace `receiver.syslog_cef.received.items` with `receiver.received.messages`. `forwards.items` has no exact replacement. Use `node.output.items` for Ack/Nack outcomes (enable detailed runtime metrics or `item_counts`), or `channel.sender.messages` for immediate batch send results.

- `pipeline`: Migrated topic receiver telemetry from flat counters to dimensioned metric populations with enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update queries for dimensioned metrics: forward -> `forward.messages{outcome}`, lag -> `lag.events{event.type}`, bridge -> `bridge.controls{control, result}`. Units for forward metrics and lagged_messages changed from `{item}` to `{message}`.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#4062](https://github.com/open-telemetry/otel-arrow/issues/4062), [#4118](https://github.com/open-telemetry/otel-arrow/issues/4118))
- `engine`: Improve transport-header capture and propagation while preserving configured name casing. ([#3919](https://github.com/open-telemetry/otel-arrow/issues/3919), [#4008](https://github.com/open-telemetry/otel-arrow/issues/4008))
  New original-name requirements need an engine restart. Compatible pipelines can update live while preserving the initial representation and stored-name spelling.
- `otap`: Implement resource and scope name, version, schema_url, and dropped_attributes_count in the OTAP logs view, reading each from its group's representative row in O(1) ([#3993](https://github.com/open-telemetry/otel-arrow/issues/3993))
- `otap`: Allow OTLP receivers to store selected verified authorization claims in typed pdata context entries. ([#3920](https://github.com/open-telemetry/otel-arrow/issues/3920))
  Configure policies.authorized_identity with claim and store_as fields. Missing claims are omitted, and multi-valued claims preserve their values.

- `otap`: Re-export the `arrow` crate from pdata as `otel_arrow_dfe_pdata::arrow` so downstream code can build against the exact Arrow version pdata uses ([#4078](https://github.com/open-telemetry/otel-arrow/issues/4078))
- `pipeline`: Kafka receiver now suffixes a configured group.instance.id with the pipeline deployment generation so a new pipeline instance is a distinct static member during a live-reconfiguration cutover. ([#3959](https://github.com/open-telemetry/otel-arrow/issues/3959))
  The resolved group.instance.id is now base-g<generation> (and -<core> on multi-core pipelines), so a new-generation instance's join is not fenced as a duplicate static member of the draining old instance.

### :toolbox: Bug fixes :toolbox:

- `dependencies`: Reject TLS 1.3 handshake messages received at the wrong encryption level by updating rustls to 0.23.45 (RUSTSEC-2026-0285). ([#4069](https://github.com/open-telemetry/otel-arrow/issues/4069))
- `pdata`: Fix OTLP to OTAP conversion panic for exemplars with no timestamp ([#4056](https://github.com/open-telemetry/otel-arrow/issues/4056))
  OTLP metrics data containing exemplars with no timestamp set now
  converts to OTAP successfully instead of failing.
- `pdata`: Prevent pipeline panic when exporting attributes whose dictionary-encoded value columns have null rows with stale physical keys. ([#4073](https://github.com/open-telemetry/otel-arrow/issues/4073))
  Transport-optimized encoding used raw physical dictionary keys for null slots as indices, causing an intermittent index-out-of-bounds panic during export serialization. Null rows now use a safe sentinel rank.
- `pipeline`: Kafka exporter shutdown no longer stalls past the deadline when ack/nack completions are not consumed ([#3959](https://github.com/open-telemetry/otel-arrow/issues/3959))
  On shutdown the exporter now bounds each in-flight ack/nack report by the deadline and purges the producer, so a full completion channel cannot block termination. Abandoned reports are logged; every in-flight send is still accounted.

<!-- previous-version -->

## v0.56.0

### :stop_sign: Breaking changes :stop_sign:

- `engine`: Rename node completion duration and make node telemetry measurements independently selectable. ([#3881](https://github.com/open-telemetry/otel-arrow/issues/3881))
  Migration: Query `node.completion.duration` instead of `node.input.duration` and `node.output.duration`. Per-node message, completion, duration, item, and size opt-ins now work at every runtime metric level.

- `pipeline`: Add shared receiver and exporter boundary metrics, make component duration opt-in, and migrate console exports to exporter.attempted. ([#3822](https://github.com/open-telemetry/otel-arrow/issues/3822))
  Migration: Query `processor.compute.duration` by `outcome` in seconds. Enable optional component measurements with detailed metrics or per-node telemetry policies. Adopt `receiver.received`, `receiver.processing`, and `exporter.attempted` for component boundaries.

### :bulb: Enhancements :bulb:

- `engine`: Allow extensions to be declared in the engine observability pipeline. ([#4035](https://github.com/open-telemetry/otel-arrow/issues/4035))
- `engine`: Publish the public admin API SDK as the `otel-arrow-dfe-admin-api` crate on crates.io. ([#4038](https://github.com/open-telemetry/otel-arrow/issues/4038))
- `observability`: Allow flow compute duration metrics to select basic, normal, or detailed distribution aggregation. ([#3670](https://github.com/open-telemetry/otel-arrow/issues/3670))
  Basic exports a bucketless histogram for compatibility and lower cost. Normal remains the default, while detailed provides higher-resolution exponential histogram buckets.
- `pipeline`: Add event_ids filtering to the ETW receiver for manifest-based providers ([#3895](https://github.com/open-telemetry/otel-arrow/issues/3895))
  Named providers that resolve to a registered ETW manifest accept an
  event_ids allow-list (up to 64 unique IDs) filtered server-side by ETW.
  Rejected for name-hash (TraceLogging/EventSource), classic MOF/WMI, and
  literal GUID providers, where ETW cannot guarantee the filter is applied.

- `pipeline`: Add agent-fed bearer-token authentication to the OTLP/HTTP exporter. ([#3275](https://github.com/open-telemetry/otel-arrow/issues/3275))
  Bind `agent_fed_credential_provider` to use host-managed rotating credentials. Existing bearer-provider and unauthenticated configurations are unchanged.

### :toolbox: Bug fixes :toolbox:

- `pipeline`: Preserve partition processor Nack payloads for interested upstreams and report transient only when all downstream Nacks are transient. ([#4016](https://github.com/open-telemetry/otel-arrow/issues/4016))

<!-- previous-version -->

## v0.55.0

### :stop_sign: Breaking changes :stop_sign:

- `all`: Raise the minimum supported Rust version for OTAP Dataflow from 1.87 to 1.88. ([#1340](https://github.com/open-telemetry/otel-arrow/issues/1340))
  Migration: Upgrade the Rust toolchain used to build OTAP Dataflow to Rust 1.88 or newer.

### :rocket: New components :rocket:

- `engine`: Add the `BasicAuthProvider` capability.
 ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  A capability for feeding Basic Auth credentials into components (typically
  used for authorization) retrieved via extensions. Credentials are treated as
  secrets and may be accompanied by optional expiration.

### :bulb: Enhancements :bulb:

- `all`: Publish otap, core-nodes, contrib-nodes, and contrib-extensions as versioned crates.io packages. ([#1340](https://github.com/open-telemetry/otel-arrow/issues/1340))
- `dependencies`: Upgrade various Rust dependencies. ([#4012](https://github.com/open-telemetry/otel-arrow/issues/4012), [#4013](https://github.com/open-telemetry/otel-arrow/issues/4013), [#4015](https://github.com/open-telemetry/otel-arrow/issues/4015))
- `engine`: Add TLS and mTLS support to the OpAMP controller extension WebSocket client. ([#3884](https://github.com/open-telemetry/otel-arrow/issues/3884))
  The OpAMP extension now accepts a `tls` configuration block with support for
  CA trust (inline PEM or file), client certificate authentication (mTLS), and
  system CA trust pool. Endpoints must use the `wss://` scheme when TLS is enabled.

- `observability`: Internal telemetry logs batching ([#1902](https://github.com/open-telemetry/otel-arrow/issues/1902))
  Configure internal telemetry receiver `logs.otlp.min_size`, `logs.otlp.max_size`, and `logs.otlp.sizer`, plus `logs.max_batch_duration`; defaults are 64 KiB, 2 MiB, bytes, and 200 ms.

- `pipeline`: Add Syslog decoding for Kafka log topics, including RFC 3164, RFC 5424, and embedded CEF messages. ([#3837](https://github.com/open-telemetry/otel-arrow/issues/3837))
  Set a logs signal encoding to `syslog`, or use a `MessageFormat: syslog` Kafka header. Each Kafka record must contain one complete Syslog message.

### :toolbox: Bug fixes :toolbox:

- `engine`: Live pipeline reconciliation no longer fails when a runtime finishes forced shutdown just after its graceful drain deadline. ([#3266](https://github.com/open-telemetry/otel-arrow/issues/3266))
  The drain timeout still bounds graceful processing. The controller now allows a separate bounded window for forced runtime and extension shutdown to report completion.
- `observability`: Honor `RUST_LOG` when `engine.telemetry.logs.level` is omitted, while applying an explicit level before pipelines start. ([#3996](https://github.com/open-telemetry/otel-arrow/issues/3996))
  Log level precedence is explicit configuration, then startup `RUST_LOG`, then the built-in default. Removing an explicit level during reconciliation restores the startup fallback.
- `pdata`: Return the input batch unchanged instead of panicking when `upsert_attributes` is called with no upserts ([#3987](https://github.com/open-telemetry/otel-arrow/issues/3987))
  An assignment whose source attributes are all absent from the batch resolves to zero
  upserts, and the transform then indexed an empty slice. This panicked the pipeline task
  while the process stayed healthy.

- `pipeline`: OTAP exporter shutdown now NACKs the batch already sent to the server when a streaming request is still opening. ([#2720](https://github.com/open-telemetry/otel-arrow/issues/2720), [#3870](https://github.com/open-telemetry/otel-arrow/issues/3870))
  A known gap remains when many batches are queued while the stream is still
  opening: a batch already pulled off the queue but not yet correlated can
  still be dropped on shutdown without a NACK. Issue #3870 tracks closing
  this remaining gap.

- `pipeline`: Reject invalid traffic generator receiver settings during configuration loading and live reconfiguration by validating max_batch_size to be strictly positive and preventing all-zero-weight config. ([#3569](https://github.com/open-telemetry/otel-arrow/issues/3569))
  Invalid settings now produce an invalid-user-configuration error before the receiver starts.
- `query-engine`: Fix invalid ID column encoding when inserting new attributes when no prior attributes existed ([#3985](https://github.com/open-telemetry/otel-arrow/issues/3985))

<!-- previous-version -->

## v0.54.1

### :rocket: New components :rocket:

- `engine`: Add the `ApiKeyProvider` capability.
 ([#3901](https://github.com/open-telemetry/otel-arrow/issues/3901))
  A capability for feeding API Keys into components (typically used for
  authorization) retrieved via extensions. API Key values are treated as secrets
  and may be accompanied by optional attributes and/or expiration.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3947](https://github.com/open-telemetry/otel-arrow/issues/3947), [#3960](https://github.com/open-telemetry/otel-arrow/issues/3960))
- `engine`: Allow broadcast topics to require Ack consensus from `all` eligible subscribers ([#2252](https://github.com/open-telemetry/otel-arrow/issues/2252))
  Set `broadcast.ack_mode: all` with `on_lag: disconnect` and `ack_propagation.mode: auto` on a broadcast-only topic.
  Upstream Ack waits for every eligible subscriber; zero subscribers, a required Nack, or disappearance Nacks upstream.

- `pipeline`: The OTLP receiver can now require a bearer token on OTLP/gRPC and OTLP/HTTP requests by binding the `bearer_token_authorizer` capability. ([#3878](https://github.com/open-telemetry/otel-arrow/issues/3878))
  Tokens are checked before the request payload is read. Authentication failures return
  UNAUTHENTICATED/HTTP 401, denials return PERMISSION_DENIED/HTTP 403, and an authorizer that
  cannot reach a decision fails closed with UNAVAILABLE/HTTP 503. Receivers without the binding
  are unchanged.

- `query-engine`: Add capability to cast expression evaluation results to specific primitive type in OPL and OTAP query engine ([#3972](https://github.com/open-telemetry/otel-arrow/issues/3972))
- `query-engine`: Add `now` scalar UDF to OTAP query engine. ([#3967](https://github.com/open-telemetry/otel-arrow/issues/3967))

<!-- previous-version -->

## v0.54.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Migrated temporal reaggregation processor telemetry from three flat counters to three dimensioned metric populations: `operations`, `failures{error.type}`, and `flushes{outcome,reason}`. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration:
    - flushes_timer -> flushes{reason="timer"}
    - flushes_overflow -> flushes{reason=~"id_overflow|stream_cardinality_exceeded"}
    - batches_rejected -> failures{error.type=~"view_creation|id_overflow|stream_cardinality_exceeded"}
    Note: `flushes` counts non-empty attempts.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3947](https://github.com/open-telemetry/otel-arrow/issues/3947))
- `engine`: Publish the telemetry, state, engine, admin, and controller crates as versioned crates.io packages. ([#1340](https://github.com/open-telemetry/otel-arrow/issues/1340))
- `otap`: Avoid quadratic resource and scope scans in the OTAP trace view by resolving each resource's and scope's representative row from the pre-computed row group ([#3936](https://github.com/open-telemetry/otel-arrow/issues/3936))
- `otap`: Avoid quadratic resource and scope scans in the OTAP metrics view by resolving each resource's and scope's representative row from the pre-computed row group ([#3964](https://github.com/open-telemetry/otel-arrow/issues/3964))

<!-- previous-version -->

## v0.53.0

### :stop_sign: Breaking changes :stop_sign:

- `pipeline`: Kafka receivers now replay transient NACKs by default in manual-commit mode and publish lifecycle metrics under receiver.kafka.messages. ([#3505](https://github.com/open-telemetry/otel-arrow/issues/3505))
  Replay is partition-local, uses capped backoff, and may duplicate records.
  Migration: Set transient_nack.mode: commit_and_skip to keep advancing offsets. Rename receiver.messages.{started,completed,bytes} queries to receiver.kafka.messages.{started,completed,payload_size}.

- `pipeline`: Correct durable-buffer retention metrics to report only unresolved logical loss. ([#3892](https://github.com/open-telemetry/otel-arrow/issues/3892))
  Migration: replace processor.durable_buffer.loss.segments with processor.durable_buffer.reclaimed.segments, and use reclaimed.bytes for physical storage. loss.bytes now reports logical payload bytes.

### :rocket: New components :rocket:

- `query-engine`: Publish the data-engine expression, parser-abstractions, KQL parser, and recordset crates to crates.io as otel-arrow-contrib-data-engine-* (experimental, pre-1.0). ([#3916](https://github.com/open-telemetry/otel-arrow/issues/3916), [#1340](https://github.com/open-telemetry/otel-arrow/issues/1340))
  These crates were renamed from data_engine_expressions, data_engine_parser_abstractions, data_engine_kql_parser, and data_engine_recordset. Update any path dependency or import that used the old names.

### :bulb: Enhancements :bulb:

- `all`: Publish additional OTAP Dataflow crates to crates.io for use as versioned dependencies. ([#1340](https://github.com/open-telemetry/otel-arrow/issues/1340))
- `dependencies`: Upgrade various Rust dependencies. ([#3948](https://github.com/open-telemetry/otel-arrow/issues/3948))
- `otap`: OTLP receivers now return HTTP 400 / gRPC INVALID_ARGUMENT for permanent client-caused rejections instead of a retryable 503 / UNAVAILABLE. ([#3826](https://github.com/open-telemetry/otel-arrow/issues/3826))
  Applies only when the OTLP receiver is configured with wait_for_result: true (default false); otherwise it responds before the pipeline NACK is seen. Transient failures still map to 503 / UNAVAILABLE and permanent server-side failures to 500 / INTERNAL.

- `pipeline`: OTLP HTTP exporter now reads bounded (4 KiB) error response bodies to include diagnostic information in export failures, preventing indefinite buffering from unresponsive backends. ([#3902](https://github.com/open-telemetry/otel-arrow/issues/3902))
- `pipeline`: Add `exhaustion_action` option to the retry processor to control the final NACK when retries stop. ([#3927](https://github.com/open-telemetry/otel-arrow/issues/3927))
  Defaults to `propagate_transient`, which leaves the final NACK unchanged.
  Set `mark_permanent` to force the final NACK to be permanent to notify
  upstream nodes

### :toolbox: Bug fixes :toolbox:

- `engine`: Nodes now report an error when a bound capability does not support the requested execution model. ([#3883](https://github.com/open-telemetry/otel-arrow/issues/3883))
- `engine`: Increase the size allowed for log messages to avoid truncating important error information ([#3900](https://github.com/open-telemetry/otel-arrow/issues/3900))
- `observability`: Honor the shutdown deadline when draining internal logs into a backpressured observability pipeline. ([#3843](https://github.com/open-telemetry/otel-arrow/issues/3843))
- `pipeline`: Include the Azure Monitor response body in unexpected HTTP status errors ([#3921](https://github.com/open-telemetry/otel-arrow/issues/3921))
- `pipeline`: Azure Monitor exporter now permanently rejects empty batches instead of allowing them to be retried. ([#3891](https://github.com/open-telemetry/otel-arrow/issues/3891))
- `pipeline`: Corrects population of Nack permanent flag and payload in transform processor ([#3904](https://github.com/open-telemetry/otel-arrow/issues/3904))
- `pipeline`: Prevent the transform processor from forwarding empty output when every signal item is filtered or routed. ([#3891](https://github.com/open-telemetry/otel-arrow/issues/3891))

<!-- previous-version -->

## v0.52.0

### :stop_sign: Breaking changes :stop_sign:

- `all`: Rename OTAP Dataflow Engine Cargo packages from `otap-df-*` to `otel-arrow-dfe-*`. ([#1848](https://github.com/open-telemetry/otel-arrow/issues/1848))
  Migration: Update Git or path dependency names and `cargo -p` selectors to `otel-arrow-dfe-*`, and change Rust imports from `otap_df_*` to `otel_arrow_dfe_*`.

- `engine`: Rename node and flow metric scopes to input/output, add flow messages and size, and report durations as seconds histograms. ([#2884](https://github.com/open-telemetry/otel-arrow/issues/2884))
  Migration: update node and flow scope selectors and flow metric configuration values from consumed/produced to input/output.

- `observability`: Use component-specific `InstrumentationScope.name` values for internal logs, enabling more targeted log-level filters. ([#3738](https://github.com/open-telemetry/otel-arrow/issues/3738))
  Component scopes are derived from URNs: `urn:otel:processor:transform` becomes `otel.processor.transform`. Migration: update scope-name queries and `engine.telemetry.logs.level` directives; package filters no longer select component events.

- `pipeline`: Align exporter and Kafka metrics with bounded attributes, end-to-end latency, wire-byte terminology, and actionable failure categories. ([#2884](https://github.com/open-telemetry/otel-arrow/issues/2884), [#3300](https://github.com/open-telemetry/otel-arrow/issues/3300), [#3649](https://github.com/open-telemetry/otel-arrow/issues/3649))
  Migration: Rename `exporter.pdata.exports.*` to `exporter.exports.*`; Kafka ingress to `receiver.kafka.consumer.records.*`; admitted lifecycle to `receiver.messages.*`. Export duration is seconds and excludes Ack/Nack. OTLP/OTAP failures add bounded `error.type` counters.

- `pipeline`: kafka_exporter: add an allow_auto_create_topics setting (default true, for parity with the Go Kafka exporter) that is always written to the producer config as allow.auto.create.topics. ([#3509](https://github.com/open-telemetry/otel-arrow/issues/3509))
  The value is always emitted and overrides any producer_config entry for
  allow.auto.create.topics. Migration: to keep default-deny (recommended when a
  client-controlled routing header selects the topic), set
  allow_auto_create_topics: false.

- `pipeline`: Remove duplicate fanout counters and identify timeout metrics by configured destination and signal. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Enable runtime_metrics: normal because the default basic level omits replacement node metrics. Use node.input for fanout outcomes, rename in_flight to active, and group timed_out by destination and signal.

- `pipeline`: Consolidate OTAP receiver and exporter metrics into bounded signal, outcome, and rejection error dimensions. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  Migration: Replace legacy OTAP metric queries with the documented `receiver.otap.*`, shared `exporter.exports`, and OTAP-specific `exporter.otap.*` names. Durations now use seconds (`s`) and exponential histograms; the `.p50`, `.p90`, and `.p99` gauges were removed.

- `pipeline`: Parquet Azure storage now authenticates through a bound bearer_token_provider extension. ([#3356](https://github.com/open-telemetry/otel-arrow/issues/3356))
  Migration: Remove auth and storage_scope from Parquet Azure storage config. Bind an azure_identity_auth extension configured with the Azure Storage scope.
- `pipeline`: Route Geneva events to logical account groups and their current primary upload monikers. ([#3579](https://github.com/open-telemetry/otel-arrow/issues/3579))
  Migration: Add `account_routing.default_group` to every Geneva exporter config. Add optional destination event/table overrides under `account_routing.events`.
- `pipeline`: Refactor syslog_cef_receiver metrics to align with otlp_receiver telemetry. ([#3748](https://github.com/open-telemetry/otel-arrow/issues/3748))
  Migration: Replaces received_logs_*, tcp_connections_*, tls_handshake_failures with received, forwards, rejections, truncations, connections, and transport metric sets.

### :rocket: New components :rocket:

- `pipeline`: Add the `k8s_service_account_token_auth` extension to authenticate Kubernetes service-account tokens and admit them by allow-list or RBAC. ([#3494](https://github.com/open-telemetry/otel-arrow/issues/3494))
  Admission keys off the audience `TokenReview` confirms, so an identity is
  only trusted for its confirmed audience. Kubernetes review calls have a
  configurable timeout, and concurrent requests for one token share both
  successful and failed review results.

- `pipeline`: Add an experimental multi-signal file exporter for newline-delimited OTLP JSON capture and replay. ([#3773](https://github.com/open-telemetry/otel-arrow/issues/3773))
  Configure exporter:file with an absolute path containing {signal}, {core_id}, and {generation}. The initial release supports logs, metrics, and traces.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3778](https://github.com/open-telemetry/otel-arrow/issues/3778), [#3779](https://github.com/open-telemetry/otel-arrow/issues/3779), [#3780](https://github.com/open-telemetry/otel-arrow/issues/3780), [#3781](https://github.com/open-telemetry/otel-arrow/issues/3781), [#3786](https://github.com/open-telemetry/otel-arrow/issues/3786), [#3866](https://github.com/open-telemetry/otel-arrow/issues/3866), [#3867](https://github.com/open-telemetry/otel-arrow/issues/3867), [#3868](https://github.com/open-telemetry/otel-arrow/issues/3868), [#3869](https://github.com/open-telemetry/otel-arrow/issues/3869))
- `engine`: Add graceful OS signal handling to the Dataflow Engine executable with a double-signal force-exit convention. ([#2325](https://github.com/open-telemetry/otel-arrow/issues/2325))
  Library embedders can opt in with ControllerRunOptions::handle_os_signals; it defaults to false so the host retains process-wide signal ownership.
- `engine`: Add opt-in logical payload size to node produced and consumed metrics. ([#2884](https://github.com/open-telemetry/otel-arrow/issues/2884))
  Enable with runtime_metrics: detailed for every node, or set policies.telemetry.size: true on individual nodes when runtime_metrics is normal.

- `observability`: Avoid cause of failed OTLP gRPC requests getting truncated in error logs ([#3793](https://github.com/open-telemetry/otel-arrow/issues/3793))
- `observability`: Allow admin API clients to set a User-Agent and identify dfctl requests with its version. ([#3800](https://github.com/open-telemetry/otel-arrow/issues/3800))
- `observability`: Accept JSON and YAML engine configuration from OpAMP servers. ([#3387](https://github.com/open-telemetry/otel-arrow/issues/3387))
  YAML is selected by its content type or detected when the OpAMP config file omits a content type, as the opamp-go example server does.
- `observability`: Report dfctl or admin_api as the initiator in explicit pipeline shutdown status. ([#3800](https://github.com/open-telemetry/otel-arrow/issues/3800))
- `pdata`: OTAP payload byte measurements now report logical Arrow buffer size. ([#3819](https://github.com/open-telemetry/otel-arrow/issues/3819))
  This enables representation-native byte accounting for OTAP records without using retained allocation capacity or encoding the payload.
- `pdata`: Publish the zero-dependency `otel-arrow-dfe-pdata-views` crate through the guarded release workflow. ([#2691](https://github.com/open-telemetry/otel-arrow/issues/2691))
- `pipeline`: kafka_exporter: add a max_in_flight setting that pipelines Kafka deliveries for higher throughput while bounding in-flight memory and propagating backpressure upstream. ([#3509](https://github.com/open-telemetry/otel-arrow/issues/3509))
  max_in_flight defaults to 10 (pipelined deliveries) and must be in the range 1
  to 100000. Live reconfiguration applies the new value. Batches are drained on
  shutdown and reconfig so none is dropped.

- `pipeline`: kafka_exporter: add per-signal allowed_topics and allowed_topics_regex allowlists for header-routed topics, and require regex patterns to match the whole topic (anchored) rather than a substring. ([#3509](https://github.com/open-telemetry/otel-arrow/issues/3509))
  A header-supplied topic outside the allowlist is permanently nacked. Whole-topic
  matching closes a bypass where a substring match (e.g. tenant_.* also allowing
  evil-tenant_x) permitted unintended topics. Migration: widen patterns that relied
  on substring matching (e.g. add .*).

- `pipeline`: Expanded the mock-broker integration tests for the contrib-nodes Kafka exporter, organized by focus area, hardening the exporter toward production use. ([#3509](https://github.com/open-telemetry/otel-arrow/issues/3509))
  Added cases for delivery semantics, dynamic-topic routing, retry, encodings (mixed-signal, malformed payloads, header propagation), the acks and compression matrices, telemetry snapshots, failure recovery, and configuration/packaging. Gated behind the kafka-exporter feature.
- `pipeline`: kafka_exporter: permanently nack non-retryable send errors instead of retrying them, and apply live reconfiguration (NodeControlMsg::Config) by swapping the producer in place. ([#3509](https://github.com/open-telemetry/otel-arrow/issues/3509))
  Send errors that can never succeed (message too large, malformed record,
  authorization failure, unsupported request) are now dropped at the source
  rather than retried; other send failures stay retryable. Reconfigure drains
  in-flight records before swapping and ignores an invalid config.

- `pipeline`: kafka_receiver: compute the records_in_flight metric in constant time instead of rescanning every tracked partition on each receive-loop iteration. ([#3740](https://github.com/open-telemetry/otel-arrow/issues/3740))
  The reported metric value is unchanged; only the per-iteration cost drops,
  which reduces receiver overhead under high partition fan-out. Manual commit
  mode only.

- `pipeline`: Operators can now build the df_engine binary with experimental wasm processor plugin support by enabling the `wasm` Cargo feature (`--features wasm`) ([#2973](https://github.com/open-telemetry/otel-arrow/issues/2973), [#3227](https://github.com/open-telemetry/otel-arrow/issues/3227))
  The `wasm` cargo feature is still off by default; enabling it force-links
  `otel-arrow-dfe-wasm-host` into `df_engine` and registers the `wasm_processor`
  factory (URN `urn:otel:processor:wasm_processor`). No wasmtime dependency
  is pulled into the default build.

- `pipeline`: Add error branch tests for temporal_reaggregation_processor ([#3718](https://github.com/open-telemetry/otel-arrow/issues/3718))
- `pipeline`: Render metrics from OTLP bytes and OTAP Arrow records in the console exporter's pretty format. ([#3750](https://github.com/open-telemetry/otel-arrow/issues/3750))
  Histograms use compact statistics by default, with complete bounds and buckets available through pretty.histogram: raw.
- `pipeline`: Show approximate p50, p90, and p99 values in compact console histogram output. ([#3840](https://github.com/open-telemetry/otel-arrow/issues/3840))
- `pipeline`: Reduce allocation overhead when exporting raw OTLP logs to ClickHouse. ([#3512](https://github.com/open-telemetry/otel-arrow/issues/3512))
  Raw OTLP log transformation reuses attribute storage and sizes Arrow builders from recent batches without changing exported values.

- `pipeline`: Reduce CPU used to export raw OTLP logs to ClickHouse. ([#3512](https://github.com/open-telemetry/otel-arrow/issues/3512))
  Raw OTLP log requests now build ClickHouse columns directly. Inputs that cannot use the direct path automatically use the existing conversion path.

- `query-engine`: add short circuit optimization to OTAP query engine for binary logical expressions having different data scopes ([#3817](https://github.com/open-telemetry/otel-arrow/issues/3817))

### :toolbox: Bug fixes :toolbox:

- `engine`: Keep pipeline identity and part of the failure reason visible when `state.observed_error` logs are too large. ([#3598](https://github.com/open-telemetry/otel-arrow/issues/3598))
- `pipeline`: Make ClickHouse exports participate in pipeline ACK/NACK delivery tracking. ([#3512](https://github.com/open-telemetry/otel-arrow/issues/3512))
  OTAP receivers using wait_for_result now respond after ClickHouse inserts finish. Traffic generators with enable_ack_nack wait for outstanding completions during graceful drain.

- `pipeline`: Prevent the filter processor from exporting empty requests when every signal item is dropped. ([#3444](https://github.com/open-telemetry/otel-arrow/issues/3444))
- `pipeline`: Report durable-buffer loss when finalized segments or WAL-only bundles expire during startup. ([#3705](https://github.com/open-telemetry/otel-arrow/issues/3705))
  Startup validates existing segment files and decodes expired WAL entries without changing on-disk formats.
  Finalized-segment loss includes persisted bytes; WAL-only expiry reports bundle, item, and signal counts.

- `pipeline`: Preserve receiver item-count metrics through processors that batch, split, partition, or aggregate telemetry. ([#3803](https://github.com/open-telemetry/otel-arrow/issues/3803))
- `query-engine`: fix OR expressions dropping matches when one side references an entirely absent attributes payload ([#3855](https://github.com/open-telemetry/otel-arrow/issues/3855))

<!-- previous-version -->

## v0.51.0

### :stop_sign: Breaking changes :stop_sign:

- `engine`: Add the `BearerTokenAuthorizer` capability and move bearer-token capabilities to `capability::auth`. ([#3494](https://github.com/open-telemetry/otel-arrow/issues/3494))
  Migration: Update imports from `capability::bearer_token_provider` to `capability::auth::bearer_token_provider`, import `BearerToken` from `capability::auth`, and handle `BearerTokenAuthorizer` errors with a fail-closed path.

- `engine`: Replace flow `signals.incoming`, `signals.outgoing`, and `signals.dropped` metrics with `consumed.items`, `produced.items`, and `dropped.items` counters. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  Migration: Update dashboards, alerts, and queries to use `flow.consumed.items`, `flow.produced.items`, and `flow.dropped.items`, filtering on `signal` and retaining `flow.node.decision` when analyzing drops.

- `engine`: Self-telemetry resource attributes are now produced by configurable ResourceDetectors (`engine.telemetry.detectors`), replacing the bespoke host/container/instance detection. ([#3177](https://github.com/open-telemetry/otel-arrow/issues/3177))
  Migration: to keep `host.id`/`container.id` on self-telemetry, add the `host`/`container`
  detectors to `engine.telemetry.detectors`, or set them under `engine.telemetry.resource`.
  Defaults now run only `service_instance`, `env`, and `service_name`.

- `engine`: Add NUMA-aware topology discovery, controller-owned non-overlapping core_count placement, and listener-group placement metadata. ([#1837](https://github.com/open-telemetry/otel-arrow/issues/1837))
  Migration: Update `core_count` and `core_set` policies to fit process-visible, unreserved cores. Reduce oversized counts, remove hidden cores, and stage shrink or delete operations before growth when another pipeline must release cores.

- `engine`: Add `signal` and `outcome` attributes to node message metrics and add opt-in item counters. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300), [#3436](https://github.com/open-telemetry/otel-arrow/issues/3436))
  Migration: Update dashboards, alerts, and queries to group or filter `node.producer.produced.messages` and `node.consumer.consumed.messages` by `signal` and `outcome`; enable `telemetry.runtime_metrics: detailed` or `policies.telemetry.item_counts: true` where item-level metrics are required.

- `engine`: Replace channel counters with bounded message outcome, send failure classification, and queue depth metrics. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace `channel.sender.send.*` and `channel.receiver.recv.*`
  queries with `channel.sender.messages`, `channel.sender.failures`, and
  `channel.receiver.messages`; filter by `signal`, `outcome`, and `error.type`.

- `observability`: Invalid internal log-level settings now cause startup or reconciliation to fail. ([#3387](https://github.com/open-telemetry/otel-arrow/issues/3387))
  Migration: Review `engine.telemetry.logs.level` and fix values that do not use the supported severity or target syntax before upgrading. See [log-level configuration](crates/telemetry/README.md#internal-telemetry-collection).
- `observability`: Remove the direct OpenTelemetry client SDK metrics path and Prometheus pull export. ([#2409](https://github.com/open-telemetry/otel-arrow/issues/2409))
  Migration: Use `receiver:internal_telemetry` for periodic export and views; replace Prometheus pull readers with `engine.http_admin.bind_address` and `/api/v1/metrics`. See [configuration migration guide](docs/configuration.md#migrating-internal-metrics-from-the-rust-opentelemetry-sdk).

- `pipeline`: Migrate filter_processor metrics to use enum attributes. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: The `signals_consumed` and `signals_filtered` metrics for `filter_processor` have been removed. Use the `dropped.items` metric and engine-level consumed metrics instead.

- `pipeline`: Replace durable buffer processor metric series with bounded metric sets for item flow, bundle outcomes, and loss reasons. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  Migration: Update dashboards, alerts, and queries to use the `processor.durable_buffer` metric sets, filtering on `signal`, `outcome`, and `reason` instead of the removed durable buffer metric names.

- `pipeline`: Geneva PKCS#12 certificate authentication is now disabled by default and requires an explicit build feature. ([#3408](https://github.com/open-telemetry/otel-arrow/issues/3408))
  Migration: Prefer managed identity, workload identity, or agent-fed authentication. Builds that still require `auth.type: certificate` must enable the `geneva-certificate-auth` feature.

- `pipeline`: Remove debug processor request and primary item metrics, retaining only event and link metrics under `processor.debug`. ([#3432](https://github.com/open-telemetry/otel-arrow/issues/3432), [#3649](https://github.com/open-telemetry/otel-arrow/issues/3649))
  Migration: Replace `processor.debug.pdata.consumed.requests` with `node.consumer.consumed.messages` and `processor.debug.pdata.consumed.items` with `node.consumer.consumed.items`. Rename `processor.debug.pdata.consumed.{events,links}` to `processor.debug.consumed.{events,links}`.

- `pipeline`: Migrate kafka exporter metrics to use signal attribute enums instead of separate signal-specific counters ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Replaced `logs_exported`, `metrics_exported`, etc with `exporter.kafka.exports.messages` partitioned by `SignalOutcomeAttributes`.
  Migration: Update dashboards/alerts to use `exporter.kafka.exports.messages` instead of signal-specific counters.

- `pipeline`: Refactored log sampling metrics to use standard `processor.log_sampling.dropped.items` metric instead of separate consumed/dropped counters. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace `log_signals_dropped` with `processor.log_sampling.dropped.items`. Replace `log_signals_consumed` with engine-level `node.consumer.consumed.items`, enabling item counts as needed.

- `pipeline`: Replace individual content_router metrics (e.g., signals_routed, signals_nacked) with new metric set partitioned by `outcome` and `reason` attributes ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update dashboards, alerts, and queries to use the new `processor.content_router.messages` metric with `outcome` and `reason` attributes instead of the removed individual content_router metrics.

- `pipeline`: Replace shared PData exporter outcome and OTLP receiver metric series with bounded metric sets. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  Migration: Update dashboards, alerts, and queries to use `exporter.pdata.exports.messages` and the `receiver.otlp` metric sets, filtering on `signal`, `outcome`, `protocol`, and `error.type` instead of the removed metric names.

- `pipeline`: Consolidate durable buffer retention loss as delta counters under one metric family. ([#3397](https://github.com/open-telemetry/otel-arrow/issues/3397))
  Migration: Rename `item_loss.items{signal,reason}` to `loss.items{signal,reason}`. Sum across signal to replace former aggregate item queries.

- `pipeline`: Replace the partition processor's separate success and failure counters with `processor.partition.operations`, partitioned by `outcome`, using unit `{operation}`. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace `processor.partition.partition_operations_succeeded` queries with `processor.partition.operations` filtered by `outcome=success`, and `processor.partition.partition_operations_failed` queries with the same metric filtered by `outcome=failure`.

- `pipeline`: Remove the batch processor's per-signal `consumed.batches.*` and `produced.batches.*` counters. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update dashboards, alerts, and queries to use `node.consumer.consumed.messages` and `node.producer.produced.messages` instead of the removed counters.

- `pipeline`: Remove the perf exporter counters `exporter.perf.pdata.logs`, `exporter.perf.pdata.spans`, `exporter.perf.pdata.metrics`, and `exporter.perf.pdata.invalid_batches`. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: If you use these metrics, query `node.consumer.consumed.items` for the perf exporter node with matching `signal` and `outcome=success`. Enable global `runtime_metrics: normal` and per-node `item_counts: true`, or global `runtime_metrics: detailed`.

- `pipeline`: Replace individual attributes_processor metrics (e.g., deleted_entries, inserted_entries, domains_signal) with new metric sets partitioned by `action` and `domain`" ([#3593](https://github.com/open-telemetry/otel-arrow/issues/3593), [#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Update dashboards, alerts, and queries to use the new `processor.attributes.modified` and `processor.attributes.transforms` metrics instead of the removed individual attributes_processor metrics.

- `pipeline`: Replace Azure Monitor exporter completion, HTTP, state-mapping, and heartbeat metric series with bounded metric sets. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  Migration: Update dashboards, alerts, and queries to use the `exporter.azure_monitor` metric sets, filtering on `signal`, `outcome`, `response`, and `mapping` instead of the removed Azure Monitor exporter metric names.

- `pipeline`: Replace retry processor per-signal item-outcome and retry-attempt counters with engine node metrics and bounded scheduled, recovered, and terminated metrics. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: Replace `processor.retry.{consumed_items_*,produced_items_*}` with `node.{consumer,producer}` message/item metrics. Replace `processor.retry.retry_attempts_*` with `processor.retry.retries.scheduled{signal}`; use `processor.retry.messages.{recovered,terminated}` for message outcomes.

- `pipeline`: Refactor signal_type_router telemetry to use standard outcome-and-reason enum attributes instead of discrete named metrics. ([#3716](https://github.com/open-telemetry/otel-arrow/issues/3716))
  Migration: The `processor.type_router.signals.*` discrete metrics have been removed. Use `processor.type_router.signals.decision` (with `signal`, `outcome`, and `reason` attributes) instead.

- `pipeline`: Replace transform processor message counters with bounded operation outcome and failure classification metrics. ([#3530](https://github.com/open-telemetry/otel-arrow/issues/3530))
  Migration: In dashboards, alerts, and queries, replace
  `processor.transform.msgs.transformed` and `processor.transform.msgs.transform.failed`
  with `processor.transform.operations` and `processor.transform.failures`.
  Filter by `language`, `signal`, `outcome`, and `error.type`.

### :rocket: New components :rocket:

- `pipeline`: Add the `oauth2_client_auth` extension, a `BearerTokenProvider` backed by the OAuth 2.0 client-credentials and JWT-bearer grants. ([#3479](https://github.com/open-telemetry/otel-arrow/issues/3479))
  Feature `oauth2-client-auth-extension`, URN
  `urn:otel:extension:oauth2_client_auth`. Supports the client-credentials and
  JWT-bearer grants over TLS (custom CA, mTLS). Credentials may be inline or
  in files re-read on each acquisition for rotation without a restart.
  Tokens are refreshed ahead of expiry.

- `pipeline`: Add the experimental wasm-host processor plugin runtime with a host-kernel WASM processor node ([#2973](https://github.com/open-telemetry/otel-arrow/issues/2973), [#3227](https://github.com/open-telemetry/otel-arrow/issues/3227))
  Adds a Wasmtime host for `.wasm` processor plugins that run OTel-semantic
  kernels on host-owned Arrow data. The initial release supports record-scope
  filtering and rejects unsupported scopes and invalid pdata handles.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3526](https://github.com/open-telemetry/otel-arrow/issues/3526), [#3536](https://github.com/open-telemetry/otel-arrow/issues/3536), [#3546](https://github.com/open-telemetry/otel-arrow/issues/3546), [#3570](https://github.com/open-telemetry/otel-arrow/issues/3570), [#3592](https://github.com/open-telemetry/otel-arrow/issues/3592), [#3601](https://github.com/open-telemetry/otel-arrow/issues/3601), [#3629](https://github.com/open-telemetry/otel-arrow/issues/3629), [#3633](https://github.com/open-telemetry/otel-arrow/issues/3633), [#3642](https://github.com/open-telemetry/otel-arrow/issues/3642), [#3699](https://github.com/open-telemetry/otel-arrow/issues/3699), [#3700](https://github.com/open-telemetry/otel-arrow/issues/3700), [#3702](https://github.com/open-telemetry/otel-arrow/issues/3702), [#3703](https://github.com/open-telemetry/otel-arrow/issues/3703))
- `engine`: Add the `#[component_inventory]` attribute macro and `inventory` module (RFC 0001, Phase 1) ([#3435](https://github.com/open-telemetry/otel-arrow/issues/3435))
  Adds a zero-cost, offline-tooling inventory for receiver, exporter, processor,
  and extension factories. It does not change runtime, API, or configuration
  behavior for existing components.

- `engine`: Add the `AgentFedCredentialProvider` capability, which supplies a bearer token and its vendor-defined routing attributes as one atomically-published snapshot. ([#3275](https://github.com/open-telemetry/otel-arrow/issues/3275))
  The capability returns an immutable token/routing snapshot from one host-state
  read, preventing mixed generations during rotation. The existing
  `bearer_token_provider` and `vendor_bundle` capabilities remain available
  when atomic pairing is unnecessary.

- `engine`: Add the `VendorBundle` capability so an agent-fed extension can hand an opaque, vendor-defined attribute bag (a JSON object) to data-path nodes. ([#3477](https://github.com/open-telemetry/otel-arrow/issues/3477))
  The capability carries host-resolved, vendor-defined attributes through
  data-path nodes, allowing consumers to skip a config-service handshake.

- `engine`: Generalize `AuthorizedIdentity` into a scheme-agnostic claims model: a `principal`, a `scheme` tag, and a `claims` map of single- or multi-valued `ClaimValue` keyed by name. ([#3494](https://github.com/open-telemetry/otel-arrow/issues/3494))
  One identity type serves every auth method (Kubernetes SAT, OIDC/JWT, mutual
  TLS). Claim names follow JWT registered names (`sub`, `aud`, `groups`) or are
  scheme-namespaced (`k8s.*`, `x509.*`). `subject()`/`audience()` remain as
  `sub`/`aud` accessors. Stays `#[non_exhaustive]`.

- `engine`: Add CPU profiling endpoint at `/api/v1/debug/pprof/profile` that collects a CPU profile in pprof format. ([#3692](https://github.com/open-telemetry/otel-arrow/issues/3692))
- `engine`: Remove the unimplemented `processor_chain` node kind, which the engine never supported and always rejected at build time. ([#2556](https://github.com/open-telemetry/otel-arrow/issues/2556))
  No configuration change is required: `processor_chain` was never a valid node type URN, so no pipeline could declare one. Node kinds remain `receiver`, `processor`, and `exporter`.

- `engine`: Add component inventory annotations across engine components and non-factory categories (RFC 0001, Phase 2) ([#3435](https://github.com/open-telemetry/otel-arrow/issues/3435))
  Annotates core components and non-factory categories (Admin, Controller, Cli,
  Subsystem, Safety) with #[component_inventory] metadata, and adds the
  `cargo xtask component-inventory` baseline scanner (wired into `cargo xtask
  check`) that detects component drift against components-baseline.json.

- `engine`: Add heap profiling endpoint at `/api/v1/debug/pprof/heap` that dumps jemalloc heap allocations in pprof format. ([#3660](https://github.com/open-telemetry/otel-arrow/issues/3660))
- `engine`: Wire the broadcast `all` (consensus) Ack/Nack mode into the topic engine ([#2252](https://github.com/open-telemetry/otel-arrow/issues/2252))
  Every eligible broadcast subscriber must Ack an `all`-mode tracked message. Any required Nack,
  disconnect, or unrecoverable lag resolves it as Nack. Configuration support follows in #2252.

- `engine`: Default self-telemetry `service.name`/`service.version` now come from build info (binary name and version) instead of `unknown_service`, seeded beneath config and the `OTEL_*` env detectors. ([#3177](https://github.com/open-telemetry/otel-arrow/issues/3177))
  Precedence is config > `OTEL_SERVICE_NAME` > `OTEL_RESOURCE_ATTRIBUTES` > build-info defaults.
  The `service_name` detector now reads `OTEL_SERVICE_NAME` only, with no `unknown_service` fallback.

- `engine`: Hardened security response headers (`X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store, no-cache, must-revalidate`) are now applied to all `/api/v1/*` API endpoints via an Axum `map_response` middleware layer. Previously these headers were only set on static UI routes in `dashboard.rs`. ([#3445](https://github.com/open-telemetry/otel-arrow/issues/3445))
- `observability`: Require the `scope` keyword on scope `attribute_set` declarations and remove support for named measurement attribute sets. ([#3513](https://github.com/open-telemetry/otel-arrow/issues/3513))
  As there is currently no published crate, this is considered an enhancement rather than a breaking change.

- `observability`: OpenTelemetry exponential histogram in Metrics ITS ([#2428](https://github.com/open-telemetry/otel-arrow/issues/2428), [#2458](https://github.com/open-telemetry/otel-arrow/issues/2458))
  Implements an exact logarithm table lookup function and fixed-space
  auto-widening histogram aggregator for non-negative values.
  Moves the existing Mmsc into basic level instrumentation.

- `observability`: Apply reconciled internal log-level changes without restarting the engine. ([#3387](https://github.com/open-telemetry/otel-arrow/issues/3387))
  Supports temporary severity and target-directive changes through admin or OpAMP. The first successful reconciliation replaces a valid startup RUST_LOG filter, even when logs.level is unchanged.
- `pipeline`: Run up to 10 ClickHouse inserts concurrently by default and allow max_in_flight to tune the limit. ([#3512](https://github.com/open-telemetry/otel-arrow/issues/3512))
  Set max_in_flight to 1 to retain serialized inserts. Values greater than 1 overlap synchronous HTTP inserts and may complete out of order. Shutdown drains accepted inserts only until the engine deadline.

- `pipeline`: OTLP HTTP exporter can consume the `bearer_token_provider` capability to inject a refreshed `Authorization: Bearer` header. ([#3356](https://github.com/open-telemetry/otel-arrow/issues/3356))
  When bound to the exporter node, a `bearer_token_provider` injects a fresh
  OAuth token on each request and overrides a static `authorization` header.
  Without a binding, the exporter keeps its default no-auth behavior.

- `pipeline`: ETW receiver now accepts provider names in addition to GUIDs. ([#2783](https://github.com/open-telemetry/otel-arrow/issues/2783))
- `pipeline`: Report persisted bytes removed by durable-buffer runtime retention. ([#2884](https://github.com/open-telemetry/otel-arrow/issues/2884))
  The new `processor.durable_buffer.loss.bytes` counter is partitioned by `reason=drop_oldest|expired`.
- `pipeline`: Geneva exporter now supports separate, configurable event names for logs and spans via `logs.default_event_name` and `spans.default_event_name` to control which Geneva tables telemetry routes to. ([#3600](https://github.com/open-telemetry/otel-arrow/issues/3600))
  Each of `logs.default_event_name` and `spans.default_event_name` is optional, defaulting to "Log" or "Span" respectively. This separates log and trace routing so each signal type maps to its own Geneva table.

- `pipeline`: Geneva exporter can route logs and spans to different tables based on an attribute value via `event_name_mapping`, using resource, scope, or record/span attributes (and `event_name` for logs). ([#3600](https://github.com/open-telemetry/otel-arrow/issues/3600))
  Add an optional `event_name_mapping` under `logs`/`spans` mapping a routing-key attribute value to a destination table (null value uses the source value). Also renames internal `LogConfig`/`SpanConfig` to `LogsConfig`/`TracesConfig` and makes `logs`/`spans` optional to match `GenevaClientConfig`.

- `pipeline`: Geneva exporter accepts an optional `obo` configuration to upload telemetry on behalf of multiple customer identities, keyed by event/table name. ([#3754](https://github.com/open-telemetry/otel-arrow/issues/3754))
  Add an optional top-level `obo.events` map to the Geneva exporter config. Each entry sets a customer `identity` (onbehalfid) and an optional `annotations` recipe (onbehalfannotations) for the matching event/table name. Events not listed, or an omitted `obo`, keep the previous behavior.

- `pipeline`: Switch the Geneva exporter TLS backend from native-tls/OpenSSL to rustls ([#3408](https://github.com/open-telemetry/otel-arrow/issues/3408))
  `geneva-exporter` no longer pulls in OpenSSL. Consumers must install a rustls
  `CryptoProvider` before using the exporter; otherwise construction fails with
  an error listing the required `crypto-*` features.

- `pipeline`: Add consumer-group observability metrics and structured logs to the Kafka receiver. ([#3535](https://github.com/open-telemetry/otel-arrow/issues/3535))
  Adds `rebalances_total`, `partition_assignments`, optional `consumer_lag`, and
  consumer-group lifecycle logs. Breaking: `partitions_assigned` is now a
  current-ownership gauge; cumulative assignments moved to
  `partition_assignments`; `partitions_revoked` was renamed
  `partition_revocations`.

- `pipeline`: Added an in-process Kafka test suite for the contrib-nodes Kafka receiver and exporter. Built on librdkafka's mock cluster, it needs no external broker and provides a test cluster with declarative topics, test producers and consumers, consumer-group rebalancing, broker fault injection, read-only broker/group inspection, node harnesses that wire the receiver/exporter against the mock broker, and fluent record assertions. ([#3540](https://github.com/open-telemetry/otel-arrow/issues/3540))
  The suite is gated behind the `kafka-receiver` and `kafka-exporter` features and compiles only under test, so it adds no runtime dependencies.
- `pipeline`: Resolve resource policy members independently across configuration scopes. ([#3529](https://github.com/open-telemetry/otel-arrow/issues/3529))
  A narrower core_allocation, memory_limiter, or rate_limiters declaration no longer suppresses unrelated resource members inherited from broader scopes. The rate_limiters named map still resolves as one policy family.
- `pipeline`: Add pretty and record_json output formats to the console exporter, including newline-delimited structured log records and separate internal telemetry log and metric example configurations. ([#3611](https://github.com/open-telemetry/otel-arrow/issues/3611))
- `pipeline`: The OTLP gRPC exporter can now authenticate with a refreshed OAuth bearer token by binding the `bearer_token_provider` capability. ([#3479](https://github.com/open-telemetry/otel-arrow/issues/3479))
  Binding is optional; without it behavior is unchanged. The token overrides any
  configured `authorization` header. The exporter back-pressures while no usable
  token is cached, and an `UNAUTHENTICATED` response drops the rejected token and
  retries once the provider publishes its next one.

- `pipeline`: Add bounded outcome and error type metrics to the console exporter, with actionable warnings for unsupported signals. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
- `pipeline`: Reduce CPU used to transform OTAP logs in the ClickHouse exporter. ([#3512](https://github.com/open-telemetry/otel-arrow/issues/3512))
  Canonical OTAP log batches use a specialized shape-preserving path. Unsupported layouts automatically use the existing generic transformer.

- `pipeline`: Add pressure-aware rate throttling for OTLP and Syslog receivers. ([#3484](https://github.com/open-telemetry/otel-arrow/issues/3484))
  Configure named limiters under policies.resources.rate_limiters using request_bytes or messages, then explicitly bind one with node rate_limiters: [name]. Omit the field or use an empty list to leave a node unbound. V1 limits each receiver instance while memory pressure is active.
- `pipeline`: Let the Geneva exporter use an atomic `AgentFedCredentialProvider` snapshot instead of driving its own config-service handshake. ([#3275](https://github.com/open-telemetry/otel-arrow/issues/3275))
  Agent-fed auth gets endpoint, moniker, and token from one atomic snapshot.
  It requires HTTPS and an exact-account/default URL-safe moniker, rejects
  invalid or near-expiry data, supports rotation, and uses zeroizing token/header
  buffers. Other auth modes still reject blank endpoint or region.

- `pipeline`: Auto-inject `TimeGenerated` from the log record event time when no Azure Monitor mapping targets it. An explicit mapping or passthrough attribute takes precedence. ([#3407](https://github.com/open-telemetry/otel-arrow/issues/3407))
  The value uses `time_unix_nano`, then `observed_time_unix_nano`, then the
  current time. This preserves event time instead of Azure ingestion time.

- `pipeline`: Add an Azure Monitor attribute passthrough mode that emits each log-record attribute as a top-level column. ([#3407](https://github.com/open-telemetry/otel-arrow/issues/3407))
  Set `schema.log_record_mapping.attributes` to `passthrough` to emit every
  log-record attribute as a top-level column named by its attribute key. See
  the exporter README for scoping, collision, and DCR-column-name rules.

- `pipeline`: Add export byte counter to `azure_monitor_exporter` partitioned by `signal` and `outcome`. ([#3519](https://github.com/open-telemetry/otel-arrow/issues/3519))
  Add the `exporter.azure_monitor.exports.bytes` metric, natural follow-up to metric changes in
- `pipeline`: Add support for Arc-connected servers to azure_identity_auth extension ([#3549](https://github.com/open-telemetry/otel-arrow/issues/3549))
- `pipeline`: Add pressure-aware messages-per-second rate limiting for the Syslog / CEF receiver. ([#3484](https://github.com/open-telemetry/otel-arrow/issues/3484))
  UDP datagrams and emitted TCP records are counted before parsing. Normal TCP lines count once; oversized lines emitted as multiple bounded-read fragments count once per emitted fragment. Over-limit UDP datagrams are dropped; over-limit TCP messages are dropped while keeping the connection open.
- `query-engine`: Add support for concrete metric types in OPL type hierarchy ([#3721](https://github.com/open-telemetry/otel-arrow/issues/3721))

### :toolbox: Bug fixes :toolbox:

- `engine`: Include configured custom identity attributes in channel node metrics. ([#3645](https://github.com/open-telemetry/otel-arrow/issues/3645))
  Ensures that metrics like `produced.items` properly carry the identity attributes defined in `entity.extend.identity_attributes`, bringing them to parity with standard node metrics.
- `engine`: Reject invalid node rate limiter bindings during configuration-only validation. ([#3529](https://github.com/open-telemetry/otel-arrow/issues/3529))
  --validate-and-exit now rejects unknown limiter names and V1 node bindings that select more than one limiter.
- `engine`: Automatically recover failed regular pipeline cores with bounded per-core restart policies, and fail the process when recovery is exhausted. ([#3561](https://github.com/open-telemetry/otel-arrow/issues/3561), [#3567](https://github.com/open-telemetry/otel-arrow/issues/3567))
- `engine`: Size the default memory-limiter hysteresis as `min(hard_limit - soft_limit, soft_limit / 10)` so an omitted hysteresis recovers from Soft once usage falls modestly below the soft limit. ([#2425](https://github.com/open-telemetry/otel-arrow/issues/2425))
  Previously a wide soft-to-hard gap defaulted the band to `soft_limit - 1`, so the
  limiter reported Soft pressure until usage fell to nearly zero. Policies with an
  explicit `hysteresis`, and `source: auto` setups where the gap is already narrow,
  are unaffected.

- `engine`: Report pending processor and flow metrics before returning a processing error. ([#3632](https://github.com/open-telemetry/otel-arrow/issues/3632))
  Processor failures now flush pending flow metrics and processor-local telemetry
  before shutdown. The original processing error remains the reported failure.

- `observability`: Expose metric data point attributes from the admin metrics JSON endpoint. ([#3300](https://github.com/open-telemetry/otel-arrow/issues/3300))
  The admin metrics JSON endpoint now properly includes data point attributes, matching the existing prometheus endpoint behavior.
- `pdata`: Prevent metrics encoding panics from missing resources or misaligned scope schema rows. ([#3565](https://github.com/open-telemetry/otel-arrow/issues/3565))
- `pdata`: Best-effort split of a single oversize OTLP resource entry when batching by bytes, descending to scopes then individual records; an indivisible unit may still exceed max_size. ([#3661](https://github.com/open-telemetry/otel-arrow/issues/3661))
  Previously make_bytes_batches only cut at top-level resource-entry boundaries,
  so a request with a single ResourceLogs/Spans/Metrics was emitted whole regardless
  of max_size. Splitting is best-effort: an indivisible unit (a lone record, or a
  metric with many data points) may still exceed max_size.

- `pdata`: Harden OTLP proto byte-view field decoding against malformed input so truncated LEN and fixed-width fields are treated as absent instead of producing out-of-range reads or hanging. ([#3661](https://github.com/open-telemetry/otel-arrow/issues/3661))
  field_value_range now bounds-checks LEN, FIXED64 and FIXED32 payloads and
  returns None for truncated/invalid fields, and RawKeyValue::advance advances
  past unparseable bytes so key()/value() no longer loop forever on malformed
  KeyValue protobuf.

- `pdata`: Prevent dictionary key overflow from panicking during OTAP batch concatenation. ([#3566](https://github.com/open-telemetry/otel-arrow/issues/3566))
- `pdata`: fixes panic proto decoding `common::KeyValue` with invalid field lengths ([#3672](https://github.com/open-telemetry/otel-arrow/issues/3672))
- `pipeline`: Bound journald filtered follow waits so unrelated journal activity cannot indefinitely delay batch flushes or shutdown. ([#3399](https://github.com/open-telemetry/otel-arrow/issues/3399))
  Adds behavior-level regression coverage for start_at: end follow startup, idle timeouts, non-matching wakeups, and systemd errors.
- `pipeline`: kafka_receiver: bound the shutdown drain of an in-flight consumer-lag worker by the tighter of the worker's own deadline and the pipeline shutdown deadline, and signal cooperative cancellation to the worker.
 ([#3616](https://github.com/open-telemetry/otel-arrow/issues/3616))
  Previously a recently-started lag refresh could delay shutdown by up to its
  full 15s lag deadline, and an expired-deadline drain dropped the join handle
  while the non-cancellable spawn_blocking task kept running and could outlive the
  receiver (holding the broker connection).

- `pipeline`: kafka_receiver: fix committed-offset rollback across consumer-group rebalances when a partition is revoked and reassigned to the same consumer. The offset tracker now resets a partition's pending/high-water-mark state on an ownership generation change, and the stale-ack guard drops feedback whose generation is older than the partition's currently-assigned generation (not only the tracked generation).
 ([#3505](https://github.com/open-telemetry/otel-arrow/issues/3505))
  Previously, stale ownership-period state (a stale ack arriving after reassignment
  could drive a commit below an offset already committed by another group member,
  rolling the committed offset backward and re-delivering records.

- `pipeline`: kafka_receiver: reprocess messages redelivered under a newer consumer-group generation instead of dropping them as duplicates, and bound the consumer close at shutdown to the shutdown deadline.
 ([#3505](https://github.com/open-telemetry/otel-arrow/issues/3505))
  Fixes silent record loss when a revoke-and-reassign redelivered an offset, and
  a shutdown hang when the broker was unreachable. Also adds a records_in_flight
  up/down counter (manual commit) and validates timeouts:
  session/heartbeat/max_fetch_wait > 0 and heartbeat < session.

- `pipeline`: WASM processor filtering now preserves OTAP parent-child batch relationships instead of filtering only the root batch. ([#3478](https://github.com/open-telemetry/otel-arrow/issues/3478))
  Adds minimal CollectTelemetry metrics for guest process calls, errors, and drop decisions in the experimental wasm_processor.
- `pipeline`: Preserve bytes, arrays, maps, and empty values that cannot be condensed by the Condense Attributes processor. ([#1694](https://github.com/open-telemetry/otel-arrow/issues/1694))
- `pipeline`: Attribute Ack/Nack ownership of byte-split OTLP fragments to the originating input so no fragment is untracked, and bound split fan-out with fragment and byte-amplification budgets. ([#3661](https://github.com/open-telemetry/otel-arrow/issues/3661))
  Byte splitting duplicates resource/scope headers, so output exceeds input.
  Ack/Nack subscribers are apportioned by each output's input-byte ownership weight,
  so every fragment is tracked. Per-entry fan-out/bytes and a per-flush output cap
  bound the split; over-limit entries are emitted whole.

- `pipeline`: Retain transport headers and peer address on outbound batches when the transform processor splits a batch ([#3501](https://github.com/open-telemetry/otel-arrow/issues/3501))
  Batches sent to a `route_to` port, and the batch sent to the default port alongside them, were
  given an empty context. Downstream components lost request metadata such as tenant ID, auth and
  originating peer whenever a query split the batch.

- `pipeline`: Reject unsupported live changes to the process-wide memory limiter. ([#3529](https://github.com/open-telemetry/otel-arrow/issues/3529))
  Live reconciliation cannot rebuild the process-wide pressure monitor. A memory_limiter change now returns an error instead of accepting configuration that the running monitor cannot apply. Restart the process to change it.
- `pipeline`: Clarify Azure Monitor exporter metric descriptions for completed export attempts. ([#3625](https://github.com/open-telemetry/otel-arrow/issues/3625))
- `query-engine`: Parse standard RFC 822 named time zones in date-time expressions. ([#2047](https://github.com/open-telemetry/otel-arrow/issues/2047))
- `query-engine`: Prevent scalar predicate results from terminating attribute filters. ([#3605](https://github.com/open-telemetry/otel-arrow/issues/3605))
- `query-engine`: Fix panics parsing OPL empty query and escape sequences ([#3658](https://github.com/open-telemetry/otel-arrow/issues/3658))

<!-- previous-version -->

## v0.50.0

### :stop_sign: Breaking changes :stop_sign:

- `engine`: Scope capability exports by capability module so every item has a single public path. Capability data types and registration handles move from the flat `capability::` namespace to `capability::<name>` (e.g. `capability::bearer_token_provider::BearerToken`), and trait variants move to `{local,shared}::capability::<name>`. `BearerToken::expose_secret` is renamed to `expose_token`. ([#3492](https://github.com/open-telemetry/otel-arrow/issues/3492))
  The `#[capability]` macro now emits its `local`/`shared` trait modules as
  `pub(crate)`; the traits are made public only through the hand-written
  `{local,shared}::capability` re-exports, so no capability item is reachable via
  two paths. Shared framework infrastructure (`CapabilityError`,
  `CapabilityErrorSource`, the instance-factory types, `ExtensionCapability`, and
  `KNOWN_CAPABILITIES`) remains flat at `capability::`.

- `pipeline`: Rename ETW receiver attribute keys to use dot notation for consistency (e.g. `etw.event_id` -> `etw.event.id`, `etw.process_id` -> `etw.process.id`, `etw.thread_id` -> `etw.thread.id`). ([#3346](https://github.com/open-telemetry/otel-arrow/issues/3346))
  Downstream queries or processors that reference the previous underscore-style
  keys must be updated to use the new dot-notation keys.

- `pipeline`: The Azure Monitor exporter now authenticates via the `bearer_token_provider` capability instead of an in-config `auth` block. ([#3356](https://github.com/open-telemetry/otel-arrow/issues/3356))
  Authentication is no longer configured on the exporter. It obtains bearer
  tokens from the `azure_identity_auth` extension bound via the
  `bearer_token_provider` capability. This is a breaking config change:
  existing configs that set an `auth:` block under the exporter now fail to
  deserialize (`unknown field `auth``). To migrate, declare an
  `azure_identity_auth` extension in the pipeline's `extensions:` section and
  bind it on the exporter node with
  `capabilities: { bearer_token_provider: <instance-name> }`. The exporter README
  and sample configs are updated accordingly.

### :rocket: New components :rocket:

- `engine`: Initial implementation of OpAMP Agent Controller Extension ([#3387](https://github.com/open-telemetry/otel-arrow/issues/3387))
- `pipeline`: Add an experimental ClickHouse exporter (`urn:otel:exporter:clickhouse`) ([#3291](https://github.com/open-telemetry/otel-arrow/issues/3291))
  Exports OTAP logs and traces to ClickHouse over HTTP using the official
  `clickhouse` client with `FORMAT ArrowStream`. OTAP Arrow batches are
  reshaped into the otel-collector-contrib ClickHouse schema (attributes as
  `Map(LowCardinality(String), String)`, events/links as `Array(...)`,
  hex-encoded trace/span ids), and the target database and tables are created
  automatically. Opt-in behind the `clickhouse-exporter` feature; the endpoint,
  database, credentials, `async_insert`, and per-table engine/TTL are
  configurable, and `password` supports `${env:VAR}` substitution.

- `pipeline`: Add a Kafka exporter (`urn:otel:exporter:kafka`) for exporting traces, metrics, and logs to Apache Kafka. ([#3249](https://github.com/open-telemetry/otel-arrow/issues/3249))
  Supports per-signal topic and encoding (`otlp_proto` / `otap_proto`), dynamic
  topic routing and partition-key derivation from transport headers, SASL
  authentication (including AWS MSK IAM OAUTHBEARER), and producer tuning
  (`required_acks`, `max_message_bytes`, `linger_ms`) with a `producer_config`
  escape hatch for arbitrary librdkafka settings.

- `pipeline`: Add partition processor ([#3273](https://github.com/open-telemetry/otel-arrow/issues/3273))
- `pipeline`: Add the `azure_identity_auth` extension, a `BearerTokenProvider` backed by Azure identity flows. ([#3356](https://github.com/open-telemetry/otel-arrow/issues/3356))
  New `otap-df-contrib-extensions` crate (feature `azure-identity-auth-extension`,
  URN `urn:microsoft:extension:azure_identity_auth`) that acquires and refreshes
  Azure access tokens and exposes them to data-path nodes via the shared
  `BearerTokenProvider` capability. Supports Managed Identity, developer tooling
  (`development`), and Workload Identity Federation auth methods. Tokens are
  cached and refreshed ahead of expiry in a background task, concurrent cache
  misses are coalesced onto a single credential call, and the extension gates
  pipeline startup on the first successful token publish. Emits success/failure/
  publish counters and acquisition-latency telemetry.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3329](https://github.com/open-telemetry/otel-arrow/issues/3329), [#3341](https://github.com/open-telemetry/otel-arrow/issues/3341), [#3362](https://github.com/open-telemetry/otel-arrow/issues/3362), [#3376](https://github.com/open-telemetry/otel-arrow/issues/3376), [#3384](https://github.com/open-telemetry/otel-arrow/issues/3384), [#3390](https://github.com/open-telemetry/otel-arrow/issues/3390), [#3414](https://github.com/open-telemetry/otel-arrow/issues/3414), [#3415](https://github.com/open-telemetry/otel-arrow/issues/3415), [#3419](https://github.com/open-telemetry/otel-arrow/issues/3419), [#3458](https://github.com/open-telemetry/otel-arrow/issues/3458), [#3459](https://github.com/open-telemetry/otel-arrow/issues/3459), [#3461](https://github.com/open-telemetry/otel-arrow/issues/3461), [#3463](https://github.com/open-telemetry/otel-arrow/issues/3463), [#3474](https://github.com/open-telemetry/otel-arrow/issues/3474), [#3485](https://github.com/open-telemetry/otel-arrow/issues/3485), [#3498](https://github.com/open-telemetry/otel-arrow/issues/3498), [#3508](https://github.com/open-telemetry/otel-arrow/issues/3508))
- `engine`: Add opt-in extension readiness probe to gate pipeline startup on per-extension readiness signals. ([#3143](https://github.com/open-telemetry/otel-arrow/issues/3143))
  Active and background extensions can now opt in to startup gating via
  `active().with_readiness_probe().shared(...).local(...)` (or the
  background twin), which applies the default 5-second readiness
  timeout. The timeout can be overridden (shorter or longer) with
  `with_readiness_probe_timeout_override(t)`, which emits an `INFO`
  event (`extension.readiness.timeout_override`) when set; a zero
  timeout is rejected at build time. The engine threads a
  `ReadinessSignaller` into each variant's `EffectHandler`; the
  extension fires it via `EffectHandler::signal_ready()` once it is
  ready to serve. The controller awaits all opted-in probes (in
  parallel) after the spawn barrier and before tipping nodes into their
  runtime, failing fast with a named laggard on timeout, dropped
  signaller, or an extension that exits during the readiness window.
  Extensions that do not opt in pay zero cost: `signal_ready()` is a
  silent no-op when no probe is registered.

- `engine`: Add an opt-in "Full width" layout toggle to the admin dashboard UI. ([#3373](https://github.com/open-telemetry/otel-arrow/issues/3373))
  The dashboard defaults to the centered, capped column. The toggle lets the
  page shell use the full viewport width and persists the choice per browser
  via localStorage.

- `engine`: `otap-df-ctl` now lets library embedders override the CLI identity used in output. A new `Branding` type (binary name + output-envelope `schemaVersion`) and a `run_with_terminal_and_diagnostics_branded` entrypoint allow a downstream binary that embeds the library to emit help, shell completions, and machine-readable JSON envelopes under its own identity instead of `dfctl`. The standalone `dfctl` binary and the existing public entrypoints are unchanged; they use the default `dfctl` / `dfctl/v1` branding. ([#3370](https://github.com/open-telemetry/otel-arrow/issues/3370))
  Initial scope covers the binary name and envelope `schemaVersion`. Schema catalog identifiers, schema `$id` URLs, `DFCTL_*` environment-variable prefixes, and the interactive TUI command hints remain `dfctl`-branded and may be addressed in follow-ups.
- `engine`: Add the `BearerTokenProvider` capability (with `BearerToken` and `CapabilityError`) so extensions can hand OAuth bearer tokens to data-path nodes. ([#3356](https://github.com/open-telemetry/otel-arrow/issues/3356))
  Defines the engine-side capability surface: the `#[capability]`-generated
  `BearerTokenProvider` trait (`get_token` and `token_stream`), the
  secret-redacting `BearerToken` type, and `CapabilityError` /
  `CapabilityErrorSource` for attributing runtime capability failures to the
  failing `(extension, capability)` pair. No provider implementation is
  included.

- `engine`: Add internal primitives for a broadcast `all` (consensus) Ack/Nack mode for topic hops ([#2252](https://github.com/open-telemetry/otel-arrow/issues/2252))
  Not yet usable: this is internal-only foundation work with no behavior change. It adds the
  `TopicBroadcastAckMode` enum, a consensus-capable publish tracker, and a reserve/commit ring split,
  all gated behind callers that still pass `First`. The `all` mode is not wired into the broadcast
  engine and is not configurable yet - those land in follow-up PRs under #2252.

- `engine`: Add `signals.dropped` flow metric recorded per drop decision node ([#2859](https://github.com/open-telemetry/otel-arrow/issues/2859))
  Flow metrics declared in the telemetry policy can now enable `signals_dropped`.
  A processor that declares the drop capability and lies within such a flow records
  its dropped count, attributed per decision node via the new `flow.node.decision`
  scope attribute (so a flow may contain multiple decision nodes). Flow-wide kept is
  read from `signals.outgoing`. `filter_processor` and `log_sampling_processor` are
  the first consumers. Single-node flow ranges (`start == end`) are now supported.

- `observability`: Add item-level enum-attribute mechanism for metric sets (codegen, export path, and compile-time cardinality check). ([#3430](https://github.com/open-telemetry/otel-arrow/issues/3430), [#3454](https://github.com/open-telemetry/otel-arrow/issues/3454), [#3499](https://github.com/open-telemetry/otel-arrow/issues/3499))
  Adds bounded enum dimensions to metric items, including export support and compile-time
  cardinality and key-conflict checks. Components use
  `#[attribute_set(item, registration|measurement)]` and generated `register(...)`;
  named measurement attribute sets remain supported for compatibility.

- `observability`: Route internal metrics through the Internal Telemetry System with receiver-configurable periodic emission and metric views, without requiring the OpenTelemetry client SDK. ([#2408](https://github.com/open-telemetry/otel-arrow/issues/2408))
  The internal telemetry receiver supports exact scope name, scalar scope attribute, and instrument selectors with metric name and description overrides.

- `pdata`: Add retained-memory byte estimates for OTAP Arrow records and payloads. ([#3442](https://github.com/open-telemetry/otel-arrow/issues/3442))
- `pipeline`: Enhance durable_buffer observability with storage utilization and per-signal data loss metrics. ([#3117](https://github.com/open-telemetry/otel-arrow/issues/3117))
- `pipeline`: Add ETW receiver telemetry counters for produced events, slow-worker drops, and decode failures, with an explicit counter-algebra contract. ([#3361](https://github.com/open-telemetry/otel-arrow/issues/3361))
  The ETW receiver now records (emitted under the `receiver.etw` metric set;
  the names below are the exact field names you query):
  - `received_events_total`: every event the session produced, counted on the
    producer (`ProcessTrace`) side before the per-core channel send. This is
    the single ingress denominator.
  - `received_events_dropped_slow_worker`: events dropped when an internal
    per-core channel is full (previously only logged), bridged from the
    `!Send` ProcessTrace callback via a shared atomic.
  - `received_events_invalid`: TDH decode failures (the counter existed but was
    never incremented; the failing decode path now feeds it).
  Counter algebra (the exact relationships; the authoritative copy lives in the
  doc comment on `EtwReceiverMetrics` in
  `rust/otap-dataflow/crates/contrib-nodes/src/receivers/etw_receiver/mod.rs`):
  - `received_events_total = received_events_forwarded + received_events_forward_failed
    + received_events_dropped_slow_worker` plus any events still buffered in the
    per-core channel and/or in the in-flight builder at snapshot time.
  - Slow-worker drop rate = `received_events_dropped_slow_worker / received_events_total`.
  - Forward-failure rate = `received_events_forward_failed / received_events_total`.
  - `received_events_invalid` is orthogonal: a decode failure does not drop the
    event (it is still forwarded with empty fields), so it is not subtracted
    from `received_events_total`.

  The producer-side counters are session-scoped (shared across all per-core
  receivers of a `session_name`); each field is claimed via an independent
  `swap(0)`, so concurrent per-core drains never double-count and the registry
  sums the per-core snapshots into one exact session-wide series. A residual
  delta produced after the last core's terminal snapshot is acceptably dropped
  at teardown.
- `pipeline`: The journald receiver no longer double-copies each entry's `MESSAGE` payload. The decoded log body now references the `MESSAGE` value already stored in the entry's field list instead of cloning it into a second buffer, removing one allocation and copy of the message (typically the largest field) per record. Emitted OTLP output is unchanged. ([#3398](https://github.com/open-telemetry/otel-arrow/issues/3398))
- `pipeline`: Add a Kafka receiver to the contrib nodes. ([#3248](https://github.com/open-telemetry/otel-arrow/issues/3248))
  Consumes OTLP and OTAP messages from Apache Kafka topics with per-signal
  topic routing, optional header-to-resource-attribute extraction, manual or
  auto offset commit, and consumer-group rebalance handling (commit-before-revoke
  with in-memory offset tracking). Supports SASL (PLAIN, SCRAM, AWS MSK IAM) and
  TLS.

- `pipeline`: Add Workload Identity Federation authentication support to the Azure Monitor exporter ([#3336](https://github.com/open-telemetry/otel-arrow/issues/3336))
  Adds a new `workload_identity` (aliases: `wif`, `workload_identity`) auth
  method that exchanges a projected federated ServiceAccount token with Entra
  ID for an access token. New optional `tenant_id` and `token_file_path`
  config fields fall back to the `AZURE_TENANT_ID` and
  `AZURE_FEDERATED_TOKEN_FILE` environment variables, and `client_id` falls
  back to `AZURE_CLIENT_ID`. This enables Azure Monitor export from Kubernetes
  workloads that do not have a managed identity (e.g. self-hosted or
  non-AKS clusters using Workload Identity Federation).

- `pipeline`: Static exporter `headers` values are now wrapped in `secrecy::SecretString` and marked sensitive on the wire, so a header credential (e.g. an `Authorization` token or tenant API key) is redacted in the `Debug`/telemetry output of the typed `HttpClientSettings` / `GrpcClientSettings` and excluded from HTTP/2 HPACK indexing. The cleartext is read only via an explicit `expose_secret()` accessor (during validation and when building the request); behavior is otherwise unchanged. ([#3306](https://github.com/open-telemetry/otel-arrow/issues/3306))
  Scope: this protects the typed settings and the values placed on the wire. It does not redact the raw configuration snapshot returned by the admin config endpoints (e.g. `GET /api/v1/config`), which still serialize the original config value; that broader redaction is tracked in #3328. `user_agent` is intentionally left a plain `String` as a non-credential client identifier.
- `pipeline`: Add additional details to auth handler creation error for azure monitor exporter ([#3409](https://github.com/open-telemetry/otel-arrow/issues/3409))
- `pipeline`: Record the `signals.dropped` flow metric from the transform processor ([#2859](https://github.com/open-telemetry/otel-arrow/issues/2859))
  The transform processor now declares the drop-decision capability and records the
  number of records removed by the query engine's filter (`where`) stages, so a
  telemetry policy that enables `signals_dropped` can observe dropped counts for a
  transform node.

- `pipeline`: Record the `signals.dropped` flow metric from the recordset_kql processor ([#2859](https://github.com/open-telemetry/otel-arrow/issues/2859))
  The recordset_kql processor now declares the drop-decision capability and records
  the number of records it filters out, so a telemetry policy that enables
  `signals_dropped` can observe dropped counts for the node (e.g. a KQL `where`
  filter). Records folded into a `summarize` aggregation are excluded from the
  dropped count: the recordset engine now reports summarized records separately from
  genuinely filtered ones, so aggregation is no longer miscounted as dropping.

- `query-engine`: Add nested path assignment support for serialized Map and Slice attribute values in OPL transforms ([#3343](https://github.com/open-telemetry/otel-arrow/issues/3343))

### :toolbox: Bug fixes :toolbox:

- `engine`: Use flume's async interface in the shared MPMC channel so `SharedSender::send` and `SharedReceiver::recv` no longer block the Tokio worker thread ([#1704](https://github.com/open-telemetry/otel-arrow/issues/1704))
  The MPMC variant of the shared channel called flume's synchronous `send()`/`recv()`
  from inside `async fn`, which parked the underlying async runtime thread instead of
  yielding cooperatively. These now use `send_async().await` / `recv_async().await`,
  matching the local channel abstraction.

- `engine`: Credential header values are now redacted from the admin config snapshot APIs (`GET /api/v1/config`, the per-group detail endpoint, and the per-pipeline detail endpoint). Static exporter `headers` values (e.g. an `Authorization` token or tenant API key) were previously returned in cleartext from the raw node `config`, bypassing the `secrecy::SecretString` protection on the typed settings; they are now replaced with `[REDACTED]` in the response while the header keys are preserved so operators can still see which headers are configured. ([#3328](https://github.com/open-telemetry/otel-arrow/issues/3328))
  Redaction is applied to the API response only; the controller's stored configuration retains the original values, so reconciliation and runtime behavior are unchanged.
- `engine`: `AttributeValue` serialization now emits plain scalars/sequences, fixing YAML/JSON round-trip failures for telemetry resource attributes. ([#3358](https://github.com/open-telemetry/otel-arrow/issues/3358))
  The derived Serialize on AttributeValue and AttributeValueArray produced
  externally-tagged enum output (e.g. `!String value` in YAML) that the custom
  Deserialize implementation could not parse back. Replaced with custom Serialize
  impls that emit plain values matching the Deserialize expectations.

- `observability`: Suppress noisy per-scrape `MetricValidationFailed` warnings from the Prometheus pull exporter ([#2734](https://github.com/open-telemetry/otel-arrow/issues/2734))
  The `opentelemetry-prometheus` crate flattens OpenTelemetry
  instrumentation scopes into a single namespace keyed by metric name (scope is
  exposed only as the `otel_scope_name` label, per the OTel/Prometheus interop
  spec). When two scopes emit the same metric name with different descriptions
  (e.g. `cpu_utilization`, `pending_sends.buffered`), the exporter keeps the
  first `# HELP` and logs an "Instrument description conflict" warning on every
  scrape. No data is lost - each scope remains a distinct time series - so the
  warning was pure noise. The internal-telemetry log filter now adds a
  field-scoped directive
  (`opentelemetry-prometheus[{metric_description}]=error`) that silences only
  that benign description-conflict warning. The sibling type-conflict warning
  (which carries a `metric_type` field and *does* drop data) and every other
  diagnostic from the crate remain visible at their original level.

- `otap`: `GrpcServerSettings::default()` now binds the loopback interface (`127.0.0.1:0`) instead of all interfaces (`0.0.0.0:0`). Production is unaffected because `listening_addr` is a required config field; the default is only reached when a gRPC server is built programmatically via `..Default::default()`, where the previous all-interfaces default tripped the Windows Defender Firewall prompt during `cargo test` and exposed builder-constructed servers to the local network. ([#3400](https://github.com/open-telemetry/otel-arrow/issues/3400))
- `pdata`: OTAP logs/metrics/traces views and OTLP encoders now accept a missing root payload and produce 0 rows / an empty result instead of erroring, matching the updated spec where a missing payload is semantically equivalent to one with 0 rows. ([#3444](https://github.com/open-telemetry/otel-arrow/issues/3444))
- `pdata`: Fix silent attribute loss when decoding OTAP batches whose root IDs are not monotonic in resource/scope visitation order ([#3448](https://github.com/open-telemetry/otel-arrow/issues/3448))
  The OTLP decoder joined child records (attributes, datapoints, span
  events/links) to parents with a shared forward-only cursor that assumed parent
  IDs were visited in ascending order. When root IDs are not monotonic along
  `(resource_id, scope_id, id)` visitation order, a later-visited smaller-ID
  record's child rows were skipped, silently dropping all of that record's
  attributes with no error. `ChildIndexIter::new` now binary-searches
  (`SortedBatchCursor::seek_to_parent`) to each parent's rows, making the join
  order-independent for logs, metrics, and traces.

- `pipeline`: Report durable buffer per-signal data-loss metrics as synchronous Counters, lowers cost to export delta temporality. ([#3117](https://github.com/open-telemetry/otel-arrow/issues/3117))
  The per-signal dropped/expired metrics (`dropped_{log_records,spans,metric_datapoints}`
  and `expired_{log_records,spans,metric_datapoints}`) were `ObserveCounter`s exported as
  cumulative regardless of the configured temporality. Their source
  (`engine.drain_*_pending()`) is delta-native, so they are now plain `Counter`s: a Delta
  exporter reports per-interval loss and a cumulative exporter still reports a monotonic Sum.
- `pipeline`: The journald receiver now follows newly appended entries when `start_at: end` and no checkpoint exists - including on an empty journal, or one whose filters match none of the existing entries. Previously it sought the journal tail but never anchored the read head, so the follow loop never advanced onto new entries: a fresh `start_at: end` receiver emitted no records and never committed a checkpoint. ([#3395](https://github.com/open-telemetry/otel-arrow/issues/3395))
  `sd_journal_seek_tail()` parks the read head after the most recent entry without making any entry current; from there a bare `sd_journal_next()` advances toward a following entry, finds none, and returns `0` (the EOF marker) without anchoring; it does not move backward. (It is `sd_journal_step_one()`, not `sd_journal_next()`, that libsystemd documents as behaving like `sd_journal_previous()` at the tail.) The fresh `StartAt::End` start now issues `sd_journal_seek_tail()` then a single `sd_journal_previous()` to anchor on the last existing entry, so the worker's first `next()` steps forward onto genuinely new entries. When `previous()` finds no entry (empty or fully-filtered journal) the head is repositioned with `sd_journal_seek_head()` to avoid a permanent stall at the tail. This is the accepted best-effort idiom (see systemd/systemd#17662); across rotated or multi-file journals the tail position is approximate, and `start_at: end` has no durable resume anchor until the first checkpoint commit.
- `pipeline`: Fix shutdown deadlock in OTAPExporter when stream queues are full and the downstream receiver is unreachable. ([#3411](https://github.com/open-telemetry/otel-arrow/issues/3411))
  The exporter's enqueue loop now checks for shutdown signals while waiting for
  queue capacity, and gRPC connection attempts are abortable on shutdown.

- `pipeline`: OTLP gRPC exporter now classifies gRPC status codes as retryable or permanent per the OTLP specification. The OTLP gRPC receiver maps permanent NACKs to INTERNAL and transient NACKs to UNAVAILABLE. ([#1920](https://github.com/open-telemetry/otel-arrow/issues/1920))

<!-- previous-version -->

## v0.49.0

### :stop_sign: Breaking changes :stop_sign:

- `engine`: Pass `&ExtensionContext` to `ExtensionFactory.create` so extensions can register custom metric sets and extension entities at construction time. ([#3285](https://github.com/open-telemetry/otel-arrow/issues/3285))
  After PipelineContext was decoupled from extensions, factories had no way to
  build a `MetricSet<T>` (no public constructor) or otherwise register telemetry
  before the extension started. The new first argument re-opens that path with a
  narrower, extension-scoped context. All in-tree factories and tests have been
  updated.

- `engine`: Add scope-agnostic extension lifecycle monitor with per-variant telemetry. ([#3143](https://github.com/open-telemetry/otel-arrow/issues/3143))
  Decouples the extension subsystem from PipelineContext via a new
  ExtensionContext carrying an opaque (scope.kind, scope.id) attribute pair,
  so extensions can be hosted at pipeline scope today and engine/group scope
  in the future without changing the attribute shape. Local and shared
  extension variants are each registered as distinct telemetry entities and
  driven by a dedicated ExtensionMetricsMonitor that owns its own collection
  interval and shutdown fan-out per scope.

  Breaking changes to the public API of `otap-df-engine`:
  - `ExtensionFactory::create` no longer receives `PipelineContext`. Its
    signature is now `(ExtensionId, Arc<ExtensionUserConfig>, &ExtensionConfig)
    -> Result<ExtensionBundle, Error>`. Out-of-tree extensions need to be
    updated to drop the `PipelineContext` parameter.
  - `PipelineContext::register_channel_entity` and `channel_attribute_set`
    are renamed to `register_node_channel_entity` and
    `node_channel_attribute_set`. The `ChannelAttributeSet` struct is split
    into `NodeChannelAttributeSet` and `ExtensionChannelAttributeSet`.

- `observability`: Self-telemetry metric attributes are now split across the correct OpenTelemetry layers instead of all being emitted as data-point attributes ([#3161](https://github.com/open-telemetry/otel-arrow/issues/3161))
  Metric entity identity moves to the instrumentation scope (`otel_scope_*`
  labels); logs already emitted entity identity on scope. Process/host identity
  (`host.id`, `container.id`, `service.instance.id`) is now applied
  consistently to the Resource layer for both metrics and logs (SDK `Resource`
  / Prometheus `target_info`). Resource attributes are no longer per-metric
  labels (query `target_info`), and metric entity attributes are now
  `otel_scope_`-prefixed on the admin Prometheus output.

- `query-engine`: changes keyword "exclude" to "remove", and changes "date_time" literal tag to "timestamp" to align with nascent spec ([#3051](https://github.com/open-telemetry/otel-arrow/issues/3051))
- `query-engine`: OPL `rename` syntax changed from `rename attributes["new"] = attributes["old"]` to `rename attributes "old" as "new"`. The `project-rename` alias has been removed from OPL. ([#3224](https://github.com/open-telemetry/otel-arrow/issues/3224))

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Rust dependencies. ([#3216](https://github.com/open-telemetry/otel-arrow/issues/3216), [#3217](https://github.com/open-telemetry/otel-arrow/issues/3217), [#3293](https://github.com/open-telemetry/otel-arrow/issues/3293), [#3301](https://github.com/open-telemetry/otel-arrow/issues/3301), [#3308](https://github.com/open-telemetry/otel-arrow/issues/3308), [#3326](https://github.com/open-telemetry/otel-arrow/issues/3326))
- `engine`: Add an optional `purpose` field to flow_metric config, emitted as the `flow.purpose` scope attribute so OTel View selectors can target distinct flavors of flow work. ([#2859](https://github.com/open-telemetry/otel-arrow/issues/2859))
  The `flow.purpose` attribute is always emitted on flow metrics; when `purpose` is omitted it carries an empty value, so existing single-`flow`-scope selectors keep matching.
- `engine`: Add controller extension hooks, static validation, fail-fast runtime error handling, and an opt-in read-only controller monitor extension. ([#3263](https://github.com/open-telemetry/otel-arrow/issues/3263))
- `engine`: Add full-engine live reconciliation primitives plus Admin HTTP endpoints for config snapshots, config reconciliation, pipeline group creation, and pipeline/group deletion. ([#3266](https://github.com/open-telemetry/otel-arrow/issues/3266))
- `otap`: Propagate the receiver-observed peer socket address on `OtapPdata` so processors can read request-scoped transport facts via `OtapPdata::peer_addr()`. ([#3220](https://github.com/open-telemetry/otel-arrow/issues/3220))
  Adds an optional `Option<SocketAddr>` peer-address slot to the `Context`
  carried by every `OtapPdata`, populated by the OTLP gRPC, OTLP HTTP, OTAP
  gRPC, and syslog/CEF TCP receivers from the accepting socket. Receivers
  without a real socket (file-based, journald, UDS) leave it `None`. The
  value is preserved across transport boundaries by `clone_without_context`
  and is exposed via `OtapPdata::peer_addr()` so processors that care
  (notably the k8sattributes processor's `pod_association: connection` and
  `passthrough` modes) can opt in to reading it.

- `pipeline`: Add optional `headers` config field to `HttpClientSettings` and `GrpcClientSettings` for sending static request headers (e.g. `Authorization`, tenant routing) on every outbound OTLP/HTTP and OTLP/gRPC request ([#3303](https://github.com/open-telemetry/otel-arrow/issues/3303))
  Headers are validated at config load: the OTLP/HTTP exporter rejects
  protocol-reserved names (Content-Type/Content-Encoding/Content-Length/Host)
  and response-negotiation names (Accept/Accept-Encoding), and the OTLP/gRPC
  exporter rejects transport-reserved metadata (Content-Type/TE/User-Agent and
  the `grpc-` prefix); protocol headers always take precedence. The gRPC static
  metadata is built
  once at startup so the per-message hot path keeps its zero-allocation fast
  path. The OTAP (Arrow) exporter shares `GrpcClientSettings` but does not apply
  static headers to its streams yet, so it rejects a non-empty `headers` map at
  config load rather than silently dropping it. This is the static-header
  complement to header propagation (#2563).

- `pipeline`: Add TDH (Trace Data Helper) decoder for ETW tracelogging events in the ETW receiver ([#2783](https://github.com/open-telemetry/otel-arrow/issues/2783))
- `pipeline`: Add static gRPC endpoint syntax validation and optional startup_check (none/dns/connect) to OTLP gRPC and OTAP exporters ([#3211](https://github.com/open-telemetry/otel-arrow/issues/3211))
- `pipeline`: Add opt-in Linux per-process metrics to the host metrics receiver. ([#3066](https://github.com/open-telemetry/otel-arrow/issues/3066))
  Per-process metric series include `process.pid` by default and require it when enabled to avoid indistinguishable same-command process series.

- `pipeline`: Implement journald receiver ingestion, encoding, and cursor checkpointing. ([#2858](https://github.com/open-telemetry/otel-arrow/issues/2858))
  Adds the Linux sd-journal worker, OTAP log projection, downstream Ack/Nack
  handling, durable cursor commits, and source metrics for the journald receiver.

- `pipeline`: Improve engine configuration and node documentation for users discovering dataflow pipelines. ([#3212](https://github.com/open-telemetry/otel-arrow/issues/3212))
- `pipeline`: Add grouped session and per-subscription pending limits to the Linux user_events receiver. ([#3071](https://github.com/open-telemetry/otel-arrow/issues/3071))
- `pipeline`: Add optional `user_agent` config field to `HttpClientSettings` and `GrpcClientSettings` for custom User-Agent headers ([#3138](https://github.com/open-telemetry/otel-arrow/issues/3138))
- `pipeline`: Add `exporter.azure_monitor.in_flight_log_records` gauge to the Azure Monitor exporter for retry-backpressure visibility. ([#3304](https://github.com/open-telemetry/otel-arrow/issues/3304))
  The gauge reports the number of log records currently in-flight at the
  exporter (enqueued export requests awaiting completion, including records
  being retried).

- `pipeline`: Add end-to-end integration test for the ETW receiver on Windows ([#2783](https://github.com/open-telemetry/otel-arrow/issues/2783))
  Drives the ETW receiver from a `TestRuntime`, emits TraceLogging events via
  both the dynamic (`tracelogging_dynamic`) and static (`tracelogging`)
  producer crates, and asserts the decoded events arrive in an OTAP Arrow
  batch with the expected scalar, string, and nested-struct field values.
  Gated on `--ignored` and Administrator privileges; runs in CI on
  `windows-latest`.

- `pipeline`: Preserve `OtapPdata::peer_addr` across merging processors (`batch_processor`, `temporal_reaggregation_processor`) by merging contributing inputs' peer addresses via the new `Context::merge_peer_addr` helper. ([#3228](https://github.com/open-telemetry/otel-arrow/issues/3228))
  Adds `Context::merge_peer_addr`, which returns `Some(addr)` only when every
  contributing input observed the same peer address and `None` otherwise.
  `batch_processor` and `temporal_reaggregation_processor` - the two processors
  that rebuild `OtapPdata` with a fresh `Context` when merging multiple inputs
  - now apply this helper so single-peer streams retain the receiver-observed
  peer address end-to-end, while multi-peer merges keep `peer_addr` as `None`
  to avoid misattribution.

- `pipeline`: Align the ETW receiver with the OpenTelemetry logs data model appendix ETW mapping - preserve the raw ETW level in the `etw.level` attribute so the SeverityNumber mapping stays reversible, and emit `SeverityText` using the standardized ETW level names (`LOG_ALWAYS`, `CRITICAL`, `ERROR`, `WARNING`, `INFO`, `VERBOSE`) ([#2783](https://github.com/open-telemetry/otel-arrow/issues/2783))
- `pipeline`: Expose object-store retry settings on the Parquet exporter and add flush outcome metrics. ([#3052](https://github.com/open-telemetry/otel-arrow/issues/3052))
- `pipeline`: OTAP exporter now supports static request `headers` natively: configured headers are attached once as the initial metadata of each Arrow log/metric/trace stream. The previous config-load rejection is removed. ([#3314](https://github.com/open-telemetry/otel-arrow/issues/3314))
  Headers are sent once per stream establishment, not per `BatchArrowRecords`, so the per-message hot path remains allocation-free. Header validation (ASCII-only, no gRPC-reserved metadata) is shared with the OTLP/gRPC exporter via `GrpcClientSettings`.
- `query-engine`: Add user guide for OPL ([#3183](https://github.com/open-telemetry/otel-arrow/issues/3183))
- `query-engine`: Add `fork` operator call to OPL language and support in query-engine ([#3188](https://github.com/open-telemetry/otel-arrow/issues/3188))
- `query-engine`: Adds small application that serves an interactive playground for crafting OPL programs ([#3214](https://github.com/open-telemetry/otel-arrow/issues/3214))
- `query-engine`: Adds `drop` operator to OPL for unconditionally discarding telemetry data ([#3253](https://github.com/open-telemetry/otel-arrow/issues/3253))
- `query-engine`: Adds support for comments in OPL programs ([#3151](https://github.com/open-telemetry/otel-arrow/issues/3151))
- `query-engine`: Add `Bytes` type keyword support for OPL type-checking expressions (e.g. `attributes["x"] is Bytes`). ([#3223](https://github.com/open-telemetry/otel-arrow/issues/3223))

### :toolbox: Bug fixes :toolbox:

- `otap`: Fix gRPC startup DNS checks to skip local DNS only when the target endpoint actually uses a configured proxy. ([#3222](https://github.com/open-telemetry/otel-arrow/issues/3222))
- `otap`: Fix build failure (E0433) when a dependent crate is compiled without a crypto-* feature, by gating the rustls ring fallback in ensure_crypto_provider() behind the test-utils feature. ([#3280](https://github.com/open-telemetry/otel-arrow/issues/3280))
  rustls is pinned with default-features off, so rustls::crypto::ring only exists
  when the ring feature is enabled (via a crypto-* feature or test-utils). The
  unconditional fallback referenced that module even when it was configured out,
  breaking lib-only checks of crates that depend on otap-df-otap without selecting
  a crypto provider.

- `pdata`: Handle Duration and Timestamp cardinality estimation across all Arrow time units in concatenate (previously panicked). ([#3181](https://github.com/open-telemetry/otel-arrow/issues/3181))
- `pipeline`: Add the optional `event_name` field to the Parquet exporter logs schema so it is no longer silently dropped. ([#3270](https://github.com/open-telemetry/otel-arrow/issues/3270))
  The `event_name` column already exists in the canonical OTAP logs schema but was
  missing from the hand-written Parquet exporter logs template. Logs that carry
  `event_name` are now written with the value preserved; logs without it produce a
  NULL column.

- `pipeline`: Transform processor no longer returns a config error when the query has leading whitespace. ([#3209](https://github.com/open-telemetry/otel-arrow/issues/3209))
- `query-engine`: Fix `coalesce` to preserve spans missing the first attribute by using an outer join when aligning attribute batches. ([#3078](https://github.com/open-telemetry/otel-arrow/issues/3078))
- `query-engine`: Resolves handful of correctness issues in the otap query-engine related to logical expression evaluation ([#3003](https://github.com/open-telemetry/otel-arrow/issues/3003))

<!-- previous-version -->

## v0.48.0

### :rocket: New components :rocket:

- `pipeline`: Add the journald receiver configuration and factory skeleton. ([#2858](https://github.com/open-telemetry/otel-arrow/issues/2858))
  Adds Linux-only receiver registration, validated source/checkpoint/batch configuration,
  lifecycle metrics, and a process-local source lease. Worker ingestion and checkpoint
  persistence will land in follow-up PRs.

### :bulb: Enhancements :bulb:

- `all`: Adopt the chloggen tool for managing changelog entries. ([#1423](https://github.com/open-telemetry/otel-arrow/issues/1423))
- `dependencies`: Upgrade various Rust dependencies. ([#2548](https://github.com/open-telemetry/otel-arrow/issues/2548), [#2637](https://github.com/open-telemetry/otel-arrow/issues/2637), [#2639](https://github.com/open-telemetry/otel-arrow/issues/2639), [#2640](https://github.com/open-telemetry/otel-arrow/issues/2640), [#2707](https://github.com/open-telemetry/otel-arrow/issues/2707), [#2760](https://github.com/open-telemetry/otel-arrow/issues/2760), [#2762](https://github.com/open-telemetry/otel-arrow/issues/2762), [#2800](https://github.com/open-telemetry/otel-arrow/issues/2800), [#2831](https://github.com/open-telemetry/otel-arrow/issues/2831), [#2915](https://github.com/open-telemetry/otel-arrow/issues/2915), [#2921](https://github.com/open-telemetry/otel-arrow/issues/2921), [#2965](https://github.com/open-telemetry/otel-arrow/issues/2965), [#2968](https://github.com/open-telemetry/otel-arrow/issues/2968), [#2976](https://github.com/open-telemetry/otel-arrow/issues/2976), [#2979](https://github.com/open-telemetry/otel-arrow/issues/2979), [#2998](https://github.com/open-telemetry/otel-arrow/issues/2998), [#3081](https://github.com/open-telemetry/otel-arrow/issues/3081), [#3091](https://github.com/open-telemetry/otel-arrow/issues/3091), [#3092](https://github.com/open-telemetry/otel-arrow/issues/3092), [#3113](https://github.com/open-telemetry/otel-arrow/issues/3113), [#3114](https://github.com/open-telemetry/otel-arrow/issues/3114), [#3130](https://github.com/open-telemetry/otel-arrow/issues/3130), [#3133](https://github.com/open-telemetry/otel-arrow/issues/3133), [#3147](https://github.com/open-telemetry/otel-arrow/issues/3147), [#3148](https://github.com/open-telemetry/otel-arrow/issues/3148), [#3150](https://github.com/open-telemetry/otel-arrow/issues/3150))
- `pipeline`: Add optional `user_agent` config field to the Azure Monitor exporter for injecting a custom User-Agent HTTP header on all outgoing requests including heartbeat. ([#3137](https://github.com/open-telemetry/otel-arrow/issues/3137))
- `pipeline`: Add metric-name filtering (include/exclude with `strict` or `regexp` match) to the filter processor. ([#2777](https://github.com/open-telemetry/otel-arrow/issues/2777))
- `pipeline`: Hardens flow metric config to throw an error if the user attempts to configure a flow metric with an unreachable end node. ([#3009](https://github.com/open-telemetry/otel-arrow/issues/3009))
- `pipeline`: Add opt-in Linux load average metrics to the host metrics receiver. ([#3067](https://github.com/open-telemetry/otel-arrow/issues/3067))
- `pipeline`: Improve OTLP performance by avoiding converting to OTAP before counting items. ([#2993](https://github.com/open-telemetry/otel-arrow/issues/2993))
  The perf exporter previously converted every incoming payload into an
  OtapArrowRecords batch solely to call num_items(). For OTLP-bytes payloads
  this Arrow encoding dominated the exporter's CPU (~50%) and could bottleneck
  single-core throughput. It now uses OtapPayload::num_items().

<!-- previous-version -->
