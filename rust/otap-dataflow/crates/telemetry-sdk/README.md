# Weaver-generated telemetry SDK

This experimental crate is a reviewable prototype of a type-safe OTAP Dataflow
telemetry client generated from the project's semantic-convention v2 registry.
It is intentionally not integrated into existing instrumentation yet.

The generated surface covers entity identity types, metric sets, and events.

## API shape

Each entity definition produces an owned attribute set. Its constructor takes
the complete scope, including required descriptions such as `node.type` and
`node.urn`. Use `SemanticEntity::IDENTITY_KEYS` when only identifying keys
are needed. Each metric set has a cache-aligned struct of concrete
instruments and a static descriptor. For sets without datapoint attributes, the
registration method accepts only the scope entity types allowed by the registry.
The Rust compiler rejects invalid pairings. The generated `SemanticEntity`
metadata distinguishes enclosing scopes (`ParentOf<Child>`) from specialized
scope shapes (`ScopeVariantOf<Base>`); a variant does not imply ownership.

Compared with the current procedural macros, generated entity values are
materialized once in a fixed-size array. Attribute iteration does not allocate,
does not use a thread-local scratch vector, and does not extend lifetimes with
unsafe code. Metric recording remains direct struct-field access without a
hash-map or string lookup.

When several Rust declarations share a wire metric, each keeps the instrument
tier and description specified for it in the metric-set catalog. For example,
the basic, normal, and detailed receiver-processing durations share one wire
name but retain different histogram resolutions.

Sets that require registration-time or per-measurement attributes expose their
instruments and descriptors, but not a plain registration method: registering
them without those attributes would emit incomplete telemetry. The smooth-send
metric set has a typed measurement binding: use
`metrics.with(SmoothSendAttributes { attempt: Attempt::Retry, outcome }).attempts`
to address a bucket. The wire value remains `"retry"`, not an integer. The
catalog binds the existing shared Rust `Outcome` enum; the registry supplies
the signal-specific `Attempt` enum. Engine resource identity is supplied by
the exporter, not by a node or engine scope constructor. See the
[registry annotation reference](../../semconv/annotations.md).

Each event has a typed payload and a static descriptor distinguishing its
OTLP resource from its producing scope. Required attributes are fields and
recommended attributes are optional. Known enum values use their string wire
type. An unrefined `any` stays dynamic; a contextual integer (for example
`DatabaseReceiverCheckpointFailed::attempt`) is emitted as an integer under
the original wire key. Emit methods take a compatible scope and pass the
payload to a backend-independent sink. Run the example with:

```bash
cargo run -p otel-arrow-dfe-telemetry-sdk --example event_sink
```

## Generate

Install Weaver v0.28.0, then run from `rust/otap-dataflow`:

```bash
weaver registry generate rust crates/telemetry-sdk/src/generated \
  --v2 \
  --registry semconv \
  --templates semconv-codegen/templates \
  --params semconv-codegen/metric-sets.yaml
cargo fmt --all
```

The checked-in files below `src/generated/` are generated artifacts. Edit the
registry, metric-set catalog, or templates instead of editing those files.

## Example

The `parquet_rows` example constructs a generated node entity, registers the
generated Parquet exporter metric set, and records values through typed fields:

```bash
cargo run -p otel-arrow-dfe-telemetry-sdk --example parquet_rows
```

This crate depends only on the generic telemetry runtime and not on the
component crates that currently declare metric sets.
