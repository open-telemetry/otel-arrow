# Error Exporter

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `exporter:error` (`urn:otel:exporter:error`)
- Feature gate: Default
- Stability: Experimental

## Overview

The error exporter rejects every received message by returning a NACK with a
configured message. It is useful for tests, retry-path validation, and pipeline
experiments that need deterministic downstream failures.

## Getting Started

Configure the exporter with the NACK message that upstream nodes should
observe:

```yaml
type: exporter:error
config:
  message: "forced exporter failure"
```

## Configuration

```yaml
type: exporter:error
config:
  # Error message used in every NACK (required).
  message: "forced exporter failure"
  # Shared error.type recorded for every rejected attempt (optional).
  # One of the shared error types, such as resource_exhausted, timeout, or _OTHER.
  # When omitted, attempts record outcome=failure without error.type.
  error_type: resource_exhausted
```

`error_type` takes the wire values listed in
[Error types](../../../../../docs/telemetry/metrics-guide.md#error-types).
The configured category also selects the recorded outcome: for example,
`resource_exhausted` records `refused` and `timeout` records `failure`.

## Telemetry

This node emits only the shared exporter attempt metrics. Every received
message is one rejected attempt.

### Metric Sets

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.attempted.messages` | `{message}` | `signal`, `outcome`, `error.type` | Rejected messages. `error.type` is present only when `error_type` is configured. |

Duration, payload-size, and item-count `exporter.attempted.*` metrics follow
the pipeline telemetry policy; this exporter records no payload size or item
count.

### Events

| Event | Severity | Description |
| --- | --- | --- |
| *None* | N/A | No node-specific events are emitted. |

## Limits

- This exporter never ACKs pdata.
- It is meant for test and validation scenarios, not production export.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Core node catalog](../../../README.md)
