# Traffic Generator -- SUT Saturation Benchmarks

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `receiver:traffic_generator` (`urn:otel:receiver:traffic_generator`)
- Feature gate: `dev-tools`
- Stability: Experimental

## Overview

The traffic generator receiver emits synthetic or semantic-convention-derived
telemetry, or replays recorded telemetry, for tests, demos, and benchmark
scenarios. It is compiled only when
the `dev-tools` feature is enabled.

## Getting Started

Generate synthetic logs with pregenerated payloads:

```yaml
type: receiver:traffic_generator
config:
  data_source: synthetic
  generation_strategy: pre_generated
  traffic_config:
    production_mode: open
    max_batch_size: 1000
    metric_weight: 0
    trace_weight: 0
    log_weight: 1
    log_body_size_bytes: 1024
```

## Configuration

```yaml
type: receiver:traffic_generator
config:
  # Source of telemetry: semantic_conventions (default), synthetic, or
  # file_replay (see "File replay").
  data_source: synthetic

  # Semantic convention registry path when data_source is semantic_conventions.
  registry_path: ./semantic-conventions

  # Batch generation strategy: "fresh" or "pre_generated" (default: fresh).
  generation_strategy: pre_generated

  # Enables generated pdata ACK/NACK interests and waits for outstanding
  # completions during graceful drain (default: false).
  enable_ack_nack: false

  # Resource attributes rotated across batches (default: []).
  resource_attributes:
    - service.name: load-generator

  # Fixed or generated transport headers (default: {}).
  transport_headers:
    x-tenant-id: demo

  # Signal rate, batch size, and signal weights (required).
  traffic_config:
    production_mode: open
    signals_per_second: null
    max_signal_count: null
    max_batch_size: 1000
    metric_weight: 0
    trace_weight: 0
    log_weight: 1
    log_body_size_bytes: 1024
```

Transport-header names preserve their configured spelling. Names that differ
only by case remain distinct stored context entries.

## File replay

The `file_replay` data source replays requests recorded by the OpenTelemetry
Collector [file exporter][file-exporter]:

```yaml
type: receiver:traffic_generator
config:
  data_source:
    file_replay:
      # Paths or glob patterns per signal. A path without wildcards matches that
      # one file, and `**` matches any number of directories. Signals with an
      # empty list are not produced, but at least one signal needs a path.
      logs: ["/captures/logs/**/*.json"]
      metrics: ["/captures/metrics*.json"]
      traces: ["/captures/traces.json"]
      # Start over when the files of a signal run out (default: false).
      loop: false
      # Longest line to replay, not counting the newline (default: 64 MiB).
      max_line_bytes: 67108864
  traffic_config:
    production_mode: smooth
    signals_per_second: 10000
```

Files must use the exporter's default format: uncompressed OTLP JSON with one
request per line. Files created by `rotation` and `group_by` are supported.
Replay a finished capture: files are found when the receiver starts, and a file
that is gone by the time it is replayed stops the receiver with an error.

- **Batches:** each line is exported as one batch and is never split or merged.
  `max_batch_size`, the signal weights, `generation_strategy`, and the settings
  for synthetic data are ignored.
- **Order:** each signal replays its files one at a time, ordered by the
  timestamp that rotation adds to file names. Files without one sort last,
  because the Collector was still writing to them. Ties are ordered by path.
  Signals take turns, one batch each.
- **Rate:** `signals_per_second` is shared by all signals and is an average. The
  last batch in a one-second window can exceed it, in which case the next window
  sends less. At least one batch is sent per second, so batches larger than the
  rate exceed it: at the default rate of 30, a recording with 8192 records per
  batch replays at 8192 per second. `smooth` spreads batches over the window and
  `open` sends them at its start.
- **Timestamps:** the first record of every batch is moved to the current time,
  and all other timestamps in the batch keep their offset from it.
- **End of data:** without `loop`, the receiver idles until shutdown. With
  `loop`, each signal starts over independently. Replay also ends before the
  batch that would exceed `max_signal_count`.
- **Unusable lines:** malformed lines and lines longer than `max_line_bytes`
  are skipped and reported once per file. Long lines are never held in memory.
  The default limit fits every line that this engine's file exporter writes
  with its default `max_frame_bytes`. Lines of other signals are skipped, so a
  file can be matched by several signals.
- **Multiple cores:** every instance of the receiver replays all matched files.

Files are read one line at a time, so they can be larger than memory.

[file-exporter]: https://github.com/open-telemetry/opentelemetry-collector-contrib/tree/main/exporter/fileexporter

## Purpose

Verify that a **single traffic-gen sender core can saturate a single
`df_engine` (SUT) core** over OTLP gRPC, so that performance tests
don't need multiple load-generator cores.

```text
  sender (1 core)           SUT (1 core)            backend (1 core)
  traffic-gen -> OTLP-export --> OTLP-recv -> OTLP-export --> OTLP-recv -> noop
       :8080                     :8081                      :8082
```

## Configs (`bench/`)

| File                        | Role        | Pipeline                           |
|-----------------------------|-------------|------------------------------------|
| `sender-static-fresh.yaml`  | Load gen    | traffic-gen(fresh) -> OTLP export  |
| `sender-static-pregen.yaml` | Load gen    | traffic-gen(pregen) -> OTLP export |
| `sut-otlp-forward.yaml`     | SUT         | OTLP recv -> OTLP export           |
| `backend-noop.yaml`         | Backend     | OTLP recv -> noop                  |

## Quick start

```bash
cd rust/otap-dataflow
cargo build --release
bash crates/dev-nodes/src/receivers/traffic_generator/bench/bench.sh
```

---

## Results

Apple M3 Pro (14 cores, 24 GB), 1 pipeline core per process, release
build, logs only. Averaged over 4 runs.

| Config              | Throughput       | Sender core | SUT core     |
|---------------------|------------------|-------------|--------------|
| static/fresh 1KB    | ~480 K logs/sec  | ~82 %       | **~97 %**    |
| static/pregen 1KB   | ~500 K logs/sec  | ~66 %       | **~95 %**    |

---

## Conclusion

**Use `static` + `pre_generated` + `log_body_size_bytes: 1024`.**

This configuration saturates the SUT to ~95 % while consuming only
~66 % of a single sender core. `pre_generated` uses ~16 % less sender
CPU than `fresh` (~66 % vs ~82 %) at similar throughput, leaving more
headroom. One load-gen core is sufficient!

## Telemetry

These tables list telemetry emitted directly by this node. Common engine
runtime metric sets may also be attached by the pipeline telemetry policy.

### Metric Sets

#### `receiver.traffic_generator`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.traffic_generator.smooth.runs.terminations` | `{run}` | `outcome` | Number of smooth-mode production runs terminated, dimensionalized by outcome (`on_time`, `late`, `cancelled`). |
| `receiver.traffic_generator.smooth.payload.sends.attempts` | `{attempt}` | `attempt`, `outcome` | Number of smooth-mode payload send attempts, dimensionalized by kind of attempt (`initial`, `retry`) and outcome (`success`, `refused`, `failure`). |
| `receiver.traffic_generator.smooth.runs_started` | `{run}` | | Number of smooth-mode production runs started. |
| `receiver.traffic_generator.smooth.schedule_deadline_misses` | `{miss}` | | Number of times smooth mode detects a missed scheduling boundary. |
| `receiver.traffic_generator.completion.pending` | `{batch}` | | Number of subscribed batches waiting for Ack/Nack completion. |
| `receiver.traffic_generator.completion.drain_deadline_forced` | `{drain}` | | Number of drains forced to finish with unresolved batches at the deadline. |
| `receiver.traffic_generator.smooth.late_remaining_batches` | `{batch}` | | Number of batches remaining when smooth mode detects that a run is late. |
| `receiver.traffic_generator.smooth.late_remaining_items` | `{item}` | | Number of signal items remaining when smooth mode detects that a run is late. |
| `receiver.traffic_generator.smooth.run_batches` | `{batch}` | | Smooth-mode configured batches per one-second run. |
| `receiver.traffic_generator.smooth.batch_interval` | `ns` | | Smooth-mode configured interval between batches. |
| `receiver.traffic_generator.smooth.batch_tick_lateness_duration` | `s` | | Lateness of smooth-mode batch ticks relative to their scheduled instant. |
| `receiver.traffic_generator.smooth.payload_generate_duration` | `s` | | Wall-clock time spent generating or cloning one smooth-mode payload. |
| `receiver.traffic_generator.smooth.payload_send_duration` | `s` | | Wall-clock time spent sending one smooth-mode payload into the downstream channel. |

### Events

| Event | Severity | Description |
| --- | --- | --- |
| `traffic_generator.smooth_run_behind` | `warn` | Smooth-mode generation did not finish before the next run tick. |
| `traffic_generator.open_run_behind` | `debug` | Open-loop generation remained behind schedule. |
| `traffic_generator.drain_ingress` | `info` | Receiver ingress drain started. |
| `traffic_generator.completion_drain.deadline_reached` | `warn` | Ack/Nack drain deadline expired with unresolved batches. |
| `traffic_generator.shutdown` | `info` | Receiver shutdown completed. |
| `traffic_generator.smooth_fallback_open` | `warn` | Smooth mode fell back to open-loop behavior. |
| `traffic_generator.file_replay.lines_skipped` | `warn` | A replayed file contained lines that are not valid OTLP JSON. Reported at the end of the file. |
| `traffic_generator.file_replay.no_batches` | `warn` | None of the files matched for a signal contained usable data, so the signal stopped. |
| `traffic_generator.file_replay.finished` | `info` | All recorded data was replayed, or `max_signal_count` was reached. |

## Limits

- This receiver is available only with the `dev-tools` feature.
- `semantic_conventions` data source requires access to the configured registry
  path at startup.
- `pre_generated` mode repeats timestamps and IDs from pregenerated batches.
- `production_mode: open` can produce as fast as the runtime allows.
- `file_replay` supports neither compressed nor protobuf files, and does not
  watch for new files.
- `file_replay` moves each batch to the current time separately. The start time
  of a cumulative metric therefore differs between batches, which can look like
  a counter reset.
- `file_replay` memory use depends on the longest line, which is not limited.
- `file_replay` does not report the `smooth` metrics.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Core node catalog](../../../README.md)
