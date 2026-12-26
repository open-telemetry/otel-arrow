# MySQL Receiver

> **Driver limitation:** This checkout uses the [upstream transport](TRANSPORT.md)
> with registry `mysql_async 0.37.1`, not the Git revision described below.
> The Git driver instructions and metadata bounds are qualification requirements,
> not guarantees of this build. Do not deploy this receiver in production.

`urn:otel:receiver:mysql` polls Oracle MySQL **8.4 LTS only** into OTLP logs
using the existing `DatabaseReceiver<MySqlAdapter>` runtime. MariaDB, Percona,
other MySQL series and unknown products are unsupported. This is **local
qualification work, not a production release**, tracked in [#4452][issue].

Enable `mysql` explicitly to expose `MySqlReceiverConfig`,
`MySqlConnectionConfig`, `MySqlConfigError`, `MySqlQueryPlan`, and
`MySqlParameter`. It is excluded from default and aggregate features.
The root feature also enables `flat-file-user-pass-auth`. The optional `mysql_async`
driver has defaults disabled and uses `minimal-rust`, `rustls-tls`, and `tls12`;
the existing root `crypto-*` features select the provider.

**Separate-layer scope:** The following transport details describe the
metadata-limits qualification layer, not the driver currently compiled by this
checkout.

The transport uses an exact accepted upstream Git revision with the required
packet/metadata bounds, until those APIs are available in a qualified registry
release. No local patch or safety-reducing fallback is supplied.
Pure `--validate-and-exit` checks configuration without connecting and does
not replace native qualification.

## Configuration and delivery

The complete [console example](../../../../../configs/mysql-console.yaml)
shows composite cursors, a **single-core** pipeline, a local
`basic_auth_provider` capability binding, and mandatory verified TLS. Build
with `mysql` and the chosen root `crypto-*` feature; omitting `mysql` includes
neither its driver nor its factory. No default or contrib aggregate enables it.
The component never installs a crypto provider. Missing/local capability
wiring, invalid configuration/query, and an invalid process profile are
rejected before acquiring a checkpoint lease.

Keep credentials in the bound provider, not SQL, the connection block or a URL.
Use a dedicated account with `REQUIRE SSL` and only per-table `SELECT` grants
on the operator's source tables, for example `GRANT SELECT ON telemetry.events
TO 'receiver'@'approved-host'`. No FILE, PROCESS, SUPER, write, schema-change,
temporary-table, or KILL privileges are required. Restrict stored-function
execution separately: query validation is not a general SQL sandbox.
TLS verifies both the chain and server identity against real platform trust
or the explicitly configured PEM CA. Do not install a fake global trust root
or disable verification for local testing.

### Build and run the console example

From `rust/otap-dataflow`, set `MYSQL_TARGET_DIR` to a private absolute build
directory, then build with the committed lockfile.

**Separate-layer prerequisite:** The pinned-driver build instructions below
require Git access. The current registry-based checkout does not use that
repository and lacks the metadata limits described in the qualification
contract.

Git access to the pinned upstream repository. Ring works on Windows too;
optionally select `crypto-symcrypt` when its native prerequisites are installed:

```sh
cargo build --locked --target-dir "$MYSQL_TARGET_DIR" --bin df_engine --no-default-features --features mysql,crypto-ring
```

Before validation or execution, set `MYSQL_HOST`, `MYSQL_USERNAME_FILE`,
`MYSQL_PASSWORD_FILE`, `MYSQL_CA_FILE`, and **`MYSQL_CHECKPOINT_DIR`**.
The example uses port 3306, database `telemetry` and the query shown below;
provision matching tables and SELECT grants first. File variables name private
files, not secret values. `MYSQL_CHECKPOINT_DIR` must name an operator-owned
absolute checkpoint directory for this source on every platform. It is required,
with no fallback to `engine.state_dir`: engine state-directory provisioning is
Linux-only. Leave the example's `engine: {}` unchanged on Windows.

```sh
"$MYSQL_TARGET_DIR/debug/df_engine" --config configs/mysql-console.yaml --validate-and-exit
"$MYSQL_TARGET_DIR/debug/df_engine" --config configs/mysql-console.yaml
```

On PowerShell set environment variables using `$env:VARIABLE`, and invoke
`& (Join-Path $env:MYSQL_TARGET_DIR 'debug\df_engine.exe') --config configs\mysql-console.yaml`
(append `--validate-and-exit` for pure validation). Validation alone does not
connect or prove server compatibility. Console delivery ACKs advance the source's
checkpoint; retain its directory across restarts. Stop gracefully so the
receiver can finish joined cleanup.

All modes use explicit `query.max_rows_per_poll` and `query.max_batch_bytes`.
For a snapshot, replace the example's statement and watermark as follows,
keeping its connection, budgets and checkpoint policy:

```yaml
query:
  statement: SELECT label, value FROM snapshot_rows
  max_rows_per_poll: 1000
  max_batch_bytes: 4 MiB
watermark:
  mode: snapshot
```

Snapshots poll the entire result again on subsequent intervals; duplicates,
NULLs and unordered results are valid. A snapshot must fit completely in both
row and byte limits; overflow fails instead of emitting a partial snapshot.
For a timestamp-only scalar key, use a unique, non-null `DATETIME` (UTC)
or `TIMESTAMP` that increases in commit-visible order. If timestamps can
repeat, use composite mode instead to avoid skipping rows at page boundaries.

```yaml
query:
  statement: >
    SELECT updated_at, payload FROM events
    WHERE updated_at > :last_timestamp ORDER BY updated_at ASC
  max_rows_per_poll: 1000
  max_batch_bytes: 4 MiB
watermark:
  mode: scalar
  column: updated_at
  bind: last_timestamp
  initial: {type: timestamp, value: "2026-01-01T00:00:00Z"}
```

The timestamp must fit the column precision exactly (up to six fractional
digits). It supplies event time unless `query.event_time_column` overrides it.
The integer requirements below apply only to `int64` scalar keys.

For a scalar key:

```yaml
query:
  statement: >
    SELECT event_id, payload FROM events
    WHERE event_id > :last_id ORDER BY event_id ASC
  max_rows_per_poll: 1000
  max_batch_bytes: 4 MiB
watermark:
  mode: scalar
  column: event_id
  bind: last_id
  initial: {type: int64, value: 0}
```

Scalar keys must be non-null signed native integers and strictly increasing.
Composite mode uses a non-null DATETIME/TIMESTAMP and signed integer
tie-breaker, with the exact `timestamp`/`tie_breaker` schema in the complete
example. The timestamp may repeat; the **pair** must be stable and unique.
Operators write the strict continuation predicates and final ascending
`ORDER BY`; the receiver does not invent them. Named cursor binds become
native prepared positional parameters in lexical order, including repetitions.
Incremental SQL adds the single N+1 probe limit; do not add a final LIMIT/OFFSET
or interpolate cursor values yourself. Snapshot SQL has no generated LIMIT or
limit bind and retains authored LIMIT/OFFSET. The executor must observe EOF
within its row, byte and operation budgets; overflow retires the session
immediately instead of draining an unbounded snapshot or emitting a prefix.

MySQL uses the same `SourceQuery` contract as Oracle, PostgreSQL and SQL Server.
Incremental queries require a final SELECT, explicitly projected cursor columns,
a strict cursor guard in WHERE, and ascending ORDER BY exactly matching the
cursor keys. Top-level incremental set operations, HAVING-only guards, wildcard
projections and extra ordering columns are rejected. Fixed set queries can be
used inside a derived source, with the cursor guard outside:

```sql
SELECT id FROM (
  SELECT id FROM events UNION ALL SELECT id FROM archive
) source WHERE id > :last_id ORDER BY id
```

Configured cursor binds may appear in projections and other expressions.
The compiler checks the required guard, not arbitrary paging completeness.
Stable filtering, source uniqueness, immutability and commit visibility are
operator responsibilities.

One source owns one shared checkpoint binding derived from pipeline group,
pipeline, receiver name, source ID and the plan's configuration fingerprint.
Only a routed downstream **ACK** advances durable progress, and only through
the last emitted row, never the probe or an encoded-away suffix. Retryable
NACKs rewind to durable progress and back off. Permanent NACKs default to
`on_permanent_nack: pause`: only that source pauses and retains ownership until
repair/restart; explicit `retry` uses capped backoff without advancing progress.
Deterministic query, metadata, value, authorization and limit failures also
pause the source. Transient availability recovery disposes the old owner,
reacquires credentials, reconnects and revalidates before resuming committed
progress. Unconfirmed cleanup is not permission to retry or release the lease.

Known offline/idle server responses and transport failures report availability.
A stale packet sequence reports availability only during the idempotent
pre-query session probe, before the query callback runs; sequence failures
during queries remain protocol errors. Connection-establishment deadlines also
report availability, but query/metadata deadlines remain deadline errors and
explicit cancellation stays cancellation. Availability recovery requires
successful shutdown and joined disposal before replacement.

Restart uses the compatible durable checkpoint; corrupt, unsupported or
incompatible state fails closed, not a silent reset. A crash after delivery
but before durable ACK storage can replay rows. At-least-once delivery is
**conditional** on stable, commit-visible ordered cursors, unique keys where
required, and retention of replayable rows. Late-visible rows with older keys
are not recovered. This is neither CDC nor an exactly-once guarantee.
Process-pressure admission comes from the existing process memory state and
shared controller, not a new scheduler, reservation system or allocator.

## Supported driver build

The following describes the required transport for production qualification;
the current Cargo manifest still resolves registry `mysql_async 0.37.1` and
does not enable these metadata bounds. Keep this receiver in draft/qualification
until the separate metadata-limits layer is applied and verified.

`mysql_async` is pinned to accepted upstream merge commit
[`0c88ee27cd1e1eef77e2db4c66edc254a64f545b`][driver-commit], which includes
the allocation controls accepted in [blackbeam/mysql_async#415][driver-pr].
The Git package declares version `0.37.0`; its source identity is the full Git
revision, not the registry artifact. Registry `0.37.1` has no
`max_metadata_count` or `max_metadata_bytes` builders and applies its packet
ceiling after authentication. It is not a safe transport substitute.
Use ordinary Cargo commands with `--locked`; do not apply a local source patch,
rewrite the lockfile around builds, or remove the required admission bounds.

The direct `mysql_common =0.38.2` dependency matches the driver's codec error
types. Keep both consumers on the same resolved package, retain provider-neutral
features, and requalify bounds, TLS and lifecycle behavior before changing
the pin. Native Windows evidence does not qualify Linux/Docker, OS-specific
DNS/trust teardown or RSS.

The Git pin is a transport-layer dependency. Configuration/errors, fixture
tooling, and pure query/value preparation can be reviewed and tested first
against registry `mysql_async 0.37.1` and its matching `mysql_common 0.37.x`.
Those earlier module cuts must not declare the session, worker, executor,
adapter, result builder, or runtime factory. Introduce the dependency pin
with the session/worker transport layer, not with the earlier scaffolding.

The shared query compiler handles MySQL lexical rules and produces native
parameter order. The receiver supplies typed bindings and validates normalized
native prepared metadata against the shared result-column contract before
execution. Capacity-aware normalized-row admission follows native cursor
validation. An incremental deferred successor marks the page incomplete even
after bounded draining to EOF; snapshots require actual exhaustion without any
omitted row.

## Preparation contract

Deserialize `MySqlReceiverConfig` with Serde. Read-only accessors expose
`source_id()`, `connection()`, the unchanged `statement()`, and shared
`polling()`, `watermark()`, and `checkpoint()` settings. Configuration and
connection `Debug` output and configuration errors are redacted. Explicit
getters expose operator data and must not be logged as diagnostics.

Required top-level fields are `source_id`, `connection`, `query`, `watermark`,
and `checkpoint`. Unknown fields, invalid types, unsupported modes, and
explicit nulls fail rather than silently selecting defaults. String fields
require actual strings in JSON and YAML; quote scalar-looking names such as
`'false'` or `'123'` when those literal strings are intended.

- `source_id`: 1..256 ASCII letters, digits, underscores, hyphens, or dots.
- `connection`: explicit DNS/IP `host` and MySQL `database` name (up to
  64 characters); `port` defaults to 3306 and `connect_timeout` to 10s.
- `connection.tls`: optional `ca_file` and `server_name_override`. Omitting
  either uses platform trust and the connection host, respectively. The
  override changes the verified TLS identity, not the TCP endpoint. CA
  files are not opened during configuration preparation. There are no plaintext,
  certificate-bypass, credential, or DSN options.
- `query`: requires `statement`, `max_rows_per_poll`, and `max_batch_bytes`
  (integer bytes or a byte-unit string). Defaults are `interval: 60s`,
  `timeout: 30s`, and `fetch_size_rows: min(300, max_rows_per_poll)`.
  Explicit fetch sizes are never clamped. Shared `catch_up` defaults to
  32 pages and 10s.
- `watermark`: shared `snapshot`, `timestamp` or signed `int64` `scalar`, or `composite`
  timestamp-plus-signed-int64 shapes. Incremental modes require explicit
  initial values and bind names. Composite timezone must be UTC; the
  initial timestamp is syntax-checked and preserved, not converted.
- `checkpoint`: the shared directory, NACK policy/backoff, and consecutive
  failure limit. No filesystem access occurs.

Shared bounds apply: interval 1ms..24h, 1..10,000 rows per page, positive
fetch size no greater than the page limit, and at most 256 MiB per batch.
Connect and query timeouts are 1ms..5min. Shared checkpoint and catch-up
validation is reused without changing its policies.

Configuration deserialization checks only that SQL is nonempty and within
the shared byte limit. Factory validation also calls
`MySqlQueryPlan::prepare(&config)` to
prepare snapshot, timestamp-scalar, int64-scalar, or timestamp/int64-composite
queries without
I/O. The plan exposes the shared `query()`, native `driver_sql()`, ordered
`parameters()`, `validate_columns()`, `config_fingerprint()`, and `page_limit()`.

Operators own the watermark predicates and final ascending `ORDER BY`.
Shared validation establishes the required guard and projection/ordering
contract; it does not prove that every cursor-dependent expression preserves
paging completeness. Native SQL retains original lexemes and replaces real
configured binds with positional parameters. Incremental SQL ends with a
newline and `LIMIT ?`, outside trailing comments. Parameter roles follow lexical
order, including repeated binds and projection expressions. Snapshots require
no cursor columns or ordering and retain authored limits and offsets.

The `mysql_query_v2` fingerprint intentionally changes checkpoint identity.
Earlier local MySQL checkpoints are not compatible; use a new checkpoint
directory or explicitly retire old state before starting this implementation.

`page_limit()` is `max_rows + 1` in every mode, but is bound only for incremental
SQL. Snapshots are all-or-nothing and fail promptly if a row, byte or deadline
bound is exceeded without EOF.
The incremental adapter must compare and discard the next cursor at both
row- and byte-limited boundaries, rejecting duplicate/non-increasing keys.
Never emit the probe or advance progress through it; fail the page if the
probe cannot finish safely within the operation and resource budgets.

This is not a general SQL sandbox. The live adapter must disable
`NO_BACKSLASH_ESCAPES`, `ANSI_QUOTES`, `PIPES_AS_CONCAT` and
`HIGH_NOT_PRECEDENCE`; executable comments and optimizer hints are rejected.
Native SQL validity, unambiguous live cursor labels/types/nullability, exact
range/precision, verified TLS and product/version checks
remain separate. Source uniqueness, immutability, commit visibility and
restricted function privileges remain operator obligations.

## Value preparation

The `value` module converts prepared binary-protocol rows using their actual
column metadata. The adapter must establish UTC and `utf8mb4` results first.
`normalize_columns`, `normalize_value`, and `normalize_row` validate supported
types and enforce capacity-based normalized storage limits.

DATE becomes `YYYY-MM-DD` text; TIME becomes a signed, possibly multi-day
`[-]HH[H]:MM:SS[.fraction]` interval. DATETIME has no zone suffix; TIMESTAMP
has `Z`. Declared fractional precision (0..6) and trailing zeros are retained.
DATE/DATETIME years must be 1000..9999. TIMESTAMP requires UTC epoch seconds
1..2147483647 (1970-01-01 00:00:01 through 2038-01-19 03:14:07), with exact
declared microsecond precision. TIME is bounded by -838:59:59..838:59:59;
fractions beyond either endpoint are rejected. Zero/invalid dates, leap
seconds and out-of-range values fail without coercion.

Signed TINYINT/SMALLINT/MEDIUMINT/INT/BIGINT map to exact OTLP integers.
Unsigned versions retain their native width: values through `i64::MAX` become
OTLP integers, larger values become decimal strings, never rounded doubles.
TINYINT(1), BOOL and BOOLEAN aliases remain integers, not inferred booleans.
BIT(1..64) is a checked big-endian unsigned integer, not binary text or a
boolean; YEAR is an integer, either 0 or 1901..2155.
Finite FLOAT/DOUBLE map to OTLP doubles. DECIMAL/NUMERIC preserve exact text
and scale, including expression-derived widths. JSON is validated and kept
as original text, including numeric lexemes, not flattened or float-coerced.
UTF-8 CHAR/VARCHAR/TEXT and ENUM/SET labels remain strings;
BINARY/VARBINARY/BLOB use OTLP bytes. Collation 63 determines bytes, not a
text column's informational BINARY_FLAG. NULL remains an empty OTLP AnyValue.
GEOMETRY, VECTOR, internal/replication-only wire types, unknown types/encodings,
invalid metadata, non-finite numbers, overflow and invalid values fail explicitly.

In any watermark mode, set `query.event_time_column: created_at` to use a
selected `DATETIME` or `TIMESTAMP` column or alias as OTLP event time.
Date-only columns are rejected. A null, exact Unix epoch, or out-of-range timestamp
falls back to observation time. The column stays in the body. Changing this
setting alone does not affect paging, checkpoint compatibility, or observation
time. The following defaults apply when the setting is omitted.

Each row becomes a `database.query.row` log with all selected columns in its
key/value body. The composite timestamp also supplies event time; snapshot and
integer scalar modes use observation time. DATETIME has no inherent timezone: sources
used as cursors/event time must represent **UTC**, not local civil time.
The UTC session does not reinterpret stored DATETIME values. Unrepresentable
OTLP event times use observation time without changing the exact body/cursor.

`integer_parameter` validates non-null signed integer keys at their native
width. `timestamp_parameter` validates non-null DATETIME/TIMESTAMP keys and
produces an exact native bind; offsets normalize to UTC and timezone-less input
means UTC. `normalize_timestamp_cursor` returns UTC `Z` text at live precision.
Inexact fractions fail rather than round. Retained cursor copies require a
separate capacity charge; packet bounds and outer page containers are not
included in these conversion budgets.

## Process-wide buffer profile prerequisite

`validate_mysql_process_configuration()` checks and records the application's
process-wide packet-buffer profile without opening a connection, creating a
worker, or selecting a crypto provider. The factory calls it during startup
preparation before source ownership and admission.
Supported paths also call it
from `MySqlSession::new`, `acquire_mysql_credential`, and
`prepare_mysql_connection_options`; connect uses both preparation functions.
Configuration deserialization remains side-effect-free.

Establish the process environment **before ANY `mysql_async` use**, including
direct-driver callers, and **never mutate it at runtime**. Only these exact
non-secret variables are read:

- `MYSQL_ASYNC_BUFFER_POOL_CAP`: missing means `128`; accepted counts `1..128`.
- `MYSQL_ASYNC_BUFFER_SIZE_CAP`: missing means `4194304`; accepted byte counts
  `0..4194304`.
- `MYSQL_ASYNC_BUFFER_INIT_CAP`: missing means `0`; accepted byte counts
  `0..SIZE_CAP`.

Explicit values must be nonempty ASCII decimal digits, with no signs,
whitespace, separators, or units. Malformed, non-Unicode, overflowing, and
out-of-range values return redacted, non-retryable `ProcessConfiguration`,
not the driver's silent fallback. Pool count `0` is forbidden: the driver's
queue constructor panics; it is not a disable switch. Initial capacity is
bounded because the driver allocates it before packet validation.

A process-wide application `OnceLock` records only the first **valid numeric
tuple**. Repeated equal profiles pass; later differing reads fail without
replacing it. This does not inspect, bypass, clear, or resize the driver's
private `OnceLock`. The guard cannot prove that an unsupported earlier
direct-driver caller did not initialize a different pool. Environment reads
are not an atomic snapshot against mutation; immutability is a precondition,
not something this guard enforces. Raw worker/test seams are not a universally
validated-driver API.

The defaults permit a **512 MiB process-wide idle payload-capacity target**,
not a per-receiver bound, observed occupancy, allocation, or reservation.
Larger profiles invalidate that bound and are rejected. The optional
low-retention profile is `1/0/0` for pool/size/init, never `0/0/0`. On return,
the driver clears buffer length and calls `shrink_to(SIZE_CAP)`; `1/0/0`
deallocates returned payload `Vec` storage under the pinned standard library.
Active payloads, framing, TLS, runtime, and allocator memory remain separate.
Neither profile is an isolated heap/RSS cap or a claim that shutdown empties
all process memory. Existing shared receiver admission reacts to process-memory
pressure; it is not a byte reservation or a new global memory manager.

## Runtime and cleanup

The shared database receiver owns scheduling, ACK/NACK handling, checkpoints
and process-pressure admission. MySQL uses one query and connection per source,
without a connection pool or separate retry scheduler. The local BasicAuth
provider and its futures remain on the pipeline; only a fresh credential
snapshot crosses to the worker. Credentials must remain usable for the
operation budget plus the shared 30-second margin; username/password copies
are capped at 128 bytes/64 KiB.

Connection setup verifies the reported Oracle Community/GPL or
Enterprise/Commercial 8.4 identity, then rolls back inherited transactions
**before** enabling autocommit and read-only defaults. It establishes and
reads back UTC, utf8mb4, the query timeout and the SQL modes required by bind
compilation. Each poll finishes its transaction rather than retaining an old
snapshot. CA files and accepted root DER total at most 4 MiB each; native trust
enumeration occurs before that check. Static WebPKI roots are disabled, and
empty usable trust fails.

Prepared execution checks parameter counts and semantic metadata on every
result, including empty results and cached statement reuse. Output labels,
types, charset, widths, signedness, nullability and relevant precision must
match. Informational flags, unused string decimals and physical-origin hints
may differ. Additional result sets and deferred drain errors fail the page.
Only bounded normalized data leaves the worker; native objects and futures
remain inside it.

Like SQL Server, MySQL uses `fetch_size_rows` as a cooperative streamed-decode
chunk size, not a native network fetch size. The worker yields after each
configured number of decoded rows, including the successor probe and discarded
suffix rows after a byte-limited page, then rechecks the original cancellation
and deadline before reading another row. This does not change packet sizes,
issue extra SELECTs, reset operation budgets or weaken row/byte limits.

Each source has a dedicated current-thread runtime, a join-supervisor thread,
at most one additional blocking thread, and a capacity-one queue. The blocking
thread cannot idle-expire before shutdown: an active-thread cap alone does not
bound threads still running native destructors. Requalify these assumptions
when upgrading Tokio, the toolchain or wait backend.

One absolute deadline covers credentials, queued work and native operations.
Initial metadata preparation also receives the query-phase ceiling after
connect, without resetting the original deadline. Native SELECT timeouts do
not bound preparation. Cancellation handles are operation-scoped.

Errors, cancellation and abandoned waits retire the worker. Cleanup has an
independent five-second adapter budget; a failed, timed-out or dropped wait
retains ownership. Only confirmed connection/runtime disposal and native-thread
join permit replacement or source-lease release. Native DNS/filesystem work
can delay disposal indefinitely; detaching a replacement is not a fallback.
Dropping an unconfirmed owner quarantines it until process restart.

Successful local shutdown does **not** prove remote-query completion.
`max_execution_time` applies to supported read-only SELECT execution, not as
a KILL acknowledgement. No KILL/control connection or additional grants are
used. Errors are redacted; SQL, endpoints, credentials and rows must never
appear in diagnostics.

## Allocation and activation gates

The allocation contract below requires the pinned bounded driver, not the
unsupported registry release. Requalify it before replacing the pin.
The bounded driver enforces **4 MiB per uncompressed packet**, including
greeting/authentication, and **256 definitions / 1 MiB payload per metadata
block**, checked before allocation. Parameter, prepared-column and result-column
blocks are capped independently, not cumulatively. Typed builder setters make
the required controls a compile-time dependency rather than a runtime probe.

These are separate capacity budgets, **not an aggregate heap/RSS guarantee**:

- Framed I/O can read ahead. Under the previously qualified growth model, RX
  backing can reach 16 MiB and sequential flushed TX 8 MiB + 8 bytes.
  Those capacities already include their contained payload bytes.
- Metadata budgets exclude framing, container/Arc overhead, spare capacity,
  TLS and cached generations. With bounded holders, preparation, metadata
  refresh and cache replacement can retain 3/4/5 block-equivalents respectively.
- ERR/progress packets remain subject to the normal packet cap, outside
  metadata accounting. Invalid UTF-8 error text can expand to 12 MiB plus
  String capacity before redaction.
- Normalized page accounting includes retained vector/string capacities and
  separately owned cursor data. Native/normalized overlap and temporary
  conversion storage are separate; the shared encoder independently checks
  exact serialized `max_batch_bytes`.

Statement caching is limited to one entry. Compression, automatic socket
preference, init/setup hooks and LOCAL INFILE handlers are disabled/absent.
The driver still advertises LOCAL FILES and multi-statements; unsolicited
infile requests fail without reading a file, and the query compiler enforces
one statement. The process-wide pool budget is described above.

Production activation still requires receive/read-ahead, cached-generation,
native-trust and shared-pool qualification. TLS, runtime and allocator
overhead remain separate; Windows-native evidence does not establish
Linux/Docker or OS-specific DNS/trust teardown guarantees.

## Development and qualification

From `rust/otap-dataflow`, run the ordinary receiver suite:

```sh
cargo test --locked -p otel-arrow-dfe-contrib-nodes --no-default-features --features mysql,otel-arrow-dfe-otap/crypto-ring receivers::mysql_receiver
```

This runtime layer includes registration, factory ownership/redaction,
result, executor, adapter, session and worker tests. Native session, executor
and adapter tests remain explicitly ignored unless selected with an owned
real-server fixture lifetime. Controller live conformance and its receiver
consumer runner are deferred to the next layer; this layer does not claim
their end-to-end acceptance.

Use `--target-dir <private-target>` for artifact isolation. On Windows,
`otel-arrow-dfe-otap/crypto-symcrypt` can replace Ring when its native
prerequisites are installed. Keep the committed lockfile and pinned upstream
source unchanged. The standalone [TLS fixture](fixtures/tls/README.md)
and `ci/run.py` provide preflight only, not receiver qualification.

For manual live selection, build the test executable first, then set
`MYSQL_FIXTURE_METADATA` only inside the owned fixture lifetime. Consumers
must finish before cleanup. Keep normal parallelism and unique checkpoint
directories; do not retry failures or use sleeps as proof of state transitions.
The loopback protocol fixture is not a substitute for real MySQL 8.4
`caching_sha2_password` qualification. Factory ownership and redaction checks
now run in the ordinary test suite, without driver-specific ignored tests.

Run offline fixture/orchestration tests with Python's standard library:

```sh
python3 -m unittest discover -s rust/otap-dataflow/crates/contrib-nodes/src/receivers/mysql_receiver/ci -p 'test_*.py'
```

[issue]: https://github.com/open-telemetry/otel-arrow/issues/4452
[driver-pr]: https://github.com/blackbeam/mysql_async/pull/415
[driver-commit]: https://github.com/blackbeam/mysql_async/commit/0c88ee27cd1e1eef77e2db4c66edc254a64f545b
