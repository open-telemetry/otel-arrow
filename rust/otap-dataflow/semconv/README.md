# OTAP Dataflow semantic conventions

This directory contains the exhaustive semantic-convention contract for
production attributes, entities, metrics, and events emitted by OTAP Dataflow.
Definitions use Weaver's experimental
[`definition/2` syntax][definition-v2].

Tracking issue:
<https://github.com/open-telemetry/otel-arrow/issues/1613>

## Layout

```text
semconv/
  live-check.weaver.toml
  manifest.yaml
  registry/
    attributes.yaml
    entities.yaml
    metrics/*.yaml
    events/*.yaml
  triggers/*.sh
semconv-live-check/
  internal-events.yaml
```

The manifest imports upstream OpenTelemetry semantic conventions when the
project can reuse an existing attribute. All project-owned definitions live
under `registry/`.

## Signal and entity model

Each Rust scope-level `#[attribute_set]` is represented by an entity, and so is
each `#[entity]` type that owns a metric set. The scope of an `#[entity]` type
includes the attributes of the entities that it is part of or runs on. Item-level
attribute sets used while recording metrics are referenced by the metric's
standard `attributes` field instead. A scope's complete static key set is the
union of its entity's `identity` and `description` attributes for non-resource
entities. The engine resource alone carries `service.instance.id`: it provides
context for a node but is not a node scope attribute. For example,
`node.id` identifies a node within its execution context; `node.kind` and
`node.urn` describe what kind of node it is. Both are required on the wire.
Reading only `identity` does not reconstruct the complete scope.

The project annotation `otap_dataflow.parent_entities` describes a relationship
between **types** of scope: it gives the enclosing scope context.

The [entity-reporting RFC](https://github.com/open-telemetry/otel-arrow/pull/4798)
proposes reporting logical entities and their running instances. Today's
`otap.pipeline` is the scope that flow and extension signals extend. It
describes a pipeline execution (including generation and core), not a logical
pipeline across deployments. Signals of the execution itself belong to
`otap.pipeline_instance` and `otap.runtime`. `otap.node` and `otap.channel` are
part of the former. A channel is one queue: the ports at its ends are the
`node.id` and `port.id` attributes of its sender and receiver metrics. A control
channel has no ports. That of an extension names the extension with
`pipeline_extension.id` and `pipeline_extension.variant`. These conventions
describe emitted telemetry; they do not declare runtime UIDs, lifecycle events,
or live topology edges.

Metrics use `<metric_set>.<instrument_name>` as their canonical convention name.
Each metric records only its numeric `code_generation.metric_value_type`, its
`otap_dataflow.metric_set` membership, and exceptional generation overrides.
The standard metric fields remain the source of truth for the instrument, unit,
and description.

Events retain an existing wire name as their convention name when it is valid
v2 syntax. An invalid wire name receives a normalized `otap.*` convention name,
while `otap_dataflow.wire.event_name` preserves the emitted value. Event
definitions include every statically declared attribute, scope, severity, and
source location.

The `semconv-live-check/` manifests describe the signals that a particular CI
runtime scenario must exercise. They are coverage expectations, not
semantic-convention definitions. Weaver still validates every telemetry sample
received during the scenario against the complete registry.
Use a trigger script for events that need external traffic. For an event the
scenario cannot drive, document the reason in its scenario entry's `exempt`
field. The gate still checks any samples received for that event.

Metrics and events use `entity_associations: [otap.engine]` for the engine
resource, identified by `service.instance.id`. Weaver v0.28 checks these
associations against OTLP resource attributes. The engine encodes node,
channel, and pipeline identity on the OTLP instrumentation scope. The
`otap_dataflow.scope_entities` annotation lists the possible scope entity
types for each signal. When omitted, the scope entity defaults to the engine.

See the [annotation reference](annotations.md) for project extensions, their
consumers, defaults, and validation limits.

## Validation

The [entity type map](https://open-telemetry.github.io/otel-arrow/semconv/entity-map.svg)
shows registry types. Solid arrows connect parent and enclosed scopes; dashed
arrows connect base scopes and variants.

The [Self-observability guide](../docs/self-observability.md#entity-map-and-signal-catalog)
links to the interactive map published from `main`. The SVG is generated, not
checked in: run `cargo xtask semconv-graph` to write it to
`semconv/entity-signal-graph.svg` (ignored by git), or download the
`semconv-entity-map` artifact from a pull request's
`df-engine-internal-observability` run. After merge, the
**Publish semconv entity map** workflow renders and republishes it when the
registry or map templates change; maintainers can also run it manually from
`main`.

- Select an entity to see its events and metric sets. Expand **Shared context**
  for its identifying and descriptive attributes and the separate resource.
- Press `E` for **Events** or `M` for **Metric sets** in the selected entity.
  These shortcuts leave your filter intact and are inactive while typing.
- The map's upper-left corner lists its keyboard shortcuts. The **Day/Night**
  switch in the upper-right of the title band follows your system appearance
  until you choose a theme. Night uses the embedded engine UI's dark blue palette.
- Choose **Selected entity** to filter its signals, or **All entities** to
  search the registry by entity, event, metric set, metric, or signal attribute
  key. You can also start from **Search all entities** on the map. Each global
  signal result appears once; expand it and choose a producing entity to open
  the matching signal there. Switching search scopes keeps your query.
- On wide screens the inspector takes one third of the window. Drag the
  divider to resize it; double-click to reset. With a map card focused, use
  Up/Down to follow a branch, Left/Right to move across a row, or `/` to search.
- On narrow screens, Up/Down browse the outline and Left/Right go to the
  parent or first child. Press Enter to inspect and Escape to return to the map.

To regenerate the standalone SVG, install **Weaver v0.28.0** on your `PATH`
and run `cargo xtask semconv-graph` from `rust/otap-dataflow`. The command is a
thin wrapper around `weaver registry generate entity-map --v2`: it supplies
the embedded UI logo and output path. Pass an optional filename to write a
preview without replacing the checked-in diagram.

Equivalently, to generate it without Rust:

```bash
logo=$(base64 < crates/admin/ui/opentelemetry-logo.svg | tr -d '\r\n')
weaver registry generate entity-map semconv --v2 --registry semconv \
  --templates semconv-codegen/templates \
  --params semconv-codegen/entity-map-layout.yaml --param "logo_base64=$logo"
```

The [Weaver target](../semconv-codegen/templates/registry/entity-map/) derives
the cards, relationships, signal lists and inspector metadata from the resolved
registry. The [layout parameters](../semconv-codegen/entity-map-layout.yaml)
hold only the card positions, accents and reading order. Add a layout entry
when adding an entity; changing a signal needs no layout change. The template
inlines the CSS and JavaScript, so the browser needs neither Weaver nor network
access. Run `python3 semconv-codegen/tests/test_entity_map.py` to exercise the
target against a small offline registry.

Run the check from `rust/otap-dataflow`:

```bash
weaver registry check --v2 --registry semconv
```

The command validates the v2 registry and imported references. CI pins Weaver
to v0.28.0, runs the static check with `--v2`, and live-checks telemetry emitted
by an exercised engine scenario against the same registry.

Run `cargo xtask semconv-check` to compare the registry and the Rust type
mapping in `semconv-codegen/metric-sets.yaml` against production Rust
declarations. The checker verifies resource and instrumentation scope
associations separately. When the Rust syntax does not determine an attribute
type, it preserves the compiler-audited registry type. Use
`cargo xtask semconv-inventory` to inspect the source inventory as JSON.

A wire metric can have several Rust implementations. The inventory lists each
under `declarations`, keyed by Rust type. The checker compares each one's
description and concrete instrument with the canonical metric. If a mapping
intentionally differs (for example, a normal-resolution histogram), record
only that difference in the catalog's `rust.types[].overrides`, keyed by
canonical metric name. This does not create a second wire metric.

## Updating the contract

When a production telemetry declaration changes, update the corresponding v2
definition in the same change. Run the Weaver registry check before submitting
the change.

[definition-v2]: https://github.com/open-telemetry/weaver/blob/v0.28.0/schemas/semconv-syntax.v2.md
