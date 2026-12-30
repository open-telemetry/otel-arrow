# OTAP Benchmarks

Benchmarks for various OTAP operations.

## Concatenation

```bash
cargo bench --bench concatenate
```

## Dictionary parent-ID filtering

From `rust/otap-dataflow`:

```bash
cargo bench -p otel-arrow-dfe-pdata --bench filter_uint32_ids
```

Measures selection-mask construction for 8,000 rows with UInt16 dictionary
keys and UInt32 parent IDs. Cases cover both sides of the four-ID and 5% cutoffs,
empty and disjoint selections, and a reused dictionary. A separate 2,000-row
slice retains 32,000 dictionary values to exercise the row-wise fallback.
