# Partition Processor

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `processor:partition` (`urn:otel:processor:partition`)
- Feature gate: `partition`
- Stability: Experimental

## Overview

The partition processor can split a single batch into multiple partitions, each
consisting of the records that have the same value for some evaluated
partitioning expression. The value will be also be added as a header.

## Getting started

Write the expression to use when partitioning telemetry batches, and choose the
name of the header to which you'd like to have the partition value inserted.

```yaml
type: processor.partition
config:
  partition_by:
    opl_expression: resource.attributes["k8s.namespace.name"]
  partition_header_name: k8s-ns
```

The `opl_expression` can be any expression supported by the
[OPL](../../../../query-engine-languages/docs/opl-user-guide/).

### Partition header

Each output carries the partition value as the `partition_header_name`
transport header. The value replaces any existing values of a header with
that name, compared ASCII case-insensitively, so a value sent by the client
under the same name is dropped rather than forwarded next to it. To keep
forwarding the client's value, choose a name clients do not send.

Context composites that read the partition header are re-formed for each
output:

- An absent composite becomes present when the partition header now
  satisfies it. Its random values are generated once per input, so all
  outputs of one input share them.
- A present composite is updated to the partition value and keeps its
  random values.
- A present composite becomes absent when the partition header no longer
  satisfies it, for example when a `transport_header_match` on that header
  fails.

Other composites keep the values formed at arrival.

## Telemetry

These tables list the telemetry directly emitted by this component. Common
engine runtime metric sets may also be attached by the pipeline telemetry
policy.

### Metric Sets

### `processor.partition`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `processor.partition.operations` | `{operation}` | `outcome` | Number of partitioning operations attempted by this processor. |

The bounded `outcome` attribute is `success` when the partition operation
completes successfully and `failure` when it returns an error.

### Events

| Event | Severity | Description |
| --- | --- | --- |
| *None* | N/A | No node-specific events are emitted. |

## Limits

- OPL expression evaluation capabilities are still evolving.
- The default header serialization strategy (`to_bytes_lossy`) does not
  preserve type information of the partition value. If this is important,
  for your downstream nodes, the `json` strategy may be used instead.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Processor taxonomy](../../../../../docs/processors.md)
- [Query engine](../../../../query-engine/README.md)
- [Core node catalog](../../../README.md)
