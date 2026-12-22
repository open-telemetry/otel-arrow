# OTAP Dataflow Engine

[![build](https://github.com/open-telemetry/otel-arrow/actions/workflows/rust-ci.yml/badge.svg)](https://github.com/open-telemetry/otel-arrow/actions/workflows/rust-ci.yml)
[![build](https://github.com/open-telemetry/otel-arrow/actions/workflows/rust-audit.yml/badge.svg)](https://github.com/open-telemetry/otel-arrow/actions/workflows/rust-audit.yml)
[![codecov](https://codecov.io/gh/open-telemetry/otel-arrow/graph/badge.svg?token=tmWKFoMT2G&component=otap-dataflow)](https://codecov.io/gh/open-telemetry/otel-arrow)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![Slack](https://img.shields.io/badge/Slack-OTEL_Arrow-purple)](https://cloud-native.slack.com/archives/C07S4Q67LTF)

----

## Overview

The OTAP Dataflow Engine is a set of core Rust crates which combine
to produce an OpenTelemetry pipeline support, for use as an embedded
software component, providing a framework for collecting OpenTelemetry
data.

> [!NOTE]
> These Rust libraries are the main deliverable of Phase 2 of the OTel-Arrow
> project, as defined in the [project phases](../../docs/project-phases.md).
> The `df_engine` main program built through `cargo` in
> [`src/main.rs`](./src/main.rs) is provided as a means to test and validate
> OTAP pipelines built using the dataflow engine.

## Release builds

Choose a profile based on binary size, runtime performance, and build time:

- `release`: level `3` optimization with profiling line tables, without
  cross-crate LTO.
- `release-perf`: level `3` with fat LTO and one codegen unit to prioritize runtime
  performance, no debug information, and function symbols retained.
- `release-size`: level `z` with fat LTO and one codegen unit, no debug information,
  and function symbols retained to prioritize binary size while supporting
  diagnostics, accepting possible throughput loss.

Use `profiling` for the same optimizations as `release-perf` with full debug
information and symbols retained for profiling and debugging.

See [release profiles](docs/release-profiles.md) for build commands, feature
selection, and measurements with and without Transform.

## Architecture

![OTAP Dataflow Engine architecture](docs/images/architecture-high-level.svg)

The controller is the local control plane for pipeline groups. It allocates CPU
cores, spawns one worker thread per core, and owns lifecycle, coordination, and
runtime observability. Each pipeline runs a single-threaded engine instance per
assigned core, hot data paths stay within that thread, while cross-thread
coordination is handled through control messages and internal telemetry.

The admin HTTP server and observed-state store are driven by the controller for
runtime visibility and control. For details, see the controller and engine crate
READMEs.

## Features

The OTAP Dataflow engine consists of a number of major pieces. Here
are the major aspects of its design:

- OTel-Arrow first. The Apache Arrow record batch is the underlying
  data type used to represent "OTAP records", at the lowest level in
  our pipeline. The OTAP records format consists of a varying number
  of Arrow record batches per unit of data, representing hierarchical
  OpenTelemetry data in a column-oriented form, under a "star schema".
- Zero-copy to and from OTLP bytes. OTLP bytes are the standard for
  representing OpenTelemetry data on the wire. Through a custom
  implementation of Google Protocol buffers, we convert OTAP records
  directly to and from OTLP bytes without constructing intermediate
  data objects.
- Thread-per-core approach. Our design aims to support single-threaded
  _nothing-shared_ pipelines as our first priority. We make use of a
  [Local async
  runtime](https://docs.rs/tokio/latest/tokio/runtime/struct.LocalRuntime.html)
  freeing the pipeline from synchronizing instructions.
  Multi-threaded components are possible using `shared` adapters, but
  we choose single-threaded `local` components when possible.

The basic unit of data in an OTAP Dataflow pipeline is the OTAP
pipeline data object, `otel_arrow_dfe_otap::pdata::OtapPdata`. In the
hierarchy of types a pipeline component interacts with, this crate
`otel_arrow_dfe_otap::pdata` crate is a focal point. The `OtapPdata` data
type is a struct consisting of "context" and "payload", where context
is used for routing "Ack" and "Nack" responses, and payload has two
equivalent, signal-specific representations:

- OTLP bytes (Logs, Traces, Metrics): A signal-specific enum of
  `Vec<u8>` corresponding with one of the export requests (e.g.,
  `ExportLogsServiceRequest`).
- OTAP records (Logs, Traces, Metrics): A signal-specific array of
  [Arrow
  `RecordBatch`](https://docs.rs/arrow/latest/arrow/record_batch/struct.RecordBatch.html)
  objects defining aspects of the OpenTelemetry data model, where
  unused columns are omitted. For example, The Logs form of OTAP
  records consists of four record batches, corresponding with Logs,
  Log Attributes, Scope Attributes, and Resource Attributes.

Refer to the [OTAP basics](../../docs/otap_basics.md) documentation.

The [OTAP data model](../../docs/data_model.md) contains diagrams of
the many N-to-1 relationships expressed within an OTAP request.

## Major components

### Controller and Engine

See the controller and engine crate READMEs:

- [controller](./crates/controller/README.md).
- [engine](./crates/engine/README.md),

The `otel_arrow_dfe_engine` crate is located in `crates/engine`, here we
find the engine's overall architecture expressed:

- Local (unsynchronized) and shared (`Sync + Send`) code paths
- Queue-oriented message passing
- Separate control and data plane
- Effect handler for interacting with pipeline.

The engine's main entry point,
`otel_arrow_dfe_engine::PipelineFactory<PData>`, supports building a
single-thread pipeline for generic type `PData`. Generally, users do
not construct these, as they are managed by a controller instance.
Here are the key files to know about:

```text
crates/engine/lib.rs:    Effect handler extensions, pipeline factory
|-- attributes.rs:       Host, process/container IDs
|-- context.rs:          CPU, NUMA, thread context
|-- control.rs:          NodeControlMsg, AckMsg, NackMsg
|-- effect_handler.rs:   Component interfaces (network, clock, ack/nack)
|-- error.rs:            Structured errors
|-- exporter.rs:         Pipeline component (output only)
|-- message.rs:          The data and control plane messages
|-- node.rs:             The basic NodeId type
|-- pipeline_ctrl.rs:    Timer state, channel to all nodes
|-- processor.rs:        Pipeline component (input/input)
|-- receiver.rs:         Pipeline component (input only)
|-- runtime_pipeline.rs: Builds the graph of component channels
```

### OTAP: OTel-Arrow Protocol pipeline data

[See crate README.](./crates/otap/README.md)
The OTAP pipeline data type is defined here, therefore all of our
built-in components are provided here as well.  The main entry point
into this crate is the `otel_arrow_dfe_otap::pdata::OtapPdata` type with its
two alternate representations, OTAP records and OTLP bytes, specific
by signal type.

The PData type also facilitates datatype-aware aspects of interacting
with the pipeline engine, including `ProducerEffectHandlerExtension`,
for receivers and processors to subscribe to the `NodeControlMsg::Ack`
and `NodeControlMsg::Nack` messages, and
`ConsumerEffectHandlerExtension` for processors and exporters to
notify the next recipient in the chain of subscribers.

Here are the key files to know that support the components in this
crate:

```text
crates/otap/lib.rs:      OTAP Dataflow pipeline factory
|-- compression.rs:      OTLP and OTAP compression settings
|-- encoder.rs:          Computes OTAP from OTLP view representations
|-- metrics.rs           Metrics logic shared by several components
|-- pdata.rs             The OtapPdata type, effect handler extensions
|-- grpc/                gRPC settings, clients, and OTLP/OTAP servers
|-- http/                HTTP settings and the OTLP HTTP server
|-- otlp/                Transport-independent OTLP helpers
|-- receiver/            Cross-transport acknowledgement tracking
|-- fixtures.rs          Test support
|-- otap_mock.rs         Test support
|-- testing/             Test support
```

All gRPC services are implemented using
[Tonic](https://github.com/hyperium/tonic).

The major OTAP Dataflow components related to OTAP/OTLP pipeline transport are
listed next. Runtime components live in `otel-arrow-dfe-core-nodes`;
development-only components live in `otel-arrow-dfe-dev-nodes`.

#### Attributes processor

This component supports efficient low-level manipulation of OTAP
records. For example, this component supports O(1) column renaming for
OpenTelemetry data.

#### Debug processor

A simple component that prints information about the data passing
through, with configurable level of detail.

#### Error exporter

A simple component that returns a constant error message. All requests
fail.

#### Noop exporter

A simple component that returns success. All requests succeed.

#### Traffic Generator

A simple component to produce synthetic data from semantic convention registries.

#### Batch processor

A batching processor that works directly with OTAP records. This is
[based on lower-level support in the `otel-arrow-dfe-pdata`
crate](./crates/pdata/src/otap/batching.rs).

#### OTAP exporter

The OTAP streaming gRPC exporter. This corresponds with the
[`otelarrowexporter` Collector-Contrib exporter component][EXPORTER]
(i.e., this project's Phase 1 deliverable), based on Arrow IPC
streams over gRPC streams.

#### OTAP receiver

The OTAP streaming gRPC receiver. This corresponds with the
[`otelarrowreceiver` Collector-Contrib receiver component][RECEIVER],
this project's Phase 1 deliverable based on Arrow IPC streams over
gRPC streams.

#### OTLP exporter

The OTLP unary gRPC exporter. This corresponds with the `otlp`
Collector exporter component, exports standard OTLP bytes.

[RECEIVER]: https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/receiver/otelarrowreceiver/README.md
[EXPORTER]: https://github.com/open-telemetry/opentelemetry-collector-contrib/blob/main/exporter/otelarrowexporter/README.md

#### OTLP receiver

The OTLP unary gRPC exporter. This corresponds with the `otlp`
Collector receiver component, receives standard OTLP bytes using
[a Tonic server](https://github.com/hyperium/tonic).

#### Parquet exporter

The parquet exporter records the OTel-Arrow representation using
Parquet. While there is a direct translation between the OTel-Arrow
representation and Parquet, it requires changing several data types to
be compatible with Parquet. This component uses 32-bit identifiers, as
opposed to 16-bit identifiers used in OTel-Arrow batches, making large
batches of telemetry available for external engines to process.

#### Performance exporter

A simple component that collects and prints statistics about the
number of requests and items it sees, used for monitoring our
benchmarks.

#### Retry processor

The retry processor supports a configurable number of retries and
exponential back-off.

#### Signal type router

Supports routing OTAP data by signal type, enabling signal-specific
route destinations.

#### Syslog/CEF receiver

The Syslog/CEF receiver is considered a core component used to
establish the performance of the OTAP Dataflow system.

### Core Nodes

[See the core-node catalog.](./crates/core-nodes/README.md)

- Exporters: `console_exporter`, `noop_exporter`,
  `otap_exporter`, `otlp_grpc_exporter`, `otlp_http_exporter`,
  `parquet_exporter`, `topic_exporter`
- Processors: `attributes_processor`, `batch_processor`,
  `content_router`, `debug_processor`, `durable_buffer_processor`,
  `fanout_processor`, `filter_processor`, `retry_processor`,
  `signal_type_router`, `transform_processor`
- Receivers: `host_metrics_receiver`, `internal_telemetry_receiver`,
  `journald_receiver`, `otap_receiver`, `otlp_receiver`,
  `syslog_cef_receiver`, `topic_receiver`

### Development Nodes

[See the development-node catalog.](./crates/dev-nodes/README.md)

The unpublished `otel-arrow-dfe-dev-nodes` crate contains nodes for testing,
failure injection, and benchmarking. The default build enables them through
the `dev-tools` feature.

- Exporters: `error_exporter`, `perf_exporter`
- Processors: `delay_processor`
- Receivers: `traffic_generator`

### Contrib Nodes

[See crate README.](./crates/contrib-nodes/README.md)

The `otel-arrow-dfe-contrib-nodes` crate contains optional, feature-gated
exporters and processors that are registered into the OTAP pipeline
factory maps when enabled.

Contrib feature model:

- Aggregate exporter feature:
  - `contrib-exporters` enables all contrib exporters
- Aggregate processor feature:
  - `contrib-processors` enables all contrib processors
- Individual feature flags can still be enabled independently for
  smaller builds.

### Controller

[See crate README.](./crates/controller/README.md)

The `otel_arrow_dfe_controller` crate is located in `crates/controller` and is
the main entry point to construct an OTAP Dataflow pipeline instance. The
controller type, `otel_arrow_dfe_controller::Controller<PData>`, manages building,
running, and supervising one or more pipelines.

This component is responsible for making the assignment between OTAP
dataflow pipeline and individually-numbered CPU instances. The
`Controller::run_forever()` method is called to execute the pipeline.
Like the engine, the pipeline datatype `PData` is opaque to this crate.

### Config

[See crate README.](./crates/config/README.md)

Here, the configuration model for the OTAP Dataflow engine defines the
structs and conventions used to configure as well as observe the
pipeline, the engine, and the pipeline components.

For runtime YAML authoring, start with
[Configuration](./docs/configuration.md). Use the
[configuration model reference](./docs/configuration-model.md) when you need
exact field semantics, defaults, precedence rules, and validation behavior.

A number of example configurations are listed in
[`./configs`](./configs). These are deserialized into the
`otel_arrow_dfe_config::engine::OtelDataflowSpec` structs, defined in this crate.

### Channel

[See crate README.](./crates/channel/README.md)

Defines the low-level queues used in the OTAP dataflow pipeline,
`otel_arrow_dfe_channel::mpsc` and `otel_arrow_dfe_channel::mpmc`.

Defines a standard `SendError<T>` used to return failures throughout
the codebase to enable recovering from `try_send()`.

### Admin

[See crate README.](./crates/admin/README.md)

Defines an administrative portal for operators, an HTTP service
capable of displaying the current pipeline state, pipeline
configuration, debugging logs, and Prometheus metrics. This supports
primitive controls such as the ability to shut down the pipeline.

### State

[See crate README.](./crates/state/README.md)

Low-level library supporting the state transition diagram, enabling
observability for the state of the `Controller`.

### Telemetry

[See crate README.](./crates/telemetry/README.md)

The OTAP Dataflow system is built using a bespoke telemetry system, as
we needed to ensure NUMA-awareness from the start. Moreover, this
project is taking up a charter to investigate an OTel-Arrow first
approach to telemetry, hence we are working with the experimental
telemetry SDK here.

### PData

[See crate README.](./crates/pdata/README.md)

The `views` sub-module contains zero-copy machinery for:

- interpreting OTLP bytes using views to build OTAP records
- interpreting OTAP records using views to encode OTLP bytes

## Embedding in Custom Distributions

The engine crates are designed as reusable libraries. A custom binary can
link the same controller, factory, and node crates and register its own
components via `linkme` distributed slices -- exactly how `src/main.rs` works.

The `otel_arrow_dfe_controller::startup` module provides common helpers that every
embedding binary typically needs:

- **`validate_engine_components`** -- Checks that every node URN in a
  config maps to a registered component and runs per-component config
  validation.
- **`validate_controller_extensions`** -- Checks that every controller
  extension URN maps to a registered controller extension and runs
  extension-specific config validation.
- **`apply_cli_overrides`** -- Merges core-allocation and HTTP-admin
  bind overrides into an `OtelDataflowSpec`.
- **`system_info`** -- Returns a formatted string with CPU/memory info
  plus all registered component and controller extension URNs, useful for
  `--help` banners or diagnostics.
- **`shutdown_console_and_exit`** -- Stops the console writers after the
  run, reports the final status on stderr without waiting on a stalled
  reader, and exits the process with the run's exit code.

A minimal custom binary looks like this:

```rust
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_controller::{Controller, ControllerRunOptions, startup};

// Side-effect imports to register components via linkme.
use otel_arrow_dfe_core_nodes as _;
use otel_arrow_dfe_core_nodes::exporters::console_exporter::claim_structured_stdout;
// Bring your own contrib/custom nodes as needed.
// Bring your own controller extension crates the same way.

// Reference the pipeline factory (or define your own).
use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    otel_arrow_dfe_otap::crypto::install_crypto_provider()?;

    let mut cfg = OtelDataflowSpec::from_file("pipeline.yaml")?;

    // Apply any CLI overrides (core count, admin bind address, etc.)
    startup::apply_cli_overrides(&mut cfg, Some(4), None, None);

    // Validate that every node and controller extension URN in the config is registered.
    startup::validate_engine_components(&cfg, &OTAP_PIPELINE_FACTORY)?;
    startup::validate_controller_extensions(
        &cfg,
        &ControllerRunOptions::default().extensions,
    )?;

    // Print diagnostics on stderr, because stdout may carry `record_json` records.
    // Pass "system" here for the minimal example; in practice, align this
    // string with your binary's allocator feature (e.g. "jemalloc", "mimalloc").
    eprintln!("{}", startup::system_info(&OTAP_PIPELINE_FACTORY, "system"));

    // Reserve stdout for records before any pipeline starts; without this, a
    // `record_json` console exporter fails when it is created.
    claim_structured_stdout(&cfg);

    // Run the engine, then stop the console writers and exit. The status write
    // gives up quickly, so a stalled or closed stderr cannot hang the exit.
    let controller = Controller::new(&OTAP_PIPELINE_FACTORY);
    let result = controller.run_forever(cfg);
    startup::shutdown_console_and_exit(&result)
}
```

This pattern is analogous to the builder approach used by projects like
`bindplane-otel-collector` in the Go ecosystem. The default `src/main.rs`
is itself a thin wrapper over these library calls.

For a complete runnable example, see
[`examples/custom_collector.rs`](examples/custom_collector.rs).

### Generating a distribution from a manifest

Instead of writing the binary by hand, describe it in a YAML build
manifest and let `cargo xtask build-dist` generate (and build) the Cargo
project. Each listed crate is linked into the binary; node features select
which components are compiled in.

```yaml
dist:
  name: my-collector
  output_path: ./my-collector
  # engine_version: 0.70.0   # defaults to this checkout's version
  # engine_path: /path/to/rust/otap-dataflow   # build against a local checkout
  # crypto: ring             # ring | aws-lc | openssl | symcrypt
  # engine: rust             # rust | auto
# config_styles: [dfe]       # only the engine's native configuration
receivers:
  - crate: otel-arrow-dfe-core-nodes
    features: [otlp, otap]
exporters:
  - crate: otel-arrow-dfe-core-nodes
    features: [otlp]
  - crate: my-vendor-exporter
    version: "1.2"           # or path: / git: (+ rev, tag or branch)
```

```bash
cargo xtask build-dist my-collector.yaml                     # generate + release build
cargo xtask build-dist my-collector.yaml --skip-compilation  # generate only
```

- `otel-arrow-dfe-contrib-nodes` and `otel-arrow-dfe-contrib-extensions`
  have no default features, so list the ones you want (`contrib-nodes` and
  `contrib-extensions` select everything).
- Select the crypto backend with `dist.crypto` only; `crypto-*` features on
  engine crates are rejected.
- With `dist.engine_path`, the checkout's `[patch.crates-io]` path entries
  are carried into the generated project.

### Developing Controller Extensions

Controller extensions are trusted in-process tasks started by the controller
from `engine.controller.extensions`. They are intended for embedding binaries
that need to integrate controller-level behavior such as remote management,
monitoring, or fleet coordination. They are not exposed to pipeline nodes as
extension capabilities.

A downstream extension crate registers a statically linked factory with the
controller's `linkme` distributed slice:

```rust
use otel_arrow_dfe_controller::{
    CONTROLLER_EXTENSION_FACTORIES, ControllerExtensionContext,
    ControllerExtensionError, ControllerExtensionFactory,
    ControllerExtensionTaskFactory, distributed_slice,
};
use otel_arrow_dfe_config::validation::validate_typed_config;

pub const REMOTE_CONTROL_URN: &str = "urn:example:extension:remote_control";

#[derive(serde::Deserialize)]
struct RemoteControlConfig {
    endpoint: String,
}

#[allow(unsafe_code)]
#[distributed_slice(CONTROLLER_EXTENSION_FACTORIES)]
pub static REMOTE_CONTROL_EXTENSION: ControllerExtensionFactory =
    ControllerExtensionFactory {
        name: REMOTE_CONTROL_URN,
        description: "Remote controller integration.",
        documentation_url: "",
        validate_config: validate_remote_control_config,
        start: start_remote_control,
    };

fn validate_remote_control_config(
    config: &serde_json::Value,
) -> Result<(), otel_arrow_dfe_config::error::Error> {
    validate_typed_config::<RemoteControlConfig>(config)
}

fn start_remote_control(
    context: ControllerExtensionContext,
) -> Result<ControllerExtensionTaskFactory, ControllerExtensionError> {
    // Parse context.extension.config here and build any client state needed by
    // the running task.
    let extension_id = context.extension_id.clone();
    let control_plane = context.control_plane.clone();
    let observed_state = context.observed_state.clone();
    let telemetry_registry = context.telemetry_registry.clone();

    Ok(Box::new(move |cancellation_token| {
        Box::pin(async move {
            loop {
                tokio::select! {
                    _ = cancellation_token.cancelled() => {
                        return Ok(());
                    }
                    _ = tokio::time::sleep(
                        std::time::Duration::from_secs(30),
                    ) => {
                        // Run extension work here.
                        let _ = (
                            &extension_id,
                            &control_plane,
                            &observed_state,
                            &telemetry_registry,
                        );
                    }
                }
            }
        })
    }))
}
```

The embedding binary must link the extension crate, just like custom node
crates:

```rust
use my_remote_control_extension as _;
```

Then the engine configuration declares an instance whose `type` matches the
registered factory URN:

```yaml
engine:
  controller:
    extensions:
      remote_control:
        type: "urn:example:extension:remote_control"
        config:
          endpoint: "https://controller.example.com"
```

`ControllerRunOptions::default()` loads all linked controller extension
factories automatically. `startup::system_info(...)` lists the linked
controller extension URNs, which is the quickest way to verify that the final
binary contains the extension factory.

Controller extension task failures are treated as unrecoverable engine-level
failures. Extensions should handle transient errors internally, for example
with retry and backoff. Returning `Err` from the task requests global pipeline
shutdown and causes the controller to exit with
`ControllerExtensionRuntimeError`.

Controller extensions are statically linked Rust code. The engine does not load
controller extensions dynamically from shared libraries or configuration alone.

## Development Setup

**Requirements**:

- Rust >= 1.86.0
- Cargo

**Clone & Build**:

```bash
git clone https://github.com/open-telemetry/otel-arrow
cd otel-arrow/rust/otap-dataflow
cargo build --workspace
```

**Run Tests**:

```bash
cargo test --workspace
```

**Run Examples**:

```bash
cargo run --example <example_name>
```

**With Docker**:

```bash
docker build --build-context otel-arrow=../../ -f Dockerfile -t df_engine .
```

## Profiling

[Refer profiling Page](./PROFILING.md)

## Contributing

- [Contribution Guidelines](CONTRIBUTING.md)
- [Internal Telemetry Guidelines](docs/telemetry/README.md)
- Code of Conduct (TBD)

Before submitting a PR, please run the following commands:

```bash
# Prepare and check the entire project before submitting a PR or a commit
cargo xtask check
```

## :memo: License

Licensed under the [Apache License, Version 2.0](LICENSE).

## :telephone_receiver: Support & Community

CNCF Slack channel: [#otel-arrow](https://slack.cncf.io/)

## :star2: Roadmap

See our detailed [Roadmap](ROADMAP.md) for upcoming features and improvements.

## :white_check_mark: Changelog

- [CHANGELOG.md](CHANGELOG.md)
