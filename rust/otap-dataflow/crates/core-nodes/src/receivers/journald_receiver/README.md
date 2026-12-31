# Journald Receiver

<!-- markdownlint-disable MD013 -->

## Metadata

- Type: `receiver:journald` (`urn:otel:receiver:journald`)
- Feature gate: `journald`
- Stability: Experimental

## Overview

Linux-only receiver for local `systemd-journald` entries backed by the
`sd-journal` API. It reads structured journal records through runtime-loaded
`libsystemd.so.0`, uses journald source selection such as units, identifiers,
and priorities, and emits OTAP log records for downstream processing.

The receiver does not exec `journalctl` and does not read `.journal` files
directly. It uses journald cursors for progress tracking and advances the
durable checkpoint only after downstream Ack.

## Getting Started

Start at the end of the default system journal:

```yaml
groups:
  host:
    pipelines:
      collect:
        policies:
          resources:
            core_allocation:
              type: core_count
              count: 1
        nodes:
          journald:
            type: receiver:journald
            config:
              source_id: system
              start_at: end
          publish:
            type: exporter:topic
            config:
              topic: journald_logs
        connections:
          - from: journald
            to: publish
```

## Configuration

```yaml
type: receiver:journald
config:
  # Stable source identifier used in telemetry and checkpoint paths
  # (default: system). Only ASCII alphanumerics, "_", "-", and "." are allowed.
  source_id: system

  # Journal source. Named namespaces are reserved and rejected in v1.
  journal:
    root_path: /
    # namespace: default

  # Exact source filters. Empty lists install no filter for that field.
  # Empty entries are rejected and duplicates are removed.
  units: []
  identifiers: []

  # Priority filters. Use either priorities or max_priority, not both.
  priorities: [0, 1, 2, 3, 4, 5, 6, 7]
  # max_priority: warning

  # Where to start when no checkpoint exists: "end" or "beginning"
  # (default: end).
  start_at: end

  batch:
    # Maximum records per emitted batch (default: 1024).
    max_records: 1024
    # Maximum time to hold a partial batch before flushing (default: 200ms).
    max_flush_period: 200ms

  extraction:
    # Maximum copied bytes per journal entry (default: 1MiB).
    max_entry_bytes: 1MiB
    # Maximum copied bytes per field value (default: 256KiB).
    max_field_bytes: 256KiB
    # Maximum copied fields per journal entry (default: 256).
    max_fields_per_entry: 256
    # Behavior for oversized fields: "drop_and_count" (default).
    large_field_policy: drop_and_count

  checkpoint:
    # Root directory for cursor checkpoint files (default:
    # ${engine.state_dir}/journald).
    directory: "${engine.state_dir}/journald"
    # Maximum unacknowledged batches. Must be 1 in v1.
    max_in_flight_batches: 1
    # Behavior on downstream NACK: "rewind" or "fail" (default: rewind).
    on_nack: rewind
    # Missing cursor at startup: "next" (default), "oldest", "end", or "fail".
    on_missing_cursor: next
    # Maximum consecutive checkpoint commit failures (default: 5).
    max_consecutive_failures: 5

  # sd_journal_wait timeout (default: 1s, max: 5s).
  wait_timeout: 1s

  # Drain deadline budget (default: 5s, must be greater than wait_timeout).
  drain_timeout: 5s
```

Read a host journal mounted into a container and keep only warning-or-higher
records from selected units:

```yaml
type: receiver:journald
config:
  journal:
    root_path: /host
  units: ["ssh.service", "systemd-journald.service"]
  max_priority: warning
  batch:
    max_records: 512
    max_flush_period: 500ms
  checkpoint:
    directory: "${engine.state_dir}/journald"
    on_nack: rewind
```

## Configuration Options

| Field | Type | Default | Description |
| ----- | ---- | ------- | ----------- |
| `source_id` | string | `system` | Stable source identifier used for checkpoint paths and telemetry labels. |
| `journal.root_path` | path | `/` | Local or mounted host root used for `sd-journal` access. |
| `journal.namespace` | string | unset | Named namespaces are rejected in v1. |
| `units` | list | `[]` | Exact `_SYSTEMD_UNIT` matches. An empty list installs no unit filter. |
| `identifiers` | list | `[]` | Exact `SYSLOG_IDENTIFIER` matches. An empty list installs no identifier filter. |
| `priorities` | list | unset | Exact journald `PRIORITY` values to include. When unset, no priority filter is installed. |
| `max_priority` | enum | unset | Shorthand for all priorities up to the selected level. Mutually exclusive with `priorities`. |
| `start_at` | enum | `end` | `end` skips currently visible matching history when no checkpoint exists; see Limits for the head-recovery boundary risk. `beginning` reads existing entries. |
| `batch.max_records` | integer | `1024` | Maximum log records per emitted batch. |
| `batch.max_flush_period` | duration | `200ms` | Maximum time to hold a partial batch. |
| `extraction.max_entry_bytes` | byte size | `1MiB` | Maximum copied bytes per journal entry. |
| `extraction.max_field_bytes` | byte size | `256KiB` | Maximum copied bytes per field value. |
| `extraction.max_fields_per_entry` | integer | `256` | Maximum copied fields per journal entry. |
| `extraction.large_field_policy` | enum | `drop_and_count` | Oversized fields are dropped and counted. |
| `checkpoint.directory` | path | `${engine.state_dir}/journald` | Root directory for durable cursor checkpoints. `${engine.state_dir}` expands to `$OTAP_DF_STATE_DIR` or `.otap-state` when unset. |
| `checkpoint.max_in_flight_batches` | integer | `1` | Must be `1` in v1. |
| `checkpoint.on_nack` | enum | `rewind` | `rewind` resends the retained batch without reopening the journal; `fail` stops the source. |
| `checkpoint.on_missing_cursor` | enum | `next` | At startup, resume at the closest following match with `next`, replay retained history with `oldest`, skip retained entries with `end`, or stop for manual recovery with `fail`. |
| `checkpoint.max_consecutive_failures` | integer | `5` | Consecutive checkpoint write failures before failing the source. Must be greater than zero; unbounded retries are not supported in v1. |
| `wait_timeout` | duration | `1s` | Bounds idle wait and shutdown responsiveness. |
| `drain_timeout` | duration | `5s` | Drain deadline budget; must exceed `wait_timeout`. |

## Telemetry

These tables list telemetry emitted directly by this node. Common engine
runtime metric sets may also be attached by the pipeline telemetry policy.

### Metric Sets

#### `receiver.journald.lifecycle`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.journald.lifecycle.transitions` | `{transition}` | `transition.type` | Number of receiver lifecycle transitions (`start`, `drain`, `shutdown`). |

#### `receiver.journald.acknowledgements`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.journald.acknowledgements.responses` | `{response}` | `outcome` | Number of downstream acknowledgement responses (`success`, `refused`). |
| `receiver.journald.acknowledgements.rewinds` | `{rewind}` | `outcome` | Number of retained-batch replay requests triggered by downstream NACKs (`refused`); the name is retained for compatibility. |

#### `receiver.journald.checkpoints`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.journald.checkpoints.commits` | `{commit}` | `outcome` | Number of durable cursor checkpoint commits (`success`, `failure`). |

#### `receiver.journald.source`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.journald.source.events` | `{event}` | `error.type` | Number of journald source failures and checkpoint gaps (`permission`, `corrupt_journal`, `io_failure`, `checkpoint_cursor_lost`, `other`). |

#### `receiver.journald.output`

| Metric | Unit | Attributes | Description |
| --- | --- | --- | --- |
| `receiver.journald.output.batches` | `{batch}` | | Number of log batches emitted downstream. |
| `receiver.journald.output.records` | `{record}` | | Number of log records emitted downstream. |
| `receiver.journald.output.dropped_fields` | `{field}` | | Number of journald fields dropped by extraction limits. |

### Events

| Event | Severity | Description |
| --- | --- | --- |
| `journald_receiver.start` | `info` | Receiver started for the configured `source_id` and journal root path. |
| `journald_receiver.start_at_end_head_recovery` | `warn` | `start_at: end` found no matching tail anchor and repositioned to the journal head. |
| `journald_receiver.checkpoint_cursor_lost` | `warn` | A saved cursor was not found. Includes checkpoint and resume Unix timestamps in microseconds when available. |
| `journald_receiver.terminal_metrics.fail` | `warn` | Final metric delivery failed while the receiver was exiting with an error. |
| `journald_receiver.drain_ingress` | `info` | Receiver ingress drain started for the configured `source_id`. |
| `journald_receiver.shutdown` | `info` | Receiver shutdown completed for the configured `source_id`. |

## Limits

- `checkpoint.on_nack` currently applies to all NACKs. A separate disposition
  for permanent/partial rejection and fleet retry guarantees are tracked in
  [#5307](https://github.com/open-telemetry/otel-arrow/issues/5307).
- A missing cursor can result from rotation, a replaced journal, or a change to
  `journal.root_path`. Recovery uses `checkpoint.on_missing_cursor`, not
  `start_at`. `next` resumes at the closest following matching entry; explicit
  `oldest` can replay acknowledged history. Use `fail` to preserve a hard stop.
  Known access errors from both the initial and recovery
  checks prevent recovery, but these checks cannot identify every file-level
  error hidden by libsystemd.
- Checkpoints advance only after an Ack. Every NACK with `on_nack: rewind`
  replays the retained batch with a fresh delivery ID, even after journal vacuum,
  without reopening the reader. A restart before that
  Ack detects the missing cursor again; `end` can then skip uncommitted data.
- Gap warnings include a first-entry lookup after recovery positioning.
  `wait_timeout` bounds idle waits, not native journal reads or filesystem I/O.
- Linux only.
- Requires `libsystemd.so.0` and permission to read the selected journal.
  Startup fails clearly when journal files are present but fully unreadable;
  failing closed on partially readable journal trees is planned for production
  hardening.
- Must run in a one-core source pipeline. Use `receiver:journald` followed by a
  topic exporter to fan out to multicore downstream processing.
- Run one active journald receiver per host journal source
  (`journal.root_path` + namespace) unless duplicate collection is intentional.
  The receiver rejects duplicate journal sources inside one process, but v1 does
  not coordinate ownership across separate collector processes.
  Filters such as units, identifiers, and priorities do not define separate
  source ownership; two receivers with different filters but the same journal
  root/namespace still conflict in the same process.
- Named journal namespaces are not supported in v1.
- Kernel ring-buffer (`dmesg`) ingestion is not supported by this receiver.
- `checkpoint.max_in_flight_batches` must be `1` in v1.
- `wait_timeout` must be no more than `5s`, and `drain_timeout` must be greater
  than `wait_timeout`.
- Only one receiver in a process can target the same concrete journal source.
- Duplicate journald fields are emitted as repeated same-key attributes in the
  first implementation. Array coalescing is planned as a follow-up.
- With `start_at: end`, a process crash before the first successful checkpoint
  can skip entries already read from journald but not yet durably committed.
- With `start_at: end`, if no matching entry exists at startup, the receiver
  repositions to the journal head so future matching appends remain followable.
  A later journal invalidation (for example rotation, persistent-journal flush,
  or a newly mounted journal root) can expose pre-startup matching history.
  The receiver emits `journald_receiver.start_at_end_head_recovery` when this
  fallback is taken. A durable boundary guard remains tracked in issue #3399.
- Extraction limits are per entry and per field. There is no aggregate batch
  byte cap in v1, so tune `batch.max_records` and extraction limits for the
  expected host log volume and memory budget.
- Cross-process source locking is not implemented in v1; run one owner for a
  checkpoint identity (`source_id` and checkpoint directory) to avoid cursor
  races.
- NUMA pinning and placement are future work.

## Related Docs

- [Configuration model](../../../../../docs/configuration-model.md)
- [Journald receiver design](../../../../../docs/journald-receiver.md)
- [Core node catalog](../../../README.md)
