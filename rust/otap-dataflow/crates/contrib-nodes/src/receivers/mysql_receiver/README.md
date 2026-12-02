# MySQL configuration, query preparation and values

This stage provides side-effect-free configuration and query preparation behind
the opt-in `mysql` feature. It validates explicit connection and verified-TLS
settings, shared polling/checkpoint budgets, watermark shapes, and bounded
read-only SQL with complete keyset predicates. Query plans preserve native SQL
lexemes, bind cursor values separately, and include a bounded extra-row probe.
Diagnostics and Debug output redact operator-provided values. Preparation does
not open files or connect to MySQL.

Incremental `INTERSECT`/`EXCEPT` queries reject any operand subtree containing
both cursor binds and window functions, even when the window is independent of
the binds. This conservative restriction prevents cursor-dependent set
membership from losing rows between pages. Compute a fixed derived set first,
then apply the cursor filter and ordering outside it, for example:

```sql
SELECT id, n FROM (
  SELECT id, COUNT(*) OVER () AS n FROM events
  INTERSECT SELECT id, 3 FROM events
) fixed WHERE id > :last_id ORDER BY id
```

Snapshots, ordinary safe set queries, and a fixed window-only opposite operand
remain supported.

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
