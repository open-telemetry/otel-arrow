# `otel-arrow-dfe-policy-engine`

Pure-Rust columnar telemetry policy evaluation engine for OTAP
`OtapArrowRecords` log batches (tracked in [issue #4726][i4726] and
[issue #4718][i4718]).

> **Work in progress:** This crate implements the policy data model, policy
> compilation and validation, columnar predicate evaluation, log filter
> orchestration, and 4-stage log transforms for first-class record fields and
> flat log attributes (`PolicyEngine`). Nested CBOR `LogAttribute` and
> `body_field` transforms, Criterion benchmarks, and pipeline processor
> integration are not yet wired up.

## Implemented

- Data model from [open-telemetry/opentelemetry-proto#865][proto865]
  (`opentelemetry.proto.policies.v1development`) for `LogFilterPolicy` and
  `LogTransformPolicy`, including all 9 spec predicates (`exists`, `equals`,
  `glob`, `gt`, `gte`, `lt`, `lte`, `contains`, and RE2-compatible `regex`)
  and all 4 log transform stages (`rename`, `add`, `remove`, `redact`).
- RE2-compatible regular expression validation (bounded to 4 KiB source length,
  nesting depth 64, 256 KiB NFA size, and 64 KiB hybrid DFA cache),
  non-exponential (`O(|P| * |T|)`, linear in text length for fixed pattern
  length) `glob` matching, and exact `i64`/`f64` numeric comparison.
- Lazily allocated dense bitset (`DenseBitset`) with bounded scratch buffer
  pooling (`BitsetBufferPool`) and Apache Arrow `BooleanArray` / `NullBuffer` /
  `BooleanBuffer` interop.
- Per-field required n-gram inverted index (`FieldStringIndex`) backed by
  `aho-corasick` (`MatchKind::Standard`) with HIR/glob n-gram extraction and
  monotonic generation-stamped scan scratch buffers (`StringScanScratch`).
- Columnar OTAP `OtapArrowRecords` accessors (`LogsBatchView`, `ParentIdColumn`,
  `extract_anyval`, and `filter_otap_logs_by_bitmap`) reusing `pdata`'s
  `MaybeDictArrayAccessor` and `ByteArrayAccessor`, plus a zero-copy streaming
  RFC 8949 CBOR reader with depth-bounded validation and map-entry slicing.
- Columnar predicate kernels backed by `arrow-ord` (`arrow_ord::cmp`) for
  `AnyValue` typed scalars, `logs.body` existence, root string existence,
  `SeverityNumber` (treating `0` as absent), and fixed-size `TraceId`/`SpanId`
  columns with IEEE-754 `NaN`/`-0.0` and exact `i64`/`f64` precision.
- Atomic policy compilation (`PolicyEngine::compile`) with canonical predicate
  deduplication, per-policy compile error isolation, and order-independent
  duplicate policy ID rejection.
- Per-field columnar evaluation (`field_eval`) across root log fields,
  structured `logs.body`, and `LogAttrs`/`ResourceAttrs`/`ScopeAttrs` using
  dictionary memoization, a 20% selectivity gate for attribute tables,
  single-pass CBOR array streaming (`visit_cbor_path_status`), and per-policy
  fail-open `CborReadError` tracking (including under `negate: true`).
- Filter orchestration (`PolicyEngine::evaluate` and
  `PolicyEngine::evaluate_filter`) with `ACTION_KEEP` overriding `ACTION_DROP`,
  compact resource/scope ID-space conjunctions, short-circuit evaluation,
  reusable `EvaluationScratch`, and exact `PolicyMatchStats` (`hit`/`miss`).
- Masked 4-stage log transforms (`1. Rename -> 2. Add -> 3. Remove -> 4.
  Redact`) for first-class `RecordField` targets (`body`, `severity_text`,
  `severity_number`, `event_name`) and flat 1-segment `LogAttribute`s, sorted
  globally by ascending `Policy.id`, with pre-transform matcher evaluation
  across all log, resource, scope, and structured-body fields, lazy sparse
  overlay editors (`BodyEditor`, `RootStrEditor`, `RootSevNumEditor`,
  `FlatAttrsEditor`) backed by `pdata` adaptive dictionary-preserving builders,
  byte-for-byte preservation of untouched CBOR `Map` / `Slice` payloads, RE2
  capture-group redaction expansion bounded by
  `MAX_REDACTION_EXPANSION_BYTES`, and fail-open runtime semantics.
- No C/C++ dependencies added by the policy matcher itself, relying only on
  crates already in `rust/otap-dataflow/Cargo.lock` (`otel-arrow-dfe-pdata`
  transitively enables `arrow-ipc` and `tonic`'s workspace `zstd` features /
  `zstd-sys`).

## Not Yet Implemented & Limitations

- **Nested CBOR & `body_field` log transforms**: Mutating multi-segment
  `LogAttribute` paths (`path.len() > 1`) or `BodyField` targets is not yet
  implemented; transform policies targeting them are rejected atomically at
  compile time and kept inert (untouched CBOR `Map`/`Slice` attributes and
  bodies are preserved byte-for-byte, and filter/transform matchers already
  evaluate nested CBOR paths).
- **Unsupported policy types**: Per `policy.md` ("Conformance"),
  `MetricFilterPolicy`, `SpanSamplingPolicy`, and `Policy.custom_policy`
  (`CustomPolicy`) are modeled for compile-time rejection rather than
  evaluation in this log-only engine.
- **Wire decoding**: Protobuf binary/JSON wire deserialization (`PolicySet`,
  unknown wire field/enum rejection, and `google.protobuf.Any` unpacking) is
  handled by the caller/config layer; this crate consumes typed Rust `Policy`
  structs directly.
- **Deferred model & table codegen (tracked in [#4726][i4726])**: Policy model
  structs (including `Policy.labels`, currently limited to scalar values rather
  than structured `AnyValue`) are hand-written until
  [open-telemetry/opentelemetry-proto#865][proto865] merges and `xtask`
  proto codegen replaces them; `RE2_UNICODE_GROUPS` is also maintained statically
  until codegen from a pinned RE2 revision is added.

[i4726]: https://github.com/open-telemetry/otel-arrow/issues/4726
[i4718]: https://github.com/open-telemetry/otel-arrow/issues/4718
[proto865]: https://github.com/open-telemetry/opentelemetry-proto/pull/865
