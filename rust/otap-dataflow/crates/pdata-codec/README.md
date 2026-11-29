# PData codecs

This crate is currently pre-1.0. Its public API may evolve between minor
releases.

This crate defines the extension boundary between independently decodable byte
formats and native OTAP Arrow records in the OTel Arrow Dataflow Engine.

Codecs describe an encoded representation, register immutable factories at link
time, and keep mutable decoder, encoder, or batcher state inside one pipeline
runtime. A payload carries only its encoding identity, signal, bytes, and cached
metadata; it never owns a codec instance.

Operators: see the [codec user guide](../../docs/codecs.md) for available
encodings, optional codec bindings and named configurations, inheritance, and pass-through
limitations. This README describes the developer extension contract.

## Architecture overview

![PData forwarding, views, conversion, batching, and codec lifecycle][codec-diagram]

[codec-diagram]: assets/pdata-codec-framework.png

The four paths are alternatives selected by the consumer, not sequential
pipeline stages:

- **Unchanged forwarding (blue):** a matching output encoding forwards the
  original shared bytes without decoding, re-encoding, or creating a codec
  instance. This guarantee does not apply to merge/split operations.
- **Read-only view (teal):** `AcceptedEncodings` selects direct byte borrowing.
  Existing OTAP records are borrowed; other encodings decode to temporary OTAP
  records without changing the original payload.
- **On-demand conversion (orange):** decode to native OTAP when processing
  requires records, then encode if the output requires an encoded format.
  Already-native input skips decoding.
- **Codec-aware batching (purple):** `BatchPlan` selects codec-native merge/split
  or native OTAP batching, including item-based fallback. Outputs carry input
  ranges for delivery tracking; the processor retains contexts and owns Ack/Nack.
  Encoded batching can create new buffers and instantiate a reusable batcher
  without materializing OTAP. See [batching flow](#batching-flow) and
  [input-range ownership](#input-ranges-and-delivery-ownership) for details.

The lower band shows codec registrations, registry validation, and the pipeline
service that lazily creates and reuses decoder, encoder, and batcher instances.
Nodes access that service through effect handlers; stateless item counters do
not require an instance.

The `syslog-batch` and `syslog-in-json` codecs are available when the `syslog-cef`
feature of `otel-arrow-dfe-pdata-codec` is enabled. The syslog/CEF receiver and
Kafka enable this feature transitively; direct codec consumers do not need to
link the receiver.
Native OTAP is the common processing representation, not a registered byte codec.

## Design model

- `PdataEncoding` is the stable identity used by configuration and diagnostics.
  Put incompatible format versions and intrinsic compression in that identity.
  HTTP and gRPC compression remain transport properties.
- `CodecMetadata` declares the signals supported by an encoding and optional
  descriptive metadata.
- `CodecRegistration` supplies decoder, encoder, item-counter, and native
  batching capabilities. A codec may be decode-only or encode-only. A decoder
  must provide an item-counter capability. If counting needs prepared
  configuration, it may return `None` to retain an unknown count until
  materialization; never substitute document count for selected-record count.
  Native item batching also requires a counter, including for encode-only codecs.
- `CodecRegistry` distinguishes encoding identities from implementation IDs.
  Duplicate implementation IDs and conflicting distribution defaults fail
  deterministically. Pipeline bindings select implementations without changing
  byte compatibility.
- `CodecService` creates mutable implementations lazily and reuses them within
  one pipeline runtime. Payload admission and matching-format forwarding do not
  instantiate a codec.
- `AcceptedEncodings` identifies the resolved encodings a read-only node can
  inspect directly. Obtaining a `PdataView` borrows these bytes or existing
  native records; other encodings are decoded to native OTAP.
- Native OTAP remains the mutable processing representation and the fallback
  intermediate for conversion between different encodings.

Every encoded payload must be independently decodable. Stream-relative state,
such as a dictionary shared across batches, is not a pdata encoding unless each
payload contains everything needed to reconstruct that state.

Receivers may attach `DecodeContext` through
`EncodedPdata::with_decode_context`. `DecodeContext::with_receipt` preserves the
observation timestamp and local year from one receipt instant. Both remain
inline, without per-message allocation, in an 80-byte payload on 64-bit targets.
Clones, failure recovery, native fallback views, and cooperative materialization
retain this context. Implementations needing it override `decode_with_context`
and `start_decode_with_context`; legacy decoders continue using their existing
methods. Byte-only `decode_parts` and `view_parts` have no receipt context.
An `EncodedView` exposes the context separately from its unchanged bytes.

`selector::CompiledSelector` provides a format-independent, bounded subset of
root, nested-field, and array-iteration selectors. Format adapters enforce
container types and typed extraction while traversing; the JSON syslog adapter
does so incrementally without building an intermediate document tree.

```mermaid
flowchart LR
    extension["Codec extension crate"]
    linked["Link-time registrations"]
    registry["Validated CodecRegistry"]
    services["PipelineRuntimeServices"]
    service["Shared CodecService"]
    decoder["Lazy decoder state"]
    encoder["Lazy encoder state"]
    batcher["Lazy batcher state"]

    extension -->|"register_pdata_codec!"| linked
    linked --> registry
    registry --> services
    services --> service
    service --> decoder
    service --> encoder
    service --> batcher
```

Receivers, processors, and exporters in one pipeline receive clones of the same
runtime-services handle. The registry is immutable after validation, while the
service creates only the mutable codec state that the pipeline actually uses.

### Direct borrowing and accepted encodings

`PdataPayload::encoded_view()` borrows the existing encoding identity, signal,
and bytes together, or returns `None` for native OTAP. It performs no registry
lookup, codec creation, validation, decoding, buffer cloning, or allocation.
The consumer must check the encoding and signal before interpreting the bytes.
An `EncodedView` guarantees that bytes are available, not that their content is
valid or that the consumer accepts them.

Use `AcceptedEncodings` when a consumer supports selected encodings directly
but also needs native fallback. It selects encodings for direct access, not an
input whitelist: encodings absent from the set are decoded to owned native OTAP,
rather than rejected. Already-native records are always borrowed. An empty set
requires native OTAP access for every input. Borrowed encoded views do not
validate their content.

Resolve and reuse the set through the effect handler:

```rust,ignore
let accepted_encodings =
    effect_handler.resolve_accepted_encodings(&[PdataEncoding::OTLP])?;
let view = effect_handler.view(payload, &accepted_encodings).await?;
```

### Owned native access and delivery ownership

Nodes use `PdataEffectHandlerExtension` from the OTAP crate to obtain owned
native records through pipeline-managed codecs. Choose the operation according
to who owns delivery context and whether processing needs original-input recovery:

| Operation | Use when | Successful result |
| --- | --- | --- |
| `materialize_otap(pdata)` | Context and records should remain together | `OtapArrowPdata` |
| `materialize_otap_payload(payload)` | The caller already manages context separately | `OtapArrowRecords` |
| `prepare_otap_work(pdata)` | Working records and delivery ownership must be independent | `(PdataDelivery, OtapArrowRecords)` |
| `update_otap(pdata, update)` | A synchronous, fallible update needs recovery bookkeeping | `(OtapArrowPdata, R)` |

Materialization consumes its input and decodes only when necessary. Already-native
records move directly without creating a codec. Decode failures return the exact
original input for the caller to Nack or retry. Successful ordinary
materialization retains no original snapshot for subsequent processing failures.

`prepare_otap_work` retains a shallow snapshot before conversion only when
`RETURN_DATA` requires recovery after processing. `update_otap` uses that same
retention policy around its synchronous callback. Async algorithms instead keep
the delivery owner from `prepare_otap_work` across their awaits; no codec borrow
survives into the algorithm.

`PdataDelivery` is an inline, non-`Clone`, `#[must_use]` owner of delivery context
and conditionally retained input. `with_payload` attaches an output to the
context; `into_pdata` constructs a message for Ack/Nack with retained input, or
an empty payload of the original signal when none was retained. Neither method
sends anything, and dropping the owner does not acknowledge automatically.

`OtapPdata::into_work()` separates delivery ownership from a working payload
without materializing it. `OtapPdata::into_delivery()` transfers an already-used
input into delivery ownership without cloning, retaining or discarding its
payload according to `RETURN_DATA`.

## Configuration and implementation lifecycle

The optional `codecs` section contains `bindings` and reusable `configurations`.
The configuration crate resolves scope inheritance without depending on concrete
codecs. `PipelineRuntimeServices` supplies the resulting `ResolvedCodecsConfig`
to `CodecServiceBuilder::with_configuration`. `build()` validates bindings and
prepares immutable factories; it returns an error for invalid settings.
Node construction receives the selected immutable registry through
`PipelineContext`, so batching plans use the bound implementation's capabilities.
Only effect handlers access mutable instances. No YAML parsing or
configuration-name resolution happens per message.

Inline bindings provide one-off settings and may use the distribution's default
implementation. Named definitions select an implementation explicitly and allow
settings to be reused; both forms have the same pipeline-local lifecycle. They
are not per-node overrides. See the [binding choices and runnable example](../../docs/codecs.md#named-configurations).

`CodecRegistry::resolve_encoding` recognizes canonical byte identities and the
legacy OTLP alias without choosing an implementation. Configuration parsers use
it before pipeline bindings are applied. Implementation selection remains in
`CodecRegistry::resolve`; native OTAP and node-owned batching settings stay
outside encoding-name lookup.

```mermaid
flowchart LR
    linked["Linked registrations + distribution defaults"] --> registry["Validated registry"]
    scopes["Optional bindings + named configurations"] --> resolved["ResolvedCodecsConfig"]
    registry --> prepared["Startup validation + prepared factories"]
    resolved --> prepared
    prepared --> service["Pipeline-local CodecService"]
    service -->|"First use"| instances["Lazy decoder / encoder / batcher"]
```

Use `.with_implementation("vendor.codec")` to give registered code a stable ID
separate from its encoding. Omission uses the encoding name for simple unique
extensions. `.with_default_for_encoding()` declares a distribution default when
several implementations support compatible bytes. Multiple defaults are rejected;
without a default an explicit binding is required. Registration order has no
precedence. Alternatives must preserve the encoding's item-count contract and
byte semantics; changing incompatible representation semantics needs a new
encoding identity. Operation/signal support is checked against the selected
implementation.

### Preparing implementation-specific options

A registration may supply `.with_preparer(prepare)`:

```rust,ignore
fn prepare(
    config: &otel_arrow_dfe_config::codecs::CodecConfiguration,
) -> Result<std::sync::Arc<dyn PreparedCodecFactory>, CodecError> {
    // Deserialize config.options into this implementation's typed settings.
    // Reject unknown fields and invalid combinations without logging values.
    // Own immutable resources here; create mutable instances only on first use.
    todo!()
}
```

`PreparedCodecFactory` can override decoder, encoder, and batcher creation. Its
default methods delegate to the registered native factories. Common decode
policy and per-output `EncodePolicy` are passed to these methods. The preparation
hook must not create mutable instances, decode telemetry, or retain telemetry.
The built-in preparation rejects all custom options. Unused named definitions
are validated, but never create mutable codec state.

`allows_encoded_forwarding()` defaults to false for custom prepared factories:
output options may require rewriting already-compatible bytes. Opt in only when
forwarding satisfies every output setting. Size limits still apply. The built-in
factory permits forwarding. Borrowed-view and format matching compare encoding
identity, not configuration names or implementation pointers.

In-process topics use the publisher's decoder binding to materialize records
before publication. A codec registration can opt into forwarding encoded pdata
with `with_cross_pipeline_forwarding()` when the bytes and attached metadata
determine the records for every decoder configuration. The topic exporter
forwards the original buffer when all linked decoders for that encoding and
signal opt in, including when the publisher selects an encode-only binding.
The built-in `otlp-bytes` and `syslog-batch` decoders opt in.

Decoder authors must honor `Strict`; `BestEffort` permits, but does not require,
a relaxed parser. Select strategies when creating instances rather than branching
per field. The runtime keeps the exact original bytes for recovery; repeated
failures must not poison codec state. Changing selected configuration redeploys
the pipeline rather than mutating live instances. Instances are never shared
between pipelines, even for the same named configuration.

Admission, matching forwarding, and borrowed encoded views do not invoke a
decoder. Counters and native batchers have their own validation contracts and
must preserve encoding-wide counts independently of configuration. Native OTAP
movement remains direct. Transport settings and batch thresholds stay node-owned.

### Future WASM implementations

Prepared factories can own immutable compiled resources, keeping configuration
and mutable state out of payloads. This is a preparation boundary, not a WASM
loader or guest ABI. WASM support will need versioned interfaces, bounded input,
output and execution, host-capability restrictions, trap recovery, and a decision
about guest-backed counting. The current counter is still a native stateless
function. Ordinary codec operations run synchronously under the runtime lock;
owned incremental decode jobs release it before yielding. Prepared factories
can create either kind of decoder. Future asynchronous calls must also release
service access before suspension.

Registrations currently remain linked/static. Runtime-loaded metadata will need
registry-owned lifetimes rather than leaked static references. Module discovery,
loading, and resource policy must be explicit and separate from bindings; no
module paths or WASM fields are accepted by the built-in configurations today.
No zero-copy guest/host conversion or asynchronous execution is implied.

For new codecs, run the conformance harness with strict malformed input and test
both modes where relevant. Also cover invalid options, lazy instance creation,
independent pipeline state, configured output forwarding/rewrite behavior, and
recovery after failures. Benchmark strict and best-effort conversion separately.

## Implement a codec

Implement `PdataDecoder` to convert complete encoded batches to native OTAP.
Implement `PdataEncoder` when exporters may produce the format. Stateful
implementations can retain bounded scratch memory because factories create one
instance lazily per pipeline runtime.

Decoder implementations must:

- Treat the input as untrusted and return `CodecError` instead of panicking.
- Use `CodecError::invalid_input` for malformed bytes or input that exceeds
  decoder limits. The topic exporter reports these as permanent client refusals.
- Preserve the signal supplied by the caller.
- Recover after an error so the same instance can decode a later valid batch.
- Avoid retaining input `Bytes` in the decoder instance. An owned incremental
  job may share them until completion or cancellation; the engine preserves the
  original message for Nack or retry.

Encoder implementations must produce complete, independently decodable output.
The basic `encode` method returns owned `Bytes`. An encoder with reusable scratch
storage can override `prepare_encode`. A synchronous consumer can borrow the
prepared bytes, while an asynchronous sender calls `EncodeOutput::into_bytes`
before `.await` to detach ownership from codec state.

## Execution and asynchronous ownership

Ordinary codec decoder and encoder methods execute synchronously while the
pipeline-local codec service has exclusive access to the selected instance.
The incremental decode path releases that access before yielding:
`start_decode` returns completed records or an owned `PdataDecodeJob`, which
retains one builder until the entire batch succeeds. The effect handler supplies
Tokio-aware scheduling; a self-waking future alone may delay I/O under
`LocalSet`.
Only incremental jobs allocate a job object; native and synchronous paths do
not. Prepared output may borrow an encoder's scratch buffer only during a
synchronous callback. `EncodeOutput::into_bytes` detaches the output before an
asynchronous transport send; it does not offload or make the encoder itself
asynchronous.

The node-facing `PdataEffectHandlerExtension` operations are asynchronous so a
future execution layer can offload work without changing every node API. Their
implementations run ordinary codecs synchronously, but can drive incremental
decoding with bounded work segments on that same runtime thread. This does not
offload CPU work or make synchronous encoding cooperative.

See the engine's [runtime responsiveness guidance](../../docs/async-best-practices.md#runtime-responsiveness)
for work budgets, cancellation, backpressure, and full-engine validation.

A non-incremental decoder, encoder, or batcher can still block its caller. The
engine service boundary is the intended integration point for a future bounded
executor: fast codecs can remain inline, while codecs explicitly classified as
blocking can receive owned inputs and return owned outputs through offloaded
work. That execution policy is not part of the current codec contract.

```mermaid
flowchart LR
    bytes["Encoded Bytes"] --> admit["Admission"]
    admit --> need{"Consumer capability"}
    need -->|"Forward same encoding"| forward["Original Bytes"]
    need -->|"Accept encoded view"| view["Borrowed EncodedView"]
    need -->|"Require native records"| decode["Decode"]
    need -->|"Batch"| plan["BatchPlan"]
    plan -->|"Native codec support"| batches["Encoded batches"]
    plan -->|"OTAP fallback"| decode
    decode --> otap["Native OTAP"]
    otap --> encode["Prepare encoded output"]
    encode -->|"Synchronous use"| scratch["Borrow scratch"]
    encode -->|"Send after await"| detach["Detach owned Bytes"]
```

## Register a codec

Declare static metadata and build a registration with only the capabilities the
format supports:

```rust,ignore
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_pdata_codec::{
    CodecMetadata, CodecRegistration, PdataEncoding, register_pdata_codec,
};

const EXAMPLE_ENCODING: PdataEncoding = PdataEncoding::new("example-v1");

static EXAMPLE_METADATA: CodecMetadata = CodecMetadata::new(
    EXAMPLE_ENCODING,
    &[SignalType::Logs],
)
.with_format_version("1");

register_pdata_codec!(
    EXAMPLE_CODEC,
    CodecRegistration::new(&EXAMPLE_METADATA)
        .with_decoder(|policy| match policy.validation() {
            DecodeValidation::BestEffort => Box::new(ExampleDecoder::best_effort()),
            DecodeValidation::Strict => Box::new(ExampleDecoder::strict()),
        })
        .with_item_counter(count_items),
);
```

Decoder factories receive the pipeline decode policy once, when the lazy
pipeline-local instance is created. `BestEffort` permits a faster parser that
may not discover malformed fields it does not visit. `Strict` must reject
malformed content anywhere in the encoded batch. A codec without a useful
relaxed implementation can return the same strict decoder for both policies.

The built-in OTLP codec uses allocation-free borrowed protobuf views in
best-effort mode. Those views validate outer framing, but their nested
iterators currently cannot distinguish malformed content from normal
exhaustion. Strict OTLP decoding therefore uses Prost to validate the complete
nested message before Arrow conversion. Encoded pass-through performs no
decoding or validation under either policy.

The function-style macro is intentionally thin. It hides the link-time inventory
and required unsafe-lint exemption, so an extension crate does not need a direct
`linkme` dependency. The typed const builder remains the source of registration
options and compiler diagnostics instead of being duplicated in a custom macro
syntax. A procedural attribute macro would require another crate and generated
code without improving this contract.

Registration and duplicate-name policy belong to the registry, not the macro.
Registration order is not a precedence mechanism. Implementation IDs are unique;
encoding defaults and explicit bindings determine selection independently of link
order.

A stateless item counter is required for every registration with a decoder or
native item batching. Return `None` when malformed bytes cannot be counted; zero
means the payload was inspected and contains no primary-signal items. Payloads
cache successful counts, keeping an unavailable count distinct from zero. Count
caches are codec-owned; receivers and processors cannot inject arbitrary counts.

### Construct batches without recounting

When a codec builds bytes from individual messages, its builder already knows
the count. Return an opaque type implementing `EncodedPdataBatch`, with private
bytes and count fields, then let the receiver call `codec.admit_built(batch)`.
The syslog codec's `SyslogBatchBuilder` and `SyslogBatch` demonstrate this path.

`admit_built` checks the encoding identity, decoder support for the signal, and
count range. It moves the buffer and caches the count without invoking the
counter or decoder, copying bytes, or allocating another envelope. This is a
static extension interface; it does not add mutable codec state or a registry
factory. The ordinary payload count setter remains private.
Knowing the count does not validate record contents or bypass the selected
decoder when a consumer requests OTAP.

The codec must guarantee independently decodable bytes and a count consistent
with its registered counter. This is a trusted extension contract, like the
counter itself, not a proof against a faulty codec implementation. Test the
builder against the counter and decoder, including rejected input and empty
batches. Keep constructors that accept arbitrary bytes and claimed counts out
of the codec's public API. For externally supplied bytes, continue to use
`codec.admit(signal, bytes)`; that path leaves the count unknown until measured.

## Add native batching

Implement `PdataBatcher` only when encoded batches can be merged or split
without first materializing OTAP records. Register it with
`CodecBatcherRegistration::new` and `CodecRegistration::with_batcher`. Its
`BatchingSupport` declares the supported sizing units and default `BatchSettings`
(sizing unit, thresholds, and split budgets). Declaring `BatchSizer::Items`
requires an item counter to measure both
inputs and outputs, even without a decoder or when the default unit is bytes.
Registry validation rejects missing counters before pipeline startup;
encode-only codecs with byte-only batching do not require one.

### Batching flow

`BatchPlan` selects a working representation and an output representation before
buffering starts. In preserve mode, codecs without matching native batching use
OTAP fallback with item sizing and emit OTAP. An explicit output codec instead
requires an encoder; an encode-only codec can therefore be an output target.
`prepare` converts its mutable payload argument to the working representation
in place; `finish` converts it to the output representation. Matching formats
are untouched, and failed conversions preserve the original payload for recovery.
`PdataPayload` can hold bytes or native records; `OtapPayload` is its transitional
alias, not a guarantee of Arrow storage.

The diagram shows the successful buffered path. Blue is encoded batching without
OTAP materialization; green is native OTAP batching, including conversion fallback.
The processor owns scheduling and delivery; batchers receive payloads, not
contexts.

```mermaid
flowchart TB
    prepare["BatchPlan::prepare<br/>To working representation"]
    buffer["Buffer by plan and signal<br/>Processor retains contexts"]
    batch["BatchPlan::batch"]
    encoded["PdataBatcher via CodecService<br/>Merge / split encoded bytes"]
    native["OTAP item batcher<br/>Merge / split Arrow records"]
    result["Validated BatchingOutput<br/>Payloads + input ranges<br/>completed_inputs"]
    owners["Processor assigns owners<br/>by input range, not size"]
    finish["BatchPlan::finish<br/>To output representation"]
    send["Send downstream<br/>Track Ack/Nack by input owner"]
    complete["No-output inputs<br/>Complete without sending"]

    prepare --> buffer
    buffer -->|"Size, timer, or shutdown flush"| batch
    batch -->|"Encoded"| encoded
    batch -->|"Native OTAP or fallback"| native
    encoded --> result
    native --> result
    result --> owners
    owners -->|"Outputs to emit"| finish
    owners -->|"No-output inputs"| complete
    finish --> send

    classDef encodedPath fill:#eaf2ff,stroke:#2563eb,color:#172554
    classDef nativePath fill:#e8f5ee,stroke:#15803d,color:#14532d
    classDef delivery fill:#fff4df,stroke:#b45309,color:#78350f
    class encoded encodedPath
    class native nativePath
    class buffer,owners,complete delivery
```

Already in-range inputs skip buffering and merge/split, but still pass through
`finish` before forwarding with their original delivery context. A small final
output can stay buffered in the working format only when it belongs solely to
the last buffered input. A remainder spanning several inputs is sent immediately,
avoiding ambiguous ownership if later split again.

This is local capability validation, not graph-wide representation negotiation
or a node-signature system. OTLP is a built-in encoded codec and uses the same
inline encoded storage as other byte formats. Native OTAP alone is the mutable
processing representation; its storage and encoded storage remain private behind
payload capabilities.

### Input ranges and delivery ownership

A native batcher must preserve item order within a call and produce independently
decodable outputs. This does not promise global processor ordering: an in-range
input can bypass previously buffered input. A batcher must understand its format's
boundaries; arbitrary byte concatenation or splitting is not generally valid.

Each output reports an inclusive range of indices into that batching call's
input vector. Capture these ranges while planning or executing the batch, before
integrity repair or encoding can change counts and sizes. Outputs are ordered;
only a shared boundary input may occur in consecutive ranges when it is split.
List inputs consumed successfully without any output in `completed_inputs`.
Ranges and completed indices must account for every input without overlap
between those two categories. A failed call must return an error instead.

This example splits input 0 across two outputs and merges its remainder with
input 1. Input 2 is consumed successfully without output, for example when
integrity repair removes all of its records. Arrows show contribution, not
size conservation.

```mermaid
flowchart LR
    input0["Input 0"]
    input1["Input 1"]
    input2["Input 2"]
    outputA["Output A<br/>input range: 0..=0"]
    outputB["Output B<br/>input range: 0..=1"]
    noOutput["No output<br/>completed_inputs: [2]"]

    input0 -->|"First part"| outputA
    input0 -->|"Remaining part"| outputB
    input1 -->|"Merged"| outputB
    input2 -.->|"Consumed without output"| noOutput

    classDef output fill:#eaf2ff,stroke:#2563eb,color:#172554
    classDef completion fill:#fff4df,stroke:#b45309,color:#78350f
    class outputA,outputB output
    class noOutput completion
```

| Original input | Successful completion requires | Failure routing |
| --- | --- | --- |
| 0 | Ack from both A and B | A Nack from either output fails input 0 |
| 1 | Ack from B | A Nack from B fails input 1; A has no effect |
| 2 | No downstream Ack; the batching call consumed it without output | A failed batching call must return an error instead |

The plan validates ranges before the processor uses them. The processor installs
all output references before releasing pending input references, preventing early
completion when one input contributes to multiple outputs. A tracked input
completes once: after all of its outputs succeed, or on the first failure.

Measurements control flush thresholds and splitting, not delivery ownership.
Byte sizing includes encoding wrappers and intrinsic compression but excludes
transport framing and compression. Split targets are best effort for indivisible
entries or exhausted amplification budgets. Size estimation is a separate future
optimization; this API currently uses exact measurements.

Implementation entry points: [batching plans and codec contracts](src/batching.rs),
[shared input-range result](../pdata/src/batching.rs), and
[processor scheduling and completion](../core-nodes/src/processors/batch_processor/mod.rs).

## Test a codec

Enable the `testing` feature and run `assert_decode_conformance` with valid and
malformed samples for every supported signal. Use a codec service configured
with `DecodeValidation::Strict` when supplying malformed input. The shared
harness verifies signal and item-count preservation, repeated failure behavior,
recovery, and state reuse.

Add codec-specific tests for:

- Format boundary cases and strict malformed-input handling.
- Conversion fidelity and representation-specific limits.
- Independent decoding of every encoded output.
- Bounded scratch, allocation, and decompression behavior.
- Encoder recovery after limits or other failures.
- Native batching ranges, no-output completion, split limits, and output decoding.

From `rust/otap-dataflow`, validate changes with:

```console
cargo test -p otel-arrow-dfe-pdata-codec
cargo clippy -p otel-arrow-dfe-pdata-codec --all-targets -- -D warnings
```

Run `cargo xtask check` before submitting a pull request.

The built-in OTLP codec is the reference implementation for a codec supporting
decoding, encoding, borrowed views, stateless item counting, reusable buffers,
native batching, and all three telemetry signals.

The
[syslog/CEF codec](src/codecs/syslog/codec.rs)
is a decode-only example. Its receiver emits independently decodable framed
batches, its decoder materializes native log records only when required, and
its native batcher merges frames without parsing their syslog contents.

Enable `syslog-cef` to link the shared codec, parsers, and Arrow builders
through `builtins::syslog`. The core receiver forwards its
existing feature and retains socket handling, admission, flushing, and telemetry.
See [Syslog Parsing Behavior](src/codecs/syslog/syslog-parsing-behavior.md)
for format detection, edge cases, and output mappings.

## Cooperative syslog decoding

The syslog codec materializes up to 8,192 messages or 2 MiB of encoded framing
per input, with a 16 KiB per-message limit. The receiver still defaults to
100 messages per batch. Inputs with at most 256 messages and 256 KiB decode
synchronously without allocating a decode job; larger inputs use incremental
work automatically through the effect-handler APIs.

An incremental job retains one Arrow builder and shared input bytes. Each step
processes at most 128 records, stops after reaching 64 KiB of message bytes,
and checks a 1 ms time target every 16 records. The last record can exceed the
byte target, and an indivisible record can exceed the time target. The job emits
one complete Arrow batch only after all framing has been validated.

Jobs do not spawn or enqueue background work. Mutable codec-service access is
released before the first scheduling point, so other nodes can use the service
while conversion is pending. Dropping a conversion future releases its partial
builder and input references; delivery cancellation remains the caller's
responsibility and no acknowledgement is sent automatically.

Larger batches retain more memory in existing count-bounded channels. Review
channel capacities when raising batch targets; cooperative scheduling does not
provide a queue-byte or process-memory budget.

Arrow finalization, native batching, output encoding, and compression still
contain synchronous work. Direct synchronous codec APIs also remain available;
callers that require scheduling opportunities must use effect-handler
materialization, views, output preparation, or batch-plan preparation/finishing.
Batch-plan conversions also retain the original encoded input on cancellation.
Cooperative decoding is not a hard scheduling deadline or support for codecs
awaiting external I/O.
