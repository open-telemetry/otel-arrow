# PostgreSQL Receiver

This receiver is currently pre-1.0. Its public API may evolve between minor
releases.

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `urn:otel:receiver:postgresql`
- Crate: `otel-arrow-dfe-contrib-nodes`
- Feature gate: `postgresql` (opt-in; not enabled by `contrib-receivers`)
- Stability: Experimental
- Output: OTLP logs, one log record per selected database row
- Execution: One query per receiver, in a single-core pipeline

## Quick walkthrough

The [console example](../../../../../configs/postgresql-console.yaml) works with
the included Docker Compose fixture on Windows and Linux. It creates a
TLS-enabled PostgreSQL 15.19 database, private CA, reader, table, and sample
rows. PostgreSQL binds only to `127.0.0.1`. Run from `rust/otap-dataflow`.

```sh
docker compose --file crates/contrib-nodes/src/receivers/postgresql_receiver/fixtures/tls/compose.yaml up --build --detach --wait
```

The fixture writes the username, password, and CA to its `out` directory.

Run the receiver:

```sh
cargo run --no-default-features --features postgresql,crypto-ring --bin df_engine -- --config configs/postgresql-console.yaml
```

No OTLP endpoint is needed. The console emits three OTLP logs shaped like:

```text
RESOURCE v1.Resource [db.system.name=postgresql, receiver.database.source_id=orders-audit]
INFO database.query.row: {event_ts=2026-10-05T00:00:01.000000Z, event_id=1, actor=alice}
INFO database.query.row: {event_ts=2026-10-05T00:00:01.000000Z, event_id=2, actor=bob}
INFO database.query.row: {event_ts=2026-10-05T00:00:02.123456Z, event_id=3, actor=carol}
```

Console output is not durable downstream storage. In another terminal, verify
the live connection is encrypted:

```sh
docker compose --file crates/contrib-nodes/src/receivers/postgresql_receiver/fixtures/tls/compose.yaml exec postgres psql -U postgres -d receiver_fixture -c "SELECT usename, ssl, version, cipher FROM pg_stat_ssl JOIN pg_stat_activity USING (pid) WHERE usename = 'otel_reader';"
```

The result must show `ssl` as `t`. Stop the receiver with Ctrl+C, then clean up:

```sh
docker compose --file crates/contrib-nodes/src/receivers/postgresql_receiver/fixtures/tls/compose.yaml down --volumes --remove-orphans
rm -rf crates/contrib-nodes/src/receivers/postgresql_receiver/fixtures/tls/out .otap-state/postgresql
```

In PowerShell, replace the final `rm -rf` with:

```powershell
Remove-Item -Recurse -Force crates\contrib-nodes\src\receivers\postgresql_receiver\fixtures\tls\out -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force .otap-state\postgresql -ErrorAction SilentlyContinue
```

## Configuration

For startup-only Azure Key Vault credentials, see the
[AKV Basic Auth provider](../../../../contrib-extensions/src/azure_key_vault_user_pass_auth/README.md)
and [complete AKV pipeline](../../../../../configs/postgresql-akv-console.yaml).
Bind it through `basic_auth_provider`; receiver TLS and checkpoint behavior are unchanged.

| Field | Required? | Default / contract |
| --- | --- | --- |
| `source_id` | Yes | Stable output label and checkpoint namespace, 1-128 UTF-8 bytes without control characters. |
| `source_context` | No | Effective principal, ordered search path, and visibility revision; see [source identity](#authentication-and-source-identity). |
| `connection.host` | Yes | One DNS name or IP address; no URI or host list. |
| `connection.port` | No | `5432`; must be nonzero. |
| `connection.database` | Yes | Database name, 1-63 UTF-8 bytes. |
| `connection.tls.enabled` | No | `true`; set `false` only to request plaintext explicitly. |
| `connection.tls.ca_file` | No | PEM CA bundle; augments platform trust by default. Valid only when TLS is enabled. |
| `connection.tls.include_system_ca_certs_pool` | No | `true`; set `false` to trust only `ca_file`. Requires TLS and a nonempty `ca_file`. |
| `query.statement` | Yes | One read-only `SELECT`, at most 16 KiB. |
| `query.event_time_column` | No | Selected `timestamp` or `timestamptz` column or alias for event time in any watermark mode. Timestamps without a timezone are interpreted as UTC. |
| `query.interval` | No | `1m`; `1m`-`24h` in whole seconds (`1.5m` is valid). |
| `query.timeout` | No | `30s`; `1s`-`5m` in whole seconds. One deadline per validation, reconnect, or page fetch. |
| `query.max_rows_per_poll` | Yes | `1`-`10000`, no default. Composite/scalar: per-page ceiling, not a whole-cycle cap. Snapshot: complete-result ceiling; overflow rejects the entire observation. |
| `query.max_batch_bytes` | Yes | Separate normalized-page and encoded-OTLP ceilings, `1` byte-`256 MiB`; integer bytes or strings such as `10 MiB`. A snapshot must fit both limits completely. |
| `query.fetch_size_rows` | No | `300`; `1`-`10000`, no greater than the page ceiling. The largest of the last 32 rows may reduce a fetch; sustained smaller rows let it grow again. |
| `query.catch_up.max_pages` | No | `32`; `1`-`1024`, including empty probes. Composite/scalar only; snapshot never immediately repeats a successful observation for catch-up. |
| `query.catch_up.max_duration` | No | `10s`; `1ms`-`5min`. Composite/scalar cycle budget; gates the next page, not an active page. |
| `watermark` | Yes | Select `composite`, `scalar`, or `snapshot` using the mode-specific fields below. |
| `checkpoint.directory` | Yes | Persistent writable state directory. |

Checkpoint defaults: `on_nack: rewind`, `on_permanent_nack: pause`, `nack_backoff: 1s`, `max_consecutive_failures: 5`.

Explicit `null` values are rejected for PostgreSQL receiver fields. Omit optional
fields to use defaults.

Each operation's timeout starts after any wait for earlier server work to end.
It includes credential lookup, any needed connection setup, and all database
work for the operation. It does not bound a whole polling cycle or downstream
acknowledgement. The receiver also sets PostgreSQL's `statement_timeout` and
`idle_in_transaction_session_timeout` to this value for each session.
If credential lookup exhausts the deadline, the receiver reports a terminal
credential error rather than retrying it as a database timeout.
If rollback is confirmed during cleanup, a database rejection such as a
missing table remains non-retryable, and a snapshot row or byte limit still
pauses the source. Neither is retried as a timeout.

### Watermark modes

All modes use `fetch_size_rows`, not `fetch_size`. Fetch size is a target;
byte-aware fetch sizing can reduce it.

| Mode | Required watermark fields | Collection behavior | OTLP event timestamp |
| --- | --- | --- | --- |
| `composite` | `timestamp` and `tie_breaker` | Incremental pages ordered by timestamp and integer tie-breaker; resume from acknowledged progress. | `query.event_time_column` or the timestamp cursor. |
| `scalar` | `column`, `bind`, and typed `initial` | Incremental pages ordered by one unique, non-null key; resume from acknowledged progress. | `query.event_time_column`, or the timestamp cursor if present; otherwise observation time. |
| `snapshot` | No fields beyond `mode` | Complete result each interval, including unchanged rows; no resumable row position. | `query.event_time_column` or observation time. Selected timestamp columns remain body fields. |

The following are alternative `query` and `watermark` fragments under the
receiver's `config`, not complete pipeline configurations. Keep the existing
`source_id`, `connection`, `checkpoint`, and `basic_auth_provider` wiring.
Use a new source/checkpoint identity when changing modes; do not reuse an
incompatible checkpoint.

#### Composite: timestamp and tie-breaker

The existing configuration remains valid:

```yaml
query:
  statement: >
    SELECT a.audit_id, a.last_updated, a.user_name, a.action
    FROM public.audit_logs AS a
    WHERE (
      a.last_updated > :last_timestamp
      OR (a.last_updated = :last_timestamp AND a.audit_id > :last_tie_breaker)
    )
    ORDER BY a.last_updated ASC, a.audit_id ASC
  interval: 5m
  fetch_size_rows: 1000
  max_rows_per_poll: 10000
  max_batch_bytes: 10 MiB
watermark:
  mode: composite
  timestamp:
    column: last_updated
    bind: last_timestamp
    initial: "2026-01-01T00:00:00.000000Z"
    timezone: UTC
  tie_breaker:
    column: audit_id
    bind: last_tie_breaker
    initial: 0
```

#### Scalar: one typed key

Use a single non-null, unique column with strictly increasing values. Scalar
configuration follows the shared Oracle and SQL Server watermark shape:

```yaml
query:
  statement: >
    SELECT a.audit_id, a.last_updated, a.user_name, a.action
    FROM public.audit_logs AS a
    WHERE a.audit_id > :last_value
    ORDER BY a.audit_id ASC
  interval: 5m
  fetch_size_rows: 1000
  max_rows_per_poll: 10000
  max_batch_bytes: 10 MiB
watermark:
  mode: scalar
  column: audit_id
  bind: last_value
  initial:
    type: int64
    value: 0
```

Supported scalar types are `int64` for PostgreSQL `int2`/`int4`/`int8`
and `timestamp` for `timestamp`/`timestamptz`. Integer values must fit the native
column type. Timestamp initial values use the existing UTC normalization and
precision rules; for example, `initial.type: timestamp` with
`initial.value: "2026-01-01T00:00:00.000000Z"`. The source must return that
timestamp key in its predicate and ascending order. String and unsigned scalar
keys are not supported.

Scalar uniqueness must hold over the final result, but a catalog/index proof
is no longer required. Runtime ordering checks include a successor cursor at
row and byte boundaries. A timestamp shared by multiple rows requires composite
mode instead when the timestamp is the cursor. In the integer
example, set `query.event_time_column: last_updated` to use the selected
`timestamp` or `timestamptz` column as event time without changing the cursor.
Use the result alias if the column is aliased. An explicit column also overrides
the cursor timestamp in composite and timestamp scalar modes without changing
paging or checkpoints.

Null values, the exact Unix epoch (OTLP reserves zero), and successfully
decoded timestamps outside OTLP's unsigned nanosecond range fall back to
observation time; for example, `1900-01-01` falls back. PostgreSQL `infinity`,
`-infinity`, and values outside the receiver's decoded year range (1 through
9999 inclusive) instead fail page decoding.

#### Snapshot: complete result

No cursor predicate, parameter, initial value, or unique key is required.
Ordering is optional; this example retains it for predictable presentation:

```yaml
query:
  statement: >
    SELECT a.audit_id, a.last_updated, a.user_name, a.action
    FROM public.audit_logs AS a
    ORDER BY a.audit_id ASC
  interval: 5m
  fetch_size_rows: 1000
  max_rows_per_poll: 10000
  max_batch_bytes: 10 MiB
watermark:
  mode: snapshot
```

Optionally set `query.event_time_column: last_updated` to use the projected
timestamp as event time. Omitted, null, or out-of-range values use observation
time. This does not change which rows are returned.

Omitting `interval` uses the existing `1m` default; snapshot does not mean
one-shot execution. Duplicate rows and nullable values are allowed. Each result
must fit the row, normalized-memory, and encoded-OTLP limits; exceeding a limit
must not emit a partial snapshot. Deterministic complete-result row/byte overflow
pauses the source until repaired and restarted.

Checkpoint storage remains required for ownership and acknowledged revisions,
but snapshot checkpoints do not retain a row offset. Retryable NACKs replay the
retained immutable encoded snapshot and candidate, not the current source.
This buffer is not durable: restart and opt-in permanent-rejection retry query
the current source again and may not reproduce changed or deleted rows. Empty
results emit no logs. Transactions must finish before waiting for downstream ACK.

### Transport security

TLS is required by default and the connection does not fall back to plaintext. The configured
host is used for certificate verification and SNI. Platform CA certificates
are trusted; `connection.tls.ca_file` can add one or more PEM-encoded private
CA certificates. The CA file is read during each connection attempt, so a
replacement applies on reconnect without changing the source fingerprint.
The bundle must be nonempty, valid PEM and no larger than 4 MiB. Platform
roots are cached for the process lifetime. Trust changes do not replace a
healthy session.

To trust only a private CA bundle, without loading or trusting platform roots:

```yaml
connection:
  host: database.example
  database: telemetry
  tls:
    ca_file: /run/secrets/postgresql/ca.pem
    include_system_ca_certs_pool: false
```

CA-only mode still verifies the certificate chain and configured hostname.
A missing `ca_file` or disabled TLS is rejected during configuration validation;
an unreadable, malformed, or empty bundle fails connection setup without falling
back to system roots. Omitting `include_system_ca_certs_pool` preserves platform trust
plus any configured CA bundle.

Build with one of the workspace `crypto-*` features (for example
`postgresql,crypto-ring`). Connection setup, including trust loading, DNS,
TCP, TLS, and login, is capped at 10 seconds within the operation budget.
Cancellation requests use the same TLS policy and server identity as the
active session.

For an isolated development database that does not support TLS, opt out
explicitly:

```yaml
connection:
  host: localhost
  port: 5432
  database: receiver_fixture
  tls:
    enabled: false
```

Neither `ca_file` nor `include_system_ca_certs_pool: false` can be combined with
`enabled: false`. The receiver does not
support skipping certificate or hostname verification.

### Authentication and source identity

Optional top-level `source_context: {principal: audit_reader, schema: public,
revision: "1"}` declares the effective login, ordered search path, and visibility
policy version. Context changes reject existing saved progress; password-only
rotation does not. This does not configure the session or coordinate readers.
See [logical database-source identity and migration](../../../../scraper/README.md#logical-database-source-identity)
before enabling it for an existing checkpoint. The output `source_id` is a label,
not the path-independent database identity or an exclusive-reader guard.

Bind `basic_auth_provider` to the [flat-file provider](../../../../contrib-extensions/src/flat_file_user_pass_auth/README.md), included by the root `postgresql` feature. The capability supplies credentials for PostgreSQL's native protocol, not HTTP Basic headers.

The PostgreSQL receiver config accepts no direct `username`, `password`,
`password_secret`, `username_file`, or `password_secret_file` fields. Its
credential reference is the required `capabilities.basic_auth_provider`
binding. Configure the referenced provider with both `username_file` and
`password_secret_file`; do not put either credential value in YAML.

```yaml
extensions:
  pg-credentials:
    type: urn:otel:extension:flat_file_user_pass_auth
    config:
      username_file: /run/secrets/postgresql/username
      password_secret_file: /run/secrets/postgresql/password
      password_secret_file_refresh: 1m
nodes:
  pg:
    type: urn:otel:receiver:postgresql
    capabilities:
      basic_auth_provider: pg-credentials
    config:
      # PostgreSQL receiver fields begin here; no credential fields are accepted.
```

| Credential field | Required for PostgreSQL? | Contract |
| --- | --- | --- |
| `username_file` | Yes | Readable UTF-8 file containing a valid PostgreSQL username. |
| `password_secret_file` | Yes | Readable UTF-8 file containing the password. |
| `password_secret_file_refresh` | No | Defaults to `1h`; accepted range `10s`-`365d`. Both files are reread on this interval. |

Files refresh at `password_secret_file_refresh`; a reconnect before refresh may use the old password and fail. Healthy sessions are not replaced. Username changes during a receiver's lifetime are rejected: stop, review source identity/grants, and restart. After restart the principal must still read the same source.

### SQL and cursor contract

Use the [shared native source-query contract](../../../../scraper/README.md#sql-validation):
one read-only query retaining explicit cursor predicates and ordering. There
is no strict/relaxed switch. Schema-qualify application objects because the
connection uses `search_path=pg_catalog`. Native row-security policies are honored.

The receiver discovers the final output schema through PostgreSQL, not through
table/projection lineage or unique-index catalog checks. Cursor columns are
explicitly selected references, optionally aliased, with supported native types.
If untyped preparation infers a different cursor-parameter type from an
expression such as `COALESCE(:last_id, 0)`, discovery retries with the cursor
column's native type. The typed preparation also determines expression output
types before the schema is cached; later schema changes still fail.
Returned cursor values must be non-null, stable, and unique per output row.
The receiver preserves authored null filters and `NULLS FIRST`/`NULLS LAST`
ordering without adding either. Nullable metadata is accepted, but actual
returned null cursors fail; keys excluded by the authored SQL cannot be
diagnosed. Runtime checks reject duplicate/non-increasing keys before returning
a page, including its successor at a row or normalized-byte cut.

For composite/scalar modes, the at-least-once guarantee also requires cursor-ordered commit visibility: no row may become visible later at or before a committed cursor. The initial cursor excludes rows at or before that position. Snapshot instead repeats complete observations of current data.

For example, a composite source can join a view and use native datetime filters:

```sql
SELECT e.ts, e.id, COALESCE(c.name, 'unknown') AS customer
FROM public.event_view e
LEFT JOIN public.customers c ON c.id = e.customer_id
WHERE (
    e.ts > :last_timestamp
    OR (e.ts = :last_timestamp AND e.id > :last_id)
)
  AND e.created_at >= TIMESTAMPTZ '2026-11-01 00:00:00+00'
  AND (e.status IN ('ready', 'retry') OR e.priority >= 5)
ORDER BY e.ts ASC, e.id ASC
```

Configure `ts`/`id` and `last_timestamp`/`last_id` as the watermark columns/binds.
The receiver rewrites only real named parameters to typed native `$1`/`$2`
slots. Native positional binds are also accepted, but must not be mixed with
named binds. The alternative `(e.ts, e.id) > (:last_timestamp, :last_id)` keyset
remains supported. Keep the final ascending order. The receiver adds a bounded
`LIMIT` and checks a successor cursor; it does not invent the checkpoint
predicate. Top-level conflicting order or limits are rejected.
Nested `LIMIT`, `OFFSET`, or `FETCH` is also rejected when its query depends on a
cursor parameter, including through derived inputs, CTE chains, or correlated
outer sources. Cursor-independent sources retain their limits. With the pinned
parser, use `SELECT ... FROM ...` instead of unqualified `TABLE ...` shorthand
in incremental queries; see the [shared pagination rules](../../../../scraper/README.md#sql-validation).

Array slices retain native PostgreSQL syntax, including omitted and expression
bounds such as `tags[1:2]`, `tags[:upper_bound]`, and `tags[lower_bound:]`.
A slice delimiter is not a bind, even if its following identifier matches a
configured bind name. Use parentheses for a named bind as an index or bound:
`tags[(:last_id)]` or `tags[1:(:last_id)]`. Real parameters in array expressions,
including `ARRAY[:last_id]`, still require declared binds; snapshots remain
parameter-free. JSON-constructor separators such as `JSON_OBJECT('id': 1)` are
also preserved; only genuine parameters in their keys or values are bound.

**Known parser limitation:** `sqlparser` 0.63 misinterprets
`tags[bounds[1]:bounds[2]]` as a typed literal with a `:bounds` parameter, so
parameter validation rejects this form. Parenthesize the nested lower bound:
`tags[(bounds[1]):bounds[2]]`. The receiver does not rewrite the unsupported
form or relax bind validation to bypass the parser. Bounds named like SQL
types, such as `date`, can also be ambiguous; parenthesize them as in
`tags[(date):last_id]`. Ambiguous forms are rejected even when the apparent
parameter matches a configured bind.

Existing supported queries and [checkpoint identities](../../../../scraper/README.md#checkpoint-compatibility)
remain compatible. No new fields, SQL rewrites, or checkpoint resets are needed.

Timestamp cursors require `timestamp`/`timestamptz`; composite additionally
requires `timezone: UTC` in its timestamp block.
Initial values accept UTC RFC 3339, offset-qualified RFC 3339, or
timezone-less `YYYY-MM-DD HH:MM:SS[.fraction]` interpreted as UTC. They
normalize to `YYYY-MM-DDTHH:MM:SS.ffffffZ`. Input may contain up to nine
fractional digits but must be exactly representable at PostgreSQL's
microsecond precision; rounding, leap seconds, and years outside `0001`-`9999`
are rejected. Tie-breakers use range-checked `int2`, `int4`, or `int8`.

### Supported SQL forms

| Area | Accepted contract |
| --- | --- |
| Source relations | Native tables, views, CTEs, subqueries, and other permitted relational sources. |
| Projection | Non-cursor expressions, aliases, and wildcards; explicitly selected cursor references; 1-128 uniquely named output columns of supported types. |
| Filters | Mandatory configured keyset AND native business expressions (`OR`, `IN`, `BETWEEN`, `EXISTS`, functions, casts, temporal expressions). No business-expression allowlist. |
| Joins and sets | Native joins, grouping, windows, `DISTINCT`, and CTE/subquery set sources; no join-count cap or index proof. Incremental final SELECT needs a mandatory guard and unique cursor per row. |
| Ordering and limits | Explicit matching final ascending cursor order; receiver supplies incremental row bounds. Snapshot SQL retains native ordering/limits and is fetched through bounded portals. |
| Rejected | Mutations (including writable CTEs), extra statements, row locks, undeclared or mixed-style parameters, bypassable/incomplete keysets, unsupported output, and uncomposable native clauses. |

Relative time expressions and changing joins/aggregates are not syntactically
banned, but may violate stable eligibility or replay requirements. Prefer
snapshots unless the source can supply a stable incremental stream. Reconnects
and pages re-describe the source and reject changed result schemas.

## Value mapping

| Native type | OTLP body value |
| --- | --- |
| `bool`; `int2`, `int4`, `int8` | Boolean; signed 64-bit integer. |
| `numeric` | Exact decimal string preserving scale. |
| `float4`, `float8` | Finite double; NaN/infinity rejected. |
| `text`, `varchar`, `bpchar`; `bytea` | Valid UTF-8 string preserving padding; bytes. |
| `timestamp`, `timestamptz` | `YYYY-MM-DDTHH:MM:SS.ffffffZ`; timestamp without timezone interpreted as UTC. |
| `date`; `uuid` | `YYYY-MM-DD`; hyphenated UUID string. |
| `json`, `jsonb` | Validated JSON text preserving numeric precision, not expanded OTLP fields. |
| `interval`; nullable `NULL` | `months=N;days=N;microseconds=N`; empty OTLP value retaining the column name. |

Invalid/unsupported values, UTF-8 errors, precision loss, and oversized records fail explicitly without skipping, truncation, or automatic type-to-string fallback.

## Failure recovery

The receiver fails closed: a failed page is never emitted partially and never
advances the acknowledged checkpoint.

Shared query and checkpoint validation reports the failing configuration field
and rule, for example `query.fetch_size_rows must be greater than zero` or
`checkpoint.max_consecutive_failures must be between 1 and 1000`. These
diagnostics do not include SQL text, cursor values, paths, or credentials.
Malformed configuration input still uses a generic error rather than exposing
deserializer details.

| Class | Examples | Behavior | Operator action |
| --- | --- | --- | --- |
| Configuration | Unknown or null fields, invalid host/database/cursor, unsupported SQL mapping, zero or out-of-range limits | Validation fails before collection starts. PostgreSQL has no configurable driver field. | Correct the configuration and restart the receiver. |
| TLS configuration | Missing crypto provider, unavailable trust store, persistently missing/unreadable or invalid CA bundle, untrusted/expired/mismatched server certificate, TLS refusal | Terminal errors identify the failing TLS stage without exposing certificate contents, paths, or native server diagnostics. | Check the indicated provider, CA file, server certificate, hostname, or TLS protocol settings, then restart the receiver. |
| Authentication | Missing, expired, unavailable, or rejected username/password | Credential details are redacted. The latest provider credential is fetched for each operation, but an authentication failure is terminal rather than retried indefinitely. | Repair or rotate the provider credential, wait for provider refresh if configured, then restart the receiver. |
| Transient transport | Connection reset/refused, EOF, broken pipe (including during TLS handshakes), temporary CA-file storage I/O, failover, server restart, overload, idle-session or temporary lock timeout, serialization failure, deadlock | The partial page is discarded. The receiver reconnects and revalidates after shared backoff (`1s`, `2s`, `4s`, `8s`, `16s`, then `30s`); the checkpoint remains unchanged. | Usually none. Investigate the database, network, or CA-file storage if retries continue. |
| Timeout or cancellation | An operation reaches `query.timeout`, PostgreSQL cancels a statement, or pipeline stop interrupts a query | For in-flight database work, the receiver requests cancellation when needed and joins the local connection task. Retryable timeouts reconnect after backoff and wait out the statement timeout if old server work may still be running. Unconfirmed cleanup fails closed. A failed page does not advance the checkpoint. | Tune `query.timeout` or the query if timeouts persist. Perform a full process restart after terminal `Cleanup`. |
| Query or metadata | Syntax error, missing table, permission denied, changed result columns/types, invalid cursor | The query is non-retryable and collection terminates without emitting or checkpointing the failed page. | Restore the expected query, result contract, and grants. For an intentional semantic change, review checkpoint compatibility rather than resetting progress. |
| Conversion or bounds | Unsupported type/value, overflow, malformed timestamp or UTF-8, precision loss, non-advancing cursor, oversized frame/row/page | The entire page fails without skipping, truncating, coercing to text, or advancing the checkpoint. | Repair the source value/query or increase `max_batch_bytes`, then restart the receiver. |
| Downstream delivery | Closed output channel, retryable NACK, permanent NACK/export rejection | A matching ACK and successful checkpoint write are both required to commit. Retryable NACK replays retained immutable encoded bytes and candidate without querying or encoding again; permanent NACK pauses the source by default or explicitly retries by re-querying with capped backoff. | Repair downstream delivery. Restart a source that remains paused under the default permanent-NACK policy. |
| Checkpoint or ownership | Corrupt/oversized state, checksum/version/source/fingerprint/revision mismatch, lease conflict, unavailable storage | Startup and reads fail closed. Write failures retry up to `max_consecutive_failures`, then terminate. The receiver never assumes a cursor position. | Repair or restore the exact checkpoint storage and ownership issue; do not delete or edit state without reviewing the replay position. |

Each retryable-NACK replay send gets a fresh attempt ID; source-row edits do not
change the retained page. Backoff doubles from `nack_backoff`, capped at the
greater of `30s` and `nack_backoff`. Restart re-queries from committed progress
because the replay buffer is not durable. Permanent rejection discards that
buffer and retains committed progress and ownership: `pause` remains the default.
Opt-in `retry` re-queries after 1, 2, 4, 8, 16, then 30 seconds, capped thereafter.
Subsequent retryable NACKs stay on this permanent-rejection re-query schedule
until a matching ACK is durably committed. Neither recovery path guarantees
reproduction of source rows changed or deleted before re-query.

Hard memory pressure pauses new queries, not retained-page retries on their
existing backoff. A matching ACK releases the encoded payload before checkpoint
I/O and clears `retained.bytes` in scope `receiver.database`. New queries still
wait for successful checkpoint completion and memory admission.

## Telemetry

PostgreSQL uses the [shared database metric sets](../../../../scraper/README.md#telemetry):
`attempts{outcome}` in scope `receiver.pulled`, policy-controlled
`duration` in scope `receiver.processing`, and database-specific lifecycle, feedback,
checkpoint, and operational diagnostics.

Collection succeeds after query validation and encoding, including empty
results, before downstream handoff. ACK/NACK and checkpoint outcomes remain
separate from collection outcomes.

## Development

### Live integration CI

The shared contrib workflow selects the advisory Ubuntu 24.04 job for receiver
and shared dependency changes, following the Oracle and SQL Server patterns.
On Linux with Docker Compose v2, Python, and Rust build prerequisites, run from the
repository root:

```sh
python3 .github/scripts/run-contrib-integration-test.py --manifest rust/otap-dataflow/crates/contrib-nodes/src/receivers/postgresql_receiver/ci/integration-test.json
```

Harness checks run before provisioning the existing TLS fixture. The ignored
`worker::live_tests` suite covers native integer/timestamp scalar and composite
paging, exact values/microseconds, snapshot fit/overflow, factory emission,
NACK replay, ACK/checkpoint/restart, native cancellation, idle reconnect,
untrusted TLS rejection, and bounded shutdown. Ordinary loopback TLS tests remain
independent. Certificate rotation and full `df_engine` process smoke tests are
not part of this suite.

Runs own a unique Compose project, private temporary credentials, and ephemeral
loopback port; commands own a process group terminated before failure cleanup.
Readiness requires the final TCP server, not its Unix-only initialization server.
Manual fixture defaults are unchanged. Idle-disconnect coverage follows failed
polling, retryable error, reconnect, revalidation, and polling. It currently waits
through the receiver's conservative reconnect fence (30 seconds by default).
Shutdown during that fence reports unconfirmed cleanup.
For an already provisioned fixture, set `OTEL_ARROW_POSTGRESQL_TEST_PORT` and
`OTEL_ARROW_POSTGRESQL_TEST_CA_FILE`, then run from `rust/otap-dataflow`:

```sh
cargo test --locked -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::worker::live_tests -- --ignored --nocapture --test-threads=1
```

### Unit and transport tests

Run commands from `rust/otap-dataflow`.

Run the complete PostgreSQL receiver unit and loopback transport suite:

```sh
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver
```

Run only the socket-level TLS transport scenarios:

```sh
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::worker::tls_tests
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib stalled_tls_handshake_obeys_connection_deadline
```

Run focused PostgreSQL test groups:

```sh
# Configuration, SQL contract, cursor, and value conversion.
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::tests

# Adapter error classification and retry policy.
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::adapter::tests

# Worker session lifecycle, cancellation, cleanup, and reconnect fencing.
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::worker::tests

# Bounded PostgreSQL backend frame handling.
cargo test -p otel-arrow-dfe-contrib-nodes --no-default-features --features postgresql --lib postgresql_receiver::worker::framing_tests
```

Check the production engine with PostgreSQL and the default Ring provider:

```sh
cargo check -p otel-arrow-dfe --no-default-features --features postgresql,crypto-ring
```
