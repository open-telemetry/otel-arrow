# Parquet Exporter

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `exporter:parquet` (`urn:otel:exporter:parquet`)
- Feature gate: `parquet`; cloud backends require crate features
- Stability: Experimental

## Overview

The Parquet exporter writes OTAP batches as Parquet files through the shared
object-store abstraction. It can partition output using schema metadata and can
flush files by approximate row count or age.

## Getting Started

Write Parquet files to a local directory with a file storage backend:

```yaml
type: exporter:parquet
config:
  storage:
    file:
      base_uri: "/tmp/otap-parquet"
  writer_options:
    flush_when_older_than: 300s
    target_rows_per_file: 1000000
```

## Configuration

```yaml
type: exporter:parquet
config:
  # Object-store backend and base URI (required).
  storage:
    file:
      base_uri: "/tmp/otap-parquet"

  # Optional partition strategies.
  partitioning_strategies:
    - schema_metadata: ["_part_id"]

  writer_options:
    # Approximate row-count flush target (default: 100000000).
    target_rows_per_file: 1000000

    # Flush files older than this interval (optional).
    flush_when_older_than: 300s
```

The default build supports local file storage. Enable the top-level `azure`
feature for Azure Blob Storage and the top-level `aws` feature for S3. See
[`configs/trafficgen-parquet-azure.yaml`](../../../../../configs/trafficgen-parquet-azure.yaml)
and
[`configs/trafficgen-parquet-s3.yaml`](../../../../../configs/trafficgen-parquet-s3.yaml)
for backend-specific configuration examples.

Azure storage authentication is supplied by a bound `bearer_token_provider`
capability. The top-level `azure` feature enables the Azure identity extension
for you; you still need to declare it and bind it on the node. Configure it with
the storage scope, and do not place identity credentials in the exporter config:

```yaml
extensions:
  azure_identity:
    type: urn:microsoft:extension:azure_identity_auth
    config:
      method: managed_identity
      scope: https://storage.azure.com/.default

nodes:
  parquet:
    type: exporter:parquet
    capabilities:
      bearer_token_provider: azure_identity
    config:
      storage:
        azure:
          base_uri: https://account.blob.core.windows.net/container/prefix
```

## Examples

Partition by schema metadata:

```yaml
type: exporter:parquet
config:
  storage:
    file:
      base_uri: "/tmp/otap-parquet"
  partitioning_strategies:
    - schema_metadata: ["_part_id"]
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
| `exporter.attempted.messages` | `{message}` | `signal`, `outcome`, `error.type` | Number of component-local delivery attempts, including preparation failures. |
| `exporter.attempted.duration` | `s` | `signal`, `outcome`, `error.type` | Attempt time through the terminal local or backend result, excluding Ack/Nack notification. Emitted when component duration is enabled. |
| `exporter.attempted.payload.size` | `By` | `signal`, `outcome`, `error.type` | Uncompressed OTAP payload bytes submitted by the attempt. Emitted when size measurement is enabled. |
| `exporter.attempted.items` | `{item}` | `signal`, `outcome`, `error.type` | Signal items handled by the attempt. Emitted when item counting is enabled. |

Failed and refused attempts carry `error.type`: this exporter classifies its
node-specific errors into the shared
[error type taxonomy](../../../../../docs/telemetry/metrics-guide.md#error-types),
which also determines the `outcome`. Successful attempts never carry
`error.type`.

#### `exporter.parquet`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `exporter.parquet.file.operations` | `{operation}` | `operation` | Number of Parquet file lifecycle and flush operations performed. `operation` indicates the lifecycle event (e.g. `Created`, `Closed`, `FlushAttempts`, `FlushScheduledMaxRows`). |
| `exporter.parquet.rows.written` | `{row}` | | Total number of rows written into Parquet writers (appended, not necessarily flushed yet). |

### Events

| Event | Severity | Description |
| --- | --- | --- |
| *None* | N/A | No node-specific events are emitted. |

## Limits

- Row-count flushing is approximate and does not split a single incoming batch
  across multiple output files.
- Very small `flush_when_older_than` values can produce many small files.
- Cloud backends depend on optional compile-time features.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Core node catalog](../../../README.md)
