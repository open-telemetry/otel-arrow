---
Proposal Name: wasm-pipeline-stage
Start Date: 2026-12-22
RFC PR: open-telemetry/otel-arrow#5243
Tracking Issue: Pending; related open-telemetry/otel-arrow#2973, open-telemetry/otel-arrow#3227
---

# RFC NNNN: Query Engine to WASM PipelineStage

## Summary

This RFC proposes a user-defined operator contract inside
`otel-arrow-dfe-query-engine` backed by `PipelineStage`, with synchronous
WASI P2 WebAssembly operators hosted by `otel-arrow-dfe-wasm-host` as the first
portable implementation. Under this proposal, the native query engine owns
predicate evaluation, column projection, columnar rewrites, and OpenTelemetry
`pdata` validity, while the operator owns custom and optionally stateful logic
over typed slices. Keeping the hook in `query-engine` instead of OPL keeps OPL
optional so OPL, the planned programmatic DataFrame API, and native processors
share one contract, while full WASM processors remain reserved for custom
multi-port routing and orchestration.

## Motivation

Today `otap-dataflow` has two separate programmability tracks.
`otel-arrow-dfe-wasm-host` runs standalone `wasm_processor` plugins against
[`plugin.wit`][plugin-wit] using `async func` exports, an opaque `pdata`
handle, and `wasi:cli@0.3.0` and `wasi:clocks@0.3.0`. Meanwhile
`otel-arrow-dfe-query-engine` powers `transform_processor` and
`partition_processor` with stateless transformations over `OtapArrowRecords`.

OPL and `query-engine` play different roles, similar to SQL and DataFusion. OPL
is a declarative language for writing transformations; `query-engine` is the
execution engine that plans and runs `PipelineExpression` ASTs regardless of
which frontend produced them.

Two motivating workloads expose the gap between those tracks.

First, stateful metric processors such as `metric_start_time` with
`subtract_initial_point` track an initial observation per time series, emit it
as the start timestamp, subtract it from later points, and detect counter
resets across batches. OPL cannot express that today because it lacks generic
time-series grouping and reduction. On the other hand, adding bespoke filter
structs such as `number-point-filter` from prototype [PR #5173][pr-5173] to a
standalone WIT contract would gradually rebuild predicate parsing, regex
matching, and expression evaluation already living in `query-engine`.

Second, custom string and attribute processing such as log redaction, explored
in [AaronRM/otel-arrow#4][aaron-pr-4], needs a host-side prefilter to skip
unrelated rows, followed by copying only matched raw strings into WASM for
custom scanning and applying byte-range edits atomically on the host without
leaking original bytes.

This proposal builds on the four binary-plugin goals and the valid-OTel-data
contract defined by [@AaronRM][aaronrm] (Aaron Marten) in [#2973][issue-2973]
and [#3227][issue-3227]:

- Keep telemetry data on the host side as much as possible.
- Preserve the performance benefits of columnar processing.
- Preserve the validity of the OpenTelemetry data model.
- Avoid exposing raw Arrow or OTAP physical layouts to plugin developers.

This RFC adds two design principles raised during the December 2026 review of
[PR #5173][pr-5173]:

- Make columnar computation first-class. Encourage operators to consume
  projected columns and return intermediate columns, masks, or transformation
  parameters that native Rust kernels apply, rather than forcing row-by-row
  edits or pushing arithmetic into WASM.
- Preserve `pdata` validity by construction. Intermediate outputs may stay
  flexible, provided the native engine owns parent-child links, attributes, and
  exemplars so every emitted batch is a valid collection of `pdata` messages,
  possibly empty, without expensive per-batch re-validation.

### Prototype evidence

Before drafting this RFC, prototypes [PR #5171][pr-5171], [PR #5173][pr-5173],
[PR #5193][pr-5193], and [PR #5194][pr-5194] compared four integration models
on `metric_start_time` against the native processor in [PR #4690][pr-4690]. In
`#5171`, processor-specific host kernels ran roughly 2.15x slower than native
in steady state and 5.6x slower on passthrough, while copying OTLP protobuf
bytes ran 22x to 41x slower than native.

Subsequent columnar benchmarks in [PR #5173][pr-5173-bench] used the epoch
execution guard, 6 rounds, `benchstat`, and 1,000 data points per batch:

| Prototype | Crossings per batch | Steady state | Passthrough | Release size | Cold start |
| --- | --- | --- | --- | --- | --- |
| `#5194` OPL calling WASM operator | 1 | 166.8 us | 12.26 to 12.91 us | 157 KB | 298 to 306 ms |
| `#5173` Track C standalone | 3 | 188.1 us | 3.99 us | not reported | not reported |
| `#5193` WASM calling OPL | 3 | 201.8 us | 12.26 to 12.91 us | not reported | not reported |
| `#4690` native `metric_start_time` | 0 | 200.4 us | 17.51 us | n/a | n/a |

Dropping from 3 boundary crossings per batch to 1 and removing the opaque
`pdata` handle from the guest made OPL calling WASM the fastest option in
steady state, while OPL predicates replaced the hardcoded filter struct at a
predictable passthrough cost of roughly 8 to 9 us over a hand-coded scan. Those
numbers come from prototype code where WASM performed subtraction directly; the
proposed split where native Rust kernels perform subtraction still requires its
own benchmark.

### Non-goals

The following items are out of scope for this RFC:

- Replacing standalone `wasm_processor` for plugins that need custom multi-port
  routing or orchestration.
- Adding generic grouping, windowing, or reduction syntax to OPL.
- Allowing recursive `WASM -> OPL -> WASM` execution.
- Freezing the final string and attribute WIT schema before running a prototype
  on a log-redaction workload.
- Supporting asynchronous WASI P3 operator exports in the first milestone.
- Defining receiver, exporter, or extension plugin worlds.

## Guide-level explanation

Examples in this section illustrate the proposed design and do not represent
syntax or APIs that exist today.

### Functions versus operators

This RFC separates two kinds of user-defined extensions to the query engine:

- **User-Defined Functions**, or UDFs, are pure, side-effect-free scalar
  computations used inside expressions, such as hashing or scoring a value:
  `set attributes["risk_score"] = compute_risk_score(body)`.
- **User-Defined Operators**, or UDOs, are pipeline stages that may keep state
  across batches and may modify or drop records.

This RFC specifies UDOs so stateful operators do not break OPL's purity
expectations for foreign functions.

### Two complementary integration models

`query-engine` calling a WASM operator would be the first integration point,
especially for stateful transformations. A full WASM processor calling
`query-engine` remains a complementary model for general-purpose processors
that need control over routing and orchestration. As outlined in
[PR #5173][pr-5173-models], both can share the same underlying runtime,
columnar helpers, and budgets:

| Responsibility | Query engine calling WASM operator | WASM processor calling query engine |
| --- | --- | --- |
| Processing orchestration | Query engine | WASM processor |
| Predicate evaluation | Native query engine | Native query engine |
| Column projection | Native host | Native host |
| Custom algorithm | WASM operator | WASM processor |
| Persistent state | WASM operator instance | WASM processor instance |
| Mutation application | Native host | Native host |
| OTel validity enforcement | Native host | Native host |
| Resource accounting | WASM runtime and host | WASM runtime and host |

### Example 1: metric start time reconstruction

In an OPL pipeline, an operator registered as `normalize_start_time` could be
invoked after selecting eligible cumulative monotonic sums:

```opl
sums
| if (is_monotonic and aggregation_temporality == 2) {
    normalize_start_time(strategy = "subtract_initial_point")
}
```

Alternatively, if the operator declares its own eligibility predicate, callers
could invoke it directly on `metrics`:

```opl
metrics
| normalize_start_time(strategy = "subtract_initial_point")
```

OPL syntax stays optional. Because the WIP DataFrame API in [PR #5183][pr-5183]
builds the same `PipelineExpression` AST and passes it to `Pipeline::try_new`,
native processors could invoke the same registered operator programmatically
without parsing OPL text.

To encourage columnar computation, the proposed operator can work in one of two
output styles:

- **Direct replacement.** The guest receives selected `series_id`, timestamps,
  and values, updates its per-series map, and returns a keep mask plus adjusted
  start timestamps and values. Prototype `#5194` measured this model.
- **Masks and parameters for native kernels.** The guest updates its per-series
  map, detects counter resets, and emits only a keep mask, start timestamps,
  and baseline values. Native Rust Arrow kernels then perform subtraction,
  filtering, and column replacement on the host.

Whether the second style beats the first on `metric_start_time` and on heavier
transformations is an explicit benchmark gate before locking the output ABI.

### Example 2: log string scanning and redaction

For a string-heavy workload modeled on [AaronRM/otel-arrow#4][aaron-pr-4], the
host evaluates a predicate or compiled regex prefilter first. When nothing
matches, the host skips WASM completely. When strings match, the host copies
only the matched string values and opaque per-call IDs into the operator,
subject to a node-level opt-in setting such as `allow_log_value_access: true`
that plugin configuration cannot override.

The operator runs custom scanning logic and returns sorted, non-overlapping
UTF-8 byte-range edits specifying replacement text or an ASCII mask byte. The
host rewrites the edited columns atomically and rejects the batch with an
upstream NACK on failure so unredacted bytes are never forwarded.

### What plugin authors see

Operators export a synchronous WASI P2 interface instead of an async WASI P3
processor world. Inputs and outputs are plain typed slices such as `list<u64>`,
`list<s64>`, `list<f64>`, `list<bool>`, and `list<string>`, so guests in Rust,
Go, TinyGo, C, or Zig do not embed an Arrow or protobuf library.

This choice trades row-oriented ergonomics for speed. Plugin authors write
loops over parallel typed columns rather than OTLP message structs, while the
host hides Arrow buffers, dictionary encodings, delta-encoded OTAP IDs, and
parent-child table wiring.

## Reference-level explanation

### 1. Crate boundaries and dependency inversion

Today [`query-engine/Cargo.toml`][qe-cargo] has no dependency on `wasmtime` or
`otel-arrow-dfe-wasm-host`, and [`wasm-host/Cargo.toml`][wasm-cargo] gates
`wasmtime` and `wasmtime-wasi` behind the off-by-default `wasm` feature.

This proposal preserves that boundary:

- `otel-arrow-dfe-query-engine` would define an operator factory trait and an
  optional operator registry, without depending on `wasmtime`.
- [`PipelineOptions`][pipeline-rs], which today carries
  `filter_attribute_keys_case_sensitive`, `signal_context`, and
  `node_bindings`, would accept that registry so `Pipeline::new_with_options`
  can resolve registered operators at planning time.
- Both native user-defined operators and `otel-arrow-dfe-wasm-host` would
  implement the same factory trait, each returning a `Box<dyn PipelineStage>`.
- When the `wasm` feature is disabled, `query-engine` compiles and runs without
  pulling in `wasmtime`.

### 2. Planner integration and AST representation

Today `PipelinePlanner` in [`planner.rs`][planner-rs] lowers
`PipelineExpression` nodes from [`data_expressions.rs`][data-exprs] (`Discard`,
`Summary`, `Transform`, `Branch`, and `Output`) into a
`Vec<Box<dyn PipelineStage>>` stored in `PlannedPipeline`.
`PipelineFunctionImplementation::External` in
[`pipeline_expression.rs`][pipeline-expr] is currently resolved only for scalar
functions in `pipeline/expr/planner.rs`.

Under this proposal:

- A dedicated AST node or variant for external pipeline operators would be
  shared across OPL, other expression parsers, and the programmatic DataFrame
  API in [PR #5183][pr-5183].
- When planning a pipeline, `PipelinePlanner` would look up the operator name
  in the registry, pass its static configuration arguments and target
  `RecordType`, check `PipelineStage::supports_exec_on`, and construct the
  stage. Unknown operators, invalid arguments, or unsupported record types fail
  during planning instead of trapping at runtime.
- Any `query-engine` pipeline created inside a standalone `wasm_processor` in
  the future would receive an empty operator registry so recursive
  `WASM -> OPL -> WASM` execution is disallowed initially.

### 3. Selection versus filtering and the `PipelineStage` contract

Today `PipelineStage` in [`pipeline.rs`][pipeline-rs] uses
`#[async_trait(?Send)]` and defines `execute`, `execute_on_attributes`,
`execute_on_metric_data_points`, `supports_exec_on`, `parent_behavior`,
`init_state_for_conditional_branch`, and `clear_state_for_conditional_branch`.

Filtering drops unmatched rows. Selection marks eligible rows for an operator
while preserving unmatched rows unchanged in the same batch.

Today [`ConditionalPipelineStage`][conditional-rs] handles `if` branches by
splitting a batch into disjoint slices, executing child stages on each slice,
and concatenating the results; row order may not be preserved. Separately,
[`id_mask.rs`][id-mask-rs] already provides `IdMask` with `All`, `None`,
`Some(IdBitmap)`, and `NotSome(IdBitmap)` backed by `IdBitmapPool`.

This proposal recommends exposing planner-computed selection masks to
mask-aware stages or to a columnar operator wrapper, rather than hardcoding a
separate standalone `PreparedMetricSelection` abstraction as in
[PR #5221][pr-5221]:

- When the selection mask is empty, the stage returns the input
  `OtapArrowRecords` immediately with zero WASM crossings.
- When the mask selects a subset, logical projection stays separate from
  physical materialization, addressing the feedback on [PR #5223][pr-5223] (now
  split into draft [PR #5245][pr-5245]). Native operators can borrow existing
  Arrow buffers and the selection mask directly. The `WasmPipelineStage`
  adapter materializes only requested columns for selected rows into contiguous
  typed slices, keeping untouched columns shared via `Arc::clone`.
- Delta-encoded OTAP IDs are decoded before predicate evaluation and projection
  so ID lookups stay exact, and timestamp comparisons follow OTAP's
  `Timestamp(ns, "UTC")` representation rather than raw integer zero.

### 4. Input, output, and validity by construction

Each non-empty batch invokes the operator with a single boundary crossing. An
operator declares its required input columns or scalar expressions and output
contract during initialization and planning.

Two columnar output forms are proposed for evaluation:

- **Typed column edits.** An optional `keep` boolean mask plus replacement
  columns aligned one-to-one with the selected input rows. The host maps those
  positions back to original batch row indices, so the guest never selects or
  mutates unselected rows.
- **Parameter columns with a native kernel.** An optional `keep` mask plus
  intermediate parameter columns such as `start_time_unix_nano` and `baseline`,
  paired with a host-side native Arrow kernel that applies the transform, for
  example subtracting `baseline` from `value`.

For string and attribute workloads, [AaronRM/otel-arrow#4][aaron-pr-4] offers
the starting shape: opaque per-call value IDs and sorted, non-overlapping UTF-8
byte-range edits carrying either replacement text or a printable ASCII mask
byte.

To preserve `pdata` validity by construction, the guest never mutates OTAP `id`
or `parent_id` columns and never returns arbitrary `RecordBatch` schemas. On
return, the host enforces all invariants:

- Every returned mask and column vector matches the selected row count.
- Only selected row indices are updated; untouched columns and untouched rows
  stay intact.
- Dropping rows via `keep` runs cascading cleanup backed by `IdBitmapPool`,
  removing orphaned child attributes, exemplars, and empty parent metrics so
  the output remains a valid `OtapArrowRecords` batch without re-validating
  every row.
- `parent_behavior` reports `Preserves` when the parent hierarchy is unchanged
  and `RequiresReindex` whenever edits require reindexing across sibling
  conditional branches.
- For redaction edits, the host retains the non-overlap buffer invariant from
  [AaronRM/otel-arrow#4][aaron-pr-4], rejecting an edit if it cannot prove that
  output buffers do not overlap original string storage of edited columns,
  including unused dictionary entries.

### 5. Shared series identity

Stateful metric operators avoid copying metric names and attributes across the
WASM boundary by indexing on a host-computed 128-bit series identifier.

Today [`identity.rs`][identity-rs] in `temporal_reaggregation_processor` defines
semantic metric stream identity using `AttributeHash([u8; 16])` computed with
`xxh3_128` over attributes sorted by key with type-discriminator prefixes. The
processor key includes resource attributes, scope name, scope version, scope
attributes, metric name, unit, metric type, monotonicity, aggregation
temporality, and data point attributes.

[PR #5223][pr-5223] adds a columnar, dictionary-aware `otap::attr_hash` module
in `otel-arrow-dfe-pdata` whose `MetricIdentityHasher` covers the same logical
fields as [`identity.rs`][identity-rs] (resource attributes, scope name,
version, and attributes, metric name, unit, metric type, normalized
monotonicity, and normalized aggregation temporality), paired with data point
attributes via `mix_series_hash`. Migrating `temporal_reaggregation_processor`
to reuse it is left to a follow-up PR; until then, two differences remain:
`attr_hash.rs` sums per-entry mixed hashes with wrapping 64-bit addition into
`[u64; 2]` and digests all metric fields into 128 bits instead of sorting keys
into one `xxh3_128` call with raw string slices on `ScopeId` and `MetricId`,
and it hashes CBOR `Map` and `Slice` values whereas [`identity.rs`][identity-rs]
currently skips `Array` and `KeyValueList` attributes. Before exposing a shared
series identifier across callers, reconcile those differences so one canonical
implementation backs `temporal_reaggregation_processor`, a future OPL
`series_id()` `ScalarUDF`, and WASM operators alike.

### 6. Illustrative WIT interface and synchronous WASI P2

The snippet below illustrates the shape of a synchronous columnar operator
interface added alongside the existing async `processor` interface in
`otel:otap-dataflow-plugin`. Exact names and payload types are not frozen.

```wit
package otel:otap-dataflow-plugin@0.3.0;

interface operator {
    record number-point-input {
        series-id-lo: list<u64>,
        series-id-hi: list<u64>,
        time-unix-nano: list<u64>,
        // Nullable value vectors represented with explicit validity masks
        // or parallel typed lists; exact encoding decided in prototype.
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

A synchronous WASI P2 export is proposed for the first milestone for three
reasons:

- Today [`plugin.wit`][plugin-wit] uses `async func` with `wasi:cli@0.3.0` and
  `wasi:clocks@0.3.0`, which limits guests to WASI P3 async toolchains. Sync
  WASI P2 works today across Rust, Go, TinyGo, C, and Zig.
- In prototype [PR #5193][pr-5193], Wasmtime P3's `run_concurrent` fiber stack
  was small enough to trip `pest_stack_guard` during OPL parsing.
- In `query-engine`, `PipelineStage` and `ExecutionState` are `!Send`, while
  Wasmtime's `Store<HostState>` requires `Send + 'static`. A single-crossing
  sync operator does not call back into `query-engine`, so no `!Send`
  query-engine state needs to live inside `Store<HostState>`.

### 7. State management, threading, and lifecycle

Because `otap-dataflow` uses a thread-per-core architecture, each planned
`WasmPipelineStage` owns one instantiated WASM operator on its worker thread.
Per-series or algorithmic state lives inside that instance's linear memory
across batches with no cross-thread synchronization.

This stage does not guarantee cross-core series affinity. Operators that need
every point of a series on the same core require externally guaranteed affinity,
such as upstream sticky routing or a single-core pipeline, or keyed worker
routing across cores. `partition_processor` alone is insufficient because it
only splits batches and attaches a partition header without routing series to a
specific worker core. Without series affinity, different cores maintain
independent per-series state for the same stream.

An operator instance initializes once when the stage is planned, handles
zero-or-more `apply` calls, and drops when the pipeline shuts down or
reconfigures. Inside a conditional branch, each operator instance sees only the
rows routed to that branch; `init_state_for_conditional_branch` and
`clear_state_for_conditional_branch` handle only batch-local hooks and do not
share linear memory across sibling instances.

[`ExecutionState`][state-rs] already carries per-batch metadata, `!Send`
extensions, and `ExecutionCounters`, which currently tracks `filtered`. Rows
dropped by an operator update those counters before the stage returns so node
telemetry remains accurate.

### 8. Resource limits, security, and failure semantics

`WasmPipelineStage` reuses the existing capability limits in
[`plugin.wit`][plugin-wit] and `otel-arrow-dfe-wasm-host`:

- No ambient filesystem, sockets, random, or network access.
- Read-only plugin configuration and rate-limited, bounded `log` and
  `counter-add` helpers, capped at 16 distinct counter names of at most 256
  bytes each.
- Per-call budget for newly allocated Arrow buffers set to the larger of 1 MiB
  or 8x the input's retained Arrow bytes.
- Execution guard defaulting to `ExecutionGuard::Fuel`, with opt-in
  `ExecutionGuard::Epoch` tracked independently in [PR #5222][pr-5222] to cut
  roughly 20 percent cold-start overhead. Sharing an epoch ticker or Wasmtime
  `Engine` across cores is deferred to a follow-up to `#5222`.

One existing limit requires explicit handling. [`plugin.wit`][plugin-wit]
enforces a 16 KiB encoded-input budget per canonical lift, including exported
results. A vectorized batch of 1,000 rows carrying several `u64` columns easily
exceeds 16 KiB, which is why [AaronRM/otel-arrow#4][aaron-pr-4] stages edits in
chunks via `add-value-edits`. The adapter must either slice large batches into
fixed chunks that fit the existing lift budget or configure a separate
host-owned payload budget for columnar operator calls.

Sensitive payload access follows [AaronRM/otel-arrow#4][aaron-pr-4]: reading
raw log or attribute strings requires an explicit node-level host setting that
plugin configuration cannot grant.

Failure handling is fail-closed, with a clear split between node-fatal errors
and per-batch rejections. Traps, execution-guard exhaustion, and host-invariant
violations poison the WASM instance and return a fatal stage error so the
hosting processor terminates the node instead of re-entering a damaged
instance.

Today `transform_processor` propagates every `query-engine` error as a
node-fatal `EngineError::ProcessorError`, which exits the engine receive loop.
To keep clean `operator-error` results from stopping subsequent batches, this
proposal adds a distinct batch-rejection error variant in `query-engine` that
the hosting processor catches explicitly.

On batch rejection, the hosting processor clears any buffered routed outputs,
forwards nothing downstream so unredacted or partial data never leaks, records
a failure metric, sends an upstream NACK instead of an ACK, and returns
`Ok(())` to continue processing later batches:

- `invalid-config` fails pipeline startup during planning and never reaches
  per-batch execution.
- `invalid-input` and `failed` emit a permanent `NackMsg::new_permanent` so
  upstream does not replay a rejected batch.
- `state-limit-exceeded` emits a retryable `NackMsg::new` so upstream can retry
  after capacity frees up through eviction or TTL expiry.

Hosting processors that do not handle batch rejection fall back to the existing
node-fatal error path. No host batch handles may be retained across calls.
Guest linear memory stays bounded by Wasmtime store limits; per-series
eviction, such as a max-entry cap or TTL, is enforced inside the operator
against that memory cap.

## Drawbacks

- Adds a new operator registry trait, AST extension, and optional mask contract
  to `otel-arrow-dfe-query-engine`, plus another WIT interface to maintain.
- Supporting synchronous WASI P2 operators alongside the existing asynchronous
  WASI P3 `processor` world increases Wasmtime linker and SDK complexity until
  the two worlds converge.
- Exposing parallel typed columns forces extension authors to write
  column-oriented loops instead of working with row-oriented OTLP objects.
- Copying selected columns into WASM linear memory still adds overhead compared
  with in-place native Rust code, especially for wide string payloads.
- Keeping state inside per-core WASM linear memory means state does not survive
  restarts, live reconfiguration, or instance poisoning, and requires external
  affinity or keyed worker routing when series affinity is required.

## Rationale and alternatives

- **WASM processor calling OPL only, as in [PR #5193][pr-5193].** Requires 3
  crossings per batch, ran slower in steady state at 201.8 us versus 166.8 us,
  exposes a `pdata` handle to the guest, and needs a thread-local bridge for
  `!Send` query-engine plans inside Wasmtime's `Store<HostState>`. Kept as a
  complementary future path for processors that need custom routing.
- **Standalone Track C WIT with typed filter structs, as in
  [PR #5173][pr-5173].** Achieved the fastest passthrough at 3.99 us, but
  duplicates predicate parsing and expression evaluation already provided by
  `query-engine` as soon as filters grow beyond one signal.
- **Processor-specific host kernels, Track A in [PR #5171][pr-5171].** Couples
  the host ABI to individual processors and still ran slower than native.
- **OTLP protobuf copy-in, Track B in [PR #5171][pr-5171].** Language-neutral,
  but ran 22x to 41x slower than native because it discards OTAP's columnar
  layout.
- **Full stateful OPL.** Adding grouping, reductions, and windows to OPL
  remains worthwhile long term, but takes far more language and engine design
  upfront and still cannot run arbitrary custom logic such as proprietary
  redaction or custom parsers.
- **DataFusion-only `UserDefinedLogicalNode` or `ScalarUDF`.** Fits pure scalar
  functions, whereas `query-engine` coordinates multi-table `OtapArrowRecords`
  with parent-child IDs through `PipelineStage`.
- **Not doing this.** Forces every stateful or custom transformation to either
  wait for upstream native Rust inclusion or pay protobuf serialization and
  ad-hoc WIT maintenance costs.

## Prior art

- [#2973][issue-2973] and [#3227][issue-3227] by [@AaronRM][aaronrm] (Aaron
  Marten) define the binary-plugin epic, the four design goals, the
  valid-OTel-data constraint, and the initial `otel:otap-dataflow-plugin` WIT
  package layout, including `initialize` lifecycle hooks and OTel-semantic
  kernels.
- [AaronRM/otel-arrow#4][aaron-pr-4] by [@AaronRM][aaronrm] prototypes string
  value selection and editing for logs over `plugin.wit`, introducing
  host-compiled regex prefilters, node-level `allow_log_value_access`, chunked
  edit staging for the 16 KiB lift budget, UTF-8 byte-range replacements, and
  non-overlap buffer verification.
- [PR #5171][pr-5171], [PR #5173][pr-5173], [PR #5193][pr-5193], and
  [PR #5194][pr-5194] explored Track A, B, and C, `WASM -> OPL`, and
  `OPL -> WASM` on `metric_start_time`.
- [PR #5183][pr-5183] prototypes a programmatic DataFrame API in `query-engine`
  that compiles directly to `PipelineExpression`.
- [`identity.rs`][identity-rs] implements semantic metric stream identity in
  `temporal_reaggregation_processor` using 128-bit `xxh3_128`.
- `transform_processor` and `partition_processor` already reuse
  `otel-arrow-dfe-query-engine` outside a single language frontend.
- SQL versus DataFusion separates declarative query syntax from a reusable
  columnar execution engine, and the WebAssembly Component Model separates
  synchronous WASI P2 exports from WASI P3 async components.

## Unresolved questions

### Resolve before RFC merge

1. **Selection masks versus branch splitting.** Should `PipelineStage` take an
   optional selection mask directly, or should a wrapper stage evaluate masks
   without splitting and reordering rows the way `ConditionalPipelineStage`
   does today?
2. **Native-kernel arithmetic benchmark.** Does `metric_start_time` emitting a
   keep mask, start timestamps, and baselines for native Arrow kernels beat
   performing subtraction inside WASM once kernel dispatch and allocation are
   measured?
3. **String and attribute ABI.** Should numeric columnar updates and
   byte-range string edits from [AaronRM/otel-arrow#4][aaron-pr-4] share one
   `operator` interface, or live in separate typed operations?
4. **Chunking versus lift budget.** Should `WasmPipelineStage` slice batches to
   stay under the 16 KiB canonical lift budget, or configure a dedicated
   columnar payload budget?
5. **AST and OPL syntax.** Which `DataExpression` or `TransformExpression`
   variant represents external operators, and what OPL argument syntax and
   DataFrame builder method should construct it?
6. **Shared parent attributes.** How should scope-level and resource-level
   attribute edits, which affect every record sharing the attribute, be
   declared and reflected in `parent_behavior`?
7. **Series identity parity.** Confirm digest representation,
   `Array`/`KeyValueList` handling, and missing-value defaults when migrating
   [`identity.rs`][identity-rs] onto the columnar hasher in
   [PR #5223][pr-5223].
8. **Drop counter accounting.** Should rows dropped by an operator increment
   `ExecutionCounters::filtered` or a new counter field?

### Out of scope for follow-up work

1. Full `WASM processor -> query engine` integration for multi-port routing.
2. Pure scalar WASM UDFs inside OPL expressions.
3. Asynchronous WASI P3 operator exports.
4. Sharing an epoch ticker or Wasmtime `Engine` across cores, tracked as a
   follow-up to [PR #5222][pr-5222].
5. Cross-core state sharing, checkpointing, or migration across live
   reconfiguration.
6. Receiver, exporter, and extension plugin worlds.

## Future possibilities

- Promote widely used WASM operators into first-class native OPL or
  `query-engine` stages once their semantics stabilize in practice.
- Expose the reconciled series identity helper as a native OPL `series_id()`
  `ScalarUDF` usable from expressions and operators alike.
- Add vectorized, pure WASM UDFs reusing the same synchronous WASI P2 runtime,
  budgets, and registry.
- Add `WASM processor -> query engine` reusing the same columnar projection and
  mutation helpers, paired with the DataFrame API from [PR #5183][pr-5183] so
  OPL stays optional.
- Track the related foundation PRs alongside this RFC: [PR #5221][pr-5221] is
  closed, [PR #5222][pr-5222] and [PR #5223][pr-5223] (scoped to `attr_hash.rs`)
  are open ready-for-review PRs, and `number_points.rs` is split into draft
  [PR #5245][pr-5245] (stacked on `#5223`) to fold, adjust, or retire once the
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
