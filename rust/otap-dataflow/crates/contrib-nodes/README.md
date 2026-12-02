<!-- markdownlint-disable MD013 -->

# Contrib Nodes

This crate is currently pre-1.0. Its public API may evolve between minor
releases.

Contrib nodes are optional receivers, processors, and exporters that extend the
default OTel Arrow Dataflow Engine build. Use this catalog to find the node
`type` to put in runtime YAML and to open the node-specific documentation for
configuration examples, telemetry, limits, and stability notes.

For help writing runtime YAML, start at
[`docs/configuration.md`](../../docs/configuration.md). For exact runtime
configuration semantics, see
[`docs/configuration-model.md`](../../docs/configuration-model.md).

## How To Read Node Documentation

Each node page follows the same general shape:

- `Metadata`: node type, full URN, feature gate, and stability.
- `Overview`: what the node does and where it fits in a pipeline.
- `Configuration`: the node-level `config` payload and related node options.
- `Examples`: small YAML snippets for common use cases.
- `Telemetry`: node-specific metric sets and events.
- `Limits`: important operational or compatibility limits.
- `Related Docs`: adjacent references and examples.

Contrib nodes are enabled through Cargo features or aggregate features such as
`contrib-nodes`, `contrib-receivers`, `contrib-processors`, and
`contrib-exporters`. A node documented as `Experimental`, `Alpha`, or `WIP`
has no stable compatibility guarantee yet, and its behavior or configuration
can change between releases.

## Node Type Syntax

Use the `Type` value from the tables below in a node definition:

```yaml
type: receiver:user_events
```

The full URN form is also accepted for OTel nodes, and some vendor-specific
contrib nodes currently document only their full URN:

```yaml
type: urn:microsoft:exporter:geneva
```

For the canonical node URN format, see [`docs/urns.md`](../../docs/urns.md).

## Receivers

Receivers ingest data into a pipeline.

| Type | Feature | Stability | Description |
| --- | --- | --- | --- |
| `receiver:etw` | `etw` | Experimental | Ingests Event Tracing for Windows events as logs. |
| [`receiver:kafka`](src/receivers/kafka_receiver/README.md) | `kafka` | Experimental | Consumes traces, metrics, and logs from Kafka. |
| [`urn:microsoft:receiver:json`](src/receivers/microsoft_json_receiver/README.md) | `microsoft-json` | In-Progress; Not Operational; logs | Browser-focused, unauthenticated ingestion of Microsoft Common Schema JSON over HTTP. |
| [`urn:otel:receiver:oracle`](src/receivers/oracle_receiver/README.md) | `oracle` | Experimental | Polls Oracle queries into logs; explicitly opt-in and requires separately installed Oracle Client libraries. |
| [`urn:otel:receiver:postgresql`](src/receivers/postgresql_receiver/README.md) | `postgresql` | Experimental | Development-only PostgreSQL polling over unencrypted TCP; explicitly opt-in. |
| [`urn:otel:receiver:sql_server`](src/receivers/sql_server_receiver/README.md) | `sql-server` | Compatibility may change | Polls SQL Server queries into logs over verified TLS, using capability-based SQL credentials and shared acknowledged checkpoints. |
| [`receiver:user_events`](src/receivers/user_events_receiver/README.md) | `user-events` | Experimental | Ingests Linux `user_events` tracepoints as logs. |
| [`urn:otel:receiver:windows_perf_counters`](src/receivers/windows_perf_counters_receiver/README.md) | `windows-perf-counters` | Experimental | Collects local Windows performance counters as metrics. |

## Processors

Processors transform or validate data already moving through a pipeline.

| Type | Feature | Stability | Description |
| --- | --- | --- | --- |
| [`processor:condense_attributes`](src/processors/condense_attributes_processor/README.md) | `condense-attributes` | WIP | Condenses multiple log attributes into one string attribute. |
| `processor:log_analytics_columnar` | `log-analytics-columnar` | Experimental PoC; logs only | Combines compatible rows across messages into flat, Zstd-compressed Parquet PData. |
| [`urn:microsoft:processor:recordset_kql`](src/processors/recordset_kql_processor/README.md) | `recordset-kql` | Experimental | Runs KQL expressions over OTAP data in an opinionated shape. |
| [`processor:resource_validator`](src/processors/resource_validator_processor/README.md) | `resource-validator` | Experimental | NACKs data missing required resource attribute values. |

## Exporters

Exporters send data out of a pipeline.

| Type | Feature | Stability | Description |
| --- | --- | --- | --- |
| [`urn:microsoft:exporter:azure_data_explorer`](src/exporters/azure_data_explorer_exporter/README.md) | `azure-data-explorer` | In-Progress; Not Operational; logs, metrics, and traces | Streams OpenTelemetry data to Azure Data Explorer. |
| [`urn:microsoft:exporter:azure_monitor`](src/exporters/azure_monitor_exporter/README.md) | `azure-monitor` | Alpha; supports logs | Sends OpenTelemetry logs to Azure Monitor. |
| [`exporter:clickhouse`](src/exporters/clickhouse_exporter/README.md) | `clickhouse` | Experimental | Writes logs and traces to ClickHouse. |
| [`urn:microsoft:exporter:geneva`](src/exporters/geneva_exporter/README.md) | `geneva` | Alpha; logs and traces | Sends telemetry to Microsoft's Geneva backend. |
| [`exporter:kafka`](src/exporters/kafka_exporter/README.md) | `kafka` | Experimental | Produces traces, metrics, and logs to Kafka. |

## Feature Aggregates

- `contrib-nodes`: enables contrib receivers, processors, and exporters, except
  the explicitly opt-in MySQL, Oracle, SQL Server, PostgreSQL, and Log Analytics columnar integrations.
- `contrib-receivers`: enables contrib receivers except MySQL, Oracle, SQL Server, and PostgreSQL.
- `contrib-processors`: enables contrib processors except `log-analytics-columnar`.
- `contrib-exporters`: enables all contrib exporters.
- `kafka`: enables both the Kafka receiver and exporter.

Enable `oracle` or `postgresql` explicitly to include those integrations.
Oracle requires separately provisioned Oracle Client libraries.

The `mysql` feature is explicitly opt-in and excluded from all aggregates and
default features. It currently enables only a module placeholder
and published dependencies, not an operational receiver or runtime factory.
The root feature also enables `flat-file-user-pass-auth`.

The `sql-server` feature is also explicitly opt-in and excluded from all
aggregates. It needs no separately installed database client. The root feature
also enables `flat-file-user-pass-auth`.
See the [SQL Server README](src/receivers/sql_server_receiver/README.md)
for its operating contract and qualification limits.

When implemented node features are enabled in the top-level binary, their
factories are registered into the OTAP pipeline factory maps.

The Log Analytics PoC takes no node configuration. Use synthetic logs with event timestamps and valid column names. It discovers nullable string, boolean, signed 64-bit integer, and double columns. A type conflict skips the whole row and increments `schema.conflicts`; other invalid input is Nacked. Inputs with captured headers, identity, or materialized context are not supported. Each finished `log-analytics-flat-parquet` payload is at most 1 MiB and carries a fresh `payload-trace-id` in output context. Downstream must consume the encoded bytes directly. The processor does not write files, send HTTP, or implement native decoding.

Features describe what the build includes rather than implementation
directions. Each uses an unsuffixed name so future source or destination nodes
can join it without changing the public feature contract.

## Maintenance Notes

- Add or reuse an unsuffixed feature for every public node.
- When an integration has both source and destination nodes, gate all of them
  with the same feature and list it in both relevant categories.
- The `contrib-nodes` feature includes all three category umbrellas.
- Gate the module declaration in the category's `mod.rs` with
  `#[cfg(feature = "<feature>")]`. This gates both compilation and the
  `linkme` factory registration inside the module.
- Keep node-specific dependencies optional and activate them from the node
  feature with `dep:<dependency>` so disabling a node removes its dependency
  subtree.
- Forward every node and aggregate feature from the top-level `df_engine`
  package.
- Do not expose direction-specific features when the nodes share the same
  integration dependency surface.
- Add the exact feature name to the node catalog above.
- Add the component inventory annotation and baseline entry described in the
  [Component Inventory Guide](../../docs/component-inventory.md).
- When a contrib node reuses a core-node implementation, depend on
  `otel-arrow-dfe-core-nodes` with `default-features = false` and enable only
  the exact core feature required.
