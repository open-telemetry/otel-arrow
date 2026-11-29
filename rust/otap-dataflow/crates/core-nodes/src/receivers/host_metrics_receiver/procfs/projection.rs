// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use crate::receivers::host_metrics_receiver::ProcessMetricsConfig;
use crate::receivers::host_metrics_receiver::otap_builder::HostMetricsArrowBuilder;
use crate::receivers::host_metrics_receiver::selection::MetricSet;
use crate::receivers::host_metrics_receiver::semconv::{attr, metric};
use std::collections::{HashMap, HashSet};

use super::COUNTER_KEY_SEPARATOR;
use super::readings::{
    CpuInfo, CpuTimes, DiskStats, FilesystemStats, HugepageStats, LoadAverage, MemoryStats,
    NetworkStats, PROCESS_STATUS_NAMES, PagingStats, ProcessMetrics, ProcessStats, SwapStats,
    TcpStateCounts, frequency_hz_i64, saturating_i64,
};

/// Result of one host metrics scrape.
pub(crate) struct HostScrape {
    /// Collected host snapshot.
    pub snapshot: HostSnapshot,
    /// Number of source read errors skipped because other families succeeded.
    pub partial_errors: u64,
    /// Number of per-process reads skipped because the process exited,
    /// access was denied or the batch limit was reached.
    pub skipped_process_reads: u64,
    /// Number of optional kernel sources that were absent and skipped.
    pub skipped_optional_sources: u64,
}

/// One host metrics snapshot.
#[derive(Default)]
pub(crate) struct HostSnapshot {
    pub(super) now_unix_nano: u64,
    pub(super) start_time_unix_nano: u64,
    pub(super) counter_starts: CounterStarts,
    pub(super) memory_limit: bool,
    pub(super) memory_shared: bool,
    pub(super) memory_hugepages: bool,
    pub(super) process_metrics: ProcessMetricsConfig,
    pub(super) cpu: Option<CpuTimes>,
    pub(super) cpu_utilization: Option<CpuTimes>,
    pub(super) cpuinfo: CpuInfo,
    pub(super) load: Option<LoadAverage>,
    pub(super) memory: Option<MemoryStats>,
    pub(super) uptime_seconds: Option<f64>,
    pub(super) paging: Option<PagingStats>,
    pub(super) swaps: Vec<SwapStats>,
    pub(super) processes: Option<ProcessStats>,
    pub(super) per_processes: Vec<ProcessMetrics>,
    pub(super) disks: Vec<DiskStats>,
    pub(super) filesystems: Vec<FilesystemStats>,
    pub(super) networks: Vec<NetworkStats>,
    pub(super) resource: HostResource,
    /// Selected metrics. `None` emits everything the snapshot holds and no
    /// opt-in measurement.
    pub(super) selection: Option<MetricSet>,
    pub(super) cpu_collector_compat: bool,
    pub(super) memory_collector_compat: bool,
    pub(super) filesystem_collector_compat: bool,
    pub(super) per_cpu: Vec<(u32, CpuTimes)>,
    pub(super) per_cpu_utilization: Vec<(u32, CpuTimes)>,
    pub(super) page_size_bytes: Option<u64>,
    pub(super) tcp_connections: Option<TcpStateCounts>,
    pub(super) conntrack: Option<(u64, u64)>,
    pub(super) process_states: Option<[Option<u64>; 13]>,
    pub(super) process_resource: bool,
}

impl HostSnapshot {
    pub(super) fn has_metrics(&self) -> bool {
        self.cpu.is_some()
            || self.cpu_utilization.is_some()
            || !self.per_cpu.is_empty()
            || self.cpuinfo.logical_count != 0
            || self.cpuinfo.physical_count != 0
            || !self.cpuinfo.frequencies_hz.is_empty()
            || self.load.is_some()
            || self.memory.is_some()
            || self.uptime_seconds.is_some()
            || self.paging.is_some()
            || !self.swaps.is_empty()
            || self.processes.is_some()
            || !self.per_processes.is_empty()
            || !self.disks.is_empty()
            || !self.filesystems.is_empty()
            || !self.networks.is_empty()
            || self.tcp_connections.is_some()
            || self.conntrack.is_some()
    }

    /// Returns true when an opt-in measurement is selected.
    fn wants(&self, name: &str) -> bool {
        self.selection
            .is_some_and(|selection| selection.contains(name))
    }

    /// Converts a snapshot directly into an OTAP Arrow metrics batch.
    pub fn into_otap_records(
        self,
    ) -> Result<otel_arrow_dfe_pdata::otap::OtapArrowRecords, arrow::error::ArrowError> {
        let mut b = HostMetricsArrowBuilder::new().with_selection(self.selection);
        b.append_resource(&self.resource);
        project_snapshot(&self, &mut b);
        b.finish()
    }
}

#[derive(Clone, Default)]
pub(crate) struct HostResource {
    pub(crate) host_id: Option<String>,
    pub(crate) host_name: Option<String>,
    pub(crate) host_arch: Option<&'static str>,
}

pub(super) fn project_snapshot(snap: &HostSnapshot, b: &mut HostMetricsArrowBuilder) {
    let now = snap.now_unix_nano;
    let start = snap.start_time_unix_nano;
    let cs = &snap.counter_starts;

    // -- CPU ------------------------------------------------------------------
    let cpu_collector = snap.cpu_collector_compat;
    if !snap.per_cpu.is_empty() {
        let m = b.begin_counter_f64(metric::CPU_TIME, "s");
        for (index, cpu) in &snap.per_cpu {
            let (modes, count) = cpu_modes(cpu, cpu_collector);
            for (mode, value) in &modes[..count] {
                b.append_f64_sum_dp(m, start, now, *value, |w| {
                    w.int(attr::CPU_LOGICAL_NUMBER, i64::from(*index));
                    w.str(attr::CPU_MODE, mode);
                });
            }
        }
    } else if let Some(cpu) = snap.cpu {
        let m = b.begin_counter_f64(metric::CPU_TIME, "s");
        let (modes, count) = cpu_modes(&cpu, cpu_collector);
        for (mode, value) in &modes[..count] {
            b.append_f64_sum_dp(m, cs.get(metric::CPU_TIME, mode, start), now, *value, |w| {
                w.str(attr::CPU_MODE, mode);
            });
        }
    }
    if !snap.per_cpu_utilization.is_empty() {
        let m = b.begin_gauge_f64(metric::CPU_UTILIZATION, "1");
        for (index, cpu) in &snap.per_cpu_utilization {
            let (modes, count) = cpu_mode_values(cpu, cpu_collector);
            for (mode, value) in &modes[..count] {
                b.append_f64_gauge_dp(m, now, *value, |w| {
                    w.int(attr::CPU_LOGICAL_NUMBER, i64::from(*index));
                    w.str(attr::CPU_MODE, mode);
                });
            }
        }
    } else if snap.per_cpu.is_empty()
        && let Some(cpu) = snap.cpu_utilization
    {
        let m = b.begin_gauge_f64(metric::CPU_UTILIZATION, "1");
        let (modes, count) = cpu_mode_values(&cpu, cpu_collector);
        for (mode, value) in &modes[..count] {
            b.append_f64_gauge_dp(m, now, *value, |w| {
                w.str(attr::CPU_MODE, mode);
            });
        }
    }
    if snap.cpuinfo.logical_count != 0 {
        let m = b.begin_updown_i64(metric::CPU_LOGICAL_COUNT, "{cpu}");
        b.append_i64_sum_dp(
            m,
            start,
            now,
            saturating_i64(snap.cpuinfo.logical_count),
            |_| {},
        );
    }
    if snap.cpuinfo.physical_count != 0 {
        let m = b.begin_updown_i64(metric::CPU_PHYSICAL_COUNT, "{cpu}");
        b.append_i64_sum_dp(
            m,
            start,
            now,
            saturating_i64(snap.cpuinfo.physical_count),
            |_| {},
        );
    }
    if !snap.cpuinfo.frequencies_hz.is_empty() {
        let m = b.begin_gauge_i64(metric::CPU_FREQUENCY, "Hz");
        for (idx, &freq) in snap.cpuinfo.frequencies_hz.iter().enumerate() {
            let logical = i64::try_from(idx).unwrap_or(i64::MAX);
            b.append_i64_gauge_dp(m, now, frequency_hz_i64(freq), |w| {
                w.int(attr::CPU_LOGICAL_NUMBER, logical);
            });
        }
    }
    if let Some(load) = snap.load {
        let m = b.begin_gauge_f64(metric::CPU_LOAD_AVERAGE_1M, "{thread}");
        b.append_f64_gauge_dp(m, now, load.one_minute, |_| {});
        let m = b.begin_gauge_f64(metric::CPU_LOAD_AVERAGE_5M, "{thread}");
        b.append_f64_gauge_dp(m, now, load.five_minutes, |_| {});
        let m = b.begin_gauge_f64(metric::CPU_LOAD_AVERAGE_15M, "{thread}");
        b.append_f64_gauge_dp(m, now, load.fifteen_minutes, |_| {});
    }

    // -- Memory ---------------------------------------------------------------
    if let Some(memory) = snap.memory {
        let memory_collector = snap.memory_collector_compat;
        // The Collector reports reclaimable slab inside `cached` and as its
        // own state, next to the unreclaimable slab state.
        let cached = if memory_collector {
            memory.cached.saturating_add(memory.slab_reclaimable)
        } else {
            memory.cached
        };
        let states = [
            ("used", memory.used),
            ("free", memory.free),
            ("cached", cached),
            ("buffers", memory.buffered),
            ("slab_reclaimable", memory.slab_reclaimable),
            ("slab_unreclaimable", memory.slab_unreclaimable),
        ];
        let state_count = if memory_collector { 6 } else { 4 };
        let m = b.begin_updown_i64(metric::MEMORY_USAGE, "By");
        for (state, value) in &states[..state_count] {
            b.append_i64_sum_dp(m, start, now, saturating_i64(*value), |w| {
                w.str(attr::SYSTEM_MEMORY_STATE, state);
            });
        }
        if memory.total > 0 {
            let m = b.begin_gauge_f64(metric::MEMORY_UTILIZATION, "1");
            let total = memory.total as f64;
            for (state, value) in &states[..state_count] {
                b.append_f64_gauge_dp(m, now, *value as f64 / total, |w| {
                    w.str(attr::SYSTEM_MEMORY_STATE, state);
                });
            }
        }
        if memory.has_available {
            let m = b.begin_updown_i64(metric::MEMORY_LINUX_AVAILABLE, "By");
            b.append_i64_sum_dp(m, start, now, saturating_i64(memory.available), |_| {});
        }
        if snap.wants(metric::MEMORY_LINUX_DIRTY) {
            let m = b.begin_updown_i64(metric::MEMORY_LINUX_DIRTY, "By");
            b.append_i64_sum_dp(m, start, now, saturating_i64(memory.dirty), |_| {});
        }
        if let Some(page_size) = snap.page_size_bytes {
            let m = b.begin_gauge_i64(metric::MEMORY_PAGE_SIZE, "By");
            b.append_i64_gauge_dp(m, now, saturating_i64(page_size), |_| {});
        }
        let m = b.begin_updown_i64(metric::MEMORY_LINUX_SLAB_USAGE, "By");
        for (state, value) in [
            ("reclaimable", memory.slab_reclaimable),
            ("unreclaimable", memory.slab_unreclaimable),
        ] {
            b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                w.str(attr::SYSTEM_MEMORY_LINUX_SLAB_STATE, state);
            });
        }
        if snap.memory_limit {
            let m = b.begin_updown_i64(metric::MEMORY_LIMIT, "By");
            b.append_i64_sum_dp(m, start, now, saturating_i64(memory.total), |_| {});
        }
        if snap.memory_shared {
            let m = b.begin_updown_i64(metric::MEMORY_LINUX_SHARED, "By");
            b.append_i64_sum_dp(m, start, now, saturating_i64(memory.shared), |_| {});
        }
        if snap.memory_hugepages {
            project_hugepages(b, start, now, &memory.hugepages);
        }
    }

    // -- System / uptime ------------------------------------------------------
    if let Some(uptime) = snap.uptime_seconds {
        let m = b.begin_gauge_f64(metric::UPTIME, "s");
        b.append_f64_gauge_dp(m, now, uptime, |_| {});
    }

    // -- Paging ---------------------------------------------------------------
    if let Some(paging) = snap.paging {
        let m = b.begin_counter_i64(metric::PAGING_FAULTS, "{fault}");
        for (fault_type, value) in [
            ("minor", paging.minor_faults),
            ("major", paging.major_faults),
        ] {
            b.append_i64_sum_dp(
                m,
                cs.get(metric::PAGING_FAULTS, fault_type, start),
                now,
                saturating_i64(value),
                |w| {
                    w.str(attr::SYSTEM_PAGING_FAULT_TYPE, fault_type);
                },
            );
        }
        let m = b.begin_counter_i64(metric::PAGING_OPERATIONS, "{operation}");
        // Linux exposes swap operations and page-in/page-out counters separately.
        // Semconv requires both direction and fault.type for this metric, so the
        // receiver keeps the phase-1 mapping explicit here.
        for (direction, fault_type, value) in [
            ("in", "major", paging.swap_in),
            ("out", "major", paging.swap_out),
            ("in", "minor", paging.page_in),
            ("out", "minor", paging.page_out),
        ] {
            b.append_i64_sum_dp(
                m,
                cs.get_joined(metric::PAGING_OPERATIONS, direction, fault_type, start),
                now,
                saturating_i64(value),
                |w| {
                    w.str(attr::SYSTEM_PAGING_DIRECTION, direction);
                    w.str(attr::SYSTEM_PAGING_FAULT_TYPE, fault_type);
                },
            );
        }
    }
    if !snap.swaps.is_empty() {
        let m = b.begin_updown_i64(metric::PAGING_USAGE, "By");
        for swap in &snap.swaps {
            for (state, value) in [("used", swap.used), ("free", swap.free)] {
                b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                    w.str(attr::SYSTEM_DEVICE, &swap.name);
                    w.str(attr::SYSTEM_PAGING_STATE, state);
                });
            }
        }
    }
    if snap.swaps.iter().any(|swap| swap.size > 0) {
        let m = b.begin_gauge_f64(metric::PAGING_UTILIZATION, "1");
        for swap in &snap.swaps {
            let size = swap.size;
            if size == 0 {
                continue;
            }
            let total = size as f64;
            for (state, value) in [("used", swap.used), ("free", swap.free)] {
                b.append_f64_gauge_dp(m, now, value as f64 / total, |w| {
                    w.str(attr::SYSTEM_DEVICE, &swap.name);
                    w.str(attr::SYSTEM_PAGING_STATE, state);
                });
            }
        }
    }

    // -- Processes ------------------------------------------------------------
    if let Some(processes) = snap.processes {
        let m = b.begin_updown_i64(metric::PROCESS_COUNT, "{process}");
        if let Some(states) = &snap.process_states {
            for (name, count) in PROCESS_STATUS_NAMES.iter().zip(states) {
                if let Some(count) = count {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(*count), |w| {
                        w.str(attr::PROCESS_STATE, name);
                    });
                }
            }
        } else {
            b.append_i64_sum_dp(m, start, now, saturating_i64(processes.running), |w| {
                w.str(attr::PROCESS_STATE, "running");
            });
        }
        // /proc/stat procs_blocked has no registered process.state value.
        // Do not map it to sleeping; Linux blocked tasks are not the same state.
        let m = b.begin_counter_i64(metric::PROCESS_CREATED, "{process}");
        b.append_i64_sum_dp(
            m,
            cs.get(metric::PROCESS_CREATED, "", start),
            now,
            saturating_i64(processes.created),
            |_| {},
        );
    }
    if !snap.per_processes.is_empty() && !snap.process_resource {
        project_per_process_metrics(snap, b);
    }

    // -- Disk -----------------------------------------------------------------
    if snap.disks.iter().any(|disk| disk.limit_bytes.is_some()) {
        let m = b.begin_updown_i64(metric::DISK_LIMIT, "By");
        for disk in &snap.disks {
            let Some(limit_bytes) = disk.limit_bytes else {
                continue;
            };
            b.append_i64_sum_dp(m, start, now, saturating_i64(limit_bytes), |w| {
                w.str(attr::SYSTEM_DEVICE, &disk.name);
            });
        }
    }
    if !snap.disks.is_empty() {
        let m = b.begin_counter_i64(metric::DISK_IO, "By");
        for disk in &snap.disks {
            for (dir, value) in [("read", disk.read_bytes), ("write", disk.write_bytes)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::DISK_IO, &disk.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                        w.str(attr::DISK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_i64(metric::DISK_OPERATIONS, "{operation}");
        for disk in &snap.disks {
            for (dir, value) in [("read", disk.read_ops), ("write", disk.write_ops)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::DISK_OPERATIONS, &disk.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                        w.str(attr::DISK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_f64(metric::DISK_IO_TIME, "s");
        for disk in &snap.disks {
            b.append_f64_sum_dp(
                m,
                cs.get(metric::DISK_IO_TIME, &disk.name, start),
                now,
                disk.io_time_seconds,
                |w| {
                    w.str(attr::SYSTEM_DEVICE, &disk.name);
                },
            );
        }
        let m = b.begin_counter_f64(metric::DISK_OPERATION_TIME, "s");
        for disk in &snap.disks {
            for (dir, value) in [
                ("read", disk.read_time_seconds),
                ("write", disk.write_time_seconds),
            ] {
                b.append_f64_sum_dp(
                    m,
                    cs.get_joined(metric::DISK_OPERATION_TIME, &disk.name, dir, start),
                    now,
                    value,
                    |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                        w.str(attr::DISK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_i64(metric::DISK_MERGED, "{operation}");
        for disk in &snap.disks {
            for (dir, value) in [("read", disk.read_merged), ("write", disk.write_merged)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::DISK_MERGED, &disk.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                        w.str(attr::DISK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        if snap.wants(metric::DISK_PENDING_OPERATIONS) {
            let m = b.begin_updown_i64(metric::DISK_PENDING_OPERATIONS, "{operations}");
            for disk in &snap.disks {
                if let Some(in_progress) = disk.in_progress {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(in_progress), |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                    });
                }
            }
        }
        if snap.wants(metric::DISK_WEIGHTED_IO_TIME) {
            let m = b.begin_counter_f64(metric::DISK_WEIGHTED_IO_TIME, "s");
            for disk in &snap.disks {
                if let Some(weighted) = disk.weighted_io_time_seconds {
                    b.append_f64_sum_dp(m, start, now, weighted, |w| {
                        w.str(attr::SYSTEM_DEVICE, &disk.name);
                    });
                }
            }
        }
    }

    // -- Filesystem -----------------------------------------------------------
    if !snap.filesystems.is_empty() {
        let m = b.begin_updown_i64(metric::FILESYSTEM_USAGE, "By");
        for fs in &snap.filesystems {
            for (state, value) in [
                ("used", fs.used),
                ("free", fs.free),
                ("reserved", fs.reserved),
            ] {
                b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                    w.str(attr::SYSTEM_DEVICE, &fs.device);
                    w.str(attr::SYSTEM_FILESYSTEM_STATE, state);
                    w.str(attr::SYSTEM_FILESYSTEM_TYPE, &fs.fs_type);
                    w.str(attr::SYSTEM_FILESYSTEM_MODE, fs.mode);
                    w.str(attr::SYSTEM_FILESYSTEM_MOUNTPOINT, &fs.mountpoint);
                });
            }
        }
    }
    if snap.filesystem_collector_compat {
        // The Collector reports used / (used + free) with no state.
        let m = b.begin_gauge_f64(metric::FILESYSTEM_UTILIZATION, "1");
        for fs in &snap.filesystems {
            let capacity = fs.used.saturating_add(fs.free);
            if capacity > 0 {
                b.append_f64_gauge_dp(m, now, fs.used as f64 / capacity as f64, |w| {
                    w.str(attr::SYSTEM_DEVICE, &fs.device);
                    w.str(attr::SYSTEM_FILESYSTEM_TYPE, &fs.fs_type);
                    w.str(attr::SYSTEM_FILESYSTEM_MODE, fs.mode);
                    w.str(attr::SYSTEM_FILESYSTEM_MOUNTPOINT, &fs.mountpoint);
                });
            }
        }
    } else if snap
        .filesystems
        .iter()
        .any(|fs| fs.used.saturating_add(fs.free).saturating_add(fs.reserved) > 0)
    {
        let m = b.begin_gauge_f64(metric::FILESYSTEM_UTILIZATION, "1");
        for fs in &snap.filesystems {
            let total = fs.used.saturating_add(fs.free).saturating_add(fs.reserved);
            if total > 0 {
                let total_f = total as f64;
                for (state, value) in [
                    ("used", fs.used),
                    ("free", fs.free),
                    ("reserved", fs.reserved),
                ] {
                    b.append_f64_gauge_dp(m, now, value as f64 / total_f, |w| {
                        w.str(attr::SYSTEM_DEVICE, &fs.device);
                        w.str(attr::SYSTEM_FILESYSTEM_STATE, state);
                        w.str(attr::SYSTEM_FILESYSTEM_TYPE, &fs.fs_type);
                        w.str(attr::SYSTEM_FILESYSTEM_MODE, fs.mode);
                        w.str(attr::SYSTEM_FILESYSTEM_MOUNTPOINT, &fs.mountpoint);
                    });
                }
            }
        }
    }
    if snap.wants(metric::FILESYSTEM_INODES_USAGE) {
        let m = b.begin_updown_i64(metric::FILESYSTEM_INODES_USAGE, "{inodes}");
        for fs in &snap.filesystems {
            for (state, value) in [("used", fs.inodes_used), ("free", fs.inodes_free)] {
                if let Some(value) = value {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                        w.str(attr::SYSTEM_DEVICE, &fs.device);
                        w.str(attr::SYSTEM_FILESYSTEM_STATE, state);
                        w.str(attr::SYSTEM_FILESYSTEM_TYPE, &fs.fs_type);
                        w.str(attr::SYSTEM_FILESYSTEM_MODE, fs.mode);
                        w.str(attr::SYSTEM_FILESYSTEM_MOUNTPOINT, &fs.mountpoint);
                    });
                }
            }
        }
    }
    if snap.filesystems.iter().any(|fs| fs.limit_bytes.is_some()) {
        let m = b.begin_updown_i64(metric::FILESYSTEM_LIMIT, "By");
        for fs in &snap.filesystems {
            let Some(limit_bytes) = fs.limit_bytes else {
                continue;
            };
            b.append_i64_sum_dp(m, start, now, saturating_i64(limit_bytes), |w| {
                w.str(attr::SYSTEM_DEVICE, &fs.device);
                w.str(attr::SYSTEM_FILESYSTEM_TYPE, &fs.fs_type);
                w.str(attr::SYSTEM_FILESYSTEM_MODE, fs.mode);
                w.str(attr::SYSTEM_FILESYSTEM_MOUNTPOINT, &fs.mountpoint);
            });
        }
    }

    // -- Network --------------------------------------------------------------
    if !snap.networks.is_empty() {
        let m = b.begin_counter_i64(metric::NETWORK_IO, "By");
        for net in &snap.networks {
            for (dir, value) in [("receive", net.rx_bytes), ("transmit", net.tx_bytes)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::NETWORK_IO, &net.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::NETWORK_INTERFACE_NAME, &net.name);
                        w.str(attr::NETWORK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_i64(metric::NETWORK_PACKET_COUNT, "{packet}");
        for net in &snap.networks {
            for (dir, value) in [("receive", net.rx_packets), ("transmit", net.tx_packets)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::NETWORK_PACKET_COUNT, &net.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        // Semconv uses system.device here, while sibling network
                        // metrics use network.interface.name.
                        w.str(attr::SYSTEM_DEVICE, &net.name);
                        w.str(attr::NETWORK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_i64(metric::NETWORK_PACKET_DROPPED, "{packet}");
        for net in &snap.networks {
            for (dir, value) in [("receive", net.rx_dropped), ("transmit", net.tx_dropped)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::NETWORK_PACKET_DROPPED, &net.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::NETWORK_INTERFACE_NAME, &net.name);
                        w.str(attr::NETWORK_IO_DIRECTION, dir);
                    },
                );
            }
        }
        let m = b.begin_counter_i64(metric::NETWORK_ERRORS, "{error}");
        for net in &snap.networks {
            for (dir, value) in [("receive", net.rx_errors), ("transmit", net.tx_errors)] {
                b.append_i64_sum_dp(
                    m,
                    cs.get_joined(metric::NETWORK_ERRORS, &net.name, dir, start),
                    now,
                    saturating_i64(value),
                    |w| {
                        w.str(attr::NETWORK_INTERFACE_NAME, &net.name);
                        w.str(attr::NETWORK_IO_DIRECTION, dir);
                    },
                );
            }
        }
    }
    if let Some(counts) = &snap.tcp_connections {
        let m = b.begin_updown_i64(metric::NETWORK_CONNECTION_COUNT, "{connection}");
        for (state, count) in TcpStateCounts::NAMES.iter().zip(counts.0) {
            b.append_i64_sum_dp(m, start, now, saturating_i64(count), |w| {
                w.str(attr::NETWORK_TRANSPORT, "tcp");
                w.str(attr::NETWORK_CONNECTION_STATE, state);
            });
        }
    }
    if let Some((count, max)) = snap.conntrack {
        for (name, value) in [
            (metric::NETWORK_CONNTRACK_COUNT, count),
            (metric::NETWORK_CONNTRACK_MAX, max),
        ] {
            if snap.wants(name) {
                let m = b.begin_updown_i64(name, "{entries}");
                b.append_i64_sum_dp(m, start, now, saturating_i64(value), |_| {});
            }
        }
    }
    // Per-process Resources come last so every host metric keeps resource 0.
    if snap.process_resource {
        project_process_resources(snap, b);
    }
}

/// Aggregate CPU time modes in `cpu.mode` order. The first value is the mode
/// name, the second the time in seconds, and the count says how many entries
/// are used.
type CpuModes = ([(&'static str, f64); 8], usize);

/// Modes of a raw CPU time reading, converted to the Collector split when
/// `collector` is set.
fn cpu_modes(cpu: &CpuTimes, collector: bool) -> CpuModes {
    if collector {
        cpu_mode_values(&cpu.collector_view(), true)
    } else {
        cpu_mode_values(cpu, false)
    }
}

/// Modes of values that already use the chosen split (times or utilization).
fn cpu_mode_values(cpu: &CpuTimes, collector: bool) -> CpuModes {
    (
        [
            ("user", cpu.user),
            ("nice", cpu.nice),
            ("system", cpu.system),
            ("idle", cpu.idle),
            ("iowait", cpu.wait),
            ("interrupt", cpu.interrupt),
            ("steal", cpu.steal),
            ("softirq", cpu.softirq),
        ],
        if collector { 8 } else { 7 },
    )
}

fn project_per_process_metrics(snap: &HostSnapshot, b: &mut HostMetricsArrowBuilder) {
    let now = snap.now_unix_nano;
    let cs = &snap.counter_starts;
    let processes = &snap.per_processes;

    if snap.process_metrics.cpu_time {
        let m = b.begin_counter_f64(metric::PROCESS_CPU_TIME, "s");
        for process in processes {
            let series = process_series_key(process);
            append_process_f64_sum(
                b,
                m,
                cs.get_joined(
                    metric::PROCESS_CPU_TIME,
                    &series,
                    "user",
                    process.key.start_time_unix_nano,
                ),
                now,
                process.user_cpu_seconds,
                process,
                |w| w.str(attr::CPU_MODE, "user"),
            );
            append_process_f64_sum(
                b,
                m,
                cs.get_joined(
                    metric::PROCESS_CPU_TIME,
                    &series,
                    "system",
                    process.key.start_time_unix_nano,
                ),
                now,
                process.system_cpu_seconds,
                process,
                |w| w.str(attr::CPU_MODE, "system"),
            );
        }
    }

    if snap.process_metrics.cpu_utilization
        && processes.iter().any(|process| {
            process.user_cpu_utilization.is_some() || process.system_cpu_utilization.is_some()
        })
    {
        let m = b.begin_gauge_f64(metric::PROCESS_CPU_UTILIZATION, "1");
        for process in processes {
            if let Some(utilization) = process.user_cpu_utilization {
                append_process_f64_gauge(b, m, now, utilization, process, |w| {
                    w.str(attr::CPU_MODE, "user")
                });
            }
            if let Some(utilization) = process.system_cpu_utilization {
                append_process_f64_gauge(b, m, now, utilization, process, |w| {
                    w.str(attr::CPU_MODE, "system")
                });
            }
        }
    }

    if snap.process_metrics.memory_usage {
        let m = b.begin_updown_i64(metric::PROCESS_MEMORY_USAGE, "By");
        for process in processes {
            append_process_i64_sum(
                b,
                m,
                process.key.start_time_unix_nano,
                now,
                saturating_i64(process.memory_usage_bytes),
                process,
                |_| {},
            );
        }
    }

    if snap.process_metrics.memory_virtual {
        let m = b.begin_updown_i64(metric::PROCESS_MEMORY_VIRTUAL, "By");
        for process in processes {
            append_process_i64_sum(
                b,
                m,
                process.key.start_time_unix_nano,
                now,
                saturating_i64(process.memory_virtual_bytes),
                process,
                |_| {},
            );
        }
    }

    if snap.process_metrics.disk_io
        && processes
            .iter()
            .any(|process| process.read_bytes.is_some() || process.write_bytes.is_some())
    {
        let m = b.begin_counter_i64(metric::PROCESS_DISK_IO, "By");
        for process in processes {
            let series = process_series_key(process);
            for (direction, value) in [("read", process.read_bytes), ("write", process.write_bytes)]
            {
                let Some(value) = value else {
                    continue;
                };
                append_process_i64_sum(
                    b,
                    m,
                    cs.get_joined(
                        metric::PROCESS_DISK_IO,
                        &series,
                        direction,
                        process.key.start_time_unix_nano,
                    ),
                    now,
                    saturating_i64(value),
                    process,
                    |w| w.str(attr::DISK_IO_DIRECTION, direction),
                );
            }
        }
    }

    if snap.process_metrics.threads {
        let m = b.begin_updown_i64(metric::PROCESS_THREADS, "{thread}");
        for process in processes {
            append_process_i64_sum(
                b,
                m,
                process.key.start_time_unix_nano,
                now,
                saturating_i64(process.threads),
                process,
                |_| {},
            );
        }
    }

    if snap.process_metrics.uptime {
        let m = b.begin_gauge_f64(metric::PROCESS_UPTIME, "s");
        for process in processes {
            append_process_f64_gauge(b, m, now, process.uptime_seconds, process, |_| {});
        }
    }
}

/// Projects each process as its own Resource, as the Collector does: the
/// identity attributes live on the Resource, the metrics carry only their own
/// attributes, and cumulative series start at the process create time.
fn project_process_resources(snap: &HostSnapshot, b: &mut HostMetricsArrowBuilder) {
    let now = snap.now_unix_nano;
    let flags = &snap.process_metrics;
    let memory_utilization = snap.wants(metric::PROCESS_MEMORY_UTILIZATION);
    let disk_operations = snap.wants(metric::PROCESS_DISK_OPERATIONS);
    let open_file_descriptors = snap.wants(metric::PROCESS_OPEN_FILE_DESCRIPTORS);
    let signals_pending = snap.wants(metric::PROCESS_SIGNALS_PENDING);
    let paging_faults = snap.wants(metric::PROCESS_PAGING_FAULTS);
    let context_switches = snap.wants(metric::PROCESS_CONTEXT_SWITCHES);
    let metric_rows = [
        flags.cpu_time,
        flags.cpu_utilization,
        flags.memory_usage,
        flags.memory_virtual,
        flags.disk_io,
        flags.threads,
        flags.uptime,
        memory_utilization,
        disk_operations,
        open_file_descriptors,
        signals_pending,
        paging_faults,
        context_switches,
    ]
    .iter()
    .filter(|selected| **selected)
    .count();

    for process in &snap.per_processes {
        let Some(data) = process.collector.as_deref() else {
            continue;
        };
        if !b.has_metric_capacity(metric_rows) {
            break;
        }
        let labels = process.labels;
        let began = b.begin_resource(|w| {
            if labels.pid {
                w.int(attr::PROCESS_PID, i64::from(process.key.pid));
            }
            if labels.parent_pid {
                w.int(attr::PROCESS_PARENT_PID, i64::from(process.parent_pid));
            }
            if labels.executable_name {
                w.str(attr::PROCESS_EXECUTABLE_NAME, &process.executable_name);
            }
            if labels.executable_path {
                w.str(attr::PROCESS_EXECUTABLE_PATH, &data.executable_path);
            }
            if labels.command {
                w.str(attr::PROCESS_COMMAND, &process.command);
            }
            if labels.command_line {
                w.str(attr::PROCESS_COMMAND_LINE, &data.command_line);
            }
            if labels.owner
                && let Some(owner) = &data.owner
            {
                w.str(attr::PROCESS_OWNER, owner);
            }
            if labels.cgroup
                && let Some(cgroup) = &data.cgroup
            {
                w.str(attr::PROCESS_LINUX_CGROUP, cgroup);
            }
        });
        if began.is_none() {
            break;
        }
        let start = process.key.start_time_unix_nano;

        if flags.cpu_time {
            let m = b.begin_counter_f64(metric::PROCESS_CPU_TIME, "s");
            for (mode, value) in [
                ("user", process.user_cpu_seconds),
                ("system", process.system_cpu_seconds),
                ("wait", data.wait_cpu_seconds),
            ] {
                b.append_f64_sum_dp(m, start, now, value, |w| w.str(attr::CPU_MODE, mode));
            }
        }
        if flags.cpu_utilization
            && (process.user_cpu_utilization.is_some()
                || process.system_cpu_utilization.is_some()
                || data.wait_cpu_utilization.is_some())
        {
            let m = b.begin_gauge_f64(metric::PROCESS_CPU_UTILIZATION, "1");
            for (mode, value) in [
                ("user", process.user_cpu_utilization),
                ("system", process.system_cpu_utilization),
                ("wait", data.wait_cpu_utilization),
            ] {
                if let Some(value) = value {
                    b.append_f64_gauge_dp(m, now, value, |w| w.str(attr::CPU_MODE, mode));
                }
            }
        }
        if flags.memory_usage {
            let m = b.begin_updown_i64(metric::PROCESS_MEMORY_USAGE, "By");
            b.append_i64_sum_dp(
                m,
                start,
                now,
                saturating_i64(process.memory_usage_bytes),
                |_| {},
            );
        }
        if flags.memory_virtual {
            let m = b.begin_updown_i64(metric::PROCESS_MEMORY_VIRTUAL, "By");
            b.append_i64_sum_dp(
                m,
                start,
                now,
                saturating_i64(process.memory_virtual_bytes),
                |_| {},
            );
        }
        if memory_utilization && let Some(ratio) = data.memory_ratio {
            let m = b.begin_gauge_f64(metric::PROCESS_MEMORY_UTILIZATION, "1");
            b.append_f64_gauge_dp(m, now, ratio, |_| {});
        }
        if flags.disk_io && (process.read_bytes.is_some() || process.write_bytes.is_some()) {
            let m = b.begin_counter_i64(metric::PROCESS_DISK_IO, "By");
            for (direction, value) in [("read", process.read_bytes), ("write", process.write_bytes)]
            {
                if let Some(value) = value {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                        w.str(attr::DISK_IO_DIRECTION, direction);
                    });
                }
            }
        }
        if disk_operations && (data.read_ops.is_some() || data.write_ops.is_some()) {
            let m = b.begin_counter_i64(metric::PROCESS_DISK_OPERATIONS, "{operations}");
            for (direction, value) in [("read", data.read_ops), ("write", data.write_ops)] {
                if let Some(value) = value {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                        w.str(attr::DISK_IO_DIRECTION, direction);
                    });
                }
            }
        }
        if flags.threads {
            let m = b.begin_updown_i64(metric::PROCESS_THREADS, "{thread}");
            b.append_i64_sum_dp(m, start, now, saturating_i64(process.threads), |_| {});
        }
        if open_file_descriptors && let Some(count) = data.open_file_descriptors {
            let m = b.begin_updown_i64(metric::PROCESS_OPEN_FILE_DESCRIPTORS, "{file_descriptor}");
            b.append_i64_sum_dp(m, start, now, saturating_i64(count), |_| {});
        }
        if signals_pending && let Some(count) = data.signals_pending {
            let m = b.begin_updown_i64(metric::PROCESS_SIGNALS_PENDING, "{signals}");
            b.append_i64_sum_dp(m, start, now, saturating_i64(count), |_| {});
        }
        if paging_faults {
            let m = b.begin_counter_i64(metric::PROCESS_PAGING_FAULTS, "{fault}");
            for (fault_type, value) in [("major", data.major_faults), ("minor", data.minor_faults)]
            {
                b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                    w.str(attr::SYSTEM_PAGING_FAULT_TYPE, fault_type);
                });
            }
        }
        if context_switches
            && (data.voluntary_switches.is_some() || data.involuntary_switches.is_some())
        {
            let m = b.begin_counter_i64(metric::PROCESS_CONTEXT_SWITCHES, "{context_switch}");
            for (switch_type, value) in [
                ("voluntary", data.voluntary_switches),
                ("involuntary", data.involuntary_switches),
            ] {
                if let Some(value) = value {
                    b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
                        w.str(attr::PROCESS_CONTEXT_SWITCH_TYPE, switch_type);
                    });
                }
            }
        }
        if flags.uptime {
            let m = b.begin_gauge_f64(metric::PROCESS_UPTIME, "s");
            b.append_f64_gauge_dp(m, now, process.uptime_seconds, |_| {});
        }
    }
}

fn append_process_i64_sum<F>(
    b: &mut HostMetricsArrowBuilder,
    metric: crate::receivers::host_metrics_receiver::otap_builder::MetricHandle,
    start: u64,
    now: u64,
    value: i64,
    process: &ProcessMetrics,
    attrs: F,
) where
    F: FnOnce(&mut crate::receivers::host_metrics_receiver::otap_builder::DpAttrWriter<'_>),
{
    b.append_i64_sum_dp(metric, start, now, value, |w| {
        append_process_attrs(w, process);
        attrs(w);
    });
}

fn append_process_f64_sum<F>(
    b: &mut HostMetricsArrowBuilder,
    metric: crate::receivers::host_metrics_receiver::otap_builder::MetricHandle,
    start: u64,
    now: u64,
    value: f64,
    process: &ProcessMetrics,
    attrs: F,
) where
    F: FnOnce(&mut crate::receivers::host_metrics_receiver::otap_builder::DpAttrWriter<'_>),
{
    b.append_f64_sum_dp(metric, start, now, value, |w| {
        append_process_attrs(w, process);
        attrs(w);
    });
}

fn append_process_f64_gauge<F>(
    b: &mut HostMetricsArrowBuilder,
    metric: crate::receivers::host_metrics_receiver::otap_builder::MetricHandle,
    now: u64,
    value: f64,
    process: &ProcessMetrics,
    attrs: F,
) where
    F: FnOnce(&mut crate::receivers::host_metrics_receiver::otap_builder::DpAttrWriter<'_>),
{
    b.append_f64_gauge_dp(metric, now, value, |w| {
        append_process_attrs(w, process);
        attrs(w);
    });
}

fn append_process_attrs(
    w: &mut crate::receivers::host_metrics_receiver::otap_builder::DpAttrWriter<'_>,
    process: &ProcessMetrics,
) {
    if process.labels.pid {
        w.int(attr::PROCESS_PID, i64::from(process.key.pid));
    }
    if process.labels.command {
        w.str(attr::PROCESS_COMMAND, &process.command);
    }
    if process.labels.executable_name {
        w.str(attr::PROCESS_EXECUTABLE_NAME, &process.executable_name);
    }
    if process.labels.parent_pid {
        w.int(attr::PROCESS_PARENT_PID, i64::from(process.parent_pid));
    }
}

fn process_series_key(process: &ProcessMetrics) -> String {
    format!("{}:{}", process.key.pid, process.key.start_time_unix_nano)
}

pub(super) fn project_hugepages(
    b: &mut HostMetricsArrowBuilder,
    start: u64,
    now: u64,
    hugepages: &HugepageStats,
) {
    let m = b.begin_updown_i64(metric::MEMORY_LINUX_HUGEPAGES_LIMIT, "{page}");
    b.append_i64_sum_dp(m, start, now, saturating_i64(hugepages.total), |_| {});
    let m = b.begin_updown_i64(metric::MEMORY_LINUX_HUGEPAGES_PAGE_SIZE, "By");
    b.append_i64_sum_dp(
        m,
        start,
        now,
        saturating_i64(hugepages.page_size_bytes),
        |_| {},
    );
    let m = b.begin_updown_i64(metric::MEMORY_LINUX_HUGEPAGES_RESERVED, "{page}");
    b.append_i64_sum_dp(m, start, now, saturating_i64(hugepages.reserved), |_| {});
    let m = b.begin_updown_i64(metric::MEMORY_LINUX_HUGEPAGES_SURPLUS, "{page}");
    b.append_i64_sum_dp(m, start, now, saturating_i64(hugepages.surplus), |_| {});
    let used = hugepages.total.saturating_sub(hugepages.free);
    let m = b.begin_updown_i64(metric::MEMORY_LINUX_HUGEPAGES_USAGE, "{page}");
    for (state, value) in [("used", used), ("free", hugepages.free)] {
        b.append_i64_sum_dp(m, start, now, saturating_i64(value), |w| {
            w.str(attr::SYSTEM_MEMORY_LINUX_HUGEPAGES_STATE, state);
        });
    }
    if hugepages.total > 0 {
        let total = hugepages.total as f64;
        let m = b.begin_gauge_f64(metric::MEMORY_LINUX_HUGEPAGES_UTILIZATION, "1");
        for (state, value) in [("used", used), ("free", hugepages.free)] {
            b.append_f64_gauge_dp(m, now, value as f64 / total, |w| {
                w.str(attr::SYSTEM_MEMORY_LINUX_HUGEPAGES_STATE, state);
            });
        }
    }
}

#[derive(Default)]
pub(super) struct CounterTracker {
    states: HashMap<String, CounterState>,
}

pub(super) struct CounterState {
    previous: f64,
    start_time_unix_nano: u64,
}

#[derive(Default)]
pub(super) struct CounterStarts {
    pub(super) entries: Vec<(String, u64)>,
}

impl CounterStarts {
    fn get(&self, metric: &'static str, series: &str, default_start: u64) -> u64 {
        self.entries
            .iter()
            .find_map(|(key, start)| counter_key_matches(key, metric, series).then_some(*start))
            .unwrap_or(default_start)
    }

    pub(super) fn get_joined(
        &self,
        metric: &'static str,
        first: &str,
        second: &'static str,
        default_start: u64,
    ) -> u64 {
        self.entries
            .iter()
            .find_map(|(key, start)| {
                counter_key_matches_joined(key, metric, first, second).then_some(*start)
            })
            .unwrap_or(default_start)
    }
}

impl CounterTracker {
    pub(super) fn snapshot(
        &mut self,
        default_start: u64,
        now: u64,
        cpu: Option<&CpuTimes>,
        paging: Option<&PagingStats>,
        processes: Option<&ProcessStats>,
        per_processes: Option<&[ProcessMetrics]>,
        disks: Option<&[DiskStats]>,
        networks: Option<&[NetworkStats]>,
    ) -> CounterStarts {
        let mut starts = CounterStarts::default();
        if let Some(cpu) = cpu {
            self.observe_all(
                metric::CPU_TIME,
                default_start,
                now,
                &[
                    ("user", cpu.user),
                    ("nice", cpu.nice),
                    ("system", cpu.system),
                    ("idle", cpu.idle),
                    ("iowait", cpu.wait),
                    ("interrupt", cpu.interrupt),
                    ("steal", cpu.steal),
                ],
                &mut starts,
            );
        }
        if let Some(paging) = paging {
            self.observe_all(
                metric::PAGING_FAULTS,
                default_start,
                now,
                &[
                    ("minor", paging.minor_faults as f64),
                    ("major", paging.major_faults as f64),
                ],
                &mut starts,
            );
            for (direction, fault_type, value) in [
                ("in", "major", paging.swap_in),
                ("out", "major", paging.swap_out),
                ("in", "minor", paging.page_in),
                ("out", "minor", paging.page_out),
            ] {
                self.observe_joined(
                    metric::PAGING_OPERATIONS,
                    direction,
                    fault_type,
                    value as f64,
                    default_start,
                    now,
                    &mut starts,
                );
            }
        }
        if let Some(processes) = processes {
            self.observe(
                metric::PROCESS_CREATED,
                "",
                processes.created as f64,
                default_start,
                now,
                &mut starts,
            );
        }
        if let Some(processes) = per_processes {
            let first_process_entry = starts.entries.len();
            for process in processes {
                let series = process_series_key(process);
                let process_start = process.key.start_time_unix_nano;
                self.observe_joined(
                    metric::PROCESS_CPU_TIME,
                    &series,
                    "user",
                    process.user_cpu_seconds,
                    process_start,
                    now,
                    &mut starts,
                );
                self.observe_joined(
                    metric::PROCESS_CPU_TIME,
                    &series,
                    "system",
                    process.system_cpu_seconds,
                    process_start,
                    now,
                    &mut starts,
                );
                if let Some(read_bytes) = process.read_bytes {
                    self.observe_joined(
                        metric::PROCESS_DISK_IO,
                        &series,
                        "read",
                        read_bytes as f64,
                        process_start,
                        now,
                        &mut starts,
                    );
                }
                if let Some(write_bytes) = process.write_bytes {
                    self.observe_joined(
                        metric::PROCESS_DISK_IO,
                        &series,
                        "write",
                        write_bytes as f64,
                        process_start,
                        now,
                        &mut starts,
                    );
                }
            }
            self.prune_scraped_family(
                &starts.entries[first_process_entry..],
                &[metric::PROCESS_CPU_TIME, metric::PROCESS_DISK_IO],
            );
        }
        if let Some(disks) = disks {
            let first_disk_entry = starts.entries.len();
            for disk in disks {
                self.observe_disk_all(
                    metric::DISK_IO,
                    default_start,
                    now,
                    &disk.name,
                    &[
                        ("read", disk.read_bytes as f64),
                        ("write", disk.write_bytes as f64),
                    ],
                    &mut starts,
                );
                self.observe_disk_all(
                    metric::DISK_OPERATIONS,
                    default_start,
                    now,
                    &disk.name,
                    &[
                        ("read", disk.read_ops as f64),
                        ("write", disk.write_ops as f64),
                    ],
                    &mut starts,
                );
                self.observe(
                    metric::DISK_IO_TIME,
                    &disk.name,
                    disk.io_time_seconds,
                    default_start,
                    now,
                    &mut starts,
                );
                self.observe_disk_all(
                    metric::DISK_OPERATION_TIME,
                    default_start,
                    now,
                    &disk.name,
                    &[
                        ("read", disk.read_time_seconds),
                        ("write", disk.write_time_seconds),
                    ],
                    &mut starts,
                );
                self.observe_disk_all(
                    metric::DISK_MERGED,
                    default_start,
                    now,
                    &disk.name,
                    &[
                        ("read", disk.read_merged as f64),
                        ("write", disk.write_merged as f64),
                    ],
                    &mut starts,
                );
            }
            self.prune_scraped_family(
                &starts.entries[first_disk_entry..],
                &[
                    metric::DISK_IO,
                    metric::DISK_OPERATIONS,
                    metric::DISK_IO_TIME,
                    metric::DISK_OPERATION_TIME,
                    metric::DISK_MERGED,
                ],
            );
        }
        if let Some(networks) = networks {
            let first_network_entry = starts.entries.len();
            for network in networks {
                self.observe_network(
                    metric::NETWORK_IO,
                    default_start,
                    now,
                    network,
                    network.rx_bytes,
                    network.tx_bytes,
                    &mut starts,
                );
                self.observe_network(
                    metric::NETWORK_PACKET_COUNT,
                    default_start,
                    now,
                    network,
                    network.rx_packets,
                    network.tx_packets,
                    &mut starts,
                );
                self.observe_network(
                    metric::NETWORK_PACKET_DROPPED,
                    default_start,
                    now,
                    network,
                    network.rx_dropped,
                    network.tx_dropped,
                    &mut starts,
                );
                self.observe_network(
                    metric::NETWORK_ERRORS,
                    default_start,
                    now,
                    network,
                    network.rx_errors,
                    network.tx_errors,
                    &mut starts,
                );
            }
            self.prune_scraped_family(
                &starts.entries[first_network_entry..],
                &[
                    metric::NETWORK_IO,
                    metric::NETWORK_PACKET_COUNT,
                    metric::NETWORK_PACKET_DROPPED,
                    metric::NETWORK_ERRORS,
                ],
            );
        }
        starts
    }

    fn prune_scraped_family(
        &mut self,
        current_entries: &[(String, u64)],
        metrics: &[&'static str],
    ) {
        let current_keys = current_entries
            .iter()
            .map(|(key, _)| key.as_str())
            .collect::<HashSet<_>>();
        self.states.retain(|key, _| {
            !metrics
                .iter()
                .any(|metric| counter_key_is_metric(key, metric))
                || current_keys.contains(key.as_str())
        });
    }

    fn observe_all(
        &mut self,
        metric: &'static str,
        default_start: u64,
        now: u64,
        values: &[(&str, f64)],
        starts: &mut CounterStarts,
    ) {
        for (series, value) in values {
            self.observe(metric, series, *value, default_start, now, starts);
        }
    }

    fn observe_disk_all(
        &mut self,
        metric: &'static str,
        default_start: u64,
        now: u64,
        device: &str,
        values: &[(&'static str, f64)],
        starts: &mut CounterStarts,
    ) {
        for (direction, value) in values {
            self.observe_joined(
                metric,
                device,
                direction,
                *value,
                default_start,
                now,
                starts,
            );
        }
    }

    fn observe_network(
        &mut self,
        metric: &'static str,
        default_start: u64,
        now: u64,
        network: &NetworkStats,
        rx: u64,
        tx: u64,
        starts: &mut CounterStarts,
    ) {
        self.observe_joined(
            metric,
            &network.name,
            "receive",
            rx as f64,
            default_start,
            now,
            starts,
        );
        self.observe_joined(
            metric,
            &network.name,
            "transmit",
            tx as f64,
            default_start,
            now,
            starts,
        );
    }

    fn observe(
        &mut self,
        metric: &'static str,
        series: &str,
        value: f64,
        default_start: u64,
        now: u64,
        starts: &mut CounterStarts,
    ) {
        self.observe_key(
            counter_key(metric, series),
            value,
            default_start,
            now,
            starts,
        );
    }

    fn observe_joined(
        &mut self,
        metric: &'static str,
        first: &str,
        second: &'static str,
        value: f64,
        default_start: u64,
        now: u64,
        starts: &mut CounterStarts,
    ) {
        self.observe_key(
            counter_key_joined(metric, first, second),
            value,
            default_start,
            now,
            starts,
        );
    }

    fn observe_key(
        &mut self,
        key: String,
        value: f64,
        default_start: u64,
        now: u64,
        starts: &mut CounterStarts,
    ) {
        let state = match self.states.get_mut(&key) {
            Some(state) => state,
            None => self.states.entry(key.clone()).or_insert(CounterState {
                previous: value,
                start_time_unix_nano: default_start,
            }),
        };
        if state.start_time_unix_nano < default_start {
            state.start_time_unix_nano = default_start;
        } else if value < state.previous {
            state.start_time_unix_nano = now;
        }
        state.previous = value;
        starts.entries.push((key, state.start_time_unix_nano));
    }
}

pub(super) fn counter_key(metric: &'static str, series: &str) -> String {
    let mut key = String::with_capacity(metric.len() + 1 + series.len());
    key.push_str(metric);
    key.push(COUNTER_KEY_SEPARATOR);
    key.push_str(series);
    key
}

pub(super) fn counter_key_joined(
    metric: &'static str,
    first: &str,
    second: &'static str,
) -> String {
    let mut key = String::with_capacity(metric.len() + 2 + first.len() + second.len());
    key.push_str(metric);
    key.push(COUNTER_KEY_SEPARATOR);
    key.push_str(first);
    key.push(COUNTER_KEY_SEPARATOR);
    key.push_str(second);
    key
}

pub(super) fn counter_key_matches(key: &str, metric: &'static str, series: &str) -> bool {
    key.strip_prefix(metric)
        .and_then(|rest| rest.strip_prefix(COUNTER_KEY_SEPARATOR))
        == Some(series)
}

pub(super) fn counter_key_matches_joined(
    key: &str,
    metric: &'static str,
    first: &str,
    second: &'static str,
) -> bool {
    let Some(series) = key
        .strip_prefix(metric)
        .and_then(|rest| rest.strip_prefix(COUNTER_KEY_SEPARATOR))
    else {
        return false;
    };
    series
        .strip_prefix(first)
        .and_then(|rest| rest.strip_prefix(COUNTER_KEY_SEPARATOR))
        == Some(second)
}

fn counter_key_is_metric(key: &str, metric: &'static str) -> bool {
    key.strip_prefix(metric)
        .is_some_and(|rest| rest.starts_with(COUNTER_KEY_SEPARATOR))
}

pub(super) fn host_arch() -> Option<&'static str> {
    match std::env::consts::ARCH {
        "aarch64" => Some("arm64"),
        "arm" => Some("arm32"),
        "powerpc" => Some("ppc32"),
        "powerpc64" => Some("ppc64"),
        "x86" => Some("x86"),
        "x86_64" => Some("amd64"),
        _ => None,
    }
}
