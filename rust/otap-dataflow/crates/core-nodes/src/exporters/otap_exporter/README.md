# OTAP Exporter

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `exporter:otap` (`urn:otel:exporter:otap`)
- Feature gate: `otap`
- Stability: Experimental

## Overview

The OTAP exporter sends OTAP Arrow payloads over gRPC streams to an
OTAP-compatible receiver. It maintains independent per-signal stream tasks and
correlates stream responses back to upstream ACK/NACK handling.

## Getting Started

Point the exporter at an OTAP-compatible gRPC endpoint:

```yaml
type: exporter:otap
config:
  grpc_endpoint: "http://127.0.0.1:4317"
  compression_method: zstd
  stream_queue_capacity: 64
  streams_per_signal: 1
```

## Configuration

The config embeds shared gRPC client settings and adds OTAP stream options.

```yaml
type: exporter:otap
config:
  # gRPC endpoint to connect to (required).
  grpc_endpoint: "http://127.0.0.1:4317"

  # gRPC request compression from shared client settings (optional).
  compression: gzip

  # Legacy OTAP gRPC compression field (default: zstd; use "none" to disable).
  compression_method: zstd

  arrow:
    # Arrow IPC payload compression (default: zstd; use "none" to disable).
    payload_compression: zstd

  # Per-signal queue capacity feeding stream tasks (default: 64).
  stream_queue_capacity: 64

  # Number of streams opened for each signal type (default: 1).
  streams_per_signal: 1

  # Optional static gRPC request headers (metadata) attached once as the
  # initial metadata of each Arrow stream (e.g. auth or tenant routing).
  headers:
    authorization: "Basic dXNlcjpwYXNz"
    x-scope-orgid: "tenant-1"

  # Optional RPC timeout.
  timeout: 30s
```

Shared gRPC client fields include connection timeout, TCP keepalive, HTTP/2
window settings, TLS, proxy, and transport buffer settings. For the `tls`
fields, see [TLS configuration and behavior](../../../../../docs/tls.md).

## Examples

Disable OTAP and Arrow payload compression:

```yaml
type: exporter:otap
config:
  grpc_endpoint: "http://127.0.0.1:4317"
  compression_method: none
  arrow:
    payload_compression: none
```

## Telemetry

These tables list telemetry emitted directly by this node. Common engine
runtime metric sets may also be attached by the pipeline telemetry policy.

### Metric Sets

Input PData message volume is reported by the engine through
`channel.receiver.messages` with its `signal` attribute on the PData input
channel and is not duplicated by the exporter.

#### `exporter.attempted`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.attempted.messages` | `{message}` | `signal`, `outcome`, `error.type` | Number of component-local OTAP delivery attempts, including preparation failures. |
| `exporter.attempted.duration` | `s` | `signal`, `outcome`, `error.type` | Attempt time from dequeuing PData through the terminal OTAP export result, including stream queueing and encoding, excluding Ack/Nack notification. Emitted when component duration is enabled. |
| `exporter.attempted.payload.size` | `By` | `signal`, `outcome`, `error.type` | Encoded `BatchArrowRecords` protobuf payload bytes produced for the attempt before gRPC transport compression. Emitted when size measurement is enabled. |
| `exporter.attempted.items` | `{item}` | `signal`, `outcome`, `error.type` | Signal items handled by the attempt. Emitted when item counting is enabled. |

On `exporter.attempted.*`, `error.type` is populated using the shared boundary
taxonomy for classified failures and refusals (omitted on `success` and
`shutdown`): `payload_conversion` maps to `decoding`, `throttled` maps to
`resource_exhausted`, and `other` maps to `_OTHER`.

#### `exporter.otap.failures`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.otap.failures.messages` | `{message}` | `signal`, `error.type` | Failed OTAP exports classified by actionable error type. |

`error.type` is one of `payload_conversion`, `encoding`, `authentication`,
`authorization`, `timeout`, `throttled`, `unavailable`, `rejected`,
`server_error`, `transport`, `internal`, `shutdown`, or `other`. Successful
exports do not emit this metric.

#### `exporter.otap.streams`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.otap.streams.enqueue.duration` | `s` | `signal` | Time spent waiting to enqueue a batch into a per-signal stream task. |
| `exporter.otap.streams.enqueue.depth` | `{batch}` | `signal` | Occupancy of the per-signal stream task queue before enqueueing a batch. |
| `exporter.otap.streams.encode.duration` | `s` | `signal` | Time spent encoding an OTAP batch into outbound Arrow batch records. |
| `exporter.otap.streams.correlation.enqueue.duration` | `s` | `signal` | Time spent enqueueing a yielded batch into the response correlation queue. |
| `exporter.otap.streams.correlation.depth` | `{batch}` | `signal` | Occupancy of the response correlation queue before enqueueing a yielded batch. |
| `exporter.otap.streams.response.wait.duration` | `s` | `signal` | Time spent waiting for the next server response on an OTAP stream. |
| `exporter.otap.streams.response.active` | `{batch}` | `signal` | Number of yielded batches actively awaiting a matching server response. |

All stream duration, depth, and active-batch measurements use bounded exponential
histograms so their distributions and quantiles remain available without
unbounded telemetry state. Duration measurements are reported in seconds.

### Events

| Event | Severity | Description |
| --- | --- | --- |
| `otap_exporter.start` | `info` | Exporter startup with the configured OTAP endpoint. |
| `otap_exporter.shutdown` | `info` | Exporter shutdown and terminal reason. |
| `otap_exporter.request_failed` | `error` | An OTAP export request failed before a batch status could be handled. |
| `otap_exporter.batch_status_failed` | `warn` | A returned OTAP batch status indicated failure. |
| `otap_exporter.batch_status_unmatched` | `warn` | A returned OTAP batch status could not be matched to an in-flight batch. |
| `otap_exporter.response_stream_failed` | `warn` | The OTAP response stream failed after connection. |

## Limits

- `stream_queue_capacity` and `streams_per_signal` must be greater than zero.
- Static request `headers` are attached once, as the initial metadata of each
  Arrow stream when it is opened (or re-opened after a reconnect). They are not
  re-sent per `BatchArrowRecords`, so the per-message hot path stays
  allocation-free; the one-time cost is a single metadata clone per stream
  establishment. Header names/values are validated at config load via the shared
  `GrpcClientSettings` (ASCII-only, no gRPC-reserved metadata).
  - Because the metadata template is built once at exporter startup, a changed
    `headers` value (e.g. a rotated `authorization` or tenant header) only takes
    effect when the exporter is restarted/reconfigured and not on stream
    reconnects, which reuse the template captured at startup. This differs from
    the OTLP/gRPC exporter, which rebuilds metadata per unary request.
- Compression values are limited to the variants supported by the shared OTAP
  transport layer.
- End-to-end delivery depends on downstream OTAP stream responses.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Proxy support](../../../../../docs/proxy-support.md)
- [Transport headers](../../../../../docs/transport-headers.md)
- [Core node catalog](../../../README.md)
