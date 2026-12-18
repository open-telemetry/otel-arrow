---
title: Zero-copy telemetry transport with OpenTelemetry and Apache Arrow
date: 2026-12-11
description: >-
  Computing directly with memory-mapped files
---

By [Joshua MacDonald](https://github.com/jmacd) (Microsoft, project maintainer)

We designed the OpenTelemetry Arrow Protocol (OTAP) for
high-performance telemetry transport. The illustrations below show
how the OpenTelemetry Protocol (OTLP) and OTAP represent the same
three log records. Select any diagram to see it at full size.

## OTLP: message-oriented telemetry exchange

The [OpenTelemetry Protocol][OTLP] specifies how to encode and
exchange OpenTelemetry data. These illustrations show the binary
[Protocol Buffers][PROTOBUF] representation.

OTLP groups [log records][LOGS] by [Resource][RESOURCES] and within
each resource by [Instrumentation Scope][SCOPES]. Using the Protocol
Buffers compiler, we can generate code to marshal and unmarshal these
records as message objects.

Here are two small OTLP Logs export requests.

[![OTLP bytes grouped by resource, scope, and log record][bytes]][bytes]

## OTAP: column-oriented telemetry exchange

The [OpenTelemetry Arrow Protocol][OTELARROW] represents telemetry
as a set of related [Apache Arrow][ARROW] record batches. OTAP
exporters and receivers exchange [Arrow IPC][ARROWFORMAT] streams
inside Protocol Buffers messages over gRPC streams.

Here are the same three log records in one OTAP batch. The diagram
shows selected columns from its four Apache Arrow record batches.

[![Log records and their resource, scope, and log attributes][tables]][tables]

> Note:
> OTAP aims for 100% round-trip compatibility with OTLP.
> [See the OTLP / OTAP compatibility tracking issue.][COMPAT]

[COMPAT]: https://github.com/open-telemetry/otel-arrow/issues/5146

## Zero copy in OTel-Arrow Dataflow Engine

Working with OTLP means first we decompress the data into a stream of
bytes, then we unmarshal it meaning to decode and copy the contents
into relatively many message objects.

With the Arrow IPC stream format, we decompress bytes directly from
the network directly into a usable form. With the Arrow format
designed for direct memory access, OTAP batches can be decoded into
relatively few arrays and used in computation without an intermediate
representation.

In the [Quiver][QUIVER] library, we use the Arrow IPC file format to
store uncompressed bytes directly in the form they will be
used. Quiver consumers receive OTAP batches through memory-mapped file
access.

OTAP is the preferred intermediate form in the [OTel-Arrow Dataflow
Engine][DFE]. When we receive OTLP bytes in this system, they remain as OTLP
bytes and pass through the pipeline until conversion is necessary.
When we do convert the batch into OTAP, we "transpose unmarshal"
directly from bytes into columns. When we convert back into OTLP, we do
so directly from columns to bytes.

[![Message objects, OTLP pass-through, and direct conversion][paths]][paths]

> Note:
> These images were originally presented at Observability Summit 2026
> with [Cijo Thomas][CIJO], from the [slides][SLIDES].

[ARROWFORMAT]: https://arrow.apache.org/docs/format/Columnar.html#ipc-streaming-format
[ARROW]: https://arrow.apache.org/
[bytes]: otlp-bytes.svg
[CIJO]: https://github.com/cijothomas
[DFE]: https://github.com/open-telemetry/otel-arrow/blob/main/README.md
[LOGS]: https://opentelemetry.io/docs/specs/otel/logs/
[OTELARROW]: https://github.com/open-telemetry/otel-arrow/blob/main/docs/otap-spec.md
[OTLP]: https://opentelemetry.io/docs/specs/otlp/
[paths]: decode-paths.svg
[PROTOBUF]: https://protobuf.dev/overview/
[QUIVER]: https://github.com/open-telemetry/otel-arrow/blob/main/rust/otap-dataflow/crates/quiver/README.md
[RESOURCES]: https://opentelemetry.io/docs/concepts/resources/
[SCOPES]: https://opentelemetry.io/docs/concepts/instrumentation-scope/
[SLIDES]: https://cijothomas.github.io/pipeline-conversion-cost-slides/
[tables]: otap-tables.svg
