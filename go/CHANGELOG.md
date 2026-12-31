# Changelog

All notable changes to the Go components of this project (under `go/` and
`collector/`) are documented in this file.

Entries are generated from per-PR YAML fragments in `go/.chloggen/` using
[chloggen](https://github.com/open-telemetry/opentelemetry-go-build-tools/tree/main/chloggen).

This project is pre-1.0; minor-version releases may include breaking
changes. See [`RELEASING.md`](../RELEASING.md) for the versioning policy.

<!-- next version -->

## v0.60.7

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#5097](https://github.com/open-telemetry/otel-arrow/issues/5097), [#5098](https://github.com/open-telemetry/otel-arrow/issues/5098), [#5102](https://github.com/open-telemetry/otel-arrow/issues/5102), [#5187](https://github.com/open-telemetry/otel-arrow/issues/5187))

### :toolbox: Bug fixes :toolbox:

- `pkg/otel/arrow`: Stop writing negative (wrapped) parent_id deltas for double attributes that include NaN and for exemplars without a value. ([#5136](https://github.com/open-telemetry/otel-arrow/issues/5136))
  The producer's sorts now order NaN before every number and order exemplars
  without a value by parent id, so every delta-encoded run is in ascending
  parent_id order as the specification describes. The wire format and the
  decoded data are unchanged.

- `pkg/otel/arrow`: Stop merging different resources or scopes into one when their attributes differ only in value type or in values containing separator characters. ([#5081](https://github.com/open-telemetry/otel-arrow/issues/5081))
  For example, a resource with `k` = string "1" and one with `k` = int 1, or one
  with `a` = "1,b:2" and one with `a` = "1", `b` = "2", were sent as a single
  resource and the second one's attributes were lost. Traces, logs and metrics
  were affected.

<!-- previous-version -->

## v0.60.6

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#5099](https://github.com/open-telemetry/otel-arrow/issues/5099))

<!-- previous-version -->

## v0.60.5

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4946](https://github.com/open-telemetry/otel-arrow/issues/4946), [#5010](https://github.com/open-telemetry/otel-arrow/issues/5010), [#5016](https://github.com/open-telemetry/otel-arrow/issues/5016))

<!-- previous-version -->

## v0.60.4

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4834](https://github.com/open-telemetry/otel-arrow/issues/4834), [#4839](https://github.com/open-telemetry/otel-arrow/issues/4839))

<!-- previous-version -->

## v0.60.3

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4717](https://github.com/open-telemetry/otel-arrow/issues/4717), [#4735](https://github.com/open-telemetry/otel-arrow/issues/4735))

<!-- previous-version -->

## v0.60.2

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4442](https://github.com/open-telemetry/otel-arrow/issues/4442), [#4478](https://github.com/open-telemetry/otel-arrow/issues/4478), [#4550](https://github.com/open-telemetry/otel-arrow/issues/4550), [#4598](https://github.com/open-telemetry/otel-arrow/issues/4598), [#4599](https://github.com/open-telemetry/otel-arrow/issues/4599))

<!-- previous-version -->

## v0.60.1

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4323](https://github.com/open-telemetry/otel-arrow/issues/4323), [#4348](https://github.com/open-telemetry/otel-arrow/issues/4348), [#4352](https://github.com/open-telemetry/otel-arrow/issues/4352), [#4376](https://github.com/open-telemetry/otel-arrow/issues/4376))

<!-- previous-version -->

## v0.60.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4061](https://github.com/open-telemetry/otel-arrow/issues/4061), [#4063](https://github.com/open-telemetry/otel-arrow/issues/4063))

<!-- previous-version -->

## v0.59.0

No changes. This release maintains version parity across the repository.

<!-- previous-version -->

## v0.58.0

### :bulb: Enhancements :bulb:

- `pkg/arrow`: OTAP timestamp columns are now required to be in nanoseconds with a time zone
set to either 'UTC', '+00:00', or no timezone. In the future no timezone will also be rejected.
 ([#2369](https://github.com/open-telemetry/otel-arrow/issues/2369))
  Data produced by this library already used UTC nanosecond timestamps, so no
  action is needed. Received data that omits the time zone is still accepted and
  read as UTC, so upgrading senders and receivers in any order is safe.

<!-- previous-version -->

## v0.57.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#4119](https://github.com/open-telemetry/otel-arrow/issues/4119))

<!-- previous-version -->

## v0.56.0

No changes. This release maintains version parity across the repository.

<!-- previous-version -->

## v0.55.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3951](https://github.com/open-telemetry/otel-arrow/issues/3951), [#4014](https://github.com/open-telemetry/otel-arrow/issues/4014))

<!-- previous-version -->

## v0.54.1

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3974](https://github.com/open-telemetry/otel-arrow/issues/3974))

<!-- previous-version -->

## v0.54.0

No changes. This release maintains version parity across the repository.

<!-- previous-version -->

## v0.53.0

No changes. This release maintains version parity across the repository.

<!-- previous-version -->

## v0.52.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3761](https://github.com/open-telemetry/otel-arrow/issues/3761), [#3783](https://github.com/open-telemetry/otel-arrow/issues/3783))

<!-- previous-version -->

## v0.51.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3545](https://github.com/open-telemetry/otel-arrow/issues/3545), [#3599](https://github.com/open-telemetry/otel-arrow/issues/3599), [#3643](https://github.com/open-telemetry/otel-arrow/issues/3643))

### :toolbox: Bug fixes :toolbox:

- `pkg/otel/arrow`: Return an error instead of panicking when a batch contains more than 65535 records. ([#1883](https://github.com/open-telemetry/otel-arrow/issues/1883))
  The uint16 record-ID counters used by the metrics, logs, and traces producers
  previously wrapped past their maximum value, causing the delta ID builder to
  panic. These builders now return ErrTooManyRecords ("OTel Arrow components do
  not currently support batch sizes larger than 65535").

<!-- previous-version -->

## v0.50.0

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3429](https://github.com/open-telemetry/otel-arrow/issues/3429), [#3460](https://github.com/open-telemetry/otel-arrow/issues/3460))

<!-- previous-version -->

## v0.49.0

### :stop_sign: Breaking changes :stop_sign:

- `collector/cmd/otelarrowcol`: Remove the generated `collector/cmd/otelarrowcol` collector module and its `go.mod`/`go.sum` ([#1482](https://github.com/open-telemetry/otel-arrow/issues/1482), [#2439](https://github.com/open-telemetry/otel-arrow/issues/2439), [#2440](https://github.com/open-telemetry/otel-arrow/issues/2440))
  The `github.com/open-telemetry/otel-arrow/collector/cmd/otelarrowcol` module
  is no longer published. The OpenTelemetry Protocol with Apache Arrow (OTAP)
  components are now exercised using the upstream OpenTelemetry Collector
  Contrib distribution instead of a collector generated in this repository.
  This removes a large set of test-only collector dependencies (and the
  associated dependency/security alerts) from the repository.

### :bulb: Enhancements :bulb:

- `dependencies`: Upgrade various Go dependencies. ([#3185](https://github.com/open-telemetry/otel-arrow/issues/3185), [#3295](https://github.com/open-telemetry/otel-arrow/issues/3295), [#3338](https://github.com/open-telemetry/otel-arrow/issues/3338), [#3339](https://github.com/open-telemetry/otel-arrow/issues/3339))

<!-- previous-version -->

## v0.48.0

### :bulb: Enhancements :bulb:

- `all`: Adopt the chloggen tool for managing changelog entries. ([#1423](https://github.com/open-telemetry/otel-arrow/issues/1423))
- `dependencies`: Upgrade various Go dependencies. ([#2546](https://github.com/open-telemetry/otel-arrow/issues/2546), [#2547](https://github.com/open-telemetry/otel-arrow/issues/2547), [#2595](https://github.com/open-telemetry/otel-arrow/issues/2595), [#2625](https://github.com/open-telemetry/otel-arrow/issues/2625), [#2708](https://github.com/open-telemetry/otel-arrow/issues/2708), [#2801](https://github.com/open-telemetry/otel-arrow/issues/2801), [#2814](https://github.com/open-telemetry/otel-arrow/issues/2814), [#2815](https://github.com/open-telemetry/otel-arrow/issues/2815), [#2903](https://github.com/open-telemetry/otel-arrow/issues/2903), [#2911](https://github.com/open-telemetry/otel-arrow/issues/2911), [#2923](https://github.com/open-telemetry/otel-arrow/issues/2923), [#2999](https://github.com/open-telemetry/otel-arrow/issues/2999), [#3099](https://github.com/open-telemetry/otel-arrow/issues/3099), [#3131](https://github.com/open-telemetry/otel-arrow/issues/3131), [#3136](https://github.com/open-telemetry/otel-arrow/issues/3136), [#3162](https://github.com/open-telemetry/otel-arrow/issues/3162))

<!-- previous-version -->

## [0.47.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.47.0) - 2026-04-02

- Upgrade various Go dependencies.
  [#1767](https://github.com/open-telemetry/otel-arrow/pull/1767),
  [#1802](https://github.com/open-telemetry/otel-arrow/pull/1802),
  [#1826](https://github.com/open-telemetry/otel-arrow/pull/1826),
  [#1890](https://github.com/open-telemetry/otel-arrow/pull/1890),
  [#1894](https://github.com/open-telemetry/otel-arrow/pull/1894),
  [#1959](https://github.com/open-telemetry/otel-arrow/pull/1959),
  [#2007](https://github.com/open-telemetry/otel-arrow/pull/2007),
  [#2009](https://github.com/open-telemetry/otel-arrow/pull/2009),
  [#2044](https://github.com/open-telemetry/otel-arrow/pull/2044),
  [#2046](https://github.com/open-telemetry/otel-arrow/pull/2046),
  [#2025](https://github.com/open-telemetry/otel-arrow/pull/2025),
  [#2090](https://github.com/open-telemetry/otel-arrow/pull/2090),
  [#2092](https://github.com/open-telemetry/otel-arrow/pull/2092),
  [#2097](https://github.com/open-telemetry/otel-arrow/pull/2097),
  [#2196](https://github.com/open-telemetry/otel-arrow/pull/2196),
  [#2236](https://github.com/open-telemetry/otel-arrow/pull/2236),
  [#2287](https://github.com/open-telemetry/otel-arrow/pull/2287),
  [#2373](https://github.com/open-telemetry/otel-arrow/pull/2373),
  [#2399](https://github.com/open-telemetry/otel-arrow/pull/2399),
  [#2456](https://github.com/open-telemetry/otel-arrow/pull/2456)
- Mark `time_unix_nano` as required for metrics histogram dp tables.
  [#2151](https://github.com/open-telemetry/otel-arrow/pull/2151)
- Upgrade to v0.147.0/v1.53.0 of collector dependencies.
  [#2171](https://github.com/open-telemetry/otel-arrow/pull/2171)
- Upgrade to v0.149.0/v1.55.0 of collector dependencies.
  [#2480](https://github.com/open-telemetry/otel-arrow/pull/2480)

## [0.46.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.46.0) - 2026-01-07

- Upgrade various Go dependencies.
  [#1463](https://github.com/open-telemetry/otel-arrow/pull/1463),
  [#1466](https://github.com/open-telemetry/otel-arrow/pull/1466),
  [#1682](https://github.com/open-telemetry/otel-arrow/pull/1682)
- Upgrade Go toolchain to `v1.25.4`.
  [#1464](https://github.com/open-telemetry/otel-arrow/pull/1464)
- Upgrade to v0.140.0/v0.140.1/v1.46.0 of collector dependencies.
  - Note: Collector-Contrib dependencies were [released at
    v0.140.1](https://github.com/open-telemetry/opentelemetry-collector-contrib/releases/tag/v0.140.1)
    due to some release process failures.
    [#1470](https://github.com/open-telemetry/otel-arrow/pull/1470)
- Upgrade to v0.142.0/v1.48.0 of collector dependencies.
  [#1682](https://github.com/open-telemetry/otel-arrow/pull/1682)
- Upgrade `arrow-go` to `v18.5.0`.
  [#1702](https://github.com/open-telemetry/otel-arrow/pull/1702)
  - Note: Includes small changes to JSON serialization of timestamps due to
    upstream bugfix.
- Upgrade to v0.143.0/v1.49.0 of collector dependencies.
  [#1732](https://github.com/open-telemetry/otel-arrow/pull/1732)

## [0.45.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.45.0) - 2025-11-11

- Upgrade to v0.139.0 / v1.45.0 of collector dependencies.
  [#1401](https://github.com/open-telemetry/otel-arrow/pull/1401)

## [0.44.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.44.0) - 2025-10-23

- Upgrade to v0.137.0 / v1.43.0 of collector dependencies.
  [#1298](https://github.com/open-telemetry/otel-arrow/pull/1298)

## [0.43.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.43.0) - 2025-09-30

- Upgrade to v0.136.0 / v1.39.0 of collector dependencies.
  [#1176](https://github.com/open-telemetry/otel-arrow/pull/1176)

## [0.42.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.42.0) - 2025-08-27

- Standardize to shorthand license header.
  [#954](https://github.com/open-telemetry/otel-arrow/pull/954)
- Fix logs handling of missing optional trace_id and span_id columns.
  [#973](https://github.com/open-telemetry/otel-arrow/pull/973)
- Upgrade to v0.133.0 / v1.37.0 of collector dependencies.
  [#890](https://github.com/open-telemetry/otel-arrow/pull/890),
  [#1010](https://github.com/open-telemetry/otel-arrow/pull/1010)
  - Notable upgrade, this also bumps minimum Go version from `1.23.0` to `1.24`,
    see [collector
    #13627](https://github.com/open-telemetry/opentelemetry-collector/pull/13627)
    and [collector-contrib
    #41968](https://github.com/open-telemetry/opentelemetry-collector-contrib/pull/41968).

## [0.41.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.41.0) - 2025-08-06

- Add proper automation in `prepare-release` workflow for
  `collector/otelarrowcol-build.yaml`.
  [#804](https://github.com/open-telemetry/otel-arrow/pull/804)
- Upgrade various Go dependencies.
  [#866](https://github.com/open-telemetry/otel-arrow/pull/866)
- Upgrade to v0.131.0 / v1.37.0 of collector dependencies.
  [#866](https://github.com/open-telemetry/otel-arrow/pull/866)

## [0.40.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.40.0) - 2025-07-28

- Upgrade to v0.130.0 / v1.36.0 of collector dependencies.
  [#718](https://github.com/open-telemetry/otel-arrow/pull/718)
- Use `replaces` directive to builder config to use dependencies from `go`
  folder when referenced as `github.com/open-telemetry/otel-arrow/go`.
  [#718](https://github.com/open-telemetry/otel-arrow/pull/718)

## [0.39.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.39.0) - 2025-07-07

- Upgrade to v0.129.0 / v1.35.0 of collector dependencies.
  [#669](https://github.com/open-telemetry/otel-arrow/pull/669)
- Change module name to `github.com/open-telemetry/otel-arrow/go`.
  [#574](https://github.com/open-telemetry/otel-arrow/pull/574)

## [0.38.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.38.0) - 2025-06-10

- Downgrade Go to 1.23.0.
  [#569](https://github.com/open-telemetry/otel-arrow/pull/569)
- Mark terminal version of `github.com/open-telemetry/otel-arrow` module.
  [#572](https://github.com/open-telemetry/otel-arrow/pull/572)
- Retract `github.com/open-telemetry/otel-arrow v0.37.0`.
  [#572](https://github.com/open-telemetry/otel-arrow/pull/572)

## [0.37.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.37.0) - 2025-06-10

> Note: v0.36.0 release was attempted on 2025-06-09, but had to be deleted per
> problems mentioned in
> [#566](https://github.com/open-telemetry/otel-arrow/issues/566).

- Remove `concurrentbatch` and `obfuscation` processors.
  [#409](https://github.com/open-telemetry/otel-arrow/pull/409)
- OTAP AttributeStore parent_id encoding cleanup.
  [#431](https://github.com/open-telemetry/otel-arrow/pull/431)
- Upgrade Go to 1.24.3.
  [#440](https://github.com/open-telemetry/otel-arrow/pull/440),
  [#508](https://github.com/open-telemetry/otel-arrow/pull/508)
- Fix time unit of `DurationTimeUnixNano` to `Duration_ns` in Traces.
  [#517](https://github.com/open-telemetry/otel-arrow/pull/517)
- Upgrade to v0.127.0 / v1.33.0 of collector dependencies.
  [#526](https://github.com/open-telemetry/otel-arrow/pull/526)
- Retract `github.com/open-telemetry/otel-arrow v0.36.0`.
  [#567](https://github.com/open-telemetry/otel-arrow/pull/567)

## [0.35.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.35.0) - 2025-04-07

- Upgrade to v0.123.x of collector dependencies.
  [#332](https://github.com/open-telemetry/otel-arrow/pull/332)
- Upgrade to Arrow v18.
  [#321](https://github.com/open-telemetry/otel-arrow/pull/321)
- Upgrade to v0.122.x of collector dependencies.
  [#307](https://github.com/open-telemetry/otel-arrow/pull/307)

## [0.34.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.34.0) - 2025-02-25

- Upgrade to v0.120.0 of collector dependencies.
  [#292](https://github.com/open-telemetry/otel-arrow/pull/292)

## [0.33.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.33.0) - 2025-02-06

- Upgrade to v0.119.0 of collector dependencies.
  [#285](https://github.com/open-telemetry/otel-arrow/pull/285),
  [#286](https://github.com/open-telemetry/otel-arrow/pull/286)
- Perform additional updates in otel-arrow for upstream `MetricsLevel`
  deprecation. [#287](https://github.com/open-telemetry/otel-arrow/pull/287)

## [0.32.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.32.0) - 2025-01-24

- Make a generic `AttributesStore` in pkg/arrow.
  [#276](https://github.com/open-telemetry/otel-arrow/pull/276)
- Update to v0.117.0 collector dependencies.
  [#277](https://github.com/open-telemetry/otel-arrow/pull/277),
  [#279](https://github.com/open-telemetry/otel-arrow/pull/279)
- Deprecate local versions of `fileexporter` and `filereceiver` in favor of
  upstream components with related README changes.
  [#278](https://github.com/open-telemetry/otel-arrow/pull/278)
- Made an incremental step towards deprecating `MetricsLevel` usage in the
  project. [#283](https://github.com/open-telemetry/otel-arrow/pull/283)

## [0.31.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.31.0) - 2024-11-19

- Update to v0.114.0 collector dependencies.
  [#274](https://github.com/open-telemetry/otel-arrow/pull/274)
- Empty SpanID bug-fix.
  [#273](https://github.com/open-telemetry/otel-arrow/pull/273)

## [0.30.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.30.0) - 2024-11-06

- Update to v0.113.0 collector dependencies.
  [#269](https://github.com/open-telemetry/otel-arrow/pull/269)

## [0.29.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.29.0) - 2024-10-17

- Fix nullable setting in Arrow schema.
  [#264](https://github.com/open-telemetry/otel-arrow/pull/264)
- Fix bucket count used in test histogram data.
  [#265](https://github.com/open-telemetry/otel-arrow/pull/265)
- Update to v0.111.0 collector dependencies; concurrent batch processor
  component name fix.
  [#266](https://github.com/open-telemetry/otel-arrow/pull/266)

## [0.28.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.28.0) - 2024-10-09

- Concurrent batch processor: deadlock introduced in #247 fixed.
  [#257](https://github.com/open-telemetry/otel-arrow/pull/257)

## [0.27.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.27.0) - 2024-09-25

- Concurrent batch processor: concurrency limit for legacy behavior or
  otherwise. [#254](https://github.com/open-telemetry/otel-arrow/pull/254)
- Concurrent batch processor: EarlyReturn legacy compat feature.
  [#253](https://github.com/open-telemetry/otel-arrow/pull/253)
- Concurrent batch processor: Synchronize with upstream; removes in-flight bytes
  metric, removes panic recovery as unnecessary divergence.
  [#251](https://github.com/open-telemetry/otel-arrow/pull/251)
- Update collector dependencies to v0.110.0/v1.16.0; remove validation connector
  [#252](https://github.com/open-telemetry/otel-arrow/pull/252)

## [0.26.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.26.0) - 2024-09-06

- Concurrent batch processor: tracing improvements.
  [#238](https://github.com/open-telemetry/otel-arrow/pull/238),
  [#241](https://github.com/open-telemetry/otel-arrow/pull/241)
- Update to latest OTel-Collector & OTel-Go dependencies.  Remove collector
  packages now included in collector-contrib/internal/otelarrow.
  [#245](https://github.com/open-telemetry/otel-arrow/pull/245)
- Concurrent batch processor: remove support for in-flight limits.
  [#247](https://github.com/open-telemetry/otel-arrow/pull/248)

## [0.25.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.25.0) - 2024-07-17

- Wrap concurrentbatchprocessor errors
  [#235](https://github.com/open-telemetry/otel-arrow/pull/235)
- Update to OTel-Collector v0.105.0, which includes the OTel-Arrow components.
  [#233](https://github.com/open-telemetry/otel-arrow/pull/233)
- Remove the primary exporter/receiver components, update references and
  documentation. [#230](https://github.com/open-telemetry/otel-arrow/pull/230)
- Update to Arrow v17.
  [#231](https://github.com/open-telemetry/otel-arrow/pull/231)

## [0.24.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.24.0) - 2024-06-05

- Jitter is applied to once per process, not once per stream.
  [#199](https://github.com/open-telemetry/otel-arrow/pull/199)
- Network statistics tracing instrumentation simplified.
  [#201](https://github.com/open-telemetry/otel-arrow/pull/201)
- Protocol includes use of more gRPC codes.
  [#202](https://github.com/open-telemetry/otel-arrow/pull/202)
- Receiver concurrency bugfix.
  [#205](https://github.com/open-telemetry/otel-arrow/pull/205)
- Concurrent batch processor size==0 bugfix.
  [#208](https://github.com/open-telemetry/otel-arrow/pull/208)
- New integration testing.
  [#210](https://github.com/open-telemetry/otel-arrow/pull/210)
- Use gRPC Status codes in the Arrow exporter.
  [#211](https://github.com/open-telemetry/otel-arrow/pull/211)
- Fix stream-shutdown race in Arrow receiver.
  [#212](https://github.com/open-telemetry/otel-arrow/pull/212)
- Avoid work for already-canceled requests.
  [#213](https://github.com/open-telemetry/otel-arrow/pull/213)
- Call IPCReader.Err() after reader loop.
  [#215](https://github.com/open-telemetry/otel-arrow/pull/215)
- Update to Arrow-Go v16.1.0.
  [#218](https://github.com/open-telemetry/otel-arrow/pull/218)
- Update to OpenTelemetry Collector v0.102.x.
  [#219](https://github.com/open-telemetry/otel-arrow/pull/219)

## [0.23.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.23.0) - 2024-05-09

- Remove the OTel-Arrow exporter FIFO prioritizer.  Let "leastloaded" imply
  least-loaded over all streams and use this behavior by default.
  [#186](https://github.com/open-telemetry/otel-arrow/pull/186)

- Fix concurrentbatchproccessor bug to correctly propagate metadataKeys for
  multi shard batching.
  [#184](https://github.com/open-telemetry/otel-arrow/pull/184)

- Refactor otelarrowreceiver to do stream.Recv, request processing, and
  stream.Send in separate goroutines.
  [#181](https://github.com/open-telemetry/otel-arrow/pull/181)

- Add a semaphore package to limit bytes admitted and total number of waiters.
  [#174](https://github.com/open-telemetry/otel-arrow/pull/174)

## [0.22.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.22.0) - 2024-04-16

- Add load prioritization mechanism and "leastloaded" policy.
  [#178](https://github.com/open-telemetry/otel-arrow/pull/178)

## [0.21.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.21.0) - 2024-04-10

- Bump versions to latest 0.98.0 1.25.0
  [#175](https://github.com/open-telemetry/otel-arrow/pull/175)

- Update examples; add "shutdown", remove generator
  [#171](https://github.com/open-telemetry/otel-arrow/pull/171)

- Improve logging at Arrow stream shutdown; avoid the explicit Canceled message
  at stream lifetime
  [#170](https://github.com/open-telemetry/otel-arrow/pull/170)

- More lint from opentelemetry-collector-contrib PR 32015
  [#168](https://github.com/open-telemetry/otel-arrow/pull/168)

- Lint fixes for OTel-Arrow receiver in OTel-Collector-Contrib
  [#167](https://github.com/open-telemetry/otel-arrow/pull/167)

- Enable ci/cd build and test
  [#166](https://github.com/open-telemetry/otel-arrow/pull/166)

## [0.20.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.20.0) - 2024-03-27

- Lint fixes, renames, and validation update to follow conventions of
  otel-collector-contrib repository.
  [#163](https://github.com/open-telemetry/otel-arrow/pull/163)

- Update Otel Collector core dependency from `v0.96.0` to `v0.97.0`
  [#164](https://github.com/open-telemetry/otel-arrow/pull/164)

## [0.19.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.19.0) - 2024-03-26

- Fix arrow log encoder panic caused by empty attribute values.
  [#159](https://github.com/open-telemetry/otel-arrow/pull/159)

- Remove deprecated obsreporttest package.
  [#161](https://github.com/open-telemetry/otel-arrow/pull/161)

## [0.18.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.18.0) - 2024-03-06

- Update Otel Collector core dependency from `v0.94.1` to `v0.96.0`.
  [#155](https://github.com/open-telemetry/otel-arrow/pull/155)

## [0.17.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.17.0) - 2024-02-13

- Otel-Arrow receiver cleanups to help migrate component to
  `opentelemetry-collector-contrib` repo.
  [#146](https://github.com/open-telemetry/otel-arrow/pull/146)

- Add span attributes for uncompressed request size as part of netstats package.
  [#149](https://github.com/open-telemetry/otel-arrow/pull/149)

- Add metrics to record Otel-Arrow receiver in-flight bytes and items.
  [#150](https://github.com/open-telemetry/otel-arrow/pull/150)

- Cleanup deprecated telemetry object.
  [#151](https://github.com/open-telemetry/otel-arrow/pull/151)

- Update Otel Collector core dependency from `v0.92.0` to `v0.94.1`.
  [#153](https://github.com/open-telemetry/otel-arrow/pull/153)

## [0.16.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.16.0) - 2024-01-19

- Use go-1.20 in CI/CD and go.mods.
  [#144](https://github.com/open-telemetry/otel-arrow/pull/144)

## [0.15.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.15.0) - 2024-01-17

- Remove unused `mixed_signals` feature and associated protocol elements,
  regenerate mocks using go.uber.org/mock@v0.4.0, repair CI/CD pipeline.
  [#135](https://github.com/open-telemetry/otel-arrow/pull/135),
  [#136](https://github.com/open-telemetry/otel-arrow/pull/136).
- Add tracing support to the OTel-Arrow exporter and receiver.
  [#137](https://github.com/open-telemetry/otel-arrow/pull/139)

## [0.14.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.14.0) - 2024-01-11

- Remove two deprecated fields, both concurrent batch processor
  `max_in_flight_bytes` and otelarrow receiver `memory_limit` fields have
  corresponding `_mib` field names for consistency.
- OTel-Arrow exporter: Do not treat PartialSuccess as errors (see
  [#9243](https://github.com/open-telemetry/opentelemetry-collector/issues/9243)).
  [#130](https://github.com/open-telemetry/otel-arrow/pull/130)
- Use OTel Collector v0.92.0.
  [#131](https://github.com/open-telemetry/otel-arrow/pull/131)
- Use Apache Arrow v14.0.2 dependencies.
  [#132](https://github.com/open-telemetry/otel-arrow/pull/132)

## [0.13.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.13.0) - 2023-12-20

- Concurrent batch processor: Fail fast for large batch sizes.
  [#126](https://github.com/open-telemetry/otel-arrow/pull/126)
- Add the core OTLP receiver to the otelarrowcol build, for its HTTP support.
  [#125](https://github.com/open-telemetry/otel-arrow/pull/125)
- Let span context propagate through the concurrent batch processor.
  [#123](https://github.com/open-telemetry/otel-arrow/pull/123)
- Lint: use `max_in_flight_size_mib` as the configuration for maximum
  in-flight-bytes. [#121](https://github.com/open-telemetry/otel-arrow/pull/121)
- Remove HTTP support from the OTel-Arrwo receiver.
  [#120](https://github.com/open-telemetry/otel-arrow/pull/120)
- Remove the stream_unique metric attribute.
  [#119](https://github.com/open-telemetry/otel-arrow/pull/119)

## [0.12.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.12.0) - 2023-12-04

- Update to OpenTelemetry Collector v0.90.1 dependencies. (#116)
- Bug-fix for `_in_flight_bytes` metric. (#115)

## [0.11.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.11.0) - 2023-11-28

- "concurrentbatchprocessor" supports two new metrics, names ending
  `_in_flight_bytes` and `_batch_send_latency`. (#111, #112)

## [0.10.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.10.0) - 2023-11-17

- "concurrentbatchprocessor" component is ready for production testing. (#93)

## [0.9.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.9.0) - 2023-11-15

- No changes, testing release process.

## [0.8.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.8.0) - 2023-11-15

- No changes, testing release process.

## [0.7.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.7.0) - 2023-11-10

- New "concurrentbatchprocessor" component under development (#71, #79, #90)
- Update examples, add Docker build (#92)
- Collector v0.88.0 dependency updates (#76)
- Network statistics correctness (#70)
- Zstd compression level is configurable (#81)
- Instrumentation on schema changes (#77)
- Compression rate degradation fix (#82)

## [0.6.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.6.0) - 2023-10-17

- Collector v0.87.0 dependency updates, CI/minor memory optimization (#65).

## [0.5.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.5.0)

- Memory leak fixes, new instrumentation.  See #47, #52, #53, #54, #55, #56, and
  #57.

## [0.4.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.4.0) - 2023-09-06

- No code changes from v0.3.0, working on go module relationship issues.

## [0.3.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.3.0) - 2023-08-31

- This release includes a BREAKING CHANGE :stop_sign: :stop_sign: :stop_sign:
  :stop_sign: :stop_sign:, see #27.  Also includes #24, #29, #30, #36.

## [0.2.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.2.0) - 2023-08-25

- Includes fixes for stream lifetime, payload compression option, README
  updates: #13, #20, #21, #22, and #23.

## [0.1.0](https://github.com/open-telemetry/otel-arrow/releases/tag/v0.1.0) - 2023-08-17

- This is the first tagged release of the OTel Arrow project.
