# Shared Database Scraper

This crate is currently pre-1.0. Its public API may evolve between minor
releases.

<!-- markdownlint-disable MD013 -->

## Metadata

- Crate: `otel-arrow-dfe-scraper`
- Kind: Shared Rust library for database receiver implementations.
- Receiver type: None. This crate does not register a receiver URN.
- Feature gate: No crate-local vendor feature. Database drivers belong to independently gated vendor receivers, not this crate.
- Status: In development; not the complete database receiver RFC or a production-readiness claim.
- Documentation scope: Common database contracts, checkpoint storage, source ownership, polling, mapping, and delivery integration.

## Overview

The shared scraper is the database-neutral foundation for query-polling
receivers in OTAP Dataflow. It defines common configuration, validated query
plans, cursor and row types, and the interface that database-specific adapters
implement. `CheckpointStore` and `SourceLease` provide concrete persistence
and checkpoint-identity ownership. `SourceBinding` acquires the store's lease
and ties the receiver's identity to that store. The polling component
`DatabaseReceiver` integrates this binding with OTLP mapping and downstream feedback.
A concrete vendor receiver supplies the adapter and registers the node.

| Component | Responsibility |
| --- | --- |
| Database contracts | Configuration validation, query plans, adapter interfaces, row/cursor/page types, and size-accounting helpers |
| Checkpointing | Atomic file storage with platform-dependent durability and exclusive ownership of a checkpoint identity |
| Polling | Scheduling, OTLP mapping, backpressure, ACK/NACK handling, checkpoint integration, lifecycle, and telemetry |
| Vendor receiver | Native driver, connection/authentication settings, result discovery, type conversion, and node registration |

The goal is to share polling, delivery, checkpointing, and resource-management
behavior without putting every database driver into one receiver. A vendor
receiver owns its connection configuration, native driver, native bindings,
and component registration. The shared crate must not depend on those vendor
implementations.

The design is scheduled, read-only query polling, not Change Data Capture
(CDC). The [database receiver RFC][database-rfc] remains broader than the initial
single-query runtime with snapshot, scalar, and composite modes.

## Architecture and Responsibilities

The composition is:

```text
Existing Dataflow host
  |
  +-- Vendor receiver in contrib-nodes
  |     +-- Vendor configuration and node registration
  |     +-- Database driver / native client
  |     +-- DriverAdapter implementation
  |     `-- Shared scraper
  |           +-- Database-neutral contracts
  |           +-- Checkpoint storage and ownership
  |           `-- Polling, mapping, and delivery
  |
  `-- Existing processors and exporters
```

| Responsibility | Shared scraper | Vendor receiver / host |
| --- | --- | --- |
| Query policy | One native compiler, read-only policy, and required authored keyset guard | Native SQL preparation, typed parameter binding, and bounded fetching |
| Cursor parameters | Logical bind names and a typed scalar or composite cursor | Binding through the driver's parameter API |
| Row representation | Database-neutral values, metadata, and page contract | Native type inspection and precision-preserving conversion |
| Timing and lifecycle | Common scheduling, control-message handling, and worker cleanup coordination | Native timeout, cancellation, and connection cleanup |
| Progress | Common checkpoint policy, concrete file store, and source lease | Stable source identity and vendor-specific compatibility inputs |
| Authentication and TLS | No credential storage or connection implementation | Vendor/capability integration and driver configuration |
| Deployment | No installer, image, or Helm resources | Host executable and deployment tooling |

Dependencies point from vendor receiver code toward the scraper, never from
the scraper toward a vendor driver. The shared runtime reuses engine, OTAP,
pdata, and telemetry APIs; it does not replace the Dataflow host/controller or
implement another exporter.

The initial adapter contract uses `#[async_trait(?Send)]` to preserve the
engine's local, thread-per-core execution model. A blocking driver must arrange
its own bounded off-core execution rather than run native calls on the local
pipeline thread.

## Getting Started

This is a library, not a receiver that can be started with a `type:` block.
There is no `receiver:scraper` or generic `receiver:database` registration in
this library. Selecting a receiver URN cannot load a driver that was not compiled
into the host.

From the repository root, the crate can be built and its tests run
without installing a database or native client:

```powershell
cd rust\otap-dataflow
cargo check -p otel-arrow-dfe-scraper
cargo test -p otel-arrow-dfe-scraper
```

On Windows, `symlink_checkpoint_fails_closed` is ignored by default because
creating its file-symlink fixture requires symlink creation privilege or
Developer Mode. Run it explicitly from `rust\otap-dataflow` on a capable host:

```powershell
cargo test -p otel-arrow-dfe-scraper -j 1 `
    checkpoint::tests::symlink_checkpoint_fails_closed `
    -- --exact --ignored --test-threads=1 --nocapture
```

An ignored test is not executed coverage. The explicit run must create the
symlink and pass the rejection assertions; fixture creation errors remain test
failures. Unix symlink and FIFO tests run normally without this qualification.

A receiver implementation uses the library by constructing and validating
`PollingConfig`, `WatermarkConfig`, `CheckpointConfig`, and `OutputConfig`,
then passing them with authored SQL to `CompiledQuery::compile`. The adapter
uses `SourceQuery::compile` with its database dialect before native preparation,
resolves output names/types, and executes the explicit query with native cursor
bindings and bounded fetching.

The minimal shared polling block is:

```yaml
# A PollingConfig value, not a complete receiver configuration.
interval: 5m
timeout: 2m
max_rows_per_poll: 10000
fetch_size_rows: 1000
max_batch_bytes: 10485760
```

All five fields above are required by the shared deserialization type. Omitting
`catch_up` uses bounded multi-page cycles: up to 32 page fetches or 10 seconds
of elapsed admission time. The byte limit
is a numeric byte count in these common types; a vendor schema may provide
different defaults or convenience units.

## Configuration

The complete native receiver configuration belongs in the vendor README under
`crates/contrib-nodes/src/receivers`: its registered `type`, connection,
authentication, driver setup, SQL rules, and complete pipeline examples.
This shared reference owns the common contracts and semantics, not a runnable
generic `receiver:database` schema.

### Shared Contract Blocks

There is no single top-level database receiver configuration in this crate.
Concrete receivers own the outer schema and translate it into these types.

| Input | Rust type | How it is supplied |
| --- | --- | --- |
| SQL statement | `String` | Separate argument to `CompiledQuery::compile`; not a field of `PollingConfig` |
| Poll timing and bounds | `PollingConfig` | Deserializable common configuration |
| Source position | `WatermarkConfig` | Deserializable, tagged by `mode` |
| Persistence/replay policy | `CheckpointConfig` | Deserializable common configuration; does not create a store |
| Output-column requirements | `OutputConfig` | Constructed by Rust code; no `Deserialize` implementation here |

The deserializable configuration structs reject unknown fields. Successful
deserialization alone does not run all semantic checks; call `validate()` or
use `CompiledQuery::compile`, which validates all four configuration inputs.

### Polling Configuration

| Field | Type | Default | Validation / meaning |
| --- | --- | --- | --- |
| `interval` | duration string | **required** | Between `1ms` and `24h`, inclusive. Delay after a cycle ends, not between its pages; unresolved downstream feedback blocks the next page. |
| `timeout` | duration string | **required** | Must be greater than zero, with no shared upper bound. Adapters may impose native limits and document call versus whole-operation scope; not a whole-poll deadline. |
| `max_rows_per_poll` | integer | **required** | Between `1` and `10000`. Hard row ceiling the adapter must enforce while building its returned page. |
| `fetch_size_rows` | integer rows | **required** | Between `1` and `10000`, and no larger than `max_rows_per_poll`. Target rows per native fetch, not bytes. |
| `max_batch_bytes` | integer bytes | **required** | Between `1` and `268435456` (256 MiB). Applied separately to accounted normalized-row storage and the exact serialized OTLP payload; not a combined memory ceiling. |
| `catch_up` | object | Default budgets below | Optional budget overrides for normal bounded paging. Omitted fields use defaults; null and unknown fields are rejected. |
| `catch_up.max_pages` | integer | `32` | Between `1` and `1024`, inclusive. Maximum page fetches per cycle, including empty probes. Set to `1` for single-page cycles. |
| `catch_up.max_duration` | duration string | `10s` | Between `1ms` and `5min`, inclusive. Elapsed cycle budget for admitting the next fetch; not a whole-poll hard deadline. |

Shared validation, including directly compiled query plans, accepts any positive
timeout. Vendor receivers define their defaults and adapter-specific limits;
Oracle requires whole seconds from `1s` to `5m`. A whole-operation timeout
starts before credential acquisition and includes connection setup, preparation,
every fetch/conversion, and transaction completion. It must not reset per native
call. Adapters implementing this scope discard partial results and confirm native
cancellation and session cleanup before classifying expiry as retryable. A
separately bounded cleanup failure is terminal; the receiver keeps source
ownership until shutdown confirms cleanup, or quarantines it until process exit.
This does not bound a multi-page cycle, downstream ACK wait, or retry duration.

For example, this explicitly supplies the default cycle budgets without
introducing another receiver URN or changing the per-page limits:

```yaml
# A shared polling block, not a complete receiver configuration.
interval: 5m
timeout: 2m
max_rows_per_poll: 10000
fetch_size_rows: 1000
max_batch_bytes: 10485760
catch_up:
  max_pages: 32
  max_duration: 10s
```

The 32-page and 10-second defaults are implementation choices, not values
prescribed by the RFC or universal production sizing recommendations. Tune them
for database capacity and downstream latency. A partial override such as
`catch_up: { max_pages: 1 }` keeps the default duration but fetches at most one
page per cycle; it does not restore an interval timer measured from page send.
`max_rows_per_poll` and `max_batch_bytes` continue to bound each fetched/emitted
page, not the whole cycle. The cycle's maximum row work is
`catch_up.max_pages * max_rows_per_poll`; its aggregate normalized-row and
serialized-payload budgets are each at most
`catch_up.max_pages * max_batch_bytes`, separately. These are work bounds, not
an RSS ceiling or a promise to retain all those pages concurrently.

Earlier pre-release configurations must rename `fetch_size` to
`fetch_size_rows`; the old name is not accepted as an alias. The row-count
meaning and bounds are unchanged.

### Snapshot Polling

Use `watermark: { mode: snapshot }` for a complete result on each polling
interval. No cursor column, initial value, bind, uniqueness, or ordering is
required. Snapshot results may include duplicate or null values. All selected
columns are still mapped to the log body; no column is tracked as progress.

A nonempty snapshot is one pending batch. Only its matching ACK followed by a
successful checkpoint write advances the durable revision. The cursor is JSON
`null` (no source position), not a row offset, hash, or stored copy of the data.
The next poll starts after `interval`, regardless of catch-up budgets. An empty
snapshot emits nothing, leaves the checkpoint unchanged, and waits the interval.

Adapters must return a complete bounded snapshot or fail. `QueryPage.completion`
must be `QueryCompletion::Complete` only after a fetch proves exhaustion,
including for an empty result. Reaching a row limit is not proof: adapters must
probe for an extra row. A deferred successor or an early byte-bound stop leaves
the result `Incomplete`. The shared receiver rejects incomplete snapshots before
encoding or registering an ACK/checkpoint candidate; incremental keyset pages
may remain incomplete only when they retain a row whose cursor resumes the query.
An empty `Incomplete` page is invalid in every mode: it neither proves exhaustion
nor supplies a resumable cursor. Both encoder entry points return
`OtlpMappingError::EmptyIncompletePage` for this case; the receiver also rejects
empty incomplete keyset pages as non-advancing. Only complete empty results
return successful empty output.
Adapters must detect results exceeding `max_rows_per_poll` or the normalized-byte
limit, rather than silently return a prefix. The shared encoder rejects snapshots exceeding the
serialized-byte limit; it never emits or checkpoints a prefix. Split an oversized
source into independently configured queries or increase the supported bounds.
An adapter can classify deterministic overflow as source-pausing: the receiver
retains ownership and its checkpoint, emits nothing, and remains responsive to
drain and shutdown while unrelated pipeline sources continue.

Retryable NACKs replay the retained encoded snapshot, including its original
observation timestamps, without querying again. Crashes before commit, restarts,
and explicitly configured permanent-rejection retries re-execute the full query
against current data; the replay buffer is not durable. Unchanged rows
are emitted again on every interval, and changes between polls can be missed.
This is periodic observation, not CDC, deduplication, or guaranteed replay of
transient rows. The existing source lease, checkpoint identity checks, permanent
rejection policy, and worker cleanup rules still apply.

### Watermark Configuration

`mode: snapshot`, `mode: scalar`, and `mode: composite` are supported.
Vendor receivers must explicitly support
and validate a mode before executing it; these examples are shared contract
values, not complete runnable receiver configurations.

See the [SQL watermark compatibility inventory](WATERMARK_COMPATIBILITY.md) for
adapter-specific native types, precision, and checkpoint compatibility boundaries.

```yaml
# A WatermarkConfig value.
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
```

| Field | Type | Default | Validation / meaning |
| --- | --- | --- | --- |
| `mode` | string | **required** | `composite` for the fields below; `scalar` uses the separate schema below. |
| `timestamp.column` | string | **required** | Non-empty result-column name. Must differ from the tie-breaker column, ignoring ASCII case. |
| `timestamp.bind` | string | **required** | Logical bind name without a leading colon. Must differ from the tie-breaker bind, ignoring ASCII case. |
| `timestamp.initial` | string | **required** | Non-empty initial timestamp text. Parsing and normalization are adapter responsibilities. |
| `timestamp.timezone` | string | **required** | Only `UTC`, ignoring ASCII case. |
| `tie_breaker.column` | string | **required** | Non-empty result-column name for a non-null signed 64-bit tie-breaker. Live type/nullability checks belong to the adapter. |
| `tie_breaker.bind` | string | **required** | Logical bind name without a leading colon. |
| `tie_breaker.initial` | signed 64-bit integer | **required** | Initial tie-breaker value; zero is valid. |

A composite cursor orders rows by timestamp and then by a tie-breaker unique
within that timestamp group. The adapter must return a consistent timestamp
representation and deterministic ordering.
`CompositeCursor` deliberately has no `Ord` or `PartialOrd` implementation:
timestamp strings with different offsets or fractional precision cannot be
ordered safely as text. The polling controller compares validated UTC instants.

#### Scalar Watermarks

Scalar mode uses one non-null, unique, strictly increasing key. It does not
manufacture a timestamp or a hidden tie-breaker. Configure the value type
explicitly; integer-looking strings remain strings.

```yaml
mode: scalar
column: EVENT_ID
bind: last_key
initial:
  type: int64
  value: 0
```

| Field | Requirement |
| --- | --- |
| `column` | Non-empty result-column name. |
| `bind` | Named parameter without `:`; ASCII letters, digits, and underscores, starting with a letter or underscore. |
| `initial.type` | One of `int64`, `uint64`, `string`, or `timestamp`. |
| `initial.value` | Exact value of the declared type; required, never null. |

| Type | Example initial value | Ordering |
| --- | --- | --- |
| `int64` | `-1` | Signed 64-bit numeric order. |
| `uint64` | `18446744073709551615` | Unsigned 64-bit numeric order; no signed or floating-point conversion. |
| `string` | `""` | Binary UTF-8 order, not numeric, locale-aware, or case-insensitive order. |
| `timestamp` | `"2026-01-01T00:00:00.123456789Z"` | Chronological UTC instants; original text is retained for binding and checkpoints. |

Text values are bounded to 1024 UTF-8 bytes. Empty strings are valid; malformed
timestamps are not. Timestamp formats match the composite timestamp parser;
timezone-less values have UTC semantics. Floating-point, decimal, boolean,
binary, and null cursors are not supported by this scalar contract.

An illustrative scalar query using a colon-prefixed cursor parameter is:

```sql
SELECT EVENT_ID, MESSAGE
FROM EVENTS
WHERE EVENT_ID > :last_key
ORDER BY EVENT_ID ASC
```

The query supplies the exclusive cursor predicate and ascending ordering.
Adapters bind the declared native type, validate output metadata and actual
cursor values, and reject unsupported types or collations. String ordering
must agree with Rust UTF-8 byte ordering, including trailing spaces. Cursor
values are never interpolated into SQL text.

The initial value is an **exclusive** lower bound, so a source row equal to it
is not collected. Scalar timestamps must be unique; use composite mode when
several rows can share a timestamp. Uniqueness must hold over the result, not
just the currently fetched page, because page or byte limits can split ties.
Strictly increasing IDs alone do not prove commit-visible ordering: late commits
below an acknowledged key can still be missed. Stable keys, source retention,
and the existing downstream acknowledgement requirements continue to apply.

Every returned row must advance beyond the prior cursor with the same type.
Duplicate, backward, malformed, or mismatched positions fail closed, even if
the final row would advance. The last **emitted** row is checkpointed only after
ACK and durable write; NACK retains the committed position for replay.

Existing composite checkpoints retain their version-1 representation and
checksum. Scalar checkpoints carry explicit type tags and preserve full-width
integers and timestamp text. Startup rejects a checkpoint with a different
mode or scalar type before fetching rows. Receiver configuration fingerprints
must include the mode, column, bind, and typed initial value; changing them
requires an intentional checkpoint migration or a new checkpoint identity.

### Checkpoint Configuration

This block validates a persistence and replay policy. Constructing configuration
alone does not perform I/O. The receiver factory creates a `CheckpointStore`
and calls `SourceBinding::acquire(store)` before constructing the receiver;
the polling controller manages when the store and lease are used.

| Field | Type | Default | Validation / meaning |
| --- | --- | --- | --- |
| `directory` | string | **required** | Non-empty path without `..` path components, as interpreted by the host platform. |
| `on_nack` | string | **required** | Only `rewind` for retryable NACKs; permanent rejection uses the separate policy below. |
| `on_permanent_nack` | string | `pause` | `pause` stops polling this source until repair and restart; opt-in `retry` uses capped backoff without advancing the checkpoint. |
| `nack_backoff` | duration string | **required** | Between `1ms` and `5m`, inclusive. Initial retryable-NACK delay; doubles per NACK up to the greater of this value and `30s`. |
| `max_consecutive_failures` | integer | **required** | Between `1` and `1000`. Consecutive checkpoint-write failure limit, not a limit on all query or NACK retries. |

```yaml
# A CheckpointConfig value.
directory: ./state/database
on_nack: rewind
on_permanent_nack: pause
nack_backoff: 1s
max_consecutive_failures: 5
```

### Output Configuration

`OutputConfig` is constructed in Rust; it is not a deserializable native
`output:` block in the shared configuration schema.

| Field | Default | Meaning |
| --- | --- | --- |
| `timestamp_column` | `None` | Optional non-empty name of a native date or timestamp result column for event-time mapping |
| `validation_columns` | Empty list | Non-empty column names that must exist during live metadata validation |

The OTLP mapper uses a structured key-value body for selected columns.
It does not automatically promote every column to a LogRecord attribute, or
infer OTLP fields from matching column names. Richer mapping is future work.

### SQL Validation

Oracle, PostgreSQL, SQL Server, and MySQL use one `SourceQuery` contract. There
is no strict/relaxed flag or legacy execution fallback. `query.statement` describes
the data to collect and, for incremental modes, keeps the explicit checkpoint
predicate and final ascending `ORDER BY`. The receiver binds the saved cursor
(or configured initial value), adds a fetch bound where appropriate, and
verifies result metadata and cursor boundaries.

Allowed native relational SQL includes joins, views, CTEs, subqueries, arbitrary
`WHERE` expressions, casts and functions, datetime literals, grouping, window
functions, and set operations. Comments, quoted identifiers, wildcards, and one
final semicolon are accepted. There is no function allowlist, join-count
restriction, or mandatory catalog/index proof. Non-cursor projections may use
expressions; cursor columns must be explicitly selected references to the same
columns used by the guard, optionally renamed through result aliases.
The selected dialect must be parseable and composable; native preparation still
checks database syntax, permissions, and result types.
SQL Server and Oracle `--` comments must use LF or CRLF line endings; lone CR
comment boundaries are rejected because the parser cannot represent them safely.
Carriage returns inside string literals and block comments are preserved.

For example, PostgreSQL source SQL can include:

```sql
SELECT e.event_ts, e.event_id, COALESCE(c.name, 'unknown') AS customer_name
FROM public.events e
LEFT JOIN public.customers c ON c.customer_id = e.customer_id
WHERE e.created_at >= TIMESTAMPTZ '2026-11-01 00:00:00+00'
  AND (e.status IN ('ready', 'retry') OR e.priority >= 5)
  AND (
    e.event_ts > :last_timestamp
    OR (e.event_ts = :last_timestamp AND e.event_id > :last_id)
  )
ORDER BY e.event_ts ASC, e.event_id ASC
```

Scalar mode requires `key > :bind` (or its native dialect equivalent).
Composite mode requires `ts > :ts OR (ts = :ts AND id > :id)`; PostgreSQL also
accepts `(ts, id) > (:ts, :id)`. Parentheses are accepted. The keyset must be a
mandatory top-level `WHERE` condition, optionally combined with arbitrary
business filters through `AND`. An `OR` outside the keyset that bypasses it is
rejected. Put a parenthesized composite keyset before adding `AND` filters.

The final order must use the selected cursor columns ascending, with Oracle
`COLLATE BINARY` for string cursors. The guard must reference the actual selected
source column, not an unrelated same-named column from another joined table.
Result aliases may be used for ordering, with the database's identifier-case
rules. A bare order name must resolve to the cursor result, not a different
output alias shadowing its input column. When unnamed expressions make that
resolution ambiguous, use the cursor's explicit result alias or a qualified
source reference. For CTEs/subqueries/set operations,
place the guard on the final `SELECT` whose cursor columns are returned; an
unguarded top-level `UNION` is not an incremental keyset.

SQL Server keeps `@configured_name`, Oracle keeps `:configured_name`, and
PostgreSQL accepts either `:configured_name` or native `$1`/`$2`, not both in
one statement. Driver-native parameter rewriting does not touch literals,
comments, or quoted identifiers. PostgreSQL array-slice delimiters and
PostgreSQL/SQL Server JSON-constructor separators, such as
`JSON_OBJECT('id': 1)`, are not parameter markers.
Top-level incremental `TOP`, `LIMIT`, `OFFSET`, and `FETCH` are rejected because
the receiver supplies bounded fetching. Oracle `ROWNUM` predicates in the final
incremental query are also rejected: they can discard rows before cursor sorting
and skip data. The same restriction applies to nested query scopes when they
depend on a cursor parameter, directly or through derived inputs and CTE chains.
For example, an inner `WHERE id > :last_id` combined with `LIMIT`, `TOP`, or
`ROWNUM` can omit lower IDs before the final sort; an outer guard cannot recover
those rows. Remove that inner pagination and let the receiver bound the page.

The compiler respects CTE scopes, shadowing, and recursive dependencies.
Correlated scopes, including `LATERAL` and `APPLY`, conservatively inherit cursor
dependence from their outer input sources. Static limited sources should be
separate cursor-independent CTEs or non-lateral derived tables. Identifier
resolution is conservative where database collation rules are unknown.
Native ordering/limits inside cursor-independent source queries keep their meaning.

With the pinned parser, unqualified `TABLE events ...` shorthand can hide the
following clause and is rejected in incremental queries. Use
`SELECT ... FROM events ...` instead; schema-qualified independent
`TABLE public.events ...` remains supported.

Snapshots execute the native source unchanged. They may use their own ordering,
limits, duplicate rows, and nullable values, but the complete requested result
must fit the receiver's row and byte bounds.

The shared parser rejects additional executable statements, writes (including
data-modifying CTEs), `INTO`, row locks/isolation overrides (including SQL Server
`READCOMMITTED` and `SNAPSHOT` hints), unbound parameters,
and non-tabular clauses that cannot be composed safely. Input is limited to
16 KiB and bounded parser/expression nesting. Result columns must have unique,
nonempty names and supported native types; use aliases or explicit casts where
necessary.

Incremental cursors must be non-null and unique in the **returned result**, not
just in the driving table. Nullable metadata is accepted; it does not impose a
new database `NOT NULL` requirement. The receiver leaves the authored `WHERE`
and `ORDER BY` null semantics unchanged, including native `NULLS FIRST` or
`NULLS LAST` where supported. It adds neither `OR key IS NULL` nor a null-order
modifier. Null cursor values actually returned by the query fail explicitly.
Rows excluded by the query (including null keys excluded by its comparison)
cannot be diagnosed by the receiver.
Adapters inspect a successor cursor before cutting at row or normalized-byte
limits. Duplicate/backward cursors fail before a prefix is returned. The
controller checks every returned cursor before encoding can make a further
byte-limited cut.

These checks do not prove future source behavior. Late commits, changing join
or filter eligibility, volatile cursor expressions, and mutable aggregates can
violate incremental delivery requirements. Use snapshots when the source
cannot supply stable, replayable positions. SQL validation is not a sandbox
for functions or views with external effects: dedicated least-privileged
accounts and database-enforced read-only execution remain necessary. Row
limits do not bound database CPU or I/O for a join, sort, or aggregation.

### Checkpoint compatibility

Existing Oracle, PostgreSQL, and SQL Server queries and configurations continue
to work without rewriting SQL, resetting cursors, or moving checkpoint directories. The same
dialect-specific identity algorithms are retained: SQL Server's v1 token
canonicalization, Oracle's trimmed authored SQL and original mode-specific
fields, and PostgreSQL's v5 raw-SQL identity. Generated parameter spellings
and successor probes do not enter the fingerprint.

MySQL uses a `mysql_query_v2` fingerprint and does not preserve checkpoint
compatibility with earlier local MySQL implementations. Its shared-query
adoption intentionally drops the separate paging-completeness proof; see the
[MySQL receiver contract](../contrib-nodes/src/receivers/mysql_receiver/README.md)
for supported shapes and operator responsibilities.

Changing the query, watermark, or source identity still requires the existing
compatibility review. A new filter or join can define a different stream;
permissive validation does not make an old cursor correct for changed semantics.
Incompatible state is rejected, never ignored or automatically reset. Preserve
the committed checkpoint and follow stop-before-start ownership when making
intentional source changes.

### Logical database-source identity

All three adapters build the shared `LogicalSourceId` and attach it to their
`SourceBinding`. This versioned BLAKE3 ID identifies the configured database,
query, and static source range independently of checkpoint storage:

- Database system and configured address: normalized host, explicit/default port,
  and exact database name for PostgreSQL and SQL Server; exact opaque connect
  string for Oracle. DNS resolution, service aliases, and server catalog state
  are not consulted. Use one consistent address spelling for a source; update
  the context revision if an alias is retargeted to a different database.
- Validated authored SQL, including range predicates and literal values.
  Existing dialect normalization is preserved: PostgreSQL raw SQL, Oracle
  trimmed SQL, and SQL Server v1 token canonicalization. Equivalent SQL need not
  have equal IDs; case, comments, and whitespace are not universally normalized.
- Cursor mode, column/bind roles, and scalar type. Initial cursor values are
  excluded: starting later does not establish a non-overlapping partition.
  They remain part of the adapter's checkpoint compatibility fingerprint.
- Optional execution context, declared as described below.

Pipeline/group/receiver names, output `source_id`, checkpoint directories,
passwords, TLS settings, client-library paths, and polling/resource budgets do
not enter this logical ID. `source_id` remains an output label and storage
namespace component, not a database-source ownership declaration.

Each receiver accepts an optional top-level configuration block:

```yaml
source_context:
  principal: audit_reader
  schema: public
  revision: "1"
```

`principal` and `schema` are required when the block is present; `revision`
defaults to `"1"`. Each value is an exact, case-sensitive, nonblank string of
at most 1024 bytes with no control characters. For PostgreSQL, `schema` should
describe the effective ordered search path. These fields declare semantics;
they neither set session state nor supply credentials. Never put passwords
or tokens in this block.

Rotate passwords or refresh credentials without changing context when effective
principal, object resolution, and row visibility stay the same. Change
`principal` for a different effective login, `schema` for different default
object resolution, and `revision` when roles, row-level policies, view
definitions, or schema changes alter the query's meaning without changing those
names. Fully qualify objects where possible. Authentication providers do not
expose a stable effective-principal/schema contract to configuration validation;
operators must keep these declarations consistent across reconnects and
credential refreshes. Result-schema checks are not a substitute for this rule.

Without this block, all existing checkpoint paths, payloads, and compatibility
fingerprints remain byte-for-byte unchanged. Legacy configurations retain the
existing requirement that credential changes preserve query meaning/visibility.
Adding, removing, or changing explicit context changes the compatibility
fingerprint: existing state fails closed, without resetting or rewriting its
cursor. To adopt context on an existing source, stop the old receiver, preserve
its state, and explicitly plan a replay position in a new checkpoint namespace
(including downstream duplicate handling). There is no automatic conversion or
safe implicit reuse of an unverified legacy cursor.

**Identity is not ownership.** `SourceBinding::acquire_for_source` records this ID
but still acquires only the checkpoint storage lease. Equal IDs do not prevent
two bindings on different paths from polling concurrently. Neither overlapping
queries nor alias-equivalent endpoints are detected. Operators must retain
single-active-reader deployment and stop-before-start replacement; logical
ownership, multi-collector coordination, and handoff remain separate engine work
in [#4001](https://github.com/open-telemetry/otel-arrow/issues/4001) and
[#4664](https://github.com/open-telemetry/otel-arrow/pull/4664).

### Authentication and TLS

Operators must provision a dedicated, least-privileged account with only the
permissions needed for collection. The receiver does not audit account grants
or roles. Oracle and PostgreSQL additionally use read-only transactions.

There are no connection, password, TLS, or secret-provider fields in the shared
configuration. These belong to the concrete receiver and capability integration.
The shared crate must not introduce a dependency on a vendor driver or secret
store to resolve credentials. Driver dependencies must be optional in the
consuming vendor crate and activated by its feature; a workspace dependency
entry only specifies the reusable version.

Oracle's node-local mounted credential files were accepted for the first
iteration in [the authentication discussion][auth-review]. Shared database
authentication extensions remain follow-up work; exporter authentication
support does not by itself implement database login.

## Adapter and Data Contracts

### Driver Lifecycle

| Method / type | Responsibility |
| --- | --- |
| `DriverAdapter::system` | Return the stable Oracle, SQL Server, PostgreSQL, or MySQL identity without introducing driver dependencies into the shared crate. |
| `begin_operation` | Reset operation cancellation state and return a cancellation handle before native work begins. |
| `validate_query` | Validate the explicit keyset and read-only query, discover native result metadata, and prepare typed cursor bindings before polling. |
| `execute` | Execute the validated query with bound cursor parameters and return a bounded `QueryPage` strictly after the committed cursor. Notify the accounting-only failure callback before awaiting error cleanup. |
| `should_pause_source` | Classify deterministic source-local failures that should pause polling without terminating the pipeline; the default is `false`. |
| `shutdown` | Stop workers and destroy native resources off the pipeline thread. The default is a no-op; an adapter owning such resources must override it. |
| `classify_error` | Translate an adapter error into an engine `ReceiverErrorKind`; the default is `Other`. |
| `DriverCancellation::cancel` | Request interruption of one active operation. The handle is cloneable and its future is local (`?Send`). |

The page's vectors are not intrinsically bounded. The adapter must enforce
fetch, row, and normalized-byte limits while reading/converting, not after
materializing an arbitrary result set.

PostgreSQL, Oracle, and SQL Server use shared bounded helpers for
normalized-row admission. Its payload counter includes `row_heap_bytes` for
accepted rows and any adapter-accounted fixed overhead; outer `CursorRow`
vector slots are charged separately using actual capacity. It grows storage
within both ceilings and releases speculative spare slots when a wider row
would otherwise be deferred. Row-value vectors, text/binary values, and textual
cursors are charged by retained capacity, not length; inline row headers are
not counted twice.

`database::push_bounded_row` validates normalized cursor ordering by default.
PostgreSQL uses `database::push_bounded_row_with_validation` to check decoded
native positions without reparsing timestamp cursor text. Its validator runs
before admission or deferral, including the first row against committed progress;
the native position advances only after a row is retained.

The helper rejects invalid successor cursors before either limit can defer
them. A first-row overflow is an error; subsequent overflow returns only a
fitting prefix. Adapters still validate against the committed cursor, translate
any snapshot deferral into an all-or-nothing error, and own native fetching,
decoding, cancellation, and cleanup. This helper does not change `QueryPage`
or impose a bound on native driver buffers.

### Values, Metadata, and Pages

| Type | Purpose |
| --- | --- |
| `CellValue` | Closed representation of supported database scalar values. |
| `ColumnMetadata` | Column name, adapter-reported type name, and nullability, shared by the page. |
| `Row` | Ordered values corresponding to the result metadata. |
| `CompositeCursor` | Timestamp text plus a signed 64-bit tie-breaker. |
| `Cursor` | Scalar or composite position carried through polling, encoding, and checkpointing. |
| `ScalarValue` | Explicitly typed signed integer, unsigned integer, string, or timestamp position. |
| `CursorRow` | A row paired with its own source position. |
| `QueryPage` | Shared column metadata and an ordered vector of cursor-bearing rows. |

Current `CellValue` variants are:

| Variants | Representation / adapter obligation |
| --- | --- |
| `Null`, `Bool` | Preserve SQL null and Boolean values distinctly. |
| `Int64`, `UInt64` | Preserve signed and unsigned 64-bit values without narrowing. |
| `Decimal` | Preserve exact decimal text rather than rounding through floating point. |
| `Float64` | Intended for finite floating-point values; the enum itself does not reject NaN or infinity. |
| `String`, `Bytes` | Owned UTF-8 text and binary bytes. |
| `Timestamp`, `TimestampTz`, `Interval` | Adapter-normalized text that preserves source precision and temporal meaning. |

The RFC's additional `Date`, `Json`, and `Uuid` variants are not implemented.
The OTLP mapper consumes owned values, preserving bytes as OTLP
`BytesValue` and decimal precision as text rather than coercing it to floating
point.

`Row::normalized_size` includes structural storage and retained value
capacities, not the entire process working set. OTLP records, serialized output,
metadata, and native fetch buffers may coexist. The adapter's normalized-row
budget and the encoder's serialized-payload budget both use `max_batch_bytes`;
there is no additional receiver setting. Each representation is checked
separately, so their combined footprint can exceed this value. Byte accounting
does not provide an RSS ceiling. Separately, the controller gates new fetches
on the engine's local memory-pressure admission state, as described below;
it does not implement full global `MemoryAdmission` accounting.

The polling controller keeps one OTLP encoder per receiver. It caches validated
column metadata, the event-time column index, and constant resource/scope
metadata and wire sizes. Each page's full metadata is compared with the cached
schema; changed names, order, types, or nullability trigger revalidation before
encoding, including for empty result sets. The cache stores only the current schema, not query results or a
history of schemas.

The encoder moves owned cell strings and bytes into protobuf values, then hands
the serialized OTLP buffer to downstream ownership. It clears all row payloads
after every call, including failures, and reuses only the empty record vector
up to a 4 MiB capacity bound. This retention bound is not a page or process
memory limit. Protobuf still requires owned per-record keys and metadata; this
is not zero-copy encoding. The exact serialized-byte ceiling and the cursor of
the last emitted row are unchanged.

The controller retains one pristine encoded payload and its candidate cursor
until a matching ACK is received. Initial delivery and retryable-NACK
replays share the immutable byte allocation; they do not retain normalized rows
or run another encoding pass. The `retained.bytes` gauge accounts for these
serialized bytes (at most `max_batch_bytes` per source), not context overhead,
encoder scratch, downstream copies, or a process RSS ceiling. Enforced Hard
pressure gates new fetches and releases encoder scratch, but retained-page retries
continue on their existing backoff so an ACK can release that memory. A matching
ACK releases the payload and sets `retained.bytes` to zero before checkpoint I/O;
only the candidate cursor is needed for checkpoint retries. New queries still
wait for successful checkpoint completion and memory admission. Stopping releases
an unacknowledged page without committing it.

An optional cache-reuse microbenchmark compares a warmed encoder with the
optimized one-shot API. Run it in isolation from the other tests:

```powershell
cargo test -p otel-arrow-dfe-scraper compare_warmed_encoder_with_optimized_one_shot -- --ignored --nocapture --test-threads=1
```

It checks equivalent output and reports timings without a speed assertion.
Debug-build timings are not production throughput or a comparison with an
earlier revision.

For large-page memory qualification, run the ignored profile alone in a fresh
test process:

```powershell
cargo test -p otel-arrow-dfe-scraper profile_large_owned_page_memory -- --ignored --nocapture --test-threads=1
```

It constructs 10,000 owned rows with a 24 KiB string each, under a 256 MiB
`max_batch_bytes` limit, and reports normalized-row and serialized-payload sizes.
The phase markers allow an external process-memory sampler to capture the
baseline, completed input, and retained output. Measure the test process, not
Cargo or a concurrently running test suite.

Peak resident memory is a measured property, not the sum of the reported
logical byte counters: row storage, protobuf metadata, the output buffer,
allocator overhead, and the runtime can coexist. This synthetic profile does
not include an Oracle client, native fetch/prefetch buffers, transport
compression, gRPC/TLS buffers, or other pipeline nodes. Deployment sizing must
include those separately; the profile is not a container-memory guarantee.

One encoder-only Windows x64 debug measurement (Rust 1.98.1, three fresh
processes, OS peak working set sampled every 10 ms) produced:

| Quantity | Result |
| --- | --- |
| Rows and string size | 10,000 rows, 24 KiB per row |
| Accounted normalized-row storage | 234.91 MiB |
| Serialized OTLP payload | 236.07 MiB |
| Peak process working set | 482.43-482.44 MiB |

Both logical representations fit the 256 MiB setting, while peak resident
memory was much larger. The measured peak includes the test process and
encoding allocations, not native database or downstream buffers. It is a
workload-specific sizing example, not a portable peak-memory bound.

`CellValue`, `ScalarValue`, and `CompositeCursor` debug output redact their values; nested
cursor rows/pages therefore do not reveal the cursor through their debug
representation. `CompiledQuery` also redacts SQL and its initial cursor.
Timestamp and tie-breaker configuration debug output redacts `initial`,
including when nested inside `WatermarkConfig`; the actual configured values
remain available for query binding.
`EncodedPage` also redacts its serialized payload and cursor in direct, pretty,
and nested `Debug` output; only counts and sizes remain visible. The payload
itself still contains the original customer data for delivery. Formatting
extracted raw payloads directly bypasses this wrapper's protection.
This is not blanket redaction of every configuration type or error: callers
must not log raw watermark configuration, native driver errors, endpoints,
or other sensitive inputs.

## Polling and Delivery Semantics

The controller permits one pending page per source and is a reusable receiver
core, not a vendor-registered node by itself. Checkpoint storage and leases
alone do not schedule queries, send data, or process acknowledgements.

```text
Acquire source ownership and load committed position
  -> Execute a bounded query page through DriverAdapter
  -> Validate metadata and map rows to bounded log batches
  -> Send downstream, honoring backpressure
  -> Receive matching ACK/NACK
  -> ACK: durably commit only acknowledged progress
  -> Retryable NACK: retain committed progress and replay after backoff
  -> Permanent NACK: retain committed progress and pause this source (or explicitly retry)
```

| Condition | Required runtime behavior |
| --- | --- |
| Downstream backpressure | Stop admitting more work rather than accumulating unbounded pages. |
| Matching ACK | Advance progress only after checkpoint installation succeeds, subject to the filesystem guarantees below. |
| Matching retryable NACK | Retain encoded bytes and the candidate; replay with a fresh attempt ID and capped exponential backoff starting at `nack_backoff`. |
| Matching permanent NACK | Apply `on_permanent_nack`: pause by default or retry with capped backoff; keep the receiver alive, checkpoint unchanged, and lease held. |
| Stale, malformed, or duplicate ACK/NACK | Discard and count as `stale_feedback`; stale permanent NACKs cannot pause collection or schedule replay. |
| Crash after destination acceptance but before checkpoint commit | Allow replay; do not claim exactly-once delivery. |
| Invalid or incompatible checkpoint | Fail explicitly rather than silently assume a fresh position. |
| Transient database failure | Retain source ownership and checkpoint; reconnect and revalidate locally with capped backoff. |
| Terminal database failure | Return an explicit receiver error after cleanup; do not retry invalid SQL, metadata, or authorization failures. |
| Shutdown/cancellation | Stop admitting work and coordinate native cleanup before permitting a competing source owner. |

The runtime keeps one page pending per source. Multiple
in-flight batches would additionally require a contiguous acknowledgement
frontier; a later ACK must never skip an earlier unresolved batch.
Each retryable NACK immediately invalidates its attempt ID, including during
backoff. Late ACKs and duplicate NACKs cannot commit or reschedule the retained
page. A matching ACK releases that page and its retryable-NACK backoff, moving
only the candidate into checkpointing. Durable checkpoint completion is still
required before advancing committed progress or admitting another query.

### Permanent Rejection and Recovery

`checkpoint.on_permanent_nack` is an explicit source-local policy, separate from
transient database recovery and retryable NACK handling. The default is `pause`,
including when older configurations omit this field. A matching permanent NACK
no longer returns a receiver error that can repeatedly trigger pipeline recovery.
It never advances the checkpoint or skips the rejected rows.

- **`pause` (default):** Stop new queries and retries, discard the rejected
  attempt's feedback identity, and retain source ownership. The receiver stays
  alive to process telemetry, memory-pressure updates, drain, and shutdown.
  Repair the downstream routing/validation problem, then stop and recreate the
  affected receiver (or redeploy its containing pipeline). The replacement
  replays from the saved cursor after the old workers confirm cleanup and release
  ownership. Normal memory-pressure updates and late ACKs do not resume a pause.
  No live resume command or automatic readiness integration is provided.
- **`retry` (opt-in):** Re-query the committed cursor after 1, 2, 4, 8, 16, then
  30 seconds, capped at 30 seconds thereafter. Each send receives a fresh attempt
  ID; stale ACKs cannot commit a rejected attempt. Subsequent retryable NACKs also
  retain this slower schedule until an ACK is durably committed. Only that commit
  resets rejection backoff; successful queries alone do not. Attempts are
  sequential, stop-responsive, and gated by enforced memory pressure.

`retry` continues until delivery succeeds or the source is stopped; permanent
rejections are not implicitly treated as transient failures. Both policies retain
only bounded controller state, discarding the encoded-page replay buffer. Replay still
requires the documented source-retention and stable-row guarantees.

The `database_receiver.source_paused` event explains operator recovery. For
permanent downstream rejection, the `rejection_paused` gauge remains `1` on
successive scrapes while paused (`0` otherwise). Retry scheduling and recovery emit
`database_receiver.rejection_retry_scheduled` and
`database_receiver.rejection_recovered`. These events never include downstream
rejection text, which may contain customer data. During drain, either policy
stops without replaying rejected progress and performs the existing bounded cleanup.

### Transient Database Recovery

`DriverAdapter::is_retryable` explicitly classifies adapter errors. A transient
failure during operation setup, startup validation, query execution, or reconnect
stays inside the receiver instead of exhausting pipeline/controller recovery.
Retries continue until the database recovers or the receiver stops. Delays are
1, 2, 4, 8, 16, then 30 seconds between attempts, capped at 30 seconds thereafter.

`DriverAdapter::should_pause_source` classifies deterministic operation failures
that should stop only this source. A source-local pause emits and checkpoints
nothing, retains ownership, and remains alive for telemetry, drain, and shutdown.
Repair the source query or limits, then restart or reconfigure the receiver.
These are shared runtime defaults, not configurable fields in this slice.
The delay resets only after a successful query page, including an empty result,
not merely after reconnect succeeds.

Each retry calls the adapter's cancellable `reconnect` once, then revalidates SQL,
cursor metadata, and output mapping before another execution. The source lease
stays held and every execution uses the last committed cursor; no partial page
or failed progress is checkpointed. There is one operation at a time, constant
retry state, and no queue of retry tasks or retained failed result pages.

Adapters must stop failed native work before reporting a retryable error and
replace failed session/statement state without overlapping unjoined operations.
They must isolate blocking reconnect and cleanup work off the pipeline core,
honor native timeouts and cancellation, and leave retry scheduling to the shared
controller. Factories must defer transient connection work until runtime query
validation so startup outages use the same recovery path.

Drain/shutdown interrupt backoff immediately and cancel an active reconnect
using the shared stop/cleanup budget. Hard memory pressure in Enforce mode
blocks new reconnect, validation, and retry execution attempts; stale pressure
updates and observe-only mode retain their existing semantics. Controls and
telemetry remain responsive during recovery. Structured `retry_scheduled` and
`recovered` events report the source, retry count, and schedule without exposing
native error text.

Permanent adapter errors still fail explicitly. Database recovery is separate from NACK handling,
checkpoint-write retries, or the adapter's native-call timeout into a whole-poll
deadline. Oracle-specific error classification, reconnect implementation, and
live outage qualification belong to the vendor integration.

### Bounded Catch-Up and Admission

Bounded catch-up is the normal polling behavior. A successful page may be followed
immediately by the next page only after its matching ACK and durable checkpoint commit. Each fetch
still uses the existing per-page row and byte bounds. The elapsed cycle budget
includes fetch, encoding, downstream ACK, and checkpoint waits. It only gates
admission of the next fetch: already-admitted work may finish, receive its ACK,
and commit after the budget expires. It is not a whole-poll hard deadline or a
normal-operation ACK timeout.

An empty query result ends the cycle. A short nonempty page is not proof of
end-of-data: normalized or serialized byte limits can truncate it before the
row limit. Another fetch, including an extra empty probe, is allowed while
both budgets permit it. When a cycle ends, the normal `interval` starts then.
There is no separate opt-in or legacy scheduling mode; unresolved feedback still
blocks another fetch.

A retryable NACK ends the burst and replays retained bytes with capped exponential
backoff starting at `nack_backoff`, without advancing the
committed cursor, unless already recovering from a permanent rejection. A
permanent NACK ends the burst and follows the configured pause/retry policy above.
Transient query errors end immediate
catch-up and use the local database recovery policy above. A checkpoint write failure ends immediate
catch-up, but the existing checkpoint retry policy must first finish committing
the ACKed page (or reach its terminal failure limit).

Temporary downstream queue saturation pauses new-fetch admission until the send,
matching ACK, and durable checkpoint commit finish. If the same cycle still has
page and elapsed-time budget, it resumes after a cooldown of `min(interval, 1s)`,
not the full polling interval. The cooldown retains the original cycle budgets;
elapsed time is checked again before fetching. Repeated stalls each incur this
cooldown, and a sustained send or ACK wait that exhausts the cycle instead starts
the full interval. Snapshots and single-page cycles always use the full interval.
This recovery delay reuses the initial database recovery delay, with no new knob.

Hard memory pressure in Enforce mode ends the burst and pauses new-fetch admission,
even if it recovers during the send or checkpoint wait. Already-admitted work may still finish, ACK, and
commit; pressure is not a request to discard acknowledged progress. Observe-only
memory pressure does not block admission. Control messages remain handled
during fetch, encoding, send, feedback, and checkpoint phases.

Receiver factories must bootstrap admission from the process state, not assume
startup is unpressured:

```rust,ignore
let admission =
    LocalReceiverAdmissionState::from_process_state(&pipeline_ctx.memory_pressure_state());
// Supply admission immediately before metrics in DatabaseReceiver::new(...).
```

`DatabaseReceiver::new` requires this `LocalReceiverAdmissionState` argument
before its metrics argument. This honors an initial Hard state and the configured
Enforce versus observe-only mode. Vendor factory wiring is a downstream
integration responsibility; this library does not register a new receiver.

### Filesystem Guarantees

Checkpoint writes fsync the temporary file, atomically rename it into place,
then fsync that file's parent directory on Unix (the same pattern as the
journald receiver). mkdir of a new state tree is not fsynced. A power loss
before those ancestor directory entries are durable can look like a first
start and replay from the initial cursor. On Windows there is no portable
directory-fsync step: atomic visibility after a process crash does not
guarantee that a rename survives a machine crash or power loss. Source
retention must cover that recovery window; power-loss behavior has not been
experimentally qualified.

Checkpoint files use a dedicated namespace beneath `directory`, with one component for
each of the pipeline group, pipeline, receiver, and source IDs. IDs up to 64
UTF-8 bytes use `id-` followed by the lowercase hex encoding of their exact
bytes; longer IDs use `hash-` followed by their BLAKE3 digest. Source components
end in `.checkpoint`. This keeps `Orders` and `orders` separate even on
case-insensitive filesystems. The checkpoint payload still verifies the exact
source ID and configuration fingerprint.

The store reads and writes a single checkpoint layout. Without a checkpoint in
this store's namespace, collection starts from the configured initial cursor.
Corrupt or incompatible checkpoints within that namespace fail explicitly.
The newest revision must be a regular file, not a symlink, FIFO, directory,
or Windows reparse point. Unsafe revisions fail startup without falling back
to older progress. File type and the 16 KiB size ceiling are checked on the
opened handle before reading; Unix FIFO opens do not wait for a writer.
These checks protect the revision file, not ancestor directories: keep the
state directory and its parents under trusted administrative control.

After a successful commit, cleanup examines at most 32 directory entries and
attempts at most 8 deletions, including abandoned temporary files. Sweeps resume
across writes without collecting or sorting the directory or retaining a retry
queue. The committed revision and its predecessor are never removed; unexpected
future revisions and other sources' files are also preserved. Older files may
remain until later writes complete a sweep, so retention is a target of two
revisions, not a hard disk-usage bound. Failed deletions are retried on later
sweeps; directory-open or iteration errors restart the sweep on a later write.
Cleanup errors are logged with the operation, path, and filesystem error and
counted in `checkpoint_cleanup_failures`, without failing a committed write.
Cleanup requires further successful writes; stopped sources need operator
cleanup if stale files remain.

Temporary names include a random process-incarnation identifier so abandoned
names do not block the first checkpoint after a process ID is reused. Their
source-specific cleanup prefix is unchanged, so the same bounded post-commit
sweep removes abandoned names from either naming format.

### Source Correctness and Ownership

At-least-once behavior requires commit-visible cursor ordering, stable cursor
and row values, and source retention longer than the expected outage and replay
window. An increasing timestamp or sequence ID alone is insufficient: an older
transaction can become visible after the checkpoint has advanced. Live
retryable-NACK replay preserves encoded rows even if the source changes, but
restart and permanent-rejection retry re-execute SQL and cannot reproduce rows
that have changed or been deleted.

#### Checkpoint Ownership Is Not Database-Source Ownership

`DatabaseReceiver::new` accepts one `SourceBinding`, not independently supplied
checkpoint, lease, and source-ID arguments. Acquire the binding in the vendor
factory, before entering the pipeline's local async runtime:

```rust,ignore
let source = SourceBinding::acquire_for_source(store, logical_source_id)?;
let receiver = DatabaseReceiver::new(
    adapter,
    query,
    source,
    checkpoint_config.nack_backoff,
    checkpoint_config.max_consecutive_failures,
    admission,
    metrics,
);
```

Binding acquisition performs blocking lease filesystem work and propagates
contention or I/O failures to the factory. The receiver derives its emitted
OTLP and diagnostic source ID from `CheckpointStore::source_id()`. Private
binding fields prevent combining one store with another store's lease, and the
binding is moved into the receiver rather than cloned. No lease acquisition or
identity-path validation is deferred to async polling.

`CheckpointStore::lease_key()` returns the native filesystem path derived from
the state directory, pipeline group, pipeline, receiver name, and `source_id`.
`SourceBinding::acquire()` passes it directly to `SourceLease::acquire()` without
converting it to a string: lossy text conversion can move the lock away from the
checkpoint if the state directory contains non-UTF-8 components. `SourceLease` prevents competing
owners of that same storage identity using a process-local registry and an
advisory filesystem lock. Cross-process exclusion requires access to the same
lock on a filesystem that honors those locking semantics.

On-disk lock, generation, and temporary-file names use the checkpoint filename,
not its absolute mount path. Processes mounting the same backing directory at
different paths therefore share the same storage lock and recovery namespace.
The in-process registry still uses the canonical full path.

For example, two one-core pipelines named `audit-a` and `audit-b` can query
the same database rows with the same `source_id`. Their different pipeline
names give them different checkpoint locations and lease keys, so both can
acquire a lease and emit duplicate data. Separate state directories have the
same limitation. One-core placement prevents per-core duplication within a
pipeline; it does not detect equivalent sources across pipelines or replicas.

Operators must enforce a single active poller for each logical source range,
including during restarts and configuration replacement. Reusing `source_id`
alone does not enforce this rule across different checkpoint identities.
The configuration fingerprint checks whether saved progress is compatible;
it is not a database-source ownership key.
Automatic distributed partitioning and source discovery are not provided.

### Shutdown and Live Configuration Changes

Each receiver owns one dedicated thread for encoding and checkpoint I/O, with
a capacity-one request queue and nonblocking submission. This keeps large-page
encoding and filesystem calls off the pipeline's async thread without creating
per-page threads or using Tokio's runtime-owned blocking pool.

The controller continues processing control messages while work runs. On a stop
request it reserves up to five seconds for cleanup, capped at half the remaining
time before the supplied deadline. Blocked-send, operation, and checkpoint
waits end before that reservation starts. Checkpoint retries inherit the same
cutoff; phase changes and repeated stop requests cannot extend it. Unacknowledged
progress is not checkpointed and may replay after restart.

A drain received while a sent page awaits ACK/NACK stops polling and begins
cleanup immediately, without waiting for downstream feedback. Feedback handled
before the drain can commit acknowledged progress; feedback queued after the
drain is not processed. This includes an ACK already observed while a shared
output send was blocked: it can checkpoint within the existing stop cutoff even
if the sender had not yet observed delivery success. A saved matching ACK or
NACK triggers one nonblocking send poll, even at an expired drain cutoff, to
finish send accounting or propagate a ready error. An unresolved send still
honors the existing cutoff; feedback alone cannot bypass it.
Once send success is confirmed, a matching NACK already observed before drain
records its failure or refused outcome exactly once, without checkpointing or
scheduling replay. This does not admit feedback received after drain or change
immediate shutdown handling. An already-started
checkpoint write keeps the bounded stop behavior above. This avoids waiting for a
downstream flush that engine shutdown cannot trigger until receivers report
drained. Late completions are
not kept alive by this receiver-local policy; shared engine support remains
tracked in [#3849](https://github.com/open-telemetry/otel-arrow/issues/3849).
Restart replay requires the source-retention guarantees documented above and
can duplicate a page that downstream accepted without a committed checkpoint.

Active-operation cancellation and checkpoint stop waits also retain their
five-second cap. Final adapter and scraper-worker cleanup run concurrently,
bounded by the original stop deadline and a five-second cap. Error exits during
a stop retain the original deadline for final metric reporting, independently of
the cleanup cap. Without a local stop request, fatal reporting reuses the
pipeline's shared deadline or starts its finite five-second fallback after
cleanup, so cleanup cannot consume a newly established reporting budget.
A drain is reported complete only after worker cleanup is confirmed, and
the notification is also bounded by the original deadline. This is not a
universal five-second bound on the entire drain.

Worker completion requires an explicit exit acknowledgement, not merely a
dropped result handle. If both adapter and scraper cleanup subsequently succeed,
an earlier abandonment flag is cleared: the original error is preserved and the
lease can be reacquired without a process restart.
If native work or a scraper job cannot be confirmed
stopped, the receiver reports an error and retains its source lease until
process exit. The dedicated scraper thread does not make Tokio runtime
destruction wait for a stalled filesystem/encoding job. The thread is not
forcibly killed: a supervisor must terminate/restart the process to clear an
unconfirmed worker and its quarantined ownership. Starting a replacement
receiver in the same process must not bypass that quarantine.

Adapter cancellation must stop the whole operation. In particular, native fetch
and conversion loops must check cancellation between calls rather than assume
interrupting one call stops later calls. Potentially uninterruptible native
operations, including the cancellation operation itself, must use adapter-owned
workers rather than the pipeline runtime's blocking pool. Timing out a future
does not cancel a running native call.

Stop the existing pipeline before starting it with changed configuration,
including interval-only changes. A replacement started first can conflict with
the old lease. Coordinated replacement/readiness is separate work tracked in
[the readiness issue][readiness].

## Telemetry

### Metric Sets

`DatabaseReceiverMetrics` registers shared collection metrics and database
diagnostics for Oracle, PostgreSQL, and SQL Server. Configuration validation,
checkpoint storage, and leases do not emit these runtime metrics by themselves.

```text
accept query page -> operation setup/query -> validate/encode -> local outcome
|<---------------- receiver.processing.duration ------------>|
                                                               |
                                                   downstream handoff
                                                               |
                                                          ACK / NACK
                                                               |
                                                        checkpoint write
```

| OTLP scope | Instrument | Attributes | Meaning |
| --- | --- | --- | --- |
| `receiver.pulled` | `attempts` | `outcome=success/failure` | Completed accepted query-page attempts, including empty results. |
| `receiver.processing` | `duration` | None | Collection processing time in seconds, for the same terminal attempts. |
| `receiver.database.lifecycle` | `transitions` | `transition=start/drain/shutdown` | Starts and received stop requests, not successful cleanup. |
| `receiver.database.feedback` | `responses` | `outcome=success/failure/refused` | Matching ACKs, retryable NACKs, and permanent NACKs, respectively. |
| `receiver.database.checkpoints` | `writes` | `outcome=success/failure` | Completed durable checkpoint writes. Cleanup errors remain separate. |

A collection attempt starts immediately before query operation setup and ends
after required cursor validation and OTLP encoding. Valid empty pages succeed
without producing output. Query, validation, encoding, and worker errors fail
the attempt. Cancellation and query timeouts record failure before native
cancellation/join; abandoned results cannot emit output or count again.

Startup readiness, reconnect/revalidation, scheduled waits, memory-pressure
skips, retry backoff, downstream channel waits, ACK/NACK, and checkpoints are
outside collection processing. Executing a new query retry starts a collection
attempt; replaying retained encoded bytes does not execute SQL or add another
collection attempt. A later delivery or checkpoint failure cannot change an
already successful collection.

The shared helpers honor node output-count and local-duration interests and the
configured duration distribution tier. Collection metrics have no `signal`
attribute, and duration has no `outcome` attribute. See the
[shared boundary contract](../../docs/telemetry/metrics-guide.md#receiver-initiated-collection).

OTLP exports the metric-set name as the instrumentation scope, separately from
the instrument name. Instrument names use dots in place of Rust field
underscores. On the admin Prometheus endpoint, completed attempts are queried
as `attempts_total{otel_scope_name="receiver.pulled"}`; add `outcome="success"`
or `outcome="failure"` to select an outcome.

The default pipeline `policies.telemetry.runtime_metrics: basic` disables
collection counts. Enable pipeline `policies.telemetry.runtime_metrics: normal`
or `detailed`, or receiver `policies.telemetry.messages: true`, to retain counts.
Duration separately requires pipeline `detailed` or receiver
`policies.telemetry.duration: true`.

The following operational instruments retain their names in the
`receiver.database` scope:

| Instrument | Purpose |
| --- | --- |
| `query.failures` | Failed query executions, including operation setup; a narrower diagnostic than collection failure. |
| `reconnects` | Reconnect operations started after transient errors; not successful reconnections or scheduled retries. |
| `batches.sent`, `rows.sent`, `encoded.bytes.sent` | Admitted pages, records, and encoded bytes. |
| `retained.bytes` | Encoded bytes held for delivery or retryable-NACK replay, released on matching ACK before checkpoint I/O; bounded by `max_batch_bytes` per source. |
| `event.time.fallbacks` | Records whose event time is outside the OTLP timestamp range or equals its reserved zero value. |
| `replays`, `stale.feedback` | Scheduled NACK replays (not completed attempts) and rejected stale feedback. |
| `checkpoint.cleanup.failures` | Stale-revision cleanup failures, independent of successful durable writes. |
| `cancellations` | Cancellation requests for active operations; not counts of successful cleanup. |

The `rejection.paused` gauge in scope `receiver.database` is `1` while permanent rejection
has paused the source and `0` otherwise. Adapter-classified source pauses do not
set this downstream-rejection-specific gauge. It remains observable even after
counters have been scraped.

Lifecycle and outcome attributes use closed enums. Lag gauges and broader health
signals from the RFC are not implemented. SQL, endpoints, table names, source
IDs, row values, cursor values, and raw error messages are not metric dimensions.

## Limits

- This is not a runnable generic receiver, SQL Agent binary, installer, or exporter.
- Snapshot, scalar, and composite configuration and `on_nack: rewind` are accepted; permanent rejection separately supports `on_permanent_nack: pause | retry`.
- File checkpoints, leases, scheduling, mapping, and feedback are shared library functionality; database I/O and node registration remain vendor responsibilities.
- Multiple named queries, jitter, richer output mapping, collection of database metrics as an output signal, and CDC are not implemented. Internal runtime counters are implemented.
- Byte-limit validation does not bound RSS or native allocations. Local memory-pressure state gates new fetches, but full global `MemoryAdmission` accounting is not implemented.
- Authentication capabilities, credential rotation, TLS configuration, distributed ownership, and automatic source partitioning require separate work.
- Bounded immediate catch-up is the default, with configurable cycle budgets and memory-pressure new-fetch gating. Whole-poll and normal-operation ACK deadlines are not; elapsed catch-up budgets only gate the next fetch.
- No exactly-once guarantee, live database qualification, or production performance guarantee is provided by the unit tests.

## Related Issue

- [Database receiver RFC and discussion][database-rfc]

[database-rfc]: https://github.com/open-telemetry/otel-arrow/issues/3918
[auth-review]: https://github.com/open-telemetry/otel-arrow/pull/3969#discussion_r4018012217
[readiness]: https://github.com/open-telemetry/otel-arrow/issues/4049
