# Microsoft JSON Receiver

## Metadata

- Type: `urn:microsoft:receiver:json`
- Full URN: `urn:microsoft:receiver:json`
- Feature: `microsoft-json`
- Stability: In progress; not operational
- Signals: Logs
- Audience: Browser telemetry clients
- Authentication: None, by design

## Overview

The Microsoft JSON receiver accepts formatted JSON events in Microsoft Common
Schema (CS) or Application Insights / Azure Monitor sent over HTTP as sent by
the Microsoft SDKs and converts them to OpenTelemetry log records. The complete
design supports OneCollector newline-delimited JSON and Application Insights /
Azure Monitor JSON payloads.

The receiver is browser-focused. It is designed to provide the cross-origin
request controls required by browser clients through CORS (Cross-Origin
Resource Sharing).

Browser telemetry is accepted without authentication. Credentials embedded in
a web page cannot be kept secret from users or scripts running in that page,
so the receiver does not claim that API keys or other browser-provided values
authenticate the sender.

The component is registered and validates its receiver-level configuration,
but intentionally returns a `NotImplemented` error during construction.
Construction does not open a listener, read endpoint files, process requests,
or emit telemetry.

A standalone endpoint compiler and bounded JSON-to-log mapper are available.
They are not invoked by receiver construction yet. Arrow construction and
HTTP/runtime integration are not implemented.

Receiver configuration validation participates in the engine-wide preflight:
an invalid receiver configuration fails that preflight before pipelines start.
With valid configuration, `NotImplemented` instead comes from constructing
each pipeline instance that uses this receiver. Pipeline failure recovery and
any escalation remain controller policy, not endpoint-loader behavior.

## Standalone mapping implementation

The [startup loader](startup.rs) loads and compiles the complete route set.
Shared [configuration-file utilities](config_files.rs) own capped UTF-8 reads
and path confinement; neither depends on the compiler or iKey filter.
The [endpoint compiler](field_mapping.rs) resolves environment attributes once,
compiles iKey filters, flattens nested rules and merges event overrides.
Endpoint and external filter file references are
confined to the pipeline configuration directory, including symlink resolution.
Startup loading returns either the complete route set or an explicit error.
Loading and compilation are synchronous preparation operations. Future receiver
wiring must keep them outside the async event-processing path; the route and
file-size caps do not make filesystem I/O non-blocking.

The orchestration entry points are deliberately separated by lifecycle stage:

1. `startup::load_endpoints` validates the receiver (including the route cap)
   before file access, then loads routes in sorted order. Each route must pass
   path confinement, capped reading, YAML parsing, semantic compilation and the
   receiver/endpoint body-limit check. Only the complete route set is returned.
2. `CompiledEndpoint::compile` prepares one endpoint: it flattens base rules,
   merges and validates overrides, compiles iKey policy, resolves environment
   attributes and normalizes protocol settings. Field-path matching helpers
   remain in the compiler module; filesystem operations do not.
3. `MappingContext::new` normalizes decoded headers once per request and rejects
   case-insensitive duplicates. Reuse this immutable context for its events.
4. `CompiledEndpoint::map_event` inspects the parsed input and charges the cached
   request-metadata cost, selects overrides from the base event name, then
   applies iKey policy. It injects selected-rule defaults, maps fields into per-event
   staging, and checks the emitted name and final size before acceptance.
   `Mapper` and the value helpers implement that field traversal; they do not
   load configuration or perform I/O.

The [mapping tests](mapping_tests.rs) exercise these stages independently:
`endpoint_file_loading_is_confined_bounded_and_atomic` covers route loading,
`all_shipped_endpoints_compile` compiles all three shipped endpoint examples,
and `overrides_are_deterministic_and_merge_flattened_paths` covers exact/glob
selection, inherited metadata and disabled inheritance.

The [event mapper](event_mapping.rs) produces a typed intermediate log, not an
Arrow record batch. It implements validation/coercion, required defaults,
event-name transforms, iKey verdicts and remapping, severity, timestamps, trace
context, resource/log attributes, instrumentation scope, additional targets,
unmapped-field policies and retained-source `filtered_item_size`.

Mapping is transactional per event: a rejected event or exceeded safeguard
returns an error, never a partially accepted log. Override `reject` remains a
distinct request-payload rejection for the future runtime to propagate.
Explicit drops remain distinguishable from errors.

Configuration-independent-of-input checks run during compilation. Event-dependent
checks, such as requiring an object for `allowed_keys`, run on the actual source
value. Coercion and field mapping share a traversal so defaults, first-match
precedence and child/drop rules use the same values. A separate validation pass
would need to preserve those semantics and account for its extra traversal and
staging costs.

The intermediate log stages one event until all checks succeed. Future Arrow
integration can reuse the existing pdata record builders, but must also handle
resource/scope grouping and attribute/body encoding. Writing directly into a
shared batch requires atomic row admission or rollback across its builders;
otherwise a rejected event could leave partially appended columns.

Internal safeguards bound each mapping operation:

Traversal safeguards live in the receiver-local [`data_limits`](data_limits.rs)
module, including the route and configuration-file size caps.
These safeguards do not wire endpoint loading into the engine or introduce a new
runtime policy.

| Resource | Limit |
| --- | --- |
| Endpoint routes per receiver | 64 |
| Each endpoint or external filter YAML file | 1 MiB |
| JSON/rule nesting depth | 64 |
| JSON value nodes per logical event | 65,536 |
| Compiled rules, including expanded overrides | 4,096 |
| Traversal work units per event or compilation | 16,777,216 |
| Cumulative emitted data and final intermediate JSON size | 3 MiB |
| Distinct resource plus log attributes per event | 8,192 |

Work accounting includes inspected bytes, rule/path comparisons, every configured
header probe (including missing headers) and emitted data. Fan-out and overwritten
destinations consume the cumulative output budget too. Severity destinations
reserve both number and text; combined scope destinations conservatively reserve
space for both strings, including an empty version.
The output budget is deliberately conservative: an event can be
refused before its final representation reaches 3 MiB. The configured
`max_event_size` additionally caps the compact source JSON representation.
When omitted, it does not impose an input cap equal to the output budget;
request-body limits and independent traversal limits still apply.
Encoded request size, decompression limits and request-wide batch limits must
be enforced by the future HTTP/runtime implementation.
The mapper accepts an already-parsed `serde_json::Value`: its checks do not
bound the caller's initial parsing allocations. In particular, `max_event_size`
measures compact JSON after parsing, not the original wire size. Runtime
integration must limit encoded and decompressed bytes and enforce parser
depth/node limits while decoding, before invoking the mapper. Post-parse
inspection is still needed for caller-owned values and injected defaults.

### Allocation and performance expectations

The mapper is not allocation-free. Request-context construction moves header
values into reusable JSON strings and normalizes their names once. Endpoint
compilation normalizes configured header names and caches the combined
override/drop-pattern comparison cost. The iKey validator already caches its
comparison cost; its verdict cannot be cached per request because events can
have different iKeys or names.

Each event owns its intermediate log and emitted values. Header/resource values
are therefore copied into each log, preserving environment < header < event
precedence. An `apikey` header mapping must use that event's remapped key, not
a request-wide verdict. Output accounting still charges every copy and overwrite.

Missing defaults trigger at most one copy of the input event. Injection inspects
only added defaults and accounts for new parent nodes and their actual depth,
rather than inspecting and serializing the entire growing event per default.
Exact-path lookup tries the longest complete dotted representation and charges
each lookup, including fallback from incomplete prefixes.

For M matcher invocations and maximum rule depth D, the matcher allocates three
scratch buffers per invocation: `O(M)` allocation events and `O(M * D)` cumulative
scratch elements, with `O(D)` live scratch elements per invocation. Without
ancestor constraints, N visited fields and R active rules imply at most
`N * R` matcher calls; ancestor constraints and precedence checks add calls.
There are also source/default copies, sorted child-entry buffers and owned
output. Attribute fan-out and retained-size tracking add further copies.
A request containing K comparable events repeats the per-event work K times;
only request metadata is prepared once. Traversal and output budgets bound
these costs, not throughput or allocation counts. This PR does not include
hot-path profiling or HTTP load-test evidence. Profiling representative batches,
allocation counts and runtime responsiveness remains necessary before runtime
integration.

## Ingestion modes

| Method | Path | Content type | Description |
| -------- | ------ | ------------- | ------------- |
| POST | `/OneCollector/1.0` | `application/x-json-stream` or `application/json` | Newline-delimited JSON. Primary path for the 1DS Web SDK via `XMLHttpRequest`, `fetch()` or `sendBeacon()`. |
| GET | `/OneCollector/1.0[/t.js]?<values>` | URL-encoded query string | Browser beacon / `<image>` / `<script>` tag fallback. |
| POST | `/v2/track` | `application/json` | JSON array of event objects (Application Insights / Azure Monitor protocol). |
| POST | `/v2.1/track` | `application/json` | JSON array of event objects (Application Insights / Azure Monitor protocol). |
| OPTIONS | *(any configured path)* | - | CORS preflight with protocol-specific headers. |

Endpoint paths are configuration keys rather than hard-coded routes. The
paths above describe the intended standard configurations.

## Configuration reference

### Core settings

| Field | Type | Default | Description |
| ------- | ------ | --------- | ------------- |
| `listening_addr` | `string` | *(required)* | Socket address to bind, e.g. `"0.0.0.0:9090"`. |
| `allowed_origins` | `string[]` | `["*"]` | CORS allowed origins. Use `["*"]` to allow any. |
| `max_request_body_size` | `u32` | `3145728` (3 MiB) | Hard cap on request body size (bytes). Per-endpoint limits may be lower but never higher. |
| `max_concurrent_requests` | `usize` | `256` | Maximum in-flight requests before back-pressure. |
| `timeout` | `duration` | `30s` | Request processing timeout (humantime format). |
| `header_read_timeout` | `duration` | `5s` | Maximum time to receive HTTP headers. |
| `endpoints` | map | `{}` | URL path prefixes mapped to endpoint YAML files. |
| `user_agent_attr_target` | enum | `resource` | Target for user-agent enrichment. |
| `http_attr_target` | enum | `resource` | Target for HTTP enrichment. |
| `instance_id_attr` | string | unset | Resource key for a generated instance ID. |
| `origin_attr` | string | unset | Resource key for the request origin. |

Durations use humantime syntax. Enrichment targets are `resource` or
`log_attribute`.

The skeleton validates positive limits and timeouts, non-empty origins and
attribute names, endpoint paths beginning with `/`, and non-empty endpoint
file names.

## Example

```yaml
type: urn:microsoft:receiver:json
config:
  listening_addr: "0.0.0.0:4319"
  allowed_origins:
    - "https://example.com"
  max_request_body_size: 3145728
  max_concurrent_requests: 256
  timeout: 30s
  header_read_timeout: 5s
  user_agent_attr_target: resource
  http_attr_target: resource
  endpoints:
    "/OneCollector/1.0":
      config_file: "onecollector-1ds-endpoint.yaml"
    "/v2/track":
      config_file: "azure-monitor-envelope.yaml"
    "/v2.1/track":
      config_file: "azure-monitor-envelope.yaml"
```

This configuration validates, but pipeline construction fails with
`Microsoft JSON receiver is not implemented` until the runtime is added.

Configuration examples live in this receiver directory, not under
`collector/examples/microsoft-json`. See the
[local console pipeline](pipeline-local-console.yaml), the
[OneCollector / 1DS Common Schema mapping](onecollector-1ds-endpoint.yaml),
and the
[Azure Monitor preserving mapping](azure-monitor-envelope.yaml) with its
[complete Azure Monitor pipeline](azure-monitor-exporter.yaml). The pipeline
includes receiver routes, Azure identity authentication, exporter mappings,
and connection wiring; replace its Azure placeholders before use. The
[endpoint reference](Endpoint.md#azure-monitor-envelope-preservation) explains
the mapping contract and fidelity limits.

Both `/v2/track` and `/v2.1/track` can use either the preserving mapping or the
[Application Insights browser-event
mapping](azure-monitor-browser-events.yaml).
The route does not select the mapping: set `config_file` on both entries to
choose the same behavior for clients using either path.

Use the preserving mapping with the paired Azure Monitor exporter when the
goal is to retain envelope field contents without expansion. It stores fields
in
dedicated attributes and keeps `tags`, `data`, and `ext` intact as JSON strings
that the existing exporter emits unchanged as string columns. This does not
reconstruct the original nested JSON envelope. Use the expanded mapping when
downstream OTel
processors or other exporters need individual properties, measurements,
trace context, severity, and resource/scope fields. That normalization is
intentionally not reversible. Extracting fields also supports queryable keys in
Azure Data Explorer dynamic attribute columns and individual field validation
at the receiver boundary. See
[browser-event extraction and validation](Endpoint.md#browser-event-extraction-for-azure-data-explorer)
for the intended ingestion and query behavior.
The Azure Monitor exporter can export either
representation, but does not automatically reconstruct an Application Insights
envelope from expanded OTel fields. See
[choosing a mapping](Endpoint.md#choosing-an-application-insights--azure-monitor-mapping)
for concrete examples and trade-offs.

## Endpoint files

Each `endpoints` entry references an endpoint YAML configuration. The complete
configuration schema covers:

- endpoint request and event size limits
- accepted HTTP methods, content types, and body formats
- GET query-string handling and query-parameter header promotion
- CORS and additional response headers
- request-header and JSON field mappings
- unmapped-field handling and per-event overrides
- event-name validation and event drop patterns
- minimal, OneCollector, and Application Insights response formats
- inline or external iKey rules, origin restrictions, and iKey remapping
- environment-variable resource attributes

External files are a receiver-schema choice, not a limitation of the engine's
node configuration, which can carry nested objects. References let multiple
routes or receivers reuse a protocol mapping independently of listener settings.
Inline endpoint objects are not currently supported; adding them would require
an explicit schema change. These files are not engine-level includes or merges.

The iKey filtering module includes rule compilation and evaluation, external
YAML loading, origin restrictions, event allow-lists, and key remapping, with
the full contract documented in [iKey filtering](Endpoint.md#ikey-filtering).
The standalone endpoint compiler can load these files, and the mapper evaluates
the filter before emitting a log. Wiring both into receiver startup and request
handling remains follow-up work.

### Examples and regression coverage

The [browser-event mapping](azure-monitor-browser-events.yaml),
[OneCollector mapping](onecollector-1ds-endpoint.yaml) and
[preserving mapping](azure-monitor-envelope.yaml) are compiled by
`all_shipped_endpoints_compile` in the [mapping regression tests](mapping_tests.rs).
That file also tests dotted/wildcard paths, ancestor allow-list precedence,
override merging, field coercion and atomic loading failures. The
[field-path examples](Endpoint.md#field-path-matching-examples) explain the
literal-key boundaries used by the matcher.

## Telemetry

The planned runtime will opt into the shared `receiver.received` and
`receiver.processing` metric sets rather than duplicate them with
component-specific counters. See the
[shared receiver contract](../../../../../docs/telemetry/metrics-guide.md#shared-receiver-and-exporter-boundary-metrics)
for their definitions and telemetry policy.

All classified ingestion requests use `signal=logs`. One configured ingestion
HTTP request is one external message even when its payload contains
multiple JSON events or produces multiple PData messages. Engine-owned
`node.output` metrics independently count emitted PData, so their cardinality
is not expected to equal `receiver.received.messages`.

Payload size is the encoded POST body size before decompression, or the
encoded GET query-string size.

The processing duration starts when handling begins and includes concurrency
admission, body collection, decompression, request validation, JSON decoding,
field mapping, and Arrow construction. It excludes batching, downstream
channel handoff, and downstream delivery. The terminal boundary observation
is recorded before attempting downstream handoff; a later handoff failure
does not change a locally successful receiver outcome.

Health checks, CORS preflight requests, and requests that do not select a
configured ingestion endpoint are not classified as received telemetry
messages. Payload size is omitted when the receiver rejects a request before
observing an encoded application payload rather than recording a synthetic
zero-byte measurement.

The receiver also defines these non-overlapping protocol diagnostics under
`receiver.microsoft_json`:

| Metric suffix | Unit | Description |
| --- | --- | --- |
| `received.logs.invalid` | `{item}` | JSON events that fail parsing or endpoint validation. |
| `cors.preflight.requests` | `{request}` | CORS preflight requests handled. |
| `compressed.requests` | `{request}` | Requests received with an encoded body. |
| `ikey.rejected` | `{item}` | Events rejected by the iKey filter. |
| `ikey.ignored` | `{item}` | Events silently dropped by the iKey filter. |
| `ikey.unauthorized` | `{item}` | Events rejected because their origin is not allowed. |
| `events.oversized` | `{item}` | Events exceeding the endpoint event-size limit. |
| `config.endpoints.loaded` | `{item}` | Endpoint files loaded at startup. |
| `config.endpoints.failed` | `{error}` | Endpoint files that fail startup loading. |

This skeleton does not emit metric observations because construction
intentionally returns `NotImplemented`. The configuration module composes the
shared `ReceiverMetrics` helper under a `boundary` field with the diagnostic
metric set. Runtime integration must register it and record the terminal outcome
before handing accepted data downstream.

## Security model

The planned browser ingestion endpoint is unauthenticated. CORS controls which
browser origins may read or submit requests according to browser policy, but
CORS is not an authentication mechanism. Non-browser clients are not bound by
browser CORS enforcement and can supply arbitrary `Origin` headers.

Deployments must treat received events as untrusted input and use network
exposure controls, request limits, validation, filtering, and downstream
authorization appropriate to their environment.

## Future enhancements

Authenticated connections could be supported by a future non-browser-focused
mode. That enhancement is not currently planned for this browser-focused
implementation.

## Limits

- Only a direct listener address is supported by the configuration schema.
- Browser telemetry is intentionally accepted without authentication.
- Endpoint runtime behavior is not implemented.

## Related docs

- [Endpoint configuration](Endpoint.md)
- [OTAP Dataflow configuration](../../../../../docs/configuration.md)
- [Receiver and exporter boundary metrics](../../../../../docs/telemetry/metrics-guide.md#shared-receiver-and-exporter-boundary-metrics)
