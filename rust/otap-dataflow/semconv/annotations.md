# OTAP Dataflow registry annotations

Use native Weaver v2 fields whenever they express the contract: attribute
types and requirement levels, metric units and instruments, entity identity and
description, and signal-to-resource associations. `annotations` is a native
extension point; the meanings below are conventions used by this project.
Weaver preserves them in the resolved registry. Its stock registry and live
checks do **not** enforce their project-specific meaning.

## Resource, producer, and entity relationships

| Annotation under `otap_dataflow` | Meaning |
| --- | --- |
| `scope_entities` (event or metric) | Possible **producing instrumentation scopes**; defaults to the engine. Native `entity_associations: [otap.engine]` identifies the **resource**. Engine-wide signals have no extra scope keys; `service.instance.id` stays on the resource. |
| `scope_descriptor` (entity) | Name of the corresponding Rust attribute-set descriptor, e.g. `node.attrs`. |
| `parent_entities` / `scope_variant_of` (entity) | Enclosing scope types / the base type of a variant. Neither represents a live topology edge. Omit when not applicable. |
| `dynamic_identity` (entity) | The static named keys are supplemented by user-provided keys. Defaults to false. |
| `rust.{package,type,source}` (entity) | Workspace package, type name and source file for the corresponding engine declaration. |

The Rust drift checker uses these fields to match declarations. The entity map
and SDK templates use them to group signals, reconstruct scope keys and expose
relationships; resource identity must not be copied into emitted scope keys.

## Metrics and metric sets

| Annotation | Meaning |
| --- | --- |
| `otap_dataflow.metric_set` | Metrics recorded together, sharing a timestamp and attributes. The canonical name is the set name plus the instrument name; the SDK groups these fields in one Rust type. |
| `code_generation.metric_value_type` | Numeric sample kind: `int` or `double` (currently `u64` or `f64` in Rust). Not the type of a datapoint attribute. |
| `otap_dataflow.recording` | Override the default recording mode: `observed` for an observed cumulative counter or `additive` for an additive up/down counter. The native instrument remains authoritative. |
| `otap_dataflow.rust.field` / `.instrument` | Exceptional Rust field spelling / specialized instrument implementation, when the name or native instrument does not determine it. |
| `otap_dataflow.availability` | Per-metric Rust build condition. Set-wide build conditions and Rust type mappings live in the separate metric-set catalog used by the checker and SDK generator, not in each metric. |

## Events and wire compatibility

| Annotation under `otap_dataflow.wire` | Meaning |
| --- | --- |
| `event_name` / `attribute_key` | Override a canonical name only if the engine emits a different name. Otherwise use the standard event name / attribute key. These aliases are for project tooling; they do not rename incoming OTLP data for Weaver. |
| `scope_names` / `severity_levels` | Possible instrumentation scope names / log levels at the Rust emission sites. `dynamic` means the caller chooses the level. |
| `sources` / `availability` | Source files and conditional-build expressions for those sites; an empty availability list means no build condition was recorded. |

### One wire key with different types

Keep a single native attribute with `type: any` when the engine already emits
incompatible types for the same key. On each affected **attribute reference**
use `otap_dataflow.value_type` to describe the narrower type. Do not add it to
refs whose native type already suffices. The current forms are `int` and a
string enum using the native `members` shape.

For example, a retry event counts attempts:

```yaml
- ref: attempt
  requirement_level: required
  annotations:
    otap_dataflow:
      value_type: int
```

The traffic-generator metric instead records an attempt *kind*
(`initial` or `retry`). See its [metric definition](registry/metrics/receiver-traffic-generator-smooth-payload-sends.yaml)
for the enum form. Both still emit the wire key `attempt`. The drift checker,
signal inspector and SDK generator consume the per-reference type. Stock
Weaver live-check sees the native `any`, not the refinement: use the SDK and
project checks for the narrower contract. Optionality is **not** an annotation:
use native `requirement_level` on the reference when an emitter can omit it.
