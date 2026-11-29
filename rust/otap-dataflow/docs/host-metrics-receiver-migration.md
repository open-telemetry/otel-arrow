# Migrating from the Collector `hostmetricsreceiver`

<!-- markdownlint-disable MD013 -->

This guide is for users of the OpenTelemetry Collector-Contrib
`hostmetricsreceiver` (Linux) who want the OTAP Dataflow Engine
`receiver:host_metrics` to produce the same series.

The Rust receiver keeps emitting semantic-convention names, attributes and
values by default. Compatibility is opt-in and has two parts:

1. **Receiver options** collect measurements and value semantics that a rename
   cannot reproduce: per-CPU series, the full CPU and memory state sets,
   Collector mount selection, the process status breakdown, per-process
   Resources and the measurements the receiver did not collect before.
2. **A `processor:transform` pipeline** renames metrics, units and attributes,
   maps attribute values, scales values, changes one value type and edits
   resource attributes.

The mapping in this guide was checked against Collector-Contrib
`hostmetricsreceiver` v0.166.0 with its default feature gates and gopsutil
v4.26. A test runs the example pipeline on a fixture host and compares every
resulting metric with the Collector definitions: name, unit, instrument kind,
monotonicity, cumulative temporality, value type, attribute keys, attribute
values and start time.

## Quick start

Use [`configs/host-metrics-collector-compat.yaml`](../configs/host-metrics-collector-compat.yaml)
as the starting point. It collects all 51 Linux metrics and reshapes them:

```text
df_engine --config configs/host-metrics-collector-compat.yaml --num-cores 1
```

The receiver needs a one-core source pipeline. Use `exporter:topic` to fan out
to multicore processing.

The machine-readable mapping, with per-metric units, value types, scale,
attribute keys and attribute values, is
[`collector_mapping.yaml`](../crates/core-nodes/src/receivers/host_metrics_receiver/compat/collector_mapping.yaml).

## Translating a Collector configuration

| Collector config | Rust config |
| --- | --- |
| `collection_interval` | `collection_interval`; per-family `interval` overrides are also available |
| scraper enabled and `metrics.<name>.enabled` | `metrics.enable` with the Rust metric name; use `metrics.exclusive: true` to emit exactly the listed metrics |
| `cpu` scraper (per-CPU series) | `families.cpu.per_cpu: true` and `families.cpu.collector_compat: true` |
| `memory` scraper states | `families.memory.collector_compat: true` |
| `filesystem` scraper | `families.filesystem.collector_compat: true`; filters keep the same meaning |
| `processes` scraper (count by status) | `families.processes.status_breakdown: true` |
| `process` scraper | `families.processes.mode: summary_and_per_process_resource` |
| process `include` and `exclude` | `families.processes.process.include` and `.exclude` (see differences) |
| `mute_process_all_errors` | Always on for exited processes and permission errors; skips are counted in `process_reads_skipped` |
| process `resource_attributes` | `families.processes.process.resource_labels` (defaults match the Collector; cgroup is opt-in) |
| `root_path` | `host_view.root_path` |
| several receivers in one process | `allow_multiple_instances: true`, one receiver per pipeline (see below) |

The Rust receiver adds `host.id`, `host.name`, `host.arch` and `os.type` to the
host Resource; the pipeline removes them. Delete the `remove resource.attributes`
statement from the example's first query if you want to keep them.

## Metric mapping

Receiver names are the names listed under `metrics.enable`. The transform
renames them to the Collector names. "New" marks measurements added to the
receiver for this migration (opt-in, see
[the design doc](host-metrics-receiver.md#v1-metric-families)).

### CPU, load and system

| Collector metric | Receiver metric | Notes |
| --- | --- | --- |
| `system.cpu.time` | `system.cpu.time` | `cpu.logical_number` becomes `cpu="cpuN"`, `cpu.mode` becomes `state`, `iowait` becomes `wait`; needs per-CPU and `collector_compat` |
| `system.cpu.utilization` | `system.cpu.utilization` | as above; state delta divided by the total delta of the CPU |
| `system.cpu.frequency` | `system.cpu.frequency` | integer Hz becomes a double gauge; `cpu="cpuN"` |
| `system.cpu.logical.count`, `system.cpu.physical.count` | same | none |
| `system.cpu.load_average.{1m,5m,15m}` | same | `cpu_average` normalization is not supported |
| `system.uptime` | `system.uptime` | the Collector reports whole seconds |

### Disk and filesystem

| Collector metric | Receiver metric | Notes |
| --- | --- | --- |
| `system.disk.io`, `.io_time`, `.operation_time` | same | `system.device` becomes `device`, `disk.io.direction` becomes `direction` |
| `system.disk.merged`, `system.disk.operations` | same | unit `{operation}` becomes `{operations}` |
| `system.disk.pending_operations` | `system.disk.pending_operations` | New; `/proc/diskstats` in-flight count |
| `system.disk.weighted_io_time` | `system.disk.weighted_io_time` | New; milliseconds converted to seconds |
| `system.filesystem.usage` | `system.filesystem.usage` | keys `device`, `mode`, `mountpoint`, `type`, `state`; needs `collector_compat` |
| `system.filesystem.utilization` | `system.filesystem.utilization` | `used / (used + free)` with no `state`; needs `collector_compat` |
| `system.filesystem.inodes.usage` | `system.filesystem.inodes.usage` | New; `used` and `free` from `statvfs` |

Both receivers report every device in `/proc/diskstats` (including loop,
`dm-*` and partitions) and every interface in `/proc/net/dev` (including `lo`)
unless a filter excludes them. Use the receiver's `include` and `exclude`
filters, which accept the same strict and regexp matching plus glob.

### Memory and paging

| Collector metric | Receiver metric | Notes |
| --- | --- | --- |
| `system.memory.usage`, `system.memory.utilization` | same | `system.memory.state` becomes `state`, `buffers` becomes `buffered`; `collector_compat` adds the slab states and folds reclaimable slab into `cached`; `used` is total minus available in both |
| `system.memory.limit` | `system.memory.limit` | none |
| `system.memory.page_size` | `system.memory.page_size` | New |
| `system.linux.memory.available` | `system.memory.linux.available` | renamed |
| `system.linux.memory.dirty` | `system.linux.memory.dirty` | New |
| `system.paging.faults`, `system.paging.operations` | same | `system.paging.fault.type` becomes `type`; direction `in` and `out` become `page_in` and `page_out`; unit `{fault}` becomes `{faults}`; **values are multiplied by 4096** because gopsutil does so for every `/proc/vmstat` counter |
| `system.paging.usage`, `system.paging.utilization` | same | `system.device` becomes `device`, `system.paging.state` becomes `state` |

### Network and processes

| Collector metric | Receiver metric | Notes |
| --- | --- | --- |
| `system.network.io` | `system.network.io` | `network.interface.name` becomes `device`, `network.io.direction` becomes `direction` |
| `system.network.errors` | same | unit `{error}` becomes `{errors}` |
| `system.network.packets` | `system.network.packet.count` | renamed; the receiver keys this metric by `system.device` |
| `system.network.dropped` | `system.network.packet.dropped` | renamed |
| `system.network.connections` | `system.network.connection.count` | New; `network.transport` becomes `protocol`; states are reported in gopsutil spelling (`ESTABLISHED`, `FIN_WAIT1`, `CLOSE`, ...); all eleven states are reported |
| `system.network.conntrack.count`, `.max` | same | New; skipped quietly when the conntrack files are absent |
| `system.processes.count` | `system.process.count` | renamed; `process.state` becomes `status`, `defunct` becomes `zombies`; needs `status_breakdown` |
| `system.processes.created` | `system.process.created` | renamed |

### Per-process metrics

Per-process metrics need `processes.mode: summary_and_per_process_resource`.
Each process is its own Resource, as in the Collector.

| Collector metric | Receiver metric | Notes |
| --- | --- | --- |
| `process.cpu.time`, `process.cpu.utilization` | same | `cpu.mode` becomes `state` with `user`, `system`, `wait`; utilization is the delta divided by elapsed time and the logical CPU count |
| `process.disk.io` | `process.disk.io` | `disk.io.direction` becomes `direction`; in this mode the receiver reports `rchar` and `wchar`, as gopsutil does |
| `process.disk.operations` | `process.disk.operations` | New; `syscr` and `syscw` |
| `process.memory.usage`, `process.memory.virtual` | same | none |
| `process.memory.utilization` | `process.memory.utilization` | New; the receiver reports a 0 to 1 ratio and the transform multiplies it by 100 |
| `process.threads` | `process.thread.count` | renamed; unit `{thread}` becomes `{threads}` |
| `process.open_file_descriptors` | `process.unix.file_descriptor.count` | New; renamed and unit `{file_descriptor}` becomes `{count}` |
| `process.signals_pending` | `process.signals_pending` | New; numeric value of the `ShdPnd` signal mask, which is what gopsutil reports |
| `process.paging.faults` | `process.paging.faults` | New; `system.paging.fault.type` becomes `type`; unit `{fault}` becomes `{faults}` |
| `process.context_switches` | `process.context_switches` | New; summed over all threads; `process.context_switch.type` becomes `type`; unit becomes `{count}` |
| `process.uptime` | `process.uptime` | none |

The Resource carries `process.pid`, `process.parent_pid`,
`process.executable.name`, `process.executable.path`, `process.command`,
`process.command_line` and `process.owner`, with the Collector's formats: the
executable name is the kernel command name extended from `argv[0]` when it is
truncated at 15 bytes, the command is `argv[0]`, the command line joins all
arguments with spaces, kernel threads report empty strings, and the owner is
resolved through the host `/etc/passwd` (no owner when the user id is unknown).
`process.linux.cgroup` is renamed to `process.cgroup` by the pipeline.

## What the transform does

The example pipeline has two `processor:transform` nodes:

1. `collector_series` (a `metrics` query):
   - renames data point attribute keys with `apply data_points { rename ... }`
     (several stages, because one rename statement cannot map two keys to the
     same name);
   - derives `cpu` from `cpu.logical_number`;
   - maps attribute values with `if` and `else if` over `attributes[...]`;
   - renames metrics and sets units with an `if` chain over `name`;
   - applies the 4096 and 100 factors with `scale_metric`;
   - removes the host resource attributes and renames the cgroup attribute.
2. `collector_value_types` (a `gauges` query): converts the CPU frequency data
   points from integer to double with `set double_value = int_value as Double`.

## Differences that remain

- **Process name filters.** The Collector matches process `include` and
  `exclude` against the executable name only. The receiver matches either the
  command or the executable name.
- **`scrape_process_delay` and `cpu_average`** are not supported.
- **Whole-second uptime.** The Collector derives `system.uptime` from the boot
  time and reports whole seconds.
- **Process create time.** In the Resource mode it is truncated to whole
  seconds, as in the Collector, so series have the same start time.
- **Filesystem edge cases.** Empty filesystems (used plus free is zero) are not
  reported because the Collector value would be NaN. Mount selection covers
  gopsutil's block-device and bind-mount rules; exotic mount namespaces can
  differ.
- **Counter resets.** For host counters the receiver moves the start time to the
  reset time when a counter decreases; the Collector keeps the boot time.
- **Rounding.** The Collector rounds ratios and seconds to the precision of
  their inputs; the receiver does not. Compare values with a tolerance.
- **Process cap.** The Collector has no process limit. `max_processes: 0` is
  unlimited up to the 65,535 metric rows an OTAP batch can hold. The receiver
  keeps 1,024 rows for host metrics and spends one row per selected per-process
  metric and process, so with all 13 per-process metrics selected it reads up
  to about 4,900 processes; the rest are dropped and counted in
  `process_reads_skipped`.

## Running several receivers

A Collector deployment can run several `hostmetricsreceiver` instances, for
example one per collection interval. The Rust receiver rejects a second
receiver on the same host root by default only as a guard; set
`allow_multiple_instances: true` on each receiver to allow it. Every receiver
scrapes independently, so give each receiver a disjoint selection
(`metrics.exclusive: true` with its own `enable` list) and run each in its own
one-core source pipeline. Overlapping selections produce duplicate series.

## Related docs

- [Host metrics receiver design](host-metrics-receiver.md)
- [Receiver README](../crates/core-nodes/src/receivers/host_metrics_receiver/README.md)
