# MySQL configuration, query preparation and values

This stage provides side-effect-free configuration and query preparation behind
the opt-in `mysql` feature. It validates explicit connection and verified-TLS
settings, shared polling/checkpoint budgets, watermark shapes, and read-only SQL
through the same `SourceQuery` compiler as Oracle, PostgreSQL, and SQL Server.
Query plans preserve native SQL lexemes and bind cursor values separately.
Diagnostics and Debug output redact operator-provided values. Preparation does
not open files or connect to MySQL.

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
retained storage is byte-bounded; transport buffering is not covered by this
layer.

There is no executable receiver, database I/O, or registered runtime factory in
this stage. SQL preparation is an invariant checker, not a SQL sandbox or a
replacement for native metadata validation and restricted database grants.

The [standalone TLS fixture](fixtures/tls/README.md) provides a separate
real-server preflight and offline Python helper tests. It does not qualify a
receiver implementation.
