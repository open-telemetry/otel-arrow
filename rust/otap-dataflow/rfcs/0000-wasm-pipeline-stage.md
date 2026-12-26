---
Proposal Name: wasm-pipeline-stage
Start Date: 2026-12-22
RFC PR: open-telemetry/otel-arrow#5243
Tracking Issue: Pending; related open-telemetry/otel-arrow#2973, open-telemetry/otel-arrow#3227
---

# RFC NNNN: Query Engine to WASM PipelineStage

## Summary

![Query Engine to WASM PipelineStage](assets/wasm-pipeline-stage.png)

This RFC proposes a user-defined operator contract inside
`otel-arrow-dfe-query-engine` backed by `PipelineStage`, with synchronous
WASI P2 WebAssembly operators hosted by `otel-arrow-dfe-wasm-host` as the first
portable implementation. The native query engine owns predicate evaluation,
column projection, columnar rewrites, and OpenTelemetry `pdata` validity, while
the operator owns custom and optionally stateful logic over typed slices.
Keeping the hook in `query-engine` instead of OPL keeps OPL optional so OPL,
the planned DataFrame API, and native components share one contract, while full
`wasm_processor` plugins remain reserved for custom multi-port routing.

## Motivation

Today `otel-arrow-dfe-wasm-host` runs standalone `wasm_processor` plugins over
[`plugin.wit`][plugin-wit] with `async func` exports and an opaque `pdata`
handle, while `otel-arrow-dfe-query-engine` powers `transform_processor` and
`partition_processor` with stateless transformations. Like SQL and DataFusion,
OPL is a declarative frontend while `query-engine` plans and runs
`PipelineExpression` ASTs from any frontend.

Two workloads expose the gap between those tracks:

- **Stateful metric transforms** such as `metric_start_time` with
  `subtract_initial_point` track per-series state, set start timestamps,
  subtract baselines, and detect counter resets across batches. OPL lacks
  generic grouping and reduction, while bespoke WIT filter structs
  ([PR #5173][pr-5173]) would rebuild predicate evaluation already in
  `query-engine`.
- **Custom string scans** such as log redaction
  ([AaronRM/otel-arrow#4][aaron-pr-4]) need a host prefilter, copying only
  matched strings into WASM and applying atomic byte-range edits on the host.

Building on the plugin goals defined by [@AaronRM][aaronrm] (Aaron Marten) in
[#2973][issue-2973] and [#3227][issue-3227], plus review feedback on
[PR #5173][pr-5173], this design keeps telemetry data on the host, hides raw
Arrow/OTAP physical layouts, makes columnar computation first-class with native
Rust kernels applying masks or parameters, and preserves OpenTelemetry `pdata`
validity by construction without per-batch re-validation.

### Prototype evidence

Prototypes [PR #5171][pr-5171], [PR #5173][pr-5173], [PR #5193][pr-5193], and
[PR #5194][pr-5194] compared integration models on `metric_start_time` against
native [PR #4690][pr-4690]. In `#5171`, bespoke host kernels ran 2.15x slower
than native in steady state and OTLP protobuf copy-in ran 22x to 41x slower.
Columnar benchmarks in [PR #5173][pr-5173-bench] using the epoch guard, 6
rounds, `benchstat`, and 1,000 points per batch showed:

| Prototype | Crossings per batch | Steady state | Passthrough | Release size | Cold start |
| --- | --- | --- | --- | --- | --- |
| `#5194` OPL calling WASM operator | 1 | 166.8 us | 12.26 to 12.91 us | 157 KB | 298 to 306 ms |
| `#5173` Track C standalone | 3 | 188.1 us | 3.99 us | not reported | not reported |
| `#5193` WASM calling OPL | 3 | 201.8 us | 12.26 to 12.91 us | not reported | not reported |
| `#4690` native `metric_start_time` | 0 | 200.4 us | 17.51 us | n/a | n/a |

Dropping to 1 crossing without an opaque `pdata` handle made OPL calling WASM
fastest in steady state at roughly 8 to 9 us passthrough cost over a hand-coded
filter. `#5194` subtracted inside WASM; delegating arithmetic to native Arrow
kernels still requires its own benchmark before locking the output ABI.

### Non-goals

- Replacing standalone `wasm_processor` for custom multi-port routing or
  orchestration.
- Adding generic grouping, windowing, or reduction syntax to OPL.
- Allowing recursive `WASM -> OPL -> WASM` execution.

## Guide-level explanation

Examples below illustrate the proposed design and do not exist today. This RFC
specifies **User-Defined Operators (UDOs)**, stateful or record-mutating
pipeline stages, separately from pure scalar **User-Defined Functions (UDFs)**
so stateful logic never breaks OPL expression purity. As shown in the summary
diagram and [PR #5173][pr-5173-models], `query-engine` calling a WASM operator
is the primary path for stateful transforms, while standalone `wasm_processor`
calling `query-engine` remains a complementary path for custom routing sharing
the same runtime, columnar helpers, and budgets.

### Example 1: metric start time reconstruction

Here `normalize_start_time` is a WASM operator backed by a `.wasm` component
and registered with the query-engine operator registry via host configuration:

```yaml
operators:
  normalize_start_time:
    wasm_path: /plugins/metric_start_time.wasm
```

An OPL pipeline invokes that registered WASM operator by name after selecting
eligible cumulative monotonic sums, or directly on `metrics` if the operator
declares its own eligibility predicate:

```opl
sums
| if (is_monotonic and aggregation_temporality == 2) {
    normalize_start_time(strategy = "subtract_initial_point")
}
```

Because `query-engine` resolves `normalize_start_time` through the registry
trait, pipeline syntax stays identical whether the stage runs in WASM or is
later promoted to native Rust. The WIP DataFrame API in [PR #5183][pr-5183]
emits the same `PipelineExpression` AST and calls the same registered operator
without parsing OPL.

### Example 2: log string scanning and redaction

Modeled on [AaronRM/otel-arrow#4][aaron-pr-4], the host runs a predicate or
compiled regex prefilter first and skips WASM when nothing matches. For matched
rows, gated by a node-level `allow_log_value_access: true` setting that plugin
config cannot override, the host passes only matched strings and opaque value
IDs to WASM. The operator returns sorted, non-overlapping UTF-8 byte-range
edits, and the host rewrites columns atomically or rejects the batch with an
upstream NACK on failure so unredacted bytes never leak.

## Reference-level explanation

### 1. Crate boundaries and planner integration

[`query-engine/Cargo.toml`][qe-cargo] has no dependency on `wasmtime`, and
[`wasm-host/Cargo.toml`][wasm-cargo] gates `wasmtime` behind the off-by-default
`wasm` feature. Today `PipelinePlanner` in [`planner.rs`][planner-rs] lowers
[`data_expressions.rs`][data-exprs] into `Vec<Box<dyn PipelineStage>>`, while
`PipelineFunctionImplementation::External` in
[`pipeline_expression.rs`][pipeline-expr] covers only scalar functions.

- `otel-arrow-dfe-query-engine` defines an operator factory trait and optional
  registry on [`PipelineOptions`][pipeline-rs] without depending on `wasmtime`.
  Native operators and `otel-arrow-dfe-wasm-host` implement the same trait and
  return `Box<dyn PipelineStage>`.
- A shared AST node represents external operators across OPL, other frontends,
  and the [PR #5183][pr-5183] DataFrame API.
- `PipelinePlanner` resolves the operator, passes static config and target
  `RecordType`, validates `PipelineStage::supports_exec_on`, and fails startup
  on unknown operators, bad arguments, or unsupported signals.
- Any `query-engine` pipeline hosted inside a future `wasm_processor` receives
  an empty registry so recursive `WASM -> OPL -> WASM` stays disallowed.

### 2. Selection masks, projection, and validity by construction

Filtering drops unmatched rows; selection marks eligible rows while preserving
unmatched rows unchanged. Today [`ConditionalPipelineStage`][conditional-rs]
splits and concatenates batches without guaranteed row order, while
[`id_mask.rs`][id-mask-rs] already provides `IdMask` backed by `IdBitmapPool`.
Instead of a standalone `PreparedMetricSelection` wrapper
([PR #5221][pr-5221]), this proposal exposes planner-computed selection masks
to mask-aware stages:

- An empty mask returns the input `OtapArrowRecords` with zero WASM crossings.
- Logical projection stays separate from physical materialization
  ([PR #5223][pr-5223] and draft [PR #5245][pr-5245]): native operators borrow
  Arrow buffers directly, while `WasmPipelineStage` materializes only requested
  columns for selected rows and shares untouched columns via `Arc::clone`.
- Delta-encoded OTAP IDs are decoded before projection, and timestamps follow
  OTAP `Timestamp(ns, "UTC")` semantics rather than raw zero.

Each non-empty batch crosses into WASM once. Two output styles are evaluated
by benchmark: **typed column edits** returning a `keep` mask and replacement
columns aligned to selected rows as in `#5194`, versus **parameter columns
with a native kernel** returning a `keep` mask and parameters such as
`start_time_unix_nano` and `baseline` applied by native Arrow kernels. String
workloads use per-call value IDs and UTF-8 byte-range edits from
[AaronRM/otel-arrow#4][aaron-pr-4].

Guests never mutate OTAP `id` or `parent_id` columns or return arbitrary
schemas. On return, the host enforces that every returned mask and column
matches the selected row count, updates only selected indices, cascades `keep`
drops via `IdBitmapPool` to prune orphaned child attributes, exemplars, and
empty parent metrics, sets `parent_behavior` to `Preserves` or
`RequiresReindex`, and enforces the non-overlap string buffer invariant from
[AaronRM/otel-arrow#4][aaron-pr-4] including unused dictionary entries.

### 3. Shared series identity

Stateful metric operators key on a host-computed 128-bit `series_id` instead of
copying metric metadata across WASM. [`identity.rs`][identity-rs] in
`temporal_reaggregation_processor` hashes resource, scope, metric, and data
point fields with sorted-key `xxh3_128`, and [PR #5223][pr-5223] adds columnar
`otap::attr_hash` covering the same logical fields. Before sharing one
canonical implementation across `temporal_reaggregation_processor`, OPL
`series_id()`, and WASM operators, reconcile two differences: `attr_hash.rs`
sums per-entry mixed hashes into `[u64; 2]` instead of sorting keys into one
`xxh3_128` call with raw `ScopeId`/`MetricId` slices, and hashes CBOR
`Map`/`Slice` values whereas [`identity.rs`][identity-rs] skips `Array` and
`KeyValueList`.

### 4. Illustrative WIT interface and synchronous WASI P2

Exact names and payload shapes are not frozen; this sketch adds a synchronous
columnar `operator` interface alongside the existing async `processor` world:

```wit
package otel:otap-dataflow-plugin@0.3.0;

interface operator {
    record number-point-input {
        series-id-lo: list<u64>,
        series-id-hi: list<u64>,
        time-unix-nano: list<u64>,
        int-values: list<s64>,
        int-valid: list<bool>,
        double-values: list<f64>,
        double-valid: list<bool>,
    }

    record number-point-output {
        keep: option<list<bool>>,
        start-time-unix-nano: option<list<u64>>,
        baseline-int: option<list<s64>>,
        baseline-double: option<list<f64>>,
    }

    enum operator-error {
        invalid-config,
        invalid-input,
        state-limit-exceeded,
        failed,
    }

    initialize: func(config-json: string) -> result<_, operator-error>;
    apply-number-points: func(
        input: number-point-input,
    ) -> result<number-point-output, operator-error>;
}
```

Guests loop over plain typed lists rather than embedding Arrow or OTLP
libraries. Synchronous WASI P2 fits slice-in/slice-out operators that do no
async I/O, works across Rust, Go, TinyGo, C, and Zig today, avoids Wasmtime P3
`run_concurrent` fiber stack limits hit in [PR #5193][pr-5193], and keeps
`!Send` `PipelineStage` and `ExecutionState` out of `Send + 'static`
`Store<HostState>`.

### 5. State, threading, limits, and failure semantics

**Threading and affinity.** Each planned `WasmPipelineStage` owns one WASM
instance on its worker thread, initialized at plan time and dropped on shutdown
or reconfiguration. Per-series state lives in guest linear memory without
cross-thread locking; conditional branch hooks stay batch-local, and dropped
rows update [`ExecutionState`][state-rs] `ExecutionCounters`. This stage does
not guarantee cross-core series affinity: operators needing every point of a
series on one core require externally guaranteed affinity, such as upstream
sticky routing or a single-core pipeline, or keyed worker routing across cores.
`partition_processor` alone is insufficient because it only splits batches and
attaches a partition header without routing series to a specific worker core.

**Capabilities and budgets.** `WasmPipelineStage` reuses
[`plugin.wit`][plugin-wit] limits: no ambient filesystem, sockets, random, or
network access; read-only config; bounded `log` and `counter-add` at 16 names
and 256 bytes each; Arrow buffer budget `max(1 MiB, 8x input retained bytes)`;
`ExecutionGuard::Fuel` default with opt-in `ExecutionGuard::Epoch` in
[PR #5222][pr-5222]; node-level opt-in for raw string access; Wasmtime store
memory caps with guest-side eviction or TTL; and no retained host batch
handles. Because [`plugin.wit`][plugin-wit] caps canonical lifts at 16 KiB, the
adapter must either chunk large batches as in [AaronRM/otel-arrow#4][aaron-pr-4]
or use a separate host-owned columnar payload budget.

**Fail-closed error and NACK policy.** Traps, execution-guard exhaustion, and
host-invariant violations poison the instance and fail the node. Today
`transform_processor` propagates every `query-engine` error as a node-fatal
`EngineError::ProcessorError`, exiting the engine receive loop. To keep clean
`operator-error` results from stopping subsequent batches, this proposal adds a
distinct batch-rejection error variant in `query-engine` caught by the hosting
processor. On rejection, the processor clears buffered routed outputs, forwards
nothing downstream, records a failure metric, sends an upstream NACK instead of
an ACK, and returns `Ok(())`: `invalid-config` fails startup at plan time,
`invalid-input` and `failed` emit `NackMsg::new_permanent`, and
`state-limit-exceeded` emits retryable `NackMsg::new` so upstream can retry
after eviction or TTL frees capacity. Processors that do not catch batch
rejection fall back to failing the node.

## Drawbacks

- Adds an operator registry trait, AST extension, optional mask contract, and
  synchronous WIT interface alongside the async `processor` world.
- Parallel typed slices trade row-oriented OTLP ergonomics for speed, and
  copying columns into WASM still adds overhead for wide strings.
- Per-core linear memory state does not survive restarts, reconfiguration, or
  poisoning, and requires external affinity or keyed routing for series state.

## Rationale and alternatives

- **WASM processor calling OPL only ([PR #5193][pr-5193]).** Needs 3 crossings
  per batch, ran slower at 201.8 us vs 166.8 us, exposes `pdata` handles, and
  needs a thread-local bridge for `!Send` plans. Kept for custom routing.
- **Standalone Track C WIT filters ([PR #5173][pr-5173]).** Fast passthrough at
  3.99 us, but duplicates `query-engine` predicate parsing and evaluation.
- **Bespoke host kernels or protobuf copy-in ([PR #5171][pr-5171]).** Couples
  ABI to individual processors or runs 22x to 41x slower than native.
- **Full stateful OPL.** Worthwhile long term, but requires major language and
  engine work upfront and still cannot run arbitrary custom logic.
- **DataFusion-only `UserDefinedLogicalNode` / `ScalarUDF`.** Fits pure scalar
  functions, not multi-table `OtapArrowRecords` `PipelineStage` mutations.
- **Not doing this.** Forces custom or stateful stages to wait for native Rust
  inclusion or pay protobuf and ad-hoc WIT maintenance costs.

## Prior art

- [#2973][issue-2973], [#3227][issue-3227], and
  [AaronRM/otel-arrow#4][aaron-pr-4] by [@AaronRM][aaronrm] (Aaron Marten):
  plugin goals, valid-OTel-data contract, WIT layout, and log redaction with
  regex prefilters, opt-in string access, chunked staging, and buffer checks.
- [PR #5171][pr-5171], [PR #5173][pr-5173], [PR #5193][pr-5193], and
  [PR #5194][pr-5194]: prototype benchmarks across integration models.
- [PR #5183][pr-5183] DataFrame API and [`identity.rs`][identity-rs] in
  `temporal_reaggregation_processor`.

## Unresolved questions

1. **Selection masks vs branch splitting.** Should `PipelineStage` take an
   optional selection mask directly, or use a wrapper stage that preserves row
   order without `ConditionalPipelineStage` splitting?
2. **Native-kernel arithmetic benchmark.** Does emitting masks and baselines
   for native Arrow kernels beat WASM-side subtraction on `metric_start_time`?
3. **String and attribute ABI.** Should numeric updates and byte-range string
   edits ([AaronRM/otel-arrow#4][aaron-pr-4]) share one `operator` interface or
   use separate operations?
4. **Chunking vs lift budget.** Should `WasmPipelineStage` chunk batches to fit
   the 16 KiB lift budget, or configure a dedicated columnar payload budget?
5. **AST and OPL syntax.** Which AST variant represents external operators, and
   what OPL syntax and DataFrame builder method construct it?
6. **Shared parent attributes.** How should scope-level and resource-level
   attribute edits be declared and reflected in `parent_behavior`?
7. **Series identity parity.** Confirm digest encoding, `Array`/`KeyValueList`
   handling, and defaults when migrating [`identity.rs`][identity-rs] onto
   [PR #5223][pr-5223].
8. **Drop counter accounting.** Should operator-dropped rows increment
   `ExecutionCounters::filtered` or a dedicated counter?

## Future possibilities

- Promote mature WASM operators into native `query-engine` or OPL stages.
- Expose reconciled `series_id()` as a native OPL `ScalarUDF`, and add pure
  vectorized WASM UDFs reusing the same runtime, budgets, and registry.
- Add `WASM processor -> query engine` paired with [PR #5183][pr-5183], shared
  epoch/`Engine` across cores (follow-up to [PR #5222][pr-5222]), and
  cross-core state sharing or checkpointing.
- Foundation PR status: [PR #5221][pr-5221] is closed, [PR #5222][pr-5222] and
  [PR #5223][pr-5223] (`attr_hash.rs`) are open, and `number_points.rs` is in
  draft [PR #5245][pr-5245] stacked on `#5223` to adjust or retire once the
  planner and mutation contracts settle.

[aaron-pr-4]: https://github.com/AaronRM/otel-arrow/pull/4
[aaronrm]: https://github.com/AaronRM
[conditional-rs]: ../crates/query-engine/src/pipeline/conditional.rs
[data-exprs]: ../../contrib/data_engine/expressions/src/data_expressions.rs
[id-mask-rs]: ../crates/query-engine/src/pipeline/id_mask.rs
[identity-rs]: ../crates/core-nodes/src/processors/temporal_reaggregation_processor/identity.rs
[issue-2973]: https://github.com/open-telemetry/otel-arrow/issues/2973
[issue-3227]: https://github.com/open-telemetry/otel-arrow/issues/3227
[pipeline-expr]: ../../contrib/data_engine/expressions/src/pipeline_expression.rs
[pipeline-rs]: ../crates/query-engine/src/pipeline.rs
[planner-rs]: ../crates/query-engine/src/pipeline/planner.rs
[plugin-wit]: ../crates/wasm-guest-sdk/wit/plugin.wit
[pr-4690]: https://github.com/open-telemetry/otel-arrow/pull/4690
[pr-5171]: https://github.com/open-telemetry/otel-arrow/pull/5171
[pr-5173]: https://github.com/open-telemetry/otel-arrow/pull/5173
[pr-5173-bench]: https://github.com/open-telemetry/otel-arrow/pull/5173#issuecomment-7865887448
[pr-5173-models]: https://github.com/open-telemetry/otel-arrow/pull/5173#issuecomment-7815225214
[pr-5183]: https://github.com/open-telemetry/otel-arrow/pull/5183
[pr-5193]: https://github.com/open-telemetry/otel-arrow/pull/5193
[pr-5194]: https://github.com/open-telemetry/otel-arrow/pull/5194
[pr-5221]: https://github.com/open-telemetry/otel-arrow/pull/5221
[pr-5222]: https://github.com/open-telemetry/otel-arrow/pull/5222
[pr-5223]: https://github.com/open-telemetry/otel-arrow/pull/5223
[pr-5245]: https://github.com/open-telemetry/otel-arrow/pull/5245
[qe-cargo]: ../crates/query-engine/Cargo.toml
[state-rs]: ../crates/query-engine/src/pipeline/state.rs
[wasm-cargo]: ../crates/wasm-host/Cargo.toml
