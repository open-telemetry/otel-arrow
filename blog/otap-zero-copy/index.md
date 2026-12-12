---
title: Zero-copy telemetry transport with OpenTelemetry and Apache Arrow
date: 2026-12-11
description: >-
  Zero copy means not converting between OTLP and OTAP
author: >-
 [Joshua MacDonald](https://github.com/jmacd) (Microsoft, project maintainer)
---

The OpenTelemetry Protocol with Apache Arrow project has designed a
high-performance telemetry transport protocol for use in memory,
network, and storage applications. The illustrations below help you
quickly visualize how these OpenTelemetry Protocol (OTLP) compares
with OpenTelemetry-Arrow Protocol (OTAP).

## OTLP: standard for message-oriented telemetry exchange

The [OpenTelemetry Protocol][OTLP] is a specification for the
OpenTelemetry data model. Based on [Protocol Buffers][PROTOBUF], this
specification encompasses a network protocol, an array-of-bytes
representation, and a "message object" interface for handling data in
memory.

The OpenTelemetry data model includes a hierarchical structure of
[Resources][RESOURCES], inside them [Instrumentation Scopes][SCOPES],
and inside them individual items of telemetry, for example
[Logs][LOGS]. Using the Protocol Buffers protocol compiler, producers
and consumers of the OTLP representation can easily marshal and
unmarshal OpenTelemetry data as simple message objects.

![OTLP bytes showing resources, scopes, log records, and attributes](./otlp-bytes.svg)

## OTAP: standard for column-oriented telemetry exchange

The [OTel-Arrow Protocol][OTELARROW] is a column-oriented
specification for the OpenTelemetry data model. Based on Apache Arrow,
[the industry standard for column-oriented data
exchange][ARROWFORMAT], the OTel-Arrow project defines producers and
consumers can easily marshal and unmarshal batches of OpenTelemetry
data expressed as sets of columnar data.

The OTel-Arrow representation includes multiple Apache Arrow record
batches. Instead of message objects, an OTAP batch consists of
multiple Apache Arrow "record batches" on the inside, a set of
relationships that make up the data. Arrow includes a streaming
serialization format for column-orented data called [Arrow
IPC][ARROWFORMAT] that OTel-Arrow exporters and receivers use to
transport the underlying records.

![OTAP tables as related columnar tables](otap-tables.svg)

> [!NOTE]
> OTAP is "complete" and 100% round-trip compatible with OpenTelemetry Protocol
> as it was defined in 2024, before the introduction of Profiles and Entities.
> We want to support these too.

## Zero copy with OTAP

The Apache Arrow format is designed "zero copy" transport in
mind. Here, it means we can read and decompress data from the network
directly into memory, compute with the data directly, and then
compress and write the data directly back out. With OTAP, we can take
advantage of zero-copy throughout the telemetry collection pipeline.

We built the [OTel-Arrow Dataflow Engine][DFE] to realize the
potential of a zero-copy telemetry pipeline using OTAP record batches
as the native data type, but we know not to convert telemetry when it
is not necessary and gave the engine a second native data type, the
which is the array-of-bytes representation. We use this form for OTLP
and other byte-oriented messages. The image below shows how when we
convert OTLP bytes to OTAP records, we "transpose unmarshal" directly
from message bytes into columns. When we convert OTAP records to OTLP
bytes we "transpose marshal" from columns into message bytes.

![OTAP records and OTLP bytes, both zero copy](decode-paths.svg)

> [!NOTE]
> These images were originally presented at Observability Summit 2026
> with [Cijo Thomas][CIJO], from the [slides][SLIDES].

[ARROWFORMAT]: https://arrow.apache.org/docs/format/index.html
[ARROW]: https://arrow.apache.org/
[CIJO]: https://github.com/cijothomas
[DFE]: https://github.com/open-telemetry/otel-arrow/blob/main/README.md
[LOGS]: https://opentelemetry.io/docs/specs/otel/logs/
[OTELARROW]: https://github.com/open-telemetry/otel-arrow/blob/main/docs/otap_basics.md
[OTLP]: https://opentelemetry.io/docs/specs/otlp/
[PROTOBUF]: https://protobuf.dev/overview/
[RESOURCES]: https://opentelemetry.io/docs/concepts/resources/
[SCOPES]: https://opentelemetry.io/docs/concepts/instrumentation-scope/
[SLIDES]: https://cijothomas.github.io/pipeline-conversion-cost-slides/
