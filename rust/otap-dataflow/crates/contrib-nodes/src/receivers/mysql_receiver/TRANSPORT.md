# MySQL configuration, query preparation, values, and native transport

These notes describe the transport stage before [receiver activation](README.md).

This stage provides side-effect-free configuration and query preparation behind
the opt-in `mysql` feature, alongside a contained native worker and verified
session setup for Oracle MySQL 8.4 LTS. It validates explicit connection and
verified-TLS settings, shared polling/checkpoint budgets, watermark shapes, and
read-only SQL through the same `SourceQuery` compiler as Oracle, PostgreSQL, and
SQL Server. Query plans preserve native SQL lexemes and bind cursor values
separately. Diagnostics and Debug output redact operator-provided values.

Incremental queries require one final `SELECT`, explicitly projected cursor
columns, the shared strict cursor guard in `WHERE`, and ascending `ORDER BY`
exactly matching the cursor keys. Set operations can be used inside a fixed
derived source, not as the final incremental result:

```sql
SELECT id FROM (
  SELECT id FROM events UNION ALL SELECT id FROM archive
) source WHERE id > :last_id ORDER BY id
```

Configured cursor binds may also appear in projections and other expressions,
as allowed by the shared compiler. Validation checks the required guard; it does
not prove arbitrary cursor-dependent filters preserve every row across pages.
Source uniqueness, immutability, commit visibility, and stable filtering remain
operator responsibilities.

Incremental execution adds `LIMIT ?` for the extra-row probe. Snapshots retain
authored limits and offsets without adding a limit parameter. A runtime consumer
must observe snapshot EOF within its row, byte, and operation budgets or fail
without emitting a prefix. MySQL parsing still accounts for native comments,
escaping, and boolean precedence; transport must retain the checked SQL modes.

Pure value conversion validates prepared-result metadata and preserves integer
signedness, exact decimals and JSON text, binary/text distinctions, and temporal
precision. Invalid values and unsupported metadata fail closed. Normalized
retained storage is byte-bounded.

There is no executable receiver, adapter, or registered runtime factory in this
stage. SQL preparation is an invariant checker, not a SQL sandbox or a
replacement for native metadata validation and restricted database grants.

## Transport dependency boundary

This is the first session-bearing stage. It uses published `mysql_async 0.37.1`
and pins direct `mysql_common` to `=0.37.3` so direct and transitive
`mysql_common` resolve to the same `0.37.3` package for typed `PacketCodecError`
downcasts. `mysql_common 0.37.3` already enforces the default 4 MiB pre-auth
packet limit via `DEFAULT_MAX_ALLOWED_PACKET`; custom pre-auth packet overrides
and prepare/result-set metadata-block limits
([blackbeam/mysql_async#415][driver-pr]) are deferred until a crates.io release
newer than `0.37.1` is published. Driver defaults are disabled; the workspace's
existing `crypto-*` features select the TLS provider.

Sessions require verified TLS using either an explicit PEM CA or the same
cached native trust as the shared OTAP TLS helper. Session setup discards
inherited transactions without chaining or releasing, and verifies the
authenticated server identity, active database, UTC, utf8mb4,
read-only/autocommit state, unlimited `sql_select_limit`, SQL modes, and the
native statement deadline. Credential acquisition remains local
to the pipeline and uses a fresh usable snapshot under the total operation
deadline. Diagnostics redact driver text and operator-provided values.

The worker owns its driver, current-thread runtime, capacity-one request queue,
and bounded blocking pool. Cancellation, errors, or abandoned polled waits
retire the owner. Retain the session and any source lease until `shutdown`
positively confirms runtime disposal and an off-pipeline native-thread join.
Cancellation or a timed-out shutdown is not cleanup evidence and does not
permit replacement; local completion does not prove remote query cancellation.

Known offline/idle server responses and transport failures report availability.
A stale packet sequence reports availability only during the idempotent
pre-query session probe, before the query callback runs; sequence failures
during queries remain protocol errors. Connection-establishment deadlines also
report availability, but query/metadata deadlines remain deadline errors and
explicit cancellation stays cancellation. Availability is retryable only after
successful shutdown and joined disposal; this stage has no reconnect controller.

Before any driver use, establish and never mutate the process-wide
`MYSQL_ASYNC_BUFFER_POOL_CAP`, `MYSQL_ASYNC_BUFFER_SIZE_CAP`, and
`MYSQL_ASYNC_BUFFER_INIT_CAP` environment. Missing values default to 128,
4194304, and 0. Explicit values must be nonempty ASCII decimal digits: pool
count 1..128, retained bytes 0..4194304, initial bytes 0..retained bytes.
Zero pool count is not a disable switch. Every supported caller must agree
with the first validated numeric profile. This validates policy, not actual
pool occupancy, a total heap/RSS cap, or unsupported earlier driver use.

Published `mysql_async 0.37.1` and `mysql_common 0.37.3` enforce the default
4 MiB pre-auth packet limit (`DEFAULT_MAX_ALLOWED_PACKET`) and cap post-auth
packet payloads at 4 MiB; custom pre-auth packet overrides and prepare or
result-set metadata-block limits ([blackbeam/mysql_async#415][driver-pr]) are
deferred until a crates.io release newer than `0.37.1` is published. TLS roots
are capped at 4 MiB after loading; platform-native certificate loading itself
has platform-controlled allocations.

## Stage validation

From `rust/otap-dataflow`, ordinary session/worker tests use local protocol and
TLS fixtures:

```sh
cargo test --locked -p otel-arrow-dfe-contrib-nodes --no-default-features --features mysql,otel-arrow-dfe-otap/crypto-ring receivers::mysql_receiver
```

Real-server session tests are explicitly ignored without
`MYSQL_FIXTURE_METADATA` and an owned native TLS fixture lifetime. Ordinary
tests do not substitute for native server/platform qualification.

The [standalone TLS fixture](fixtures/tls/README.md) provides a separate
real-server preflight and offline Python helper tests. It does not qualify a
receiver implementation.

[driver-pr]: https://github.com/blackbeam/mysql_async/pull/415
