# Resource Enricher Processor

**URN:** `urn:otel:processor:resource_enricher`
**Feature:** `resource-enricher`
**Status:** Development

The resource enricher adds resource attributes from an external metadata
source, such as Kubernetes. It works with logs, metrics, and traces.

For each resource in a batch, the processor:

1. picks the first association rule whose source attributes are all present
   on the resource;
2. looks up a metadata record using the values of those attributes;
3. writes the configured record fields onto the resource.

The processor does not talk to any metadata source itself. A separate
provider extension does that and exposes the `metadata_lookup` capability.
The processor never waits on the provider: a lookup reads from the
provider's in-memory cache and returns right away.

> No provider extension ships yet. The first one, `k8s_metadata`, is planned.
> Until a provider is available, a pipeline that uses this processor fails to
> build because the `metadata_lookup` binding cannot be resolved.

See the [design document](../../../../../docs/resource-enricher-processor.md)
for the full design.

## Configuration

```yaml
nodes:
  enrich_resource:
    type: urn:otel:processor:resource_enricher
    capabilities:
      metadata_lookup: k8s_metadata   # ID of the provider extension
    config:
      associations:
        - sources:
            - { from: resource_attribute, name: k8s.pod.uid }
        - sources:
            - { from: resource_attribute, name: k8s.pod.name }
            - { from: resource_attribute, name: k8s.namespace.name }
      attributes:
        - k8s.pod.name
        - k8s.deployment.name
        - { from: k8s.pod.label.app, to: service.name }
      conflict_policy: keep_existing  # or: overwrite
```

### `associations`

A list of rules, tried in order. Each rule has 1 to 4 sources. All sources
of a rule must be present on the resource for the rule to be chosen.

- The first rule whose sources are all present is used, and exactly one
  lookup runs. If that lookup finds nothing, later rules are **not** tried.
- A source value keeps its attribute type. String, int, bool, and bytes
  values can be used. A source whose value is a double, array, map, or empty
  counts as absent. An int `42` and a string `"42"` are different keys.
- `{ from: connection }` (match by the client's IP address) is accepted by
  the config parser but rejected for now. It needs
  [#3926](https://github.com/open-telemetry/otel-arrow/issues/3926).

### `attributes`

The record fields to write onto the resource:

- `name` writes the field `name` under the same name.
- `{ from: a, to: b }` writes the field `a` under the name `b`.

Only exact names are allowed; wildcards are not. Two entries may not write
the same destination name. A field that the record does not have is skipped.
Array values are skipped in this version.

Every name used in `associations` and in `attributes` (the `from` side) must
be in the provider's catalog. The processor checks this when it is built and
when its config is reloaded.

### `conflict_policy`

What to do when the resource already has the destination attribute:

- `keep_existing` (default): keep the current value.
- `overwrite`: replace it with the record's value.

## Behavior

- If nothing is written, the batch is forwarded as is.
- The output is always in OTAP Arrow form.
- If enrichment fails for a batch (for example, the batch is malformed), the
  batch is forwarded unchanged and a warning event is emitted.
- Early lookups can miss while the provider is still filling its cache. They
  are counted as `miss`; the processor does not wait.

## Live reconfiguration

The processor accepts new config at runtime. A valid config replaces the
rules and writes for the next batch and updates what the provider indexes.
An invalid config is ignored: the current config stays, and a
`resource_enricher_processor.reconfigure_error` warning event is emitted.

## Telemetry

| Metric | Unit | `outcome` values |
| --- | --- | --- |
| `processor.resource_enricher.lookups` | `{resource}` | `hit`, `miss`, `no_rule` |
| `processor.resource_enricher.attribute.writes` | `{attribute}` | `written`, `kept`, `overwritten` |

- `lookups` counts each resource once. `no_rule` means no rule had all of
  its sources present, so no lookup ran.
- `writes` counts each record field that the processor tried to write on a
  matched resource. `written`: the attribute was added. `kept`: it already
  existed and `keep_existing` kept it. `overwritten`: it already existed and
  `overwrite` replaced it.

Events: `resource_enricher_processor.reconfigured`,
`resource_enricher_processor.reconfigure_error`, and
`resource_enricher_processor.enrich_error`.
