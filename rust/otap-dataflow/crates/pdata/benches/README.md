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
keys and UInt32 parent IDs. Cases cover both sides of the 5% cutoff, an empty
selection, a single ID, and a nonempty selection that matches no dictionary value.
