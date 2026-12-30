# Oracle Receiver

This receiver is currently pre-1.0. Its public API may evolve between minor
releases.

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `urn:otel:receiver:oracle`
- Crate: `otel-arrow-dfe-contrib-nodes`
- Feature gate: `oracle` (opt-in; not enabled by `contrib-receivers`)
- Stability: Experimental
- Output: OTLP logs, one log record per selected database row
- Execution: One query per receiver, in a single-core pipeline

## Overview

The Oracle receiver polls an operator-authored, read-only SQL query using a
snapshot mode, a typed scalar cursor, or a composite timestamp and signed-integer
tie-breaker. It maps returned
rows to structured OTLP logs and saves acknowledged progress in filesystem
checkpoints.

Oracle connection management, SQL validation, and native type conversion live in
this receiver. Scheduling, log encoding, downstream ACK/NACK handling, and
checkpoint storage use the [shared scraper][scraper].

This is scheduled query polling, **not Change Data Capture (CDC)**. Delivery is
conditionally at least once, subject to the
[source-data and downstream requirements](#delivery-guarantees). It is not
exactly once and does not implement every capability proposed in the
[database receiver RFC][database-rfc].

## Getting Started

For startup-only Azure Key Vault credentials, see the
[AKV Basic Auth provider](../../../../contrib-extensions/src/azure_key_vault_user_pass_auth/README.md)
and [complete AKV pipeline](../../../../../configs/oracle-akv-console.yaml).
This uses the same `basic_auth_provider` binding, without local password files.

1. Choose [snapshot polling](#snapshot-mode) for periodic full results, or prepare
   stable rows with a unique, commit-ordered scalar or composite cursor. Read
   [Delivery guarantees](#delivery-guarantees) before choosing a timestamp column.
2. Install [Oracle Instant Client](#oracle-instant-client-installation) on the
   engine host and provision a least-privileged account with read access to the
   selected data.
3. Set the username in a shared credential extension's YAML and mount its
   password file so the engine can read it. Provide a persistent, writable
   checkpoint directory and bind the receiver's `basic_auth_provider`
   capability to the extension.
4. Adapt the [complete pipeline example](#full-configuration), then use the
   [Windows or Linux commands](#running) to start it on one core.

Fields marked **required** must be provided. Collection interval, query timeout,
fetch size and catch-up budgets have defaults. Unknown fields are rejected.

## Configuration

### Native Configuration

This reference describes the YAML accepted by the OTEL-Arrow engine.

Configure database connectivity, one query, its composite watermark, and
checkpoint behavior in the receiver's `config` block. Configure credential
acquisition through a pipeline extension and capability binding, and choose
destination routing in the pipeline's connections and exporters.

`connection.instant_client_dir` selects the native Oracle libraries. The
composite watermark uses nested `timestamp` and `tie_breaker` objects, each with
explicit `bind` and `initial` values, under `mode: composite`. Scalar mode
supports signed integers, unsigned integers, strings, and timestamps. Snapshot
mode requires no cursor columns. Supply every field marked required below,
including `max_batch_bytes` and `nack_backoff`.

### Top-Level Fields

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `source_id` | string | **required** | Non-empty output label and checkpoint namespace, at most 256 UTF-8 bytes. Do not include credentials or sensitive connection details. |
| `source_context` | object | omitted | Optional effective principal, default schema, and visibility revision; see [logical source context](#logical-source-context). |
| `connection` | object | **required** | Oracle connection string and Instant Client directory. |
| `query` | object | **required** | One SQL statement and its polling, row, byte, and timeout limits. |
| `watermark` | object | **required** | Snapshot selection, or a scalar/composite cursor definition and initial position. |
| `checkpoint` | object | **required** | State directory, NACK policy, replay backoff, and checkpoint-write failure limit. |

These fields belong inside a node's `config:` block, not at the pipeline root.
There is no `queries` list, `query.name`, configurable `query.output`, or
`query.error_policy` field.

### Logical source context

Optional top-level `source_context: {principal: audit_reader, schema: AUDIT,
revision: "1"}` declares the effective login, default schema, and visibility
policy version. Context changes reject existing saved progress; password-only
rotation does not. This does not configure the session or coordinate readers.
See [logical database-source identity and migration](../../../../scraper/README.md#logical-database-source-identity)
before enabling it for an existing checkpoint. The output `source_id` is a label,
not the path-independent database identity or an exclusive-reader guard.

### Connection

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `connection.connect_string` | string | **required** | Non-empty, single-address Easy Connect string, for example `//database.example.com:1521/ORCL`. |
| `connection.instant_client_dir` | string | **required** | Non-empty path to the extracted Instant Client libraries on the engine host. All Oracle receivers in one process must use the same directory. |

The adapter adds `connect_timeout` and `transport_connect_timeout`, each capped
at 10 seconds and bounded by the configured query timeout, rounded to at least
one second. It rejects connection descriptors beginning with `(`, multiple
comma-separated addresses, and user-supplied `connect_timeout`,
`transport_connect_timeout`, `retry_count`, or `retry_delay` options.
These bounds do not establish a whole-poll deadline.

Setting `instant_client_dir` does not replace operating-system library-loader
setup. See [Oracle Instant Client installation](#oracle-instant-client-installation).
Changing this directory requires a process restart because client initialization
is process-global.

### Authentication

For mounted secrets, use the
[flat-file username/password extension](../../../../contrib-extensions/src/flat_file_user_pass_auth/README.md)
with `username` in YAML and `password_secret_file`.

The extension owns password-file loading, validation, caching, and periodic
refresh. Configure the username and password-file path like the following example:

```yaml
version: otel_dataflow/v1
engine: {}
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
groups:
  default:
    pipelines:
      main:
        extensions:
          oracle-credentials:
            type: urn:otel:extension:flat_file_user_pass_auth
            config:
              username: oracle_reader
              password_secret_file: '${env:ORACLE_PASSWORD_FILE:-/run/oracle-secrets/password}'
              password_secret_file_refresh: 1m
        nodes:
          oracle-audit:
            type: urn:otel:receiver:oracle
            capabilities:
              basic_auth_provider: oracle-credentials
            config:
              source_id: oracle-audit
            ....
```

An already-open Oracle session is reused, not reauthenticated on each refresh.
New connections and reconnects use the current provider snapshot. Password
rotation does not change checkpoint identity. A username change must still
refer to the same logical source; use schema-qualified queries and do not
reuse a checkpoint for a different schema or source.

### Query

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `query.statement` | string | **required** | One read-only [native query](#native-source-sql), retaining explicit cursor predicates/order in incremental modes, at most 16 KiB after trimming surrounding whitespace and the optional final semicolon. |
| `query.event_time_column` | string | unset | Selected `DATE` or `TIMESTAMP` family column or alias for event time in any watermark mode. Values without a timezone are interpreted as UTC. |
| `query.interval` | duration string | `1m` | Between `1m` and `24h`, inclusive, with whole-second precision. `1.5m` is valid (90 seconds); `60.5s` is not. Delay after a poll cycle ends; acknowledged catch-up pages do not wait this interval. |
| `query.fetch_size_rows` | integer | `300` | Between `1` and `10000`, and no greater than `max_rows_per_poll`. Target rows per native fetch, further capped by row and byte budgets. |
| `query.max_rows_per_poll` | integer | **required** | Between `1` and `10000`. Maximum rows fetched per page, including catch-up pages. |
| `query.max_batch_bytes` | byte count or size string | **required** | Between 1 byte and 256 MiB, inclusive. For example, `10485760` or `10 MiB`. Applied separately to normalized row storage and encoded OTLP. |
| `query.timeout` | duration string | `30s` | Positive whole seconds from `1s` through `5m`. Whole-operation deadline for each validation, reconnect, or page fetch, plus bounded cleanup below. Not a whole-poll or downstream-ACK deadline. |
| `query.catch_up.max_pages` | integer | `32` | Between `1` and `1024`. Maximum page fetches per cycle, including empty probes. Set to `1` for single-page cycles. |
| `query.catch_up.max_duration` | duration string | `10s` | Between `1ms` and `5m`. Elapsed cycle budget for admitting another fetch, not an in-flight query deadline. |

Catch-up remains ACK-gated with one pending page. It stops on an empty page,
budget exhaustion, downstream admission pressure, or a stop request. The receiver
also observes the pipeline's process-memory admission state.

Omitting the three operational settings selects `interval: 1m`, `timeout: 30s`,
and `fetch_size_rows: 300`. Explicit blank, null, negative or invalid values are
rejected, not replaced with defaults or rounded. A configured page limit below
300 requires an explicitly smaller fetch size. Product configuration may hold
the timeout and fetch size fixed while still using these native defaults.

`query.max_batch_bytes` controls both row-normalization and encoding budgets.
For example, `max_batch_bytes: 10 MiB` caps each of the normalized-row and encoded-payload
representations at 10 MiB separately; it does not cap their combined memory use.

The encoder emits the largest non-empty row prefix that fits the encoded
ceiling. The checkpoint candidate is the last row actually emitted. Remaining
rows are queried again after that cursor. If the first row alone exceeds either
budget, the receiver fails explicitly rather than skipping the row.
Native fetch buffers, metadata, allocator overhead, and intermediate
representations are additional memory; this is not a process-RSS limit.

Earlier pre-release configurations must rename `query.fetch_size` to
`query.fetch_size_rows`. The old name is rejected, not silently ignored.
The 300-row default, native fetch bounds, and checkpoint fingerprint are unchanged.

### Watermark

`watermark.mode` accepts `snapshot`, `composite`, or `scalar`. In composite mode, the timestamp and tie-breaker
form an exclusive lower bound: the first poll selects rows strictly after the
configured initial pair; subsequent polls use the last committed pair.

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `watermark.mode` | string | **required** | `composite` for the fields below; `scalar` uses the separate schema below. `snapshot` requires only the mode field. |
| `watermark.timestamp.column` | string | **required** | Timestamp result-column name, including aliases. |
| `watermark.timestamp.bind` | string | **required** | Named query parameter without `:`. ASCII letters, digits, and `_` only, starting with a letter or `_`. |
| `watermark.timestamp.initial` | string | **required** | Oracle timestamp text, such as `"1970-01-01 00:00:00"`, with at most nine digits per numeric component. Fractional precision above nine digits is rejected, not truncated. Used only when no checkpoint exists. |
| `watermark.timestamp.timezone` | string | **required** | Must be `UTC`, ignoring ASCII case. The adapter sets its Oracle session timezone to UTC. |
| `watermark.tie_breaker.column` | string | **required** | Signed-integer tie-breaker result-column name. |
| `watermark.tie_breaker.bind` | string | **required** | Named parameter with the same syntax as the timestamp bind. |
| `watermark.tie_breaker.initial` | signed 64-bit integer | **required** | Initial tie-breaker; zero is valid but is not a default. |

Cursor columns and bind names must each be distinct, ignoring ASCII case.
Cursor column settings are result names, not SQL identifier expressions.
Names may contain spaces or punctuation; the receiver resolves live metadata
and checks them against the explicitly selected cursor references. Use the name itself, without
adding SQL quoting. Names are limited to 128 bytes without control characters.

Both returned cursor values must be non-null; nullable metadata is accepted. Supported timestamp metadata
is Oracle `DATE`, `TIMESTAMP`, `TIMESTAMP WITH TIME ZONE`, or
`TIMESTAMP WITH LOCAL TIME ZONE`. Tie-breaker metadata must be `Int64` or
`NUMBER(p,0)` with `1 <= p <= 18`; unconstrained, fractional, unsigned, and
wider numeric cursor types are rejected.

Initial and checkpoint cursor timestamps must be exactly representable by the
cursor column's fractional precision. For `TIMESTAMP(6)`, `.123456000` is valid
but `.123456789` is rejected; `DATE` requires whole seconds. The receiver reports
a configuration error before executing a normal poll with a lossy bind, rather
than truncating the timestamp and reading rows before the requested start.
Timezone offsets are still normalized to UTC without changing the instant.

The tie-breaker must be unique within each timestamp group. The receiver checks
column presence, types, and nullability, but cannot prove source uniqueness,
commit ordering, or immutability.

#### Scalar cursor configuration

A scalar cursor uses one unique, non-null, stable key and one named parameter.
The starting value is an exclusive lower bound. Do not use a non-unique timestamp
as a scalar key; retain composite mode when several rows can share a timestamp.

```yaml
watermark:
  mode: scalar
  column: EVENT_ID
  bind: last_key
  initial:
    type: uint64
    value: 0
```

For integers and timestamps, keep the explicit cursor predicate and ordering:

```sql
SELECT EVENT_ID, PAYLOAD FROM OTAP_ORACLE_EVENTS
WHERE EVENT_ID > :last_key
ORDER BY EVENT_ID ASC
```

Return the configured cursor reference, optionally under a result alias.
Native filters, joins, and subqueries are allowed. Keep the required keyset
as a mandatory `WHERE` condition and add business filters with `AND`. The
receiver binds cursor values through typed parameters, never SQL interpolation.

| `initial.type` | Oracle column | Value requirements |
| --- | --- | --- |
| `int64` | `NUMBER(p,0)` with p=1..19, or native Int64 | Exact signed 64-bit value. Out-of-range rows fail conversion. |
| `uint64` | `NUMBER(p,0)` with p=1..20, or native UInt64 | Exact unsigned 64-bit value. Negative or out-of-range rows fail conversion. |
| `timestamp` | DATE or TIMESTAMP family | Parseable UTC timestamp, with no numeric component longer than nine digits. |
| `string` | VARCHAR2 only | Nonempty UTF-8 text, no NUL, at most 1024 UTF-8 bytes. See collation requirements below. |

Actual scalar cursor values must be non-null. Unsupported or unspecified numeric
precision/scale, floating point, decimal/fractional, boolean, RAW, CHAR, and
national-character cursor types are rejected. A NUMBER column can contain values
outside the selected Rust integer range; those rows stop progress rather than
rounding or wrapping. Full uint64 values never pass through i64 or floating point.

Scalar and composite timestamps use native type-aware handling. Metadata
discovery uses a lossless zoned timestamp bind; normal paging uses the exact
Oracle timestamp family and precision. Configured initial timestamps are canonicalized
to UTC before fingerprinting. Cursors are extracted from the already-normalized
output row, without a second native decode.

Set `query.event_time_column: EVENT_TIME` to use a selected timestamp column
or result alias without changing paging or checkpoints. This takes precedence
over the timestamp cursor in timestamp scalar and composite modes. If unset,
the timestamp cursor supplies event time when present. With no mapped column,
a null value, the Unix epoch, or a value outside OTLP's timestamp range, the
record uses observation time. The column remains in the body.

For example, consider an integer scalar watermark on `EVENT_ID` with
`source_id: oracle-audit`. The query returns this input row:

| EVENT_ID | MESSAGE |
| ---: | --- |
| 42 | `ready` |

The resulting OTLP `LogRecord`, shown in abbreviated YAML, is:

```yaml
time_unix_nano: <poll observation time>
observed_time_unix_nano: <poll observation time>
severity_text: INFO
event_name: database.query.row
body:
  EVENT_ID: 42
  MESSAGE: ready
attributes:
  receiver.database.source_id: oracle-audit
  receiver.database.query.name: oracle-audit
```

`EVENT_ID` remains in the body even though it controls polling progress. Because
it is an integer rather than a timestamp, both record times use the observation
time. A timestamp scalar watermark would instead supply `time_unix_nano` while
`observed_time_unix_nano` would still record when the row was collected.

##### Oracle string ordering

Oracle treats an empty string as SQL NULL, so an empty initial string is invalid.
Use an explicit nonempty lower bound that is below every desired source key.
String mode requires an AL32UTF8 database character set, VARCHAR2 cursor metadata,
and support for Oracle's COLLATE operator. The receiver checks the database
character set once per connection before preparing the configured query. The
account must be able to read `NLS_DATABASE_PARAMETERS`; failure is not bypassed.

Keep explicit BINARY collation on both predicate operands and the ordering key:

```sql
SELECT EVENT_KEY, PAYLOAD FROM OTAP_ORACLE_EVENTS
WHERE EVENT_KEY COLLATE BINARY > :last_key COLLATE BINARY
ORDER BY EVENT_KEY COLLATE BINARY ASC
```

This prevents session or declared column linguistic collation from disagreeing
with the shared runtime's UTF-8 ordering. See Oracle's
[COLLATE operator](https://docs.oracle.com/en/database/oracle/oracle-database/19/sqlrf/COLLATE-Operator.html)
and [comparison rules](https://docs.oracle.com/en/database/oracle/oracle-database/19/sqlrf/Data-Type-Comparison-Rules.html). CHAR padding and national-character
ordering are not supported. A server/configuration without COLLATE support will
reject statement preparation; no linguistic fallback is used.

Scalar progress uses the ACK/NACK and durable checkpoint behavior defined by the
[shared scraper delivery contract][scraper-delivery]. Only the last emitted row
is committed after ACK and a successful write; rejected or byte-deferred rows
are re-queried. The mode, key, bind, and typed initial value identify scalar
checkpoints. Existing composite fingerprint schemas and checkpoint
representations are preserved. Switching mode or type requires an intentional
new checkpoint identity or migration, not reinterpreting existing progress.
Source commit visibility and retention remain requirements for both modes;
monotonically allocated IDs alone are insufficient.

### Snapshot Mode

Set only `mode: snapshot` in the watermark block. No result column, bind, initial
value, or `ORDER BY` is needed. Nullable columns and duplicate rows are allowed.
For example, replace the query and watermark blocks in the full configuration
with:

```yaml
query:
  statement: SELECT STATUS, COUNT(*) AS TOTAL FROM AUDIT_LOGS GROUP BY STATUS
  interval: 1m
  timeout: 30s
  max_rows_per_poll: 1000
  fetch_size_rows: 100
  max_batch_bytes: 4MiB
watermark:
  mode: snapshot
```

Snapshot SQL retains the single read-only source restriction: no user
parameters, `FOR UPDATE`, `INTO`, or additional executable statements.
Native joins, CTEs, subqueries, expressions, comments, and set operations are
allowed. Source ordering and row limits retain their native meaning.
All returned columns are mapped to the log body. To use a selected timestamp
column or alias as event time, set `query.event_time_column`. Without this
setting, or when the value is null or outside OTLP's range, event time is the
poll observation time. Snapshot mode still returns the complete result on
every poll, including unchanged rows.

For example, if the query returns this result row:

| STATUS | TOTAL |
| --- | ---: |
| `OPEN` | 17 |

the receiver emits an abbreviated OTLP `LogRecord` like:

```yaml
time_unix_nano: <poll observation time>
observed_time_unix_nano: <poll observation time>
severity_text: INFO
event_name: database.query.row
body:
  STATUS: OPEN
  TOTAL: 17
attributes:
  receiver.database.source_id: oracle-audit
  receiver.database.query.name: oracle-audit
```

The `TOTAL` alias is an ordinary returned column in snapshot mode; no result
column is interpreted as checkpoint progress.

Each full nonempty result is one ACK-driven checkpoint unit. The checkpoint
stores a revision and no source position (`cursor: null`), not the result rows.
After ACK and a successful write, the next query waits `query.interval`;
catch-up does not repeatedly execute snapshots within that interval. Empty
results emit no batch, leave the checkpoint unchanged, and wait the interval.

The complete result must fit `max_rows_per_poll` and both the normalized-memory
and serialized-byte ceilings from `max_batch_bytes`. An extra-row probe detects
row truncation; byte truncation also fails before any partial snapshot is sent.
Exceeding these bounds is a configuration error, not silent row loss.
The affected source pauses without emitting or checkpointing a partial result;
other pipeline sources continue. Split the query or increase the bound, then
restart or reconfigure this source.

Retryable NACKs replay the retained immutable encoded snapshot and candidate
without re-querying or re-encoding; edits to source rows do not change that
retained observation. This buffer is not durable: restart and opt-in
permanent-rejection retry re-run the full query against current data, so changed
or deleted rows may not be reproducible. Unchanged rows are intentionally emitted
on every poll; snapshot mode offers neither CDC nor deduplication.
The keyset source-ordering requirements below apply only to scalar
and composite modes. Snapshot checkpoints still use source ownership, identity
validation, and the configured permanent-NACK policy. Changing SQL, database,
source identity, or mode requires a compatible checkpoint identity; it never
reinterprets a scalar or composite checkpoint as a snapshot.

The opt-in `live_snapshot_bounds_are_all_or_nothing` test exercises exact row
limits, an extra-row probe, and normalized-byte overflow using read-only `DUAL`
queries. Set `ORACLE_SNAPSHOT_TEST_CONFIG` to a full receiver JSON configuration
with working connection settings, set `ORACLE_USERNAME` and
`ORACLE_PASSWORD_FILE` for the bound credential provider, then run that test
with `-- --ignored` under the `oracle` feature. No source-table writes
are required.

### Checkpoint

| Field | Type | Default | Description |
| --- | --- | --- | --- |
| `checkpoint.directory` | string | **required** | Non-empty state directory without `..` components. Supports the `${engine.state_dir}` prefix; keep this directory persistent across restarts. |
| `checkpoint.on_nack` | string | **required** | Only `rewind`: keep committed progress unchanged and replay the retained encoded page and candidate after a matching retryable NACK. |
| `checkpoint.on_permanent_nack` | string | `pause` | Pause until repair and restart, or explicitly `retry` with shared capped backoff. Neither policy skips rows. |
| `checkpoint.nack_backoff` | duration string | **required** | Between `1ms` and `5m`, inclusive. Initial retryable-NACK delay; doubles per NACK up to the greater of this value and `30s`. Also used between checkpoint-write retries. |
| `checkpoint.max_consecutive_failures` | integer | **required** | Between `1` and `1000`. Consecutive checkpoint-write failures before termination; not a query-error or NACK retry limit. |

See [Live configuration changes](#live-configuration-changes) for source
ownership and [Delivery guarantees](#delivery-guarantees) for recovery behavior.

### Native source SQL

The following source matches the cursor configuration in the complete pipeline
and adds native filters:

```sql
SELECT EVENT_ID, EVENT_TS, PAYLOAD
FROM OTAP_ORACLE_EVENTS
WHERE (
    EVENT_TS > :last_timestamp
    OR (EVENT_TS = :last_timestamp AND EVENT_ID > :last_tie_breaker)
)
  AND EVENT_TS >= TIMESTAMP '2026-11-01 00:00:00'
  AND EVENT_ID BETWEEN 1 AND 1000000
ORDER BY EVENT_TS ASC, EVENT_ID ASC
```

Oracle uses the same [source-query contract](../../../../scraper/README.md#sql-validation)
as SQL Server and PostgreSQL, without an opt-in or legacy validator. Joins,
views, CTEs, subqueries, casts/functions, grouping, windows, and set operations
are accepted when parseable/composable. For incremental set sources, use a CTE
or subquery beneath a final guarded `SELECT`. Comments, quoted identifiers,
non-cursor wildcards/expressions, and one final semicolon are supported. Explicitly
select the cursor column references, optionally aliased. Output names must be unique ignoring
ASCII case, and native result types must be supported.

Keep cursor parameters and ascending final order in `query.statement`. The
standard strict keyset must constrain every returned incremental row; combine
business filters through `AND`, never a bypassing `OR`. Conflicting order and
top-level incremental row limits are rejected, including `ROWNUM` predicates in
the final query block and cursor-dependent nested scopes. Oracle applies those
filters before sorting, which can advance a checkpoint past rows that were never
returned. Dependence is tracked through derived inputs, CTE chains, and correlated
outer sources. Cursor-independent source subqueries and snapshot queries retain
their native limits. Writes, extra
statements, locks, and undeclared parameters are rejected in every mode.

The returned incremental result must have a stable, non-null, unique cursor per
output row. No catalog/index proof is required, but a one-to-many join needs a
cursor distinguishing each output row. Returned null, duplicate, or backward
keys fail explicitly, including the successor at a row or normalized-byte
boundary. Authored null filtering and `NULLS FIRST`/`NULLS LAST` ordering are
preserved; the receiver adds neither. It cannot diagnose null keys filtered out
by the authored SQL and does not require `NOT NULL` metadata.
Snapshot results do not require cursor uniqueness or ordering.

The adapter uses read-only transactions and re-describes source metadata before
each page. Functions and views are not proven free of external side effects,
and future source visibility/replayability cannot be certified by a parser.
Use a reviewed query and a dedicated least-privileged account.

Existing supported explicit queries and [checkpoint identities](../../../../scraper/README.md#checkpoint-compatibility)
remain compatible, including the original Oracle mode-specific fingerprint
format. No migration or reset is required for unchanged configurations.

### Output Mapping

| Output | Mapping |
| --- | --- |
| Signal | Logs only; one `LogRecord` per emitted row. |
| Body | Structured key-value body containing all selected columns under their returned names. |
| Event timestamp | Explicit `query.event_time_column`, otherwise the timestamp cursor if present. Observation time is used if no column is mapped or the value is null, the Unix epoch, or outside OTLP's range. |
| Observed timestamp | Time the page was observed by the receiver. |
| Severity / event name | `INFO` / `database.query.row`. |
| Resource attributes | `db.system.name=oracle.db` and `receiver.database.source_id=<source_id>`. |
| Log attributes | `receiver.database.source_id` and `receiver.database.query.name`, both using `source_id` because there is one query per receiver. |

Precision-sensitive values such as Oracle NUMBER values are emitted as decimal
strings; binary values remain OTLP bytes. Timestamp and interval body values are
text, and NULL maps to an empty OTLP `AnyValue`. Unsupported native types and
non-finite floating-point values fail explicitly rather than using a lossy
fallback. There is no configurable per-column mapping or separate metrics/traces
output in this receiver.

**Database text limitation:** the Oracle driver's character-to-`String`
conversion can replace invalid UTF-8 sequences with replacement characters
instead of returning an error. The adapter propagates conversion errors that
the driver reports, but does not independently detect or reject these
replacements. Strict invalid-UTF-8 rejection for database text remains follow-up
work. Credential files are handled separately and require valid UTF-8; invalid
credential bytes are rejected. Scalar string cursor columns must contain valid
UTF-8 source text: replacements can invalidate cursor ordering. If invalid bytes
are possible, do not use string watermarks until strict decoding is available.

### Schema Changes

The source is described through a fresh statement before each page, because the
Oracle driver caches metadata on reused statements. Reported changes in result
names, types, or nullability stop collection without advancing the checkpoint.

Stop the receiver before intentional schema changes, review the new result and
cursor contract, then restart to validate it. Restarting does not make unsupported
types valid. Resolve checkpoint compatibility explicitly when SQL or cursor
definitions change; do not delete checkpoints to bypass validation.

## Delivery guarantees

Delivery is **at least once only when all requirements below hold**. Replays and
duplicates are possible; exactly-once delivery is not provided.

### Source-Data Requirements

| Requirement | Why it is necessary |
| --- | --- |
| Commit-visible cursor ordering | Once progress passes a cursor, no transaction may later expose a row at or before that cursor. Increasing IDs or append-only storage alone do not ensure this. |
| Unique cursor | Rows must not share the same scalar key or timestamp/tie-breaker pair; otherwise a page boundary can exclude an unread row with an equal cursor. |
| Stable cursor and selected values | Live retryable-NACK replay preserves the encoded page, but restart and opt-in permanent-rejection retry re-query. Updates can change both which rows qualify and what they contain on those paths. |
| Sufficient retention | Keep rows available and unchanged throughout the maximum outage, downstream retry, and checkpoint-recovery window. Deletion or expiration before replay can lose the original data. |
| Stable query semantics | The selected cursor must match the predicate/order values, and the query must continue to describe the same logical stream. |

For example, transaction A assigns timestamp 10:00 but stays uncommitted.
Transaction B commits a row at 10:05, which is delivered and checkpointed.
If A commits afterward, the next query starts after 10:05 and misses A.
**Append-only data does not prevent this late-commit case.**

Likewise, if a returned row is changed or deleted before restart replay or opt-in
permanent-rejection retry, the original row cannot necessarily be reproduced.
Live retryable-NACK replay retains the original encoded bytes despite source
edits; it does not make the buffer durable. Backdated inserts, late commits behind
the checkpoint, cursor reuse, mutable selected values, and insufficient retention
are unsupported for the at-least-once guarantee.

### Downstream Acknowledgement Boundary

Progress advances only after matching downstream acknowledgement **and** a
successful checkpoint installation. Successful enqueue alone is not a durable
delivery boundary.

Choose an ACK boundary that represents the durability your deployment needs.
Intermediate processors, buffers, topics, and fan-out must preserve feedback to
that boundary. The receiver does not validate an entire downstream graph's
delivery guarantees. The console example below demonstrates collection and
formatting; it is not a durable production destination.

### Failure Handling and Retries

| Condition | Receiver behavior |
| --- | --- |
| Matching ACK | Write the last emitted cursor to the checkpoint, then advance in-memory progress. |
| Matching retryable NACK | Keep committed progress unchanged and replay the retained immutable encoded bytes and candidate without querying or encoding again. Each send gets a fresh attempt ID; backoff doubles from `nack_backoff`, capped at the greater of `30s` and `nack_backoff`. Source edits do not change the retained page. |
| Matching permanent NACK | Pause this source by default, retaining ownership and committed progress; opt-in `retry` discards the encoded page and re-queries with shared capped backoff. |
| Stale or duplicate feedback | Do not advance progress. |
| Empty query result | Wait for the next polling interval without advancing the cursor. |
| Transient database availability failure | Discard failed session state and partial results; reconnect and revalidate through the shared polling runtime. |
| Non-retryable query, conversion, or encoding failure | Report an error and terminate the receiver; do not silently skip a bad row. |
| Checkpoint-write failure | Retry without advancing in-memory progress, up to `max_consecutive_failures`, subject to shutdown/drain deadlines. |
| Crash after downstream acceptance but before checkpoint commit | Resume from committed progress and allow duplicates. |
| Slow or missing downstream feedback | Keep at most one page pending; normal-operation ACK deadlines are not implemented. |

The shared runtime owns retry scheduling: transient database failures retry at
1, 2, 4, 8, 16 and then 30 seconds, capped, until recovery or stop. Oracle uses
an explicit allowlist for broken sessions, listener/database unavailability and
native call timeouts, plus whole-operation expiry after confirmed cleanup.
Authentication, permissions, invalid SQL/schema/values,
and unconfirmed worker cleanup are not retryable. A native operation must
finish and drop failed session state on its worker before reporting a retryable
failure; a stuck operation follows shared bounded cleanup and ownership quarantine.

`query.timeout` bounds the entire adapter operation without resetting per OCI
call. It defaults to `30s` and accepts whole seconds from `1s` through `5m`.
Each validation, reconnect, and page fetch
gets one fresh budget covering credential acquisition, worker queueing,
connection startup, preparation/metadata, all fetches and conversions, and
transaction completion. Long operations can time out even when individual
native calls complete quickly; tune the query, page size, or timeout
within the supported range.

On expiry the adapter requests operation-scoped cancellation on the dedicated
native cancellation worker. It allows up to five additional seconds total to
join the operation and cancellation and destroy the session on the query worker,
discarding all partial results. Only confirmed cleanup returns a retryable
timeout. A native cancellation error does not skip session discard when both
workers have completed; retry still requires successful discard within the same
five-second budget and confirmed cancellation state. Worker or state failures,
unfinished work, and failed or unconfirmed discard remain terminal.
Deterministic local query failures, such as snapshot row/byte limits or
incompatible result metadata, keep their original error and source-pause policy
when teardown crosses the operation deadline but cleanup is confirmed within
that budget. They do not become retryable timeouts. Native interruption errors
are not treated as deterministic local failures.
Shared recovery then reconnects/revalidates and replays from the
committed cursor using the shared capped backoff; there is no
adapter-local retry loop or separate retry budget. Unconfirmed cleanup fails closed
and rejects new work. Shared shutdown owns its bounded cleanup attempt
and retains source ownership if native cleanup cannot be confirmed.
No async deadline can forcibly terminate a stuck OCI call or destructor; a
quarantined source requires process restart. The query deadline does not cover
downstream delivery/ACK, checkpoint I/O, a whole catch-up cycle, or all retries.

Reconnect replaces the session on the existing query worker using the current
provider credentials. Shared code revalidates metadata before fetching again.
After a recovered execution page is acknowledged, subsequent catch-up waits
for the normal polling interval. Late cancellation from a previous attempt
cannot cancel a newer attempt.

Permanent rejection with `pause` retains the checkpoint and lease without
restarting the receiver; repair the destination and restart the source.
With `retry`, re-query from committed progress after 1, 2, 4, 8, 16, then 30 seconds,
capped at 30 seconds thereafter, until a matching ACK is durably committed.
Subsequent retryable NACKs stay on this permanent-rejection re-query schedule
until that commit. The engine's separate runtime recovery policy can restart terminal
pipeline failures; disable it when testing source-local recovery in isolation.

## Live configuration changes

**Stop the existing pipeline before starting it with changed configuration,
including an interval-only change.**

The controller starts a replacement before stopping the old receiver. The old
receiver still holds the checkpoint lease, so a replacement using that identity
cannot acquire ownership. Excluding `query.interval` from the fingerprint does
not remove this lease conflict.

The required procedure is:

1. Stop the existing pipeline and wait for its receiver and native worker to
   finish.
2. Update the configuration, preserving checkpoint identity when continuing the
   same logical stream.
3. Start the pipeline with the new configuration. If semantic fields changed,
   resolve any checkpoint-compatibility error explicitly.

Until exclusive-source replacement support is available, do not use
start-before-stop live replacement for this receiver. Follow
[open-telemetry/otel-arrow#4049][readiness] for startup-readiness and safe rollout
support, and [open-telemetry/otel-arrow#4001][source-coordination] for source
coordination. If cleanup cannot be confirmed, restart the process rather than
deleting a lock or starting an overlapping owner.

## Oracle Instant Client Installation

Download **Basic** or **Basic Light** from [Oracle Instant Client downloads][instant-client].
Select a client compatible with your database and matching the engine's OS and
architecture. The examples use placeholder installation directories; substitute
the actual directory created by your ZIP package.

### Windows

Follow Oracle's [Windows ZIP installation guide][instant-client-windows]:

1. Extract the matching Basic or Basic Light package into one directory.
2. Install the Microsoft Visual C++ Redistributable required by that client
   version; Oracle's download page identifies the prerequisite.
3. Put the library directory first in `PATH`, and set
   `connection.instant_client_dir` to the same directory.

For the example configuration:

```powershell
$env:ORACLE_INSTANT_CLIENT_DIR = "C:\oracle\instantclient"
$env:PATH = "$env:ORACLE_INSTANT_CLIENT_DIR;$env:PATH"
```

Existing terminals and services do not inherit later environment changes;
restart them or configure their service environment before launching the engine.

### Linux

Follow Oracle's [Linux ZIP installation guide][instant-client-linux]:

1. Extract the selected Basic or Basic Light package into one directory readable
   by the engine's service account.
2. Install the OS dependencies required by your client version, including
   `libaio` (`libaio1` on some distributions).
3. Make the libraries discoverable through the system loader with `ldconfig`,
   or set `LD_LIBRARY_PATH` **before** starting the engine.

For a ZIP installation using the environment-variable approach:

```sh
export ORACLE_INSTANT_CLIENT_DIR=/opt/oracle/instantclient
export LD_LIBRARY_PATH="$ORACLE_INSTANT_CLIENT_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
```

For the `ldconfig` alternative, follow Oracle's instructions for adding the
actual directory to `/etc/ld.so.conf.d/` and refreshing the loader cache.
Set `connection.instant_client_dir` to that same library directory. Configure
the environment in the service or container that actually starts the engine.

## Examples

### Full Configuration

The repository provides this single-core Oracle-to-console pipeline in
[`configs/oracle-oci-console.yaml`][example-config]. Environment substitutions
refer to connection settings and secret **paths**, not secret contents.

```yaml
version: otel_dataflow/v1
engine: {}
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
groups:
  default:
    pipelines:
      main:
        extensions:
          oracle-credentials:
            type: urn:otel:extension:flat_file_user_pass_auth
            config:
              username: oracle_reader
              password_secret_file: '${env:ORACLE_PASSWORD_FILE:-/run/oracle-secrets/password}'
              password_secret_file_refresh: 1m
        nodes:
          oracle-audit:
            type: urn:otel:receiver:oracle
            capabilities:
              basic_auth_provider: oracle-credentials
            config:
              source_id: oracle-audit
              connection:
                connect_string: '${env:ORACLE_CONNECT_STRING:-//localhost:1521/FREEPDB1}'
                instant_client_dir: '${env:ORACLE_INSTANT_CLIENT_DIR:-/opt/oracle/instantclient}'
              query:
                statement: >
                  SELECT EVENT_ID, EVENT_TS, PAYLOAD
                  FROM OTAP_ORACLE_EVENTS
                  WHERE (
                    EVENT_TS > :last_timestamp
                    OR (
                      EVENT_TS = :last_timestamp
                      AND EVENT_ID > :last_tie_breaker
                    )
                  )
                  ORDER BY EVENT_TS ASC, EVENT_ID ASC
                interval: 1m
                fetch_size_rows: 300
                max_rows_per_poll: 10000
                max_batch_bytes: 10 MiB
                timeout: 30s
              watermark:
                mode: composite
                timestamp:
                  column: EVENT_TS
                  bind: last_timestamp
                  initial: "1970-01-01 00:00:00"
                  timezone: UTC
                tie_breaker:
                  column: EVENT_ID
                  bind: last_tie_breaker
                  initial: 0
              checkpoint:
                directory: ${engine.state_dir}/oracle
                on_nack: rewind
                nack_backoff: 1s
                max_consecutive_failures: 5
          console:
            type: exporter:console
            config:
              format: pretty
        connections:
          - from: oracle-audit
            to: console
```

### Running

Install Instant Client first, ensure the source table exists, set the
extension's `username` in the example YAML to your database account, and
provision its password file. Run these commands from the repository root.
The environment variables below override the paths and connection string.

**Windows (PowerShell):**

```powershell
Set-Location rust\otap-dataflow
$env:ORACLE_INSTANT_CLIENT_DIR = "C:\oracle\instantclient"
$env:PATH = "$env:ORACLE_INSTANT_CLIENT_DIR;$env:PATH"
$env:ORACLE_CONNECT_STRING = "//database.example.com:1521/ORCL"
$env:ORACLE_PASSWORD_FILE = "C:\secrets\oracle-password"
cargo run --no-default-features --features crypto-ring,oracle -- `
  --config configs\oracle-oci-console.yaml --num-cores 1
```

**Linux (shell):**

```sh
cd rust/otap-dataflow
export ORACLE_INSTANT_CLIENT_DIR=/opt/oracle/instantclient
export LD_LIBRARY_PATH="$ORACLE_INSTANT_CLIENT_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export ORACLE_CONNECT_STRING=//database.example.com:1521/ORCL
export ORACLE_PASSWORD_FILE=/run/oracle-secrets/password
cargo run --no-default-features --features crypto-ring,oracle -- \
  --config configs/oracle-oci-console.yaml --num-cores 1
```

The runtime rejects multi-core placement for this unpartitioned receiver.
Build feature options related to crypto ([more details](../../../../../docs/crypto.md))
selects the engine's TLS provider; they do not by themselves configure Oracle transport
encryption. No bundled database or Docker Compose environment is provided.

### Development Load Generation

The [`oracle_load_generator` example][load-generator] creates
`OTAP_ORACLE_EVENTS` with a non-null `TIMESTAMP(9)` and `NUMBER(18)` primary-key
cursor. It inserts deterministic rows; `--collision-size` controls how many rows
share each timestamp. Existing IDs are left unchanged.

Run against a **disposable test database**, from `rust/otap-dataflow`, after
setting `ORACLE_USERNAME`, `ORACLE_PWD`, and `ORACLE_CONNECT_STRING` and configuring
the native library path. This developer tool uses environment credentials;
the receiver itself uses mounted files.

```sh
cargo run -p otel-arrow-dfe-contrib-nodes --features oracle --example oracle_load_generator -- --rows 10000 --collision-size 100
```

The optional `--reset` flag **drops and recreates the table**. Never use it on
production data. Load rows before starting the receiver for a repeatable test;
this tool is not evidence that arbitrary concurrent writers satisfy commit
ordering.

### Tests

Unit tests do not require a database or an installed Instant Client:

```sh
cargo test -p otel-arrow-dfe-contrib-nodes --features oracle --lib oracle_receiver
cargo test -p otel-arrow-dfe-scraper
cargo test -p otel-arrow-dfe-contrib-nodes --features oracle --example oracle_load_generator
```

The `deadline_tests` unit tests use controlled Tokio time and explicitly gated
native workers, not an Oracle database. They cover one budget across credential
waits and queued native work in validation/reconnect/execution, retry only after
cleanup, native cancellation errors followed by successful or failed discard,
and non-retryable worker/state failures or unconfirmed cleanup. Test-only hooks
inject numeric native errors on the cancellation worker and gate discard
completion; they do not simulate OCI interruption or destruction.
The opt-in native tests below supplement, rather than replace, these controlled
unit tests. Passing unit tests or the row-ingestion smoke test alone does not
establish OCI interruption or cleanup guarantees.

The factory tests cover existing shared checkpoints, exact lease ownership and
case-distinct sources. The generator regression test keeps its `NUMBER(18)`
cursor compatible with the adapter's supported integer precision.

For the opt-in live smoke test, provision Instant Client and source data, then
set `OTAP_ORACLE_RECEIVER_E2E=1`, `ORACLE_CONNECT_STRING`,
`ORACLE_INSTANT_CLIENT_DIR`, `ORACLE_USERNAME` (the username value), and
`ORACLE_PASSWORD_FILE`:

```sh
cargo test -p otel-arrow-dfe-contrib-nodes --features oracle emits_oracle_rows_when_live_test_is_enabled -- --nocapture
```

#### Native qualification

The existing [`ci/integration-test.json`](ci/integration-test.json) entry invokes
[`ci/run.sh`](ci/run.sh) on Ubuntu 24.04, remains non-required, and retains its
45-minute job budget. It uses the digest-pinned Oracle Free image and
checksum-pinned Linux x64 Instant Client Basic Lite 23.26. The script allocates
an owned bridge-network container and randomly named disposable schema. The
Linux runner connects directly to the container address without publishing a
host port. [`ci/cleanup.sh`](ci/cleanup.sh) removes only the recorded container and
password file. The creating shell claims an exclusive fixture directory before
registering an EXIT cleanup trap. Only that shell passes its ownership pointer
to cleanup; the integration runner's separate cleanup invocation is harmless
without it. A refused second invocation cannot remove the first one's state.
The trap also cleans up when tests fail.

Run the database-free invocation-ownership regressions with:

```sh
python3 crates/contrib-nodes/src/receivers/oracle_receiver/ci/test-fixtures.py
```

The pinned database image ships with `DISABLE_OOB=ON` and
`BREAK_POLL_SKIP=1000`. The qualification fixture explicitly changes only the
owned container's `DISABLE_OOB` to `OFF`, retaining the poll setting, before
opening receiver connections. This enables Oracle Net out-of-band interruption;
it changes neither production receiver settings nor an external database.
Client and transport must support this profile. Docker's published-port proxy
can reject an OOB-enabled handshake with ORA-12637, including on hosted Linux
runners, so the fixture bypasses it. Docker Desktop does not expose its Linux
bridge directly to the host; local qualification there needs a client in the
owned database's network namespace rather than this hosted-runner entrypoint.

Native investigation with Oracle Free 23.26.2 and Instant Client 23.26 showed
that the default image profile completed the sleep function's normal marker
despite `break_execution()` returning successfully. A standalone native
reproduction bypassing the adapter and cancellation token behaved identically,
including on direct container loopback. Changing only the owned server's OOB
setting allowed the same workload to be interrupted without the completion
marker. Client-only `DISABLE_OOB=ON` did not fix the default profile and restored
deferred interruption even against the OOB-enabled server. These observations
do not establish cancellation guarantees for every server or network profile.
The unchanged five-second cleanup/quarantine rules remain necessary for
uninterruptible work.

The script seeds the existing load generator's ten rows with collision groups
of two, then selects the smoke test and all native qualification tests:

```sh
OTAP_ORACLE_RECEIVER_E2E=1 cargo test --locked \
  -p otel-arrow-dfe-contrib-nodes --features oracle --lib \
  when_live_test_is_enabled -- --nocapture --test-threads=1
```

Live cases retain the entrypoint's serial execution to avoid competing database
load during deadline qualification. Native workers and the observer still run
concurrently within each cancellation test.

In addition to the smoke test, the selected tests exercise:

- Several real OCI calls inside one overall deadline. Completed-call counts
  distinguish this from a single slow call. After expiry, the cached session
  must be empty and its weak connection reference expired before reconnect.
  Revalidation and the next page use a temporary durable checkpoint and must
  return exactly the next two seeded IDs, without changing committed progress.
  This is adapter/checkpoint qualification, not an end-to-end downstream ACK test.
- Cancellation during OCI execute and the production SELECT/fetch path.
  An own-schema autonomous function commits a readiness marker before a bounded
  database sleep. An independent native connection observes that marker before
  requesting break. The completion marker must remain absent after the call
  joins, proving interruption rather than rejection after normal completion.
  Session discard and both native-worker shutdown acknowledgements are awaited.
- Connect cancellation before a session exists, against an owned loopback
  listener that accepts TCP but never speaks Oracle Net. The accepted socket
  stays open until the native connect timeout returns, so this is not an EOF
  test. No late connection may be cached; shutdown must join cleanup.

`CREATE PROCEDURE` is granted only to the generated disposable test user to
create the readiness function. Existing fixture table/index privileges and
public `DBMS_SESSION` access are also needed. These are **not production receiver
privileges**. Function/table names are unique per test and dropped on success;
the owned database container is removed on failure. No catalog grants are added.
Do not run these tests in a user or production schema.

The five-second production cleanup bound, fail-closed behavior, quarantine,
and error redaction are unchanged. The loopback connect case relies on native
connect bounds, not on OCI break being able to interrupt connection establishment.
Stop racing with expiry, a hung OCI cancellation worker, database process death,
server-observed session disappearance, and controller-level ACK/retry integration
remain separate qualification gaps. Windows, other OCI versions, and other
database/OS combinations are not covered by this Linux CI entry. A test skipped
because the opt-in variable is absent is not native qualification.

Native test output is written to `oracle-receiver-test.log` in the integration
artifact directory and the job log. Existing CI uploads artifacts on failure;
successful output remains in the job log.

## Telemetry

The receiver uses shared collection metrics and database-specific diagnostics.
These instruments describe receiver activity, not database monitoring metrics.

### Metric Sets

Oracle uses the [shared database metric sets](../../../../scraper/README.md#telemetry):
`attempts{outcome}` in metric set `receiver.pulled`, policy-controlled
`duration` in metric set `receiver.processing`, and database-specific lifecycle, feedback,
checkpoint, and operational diagnostics. The same contract applies to
PostgreSQL and SQL Server.

Collection succeeds after query validation and encoding, including empty
results, before downstream handoff. ACK/NACK and checkpoint outcomes remain
separate from collection outcomes.

The `retained.bytes` gauge in metric set `receiver.database` uses unit `By` and
measures encoded payload bytes retained for delivery or replay until a matching
ACK, before checkpoint I/O. Hard memory pressure pauses new queries, not retries
of retained pages on their existing backoff. An ACK releases the payload, but the
next query still waits for successful checkpoint completion and memory admission.
The gauge is not a process-memory ceiling.

### Events

| Event | Severity | Description |
| --- | --- | --- |
| `database_receiver.start` | `info` | Startup with source, database system, checkpoint revision, and ownership generation. |
| `database_receiver.page_sent` | `debug` | Page sent, including row/byte counts and deferred rows. |
| `database_receiver.page_nacked` | `warn` | Checkpoint retained and replay scheduled. |
| `database_receiver.retry_scheduled` | `warn` | Transient database recovery scheduled without restarting the pipeline. |
| `database_receiver.recovered` | `info` | Database polling recovered after transient failures. |
| `database_receiver.source_paused` | `warn` | Permanent rejection or snapshot overflow paused the source until repair and restart. |
| `database_receiver.rejection_retry_scheduled` | `warn` | Permanent-rejection replay scheduled with capped backoff. |
| `database_receiver.rejection_recovered` | `info` | A previously rejected page was acknowledged and checkpointed. |
| `database_receiver.checkpoint_committed` | `debug` | Matching progress committed. |
| `database_receiver.checkpoint_failed` | `warn` | Checkpoint write failed; includes attempt count. |
| `database_receiver.checkpoint_cleanup_failed` | `warn` | Stale revisions could not be removed. |
| `database_receiver.event_time_fallback` | `warn` | Source event time required an observation-time fallback. |
| `database_receiver.pending_page_deferred` | `info` | Drain stops without waiting for downstream feedback; unacknowledged progress may replay after restart. |
| `database_receiver.drain_wait_expired` | `warn` | Downstream send wait ended to reserve worker cleanup time. |
| `database_receiver.cancellation_failed` | `warn` | An active operation could not be interrupted. |
| `database_receiver.worker_abandoned` | `warn` | Worker cleanup could not be joined; ownership retained until process exit. |
| `database_receiver.telemetry_failed` | `warn` | Periodic metric reporting failed. |
| `database_receiver.terminal_metrics_failed` | `warn` | Final metric reporting failed during a fatal exit. |

## Limits

- One query and one pending page per receiver; one pipeline core. Deploy one
  active collector replica per logical source. Automatic partitioning and
  distributed source discovery are not implemented.
- Snapshot, scalar, or composite mode and `on_nack: rewind`; permanent rejection separately supports `pause` or `retry`. No
  CDC, delete capture, multiple named queries, or configurable output mapping.
- No whole-poll deadline, normal-operation ACK deadline, or process-RSS ceiling.
- Only explicitly classified transient database failures retry. Conversion and
  unsupported schema failures remain terminal. Checkpoint retries have their own
  explicit failure limit; source-local availability retries continue until stop or recovery.
- Query/session work and native cancellation use separate bounded OS workers,
  each with one queue slot; the cancellation worker starts only when needed.
  Neither belongs to Tokio's blocking pool. Cancellation is checked between
  native calls, fetches, and column conversions.
- Stop/cancellation waits are bounded by the earlier active deadline and a
  five-second worker-stop cap. If cleanup cannot be joined, ownership is held
  until process exit. Shutdown confirms both workers' cleanup before releasing
  ownership. Stuck native work may outlive the runtime, but does not make Tokio
  join these workers. It still requires process-level recovery; configure the
  service supervisor with a hard process-stop timeout.
- Do not delete lock/generation files or start a replacement while abandoned
  work may still be running. Stop-before-start is required for configuration
  changes; see [Live configuration changes](#live-configuration-changes).

## Related Docs

- [Shared database scraper][scraper]
- [Complete Oracle-to-console example][example-config]
- [Configuration model](../../../../../docs/configuration-model.md)
- [Contrib node catalog](../../../README.md)
- [Oracle Instant Client downloads][instant-client]
- [Oracle Instant Client Windows installation][instant-client-windows]
- [Oracle Instant Client Linux installation][instant-client-linux]
- [Database receiver RFC: open-telemetry/otel-arrow#3918][database-rfc]
- [Original implementation: open-telemetry/otel-arrow#3969][source-pr]
- [Exclusive-source rollout: open-telemetry/otel-arrow#4049][readiness]
- [Source coordination: open-telemetry/otel-arrow#4001][source-coordination]

[scraper]: ../../../../scraper/README.md
[scraper-delivery]: ../../../../scraper/README.md#polling-and-delivery-semantics
[example-config]: ../../../../../configs/oracle-oci-console.yaml
[load-generator]: ../../../examples/oracle_load_generator.rs
[instant-client]: https://www.oracle.com/database/technologies/instant-client/downloads.html
[instant-client-windows]: https://docs.oracle.com/en/database/oracle/oracle-database/26/ntcli/installing-oracle-instant-client-using-zip-files.html
[instant-client-linux]: https://docs.oracle.com/en/database/oracle/oracle-database/21/lacli/install-instant-client-using-zip.html
[database-rfc]: https://github.com/open-telemetry/otel-arrow/issues/3918
[source-pr]: https://github.com/open-telemetry/otel-arrow/pull/3969
[readiness]: https://github.com/open-telemetry/otel-arrow/issues/4049
[source-coordination]: https://github.com/open-telemetry/otel-arrow/issues/4001
