# OTAP Benchmarks

Benchmarks for various OTAP operations.

## Concatenation

```bash
cargo bench --bench concatenate
```

## Trace ID filtering

From `rust/otap-dataflow`:

```bash
cargo bench -p otel-arrow-dfe-pdata --bench filter_uint32_ids
```

Measures selection-mask construction for 2,048 native UInt32 event or link IDs
and for 8,192 attribute rows with UInt8- or UInt16-key dictionary parent IDs.
Native cases cover empty, tiny, and larger selections around the sparse
comparison limits. Input setup and row filtering are excluded.
