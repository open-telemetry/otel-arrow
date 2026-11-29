// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Linux procfs-backed host metric source.

mod paths;
mod projection;
mod readings;

use crate::receivers::host_metrics_receiver::selection::MetricSet;
use crate::receivers::host_metrics_receiver::semconv::metric;
use crate::receivers::host_metrics_receiver::{
    CompiledFilter, HostViewValidationMode, ProcessLabelsConfig, ProcessMetricsConfig,
};
use paths::{PathKind, ProcfsPaths};
use projection::{CounterTracker, host_arch};
pub(crate) use projection::{HostResource, HostScrape, HostSnapshot};
use readings::*;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering as AtomicOrdering},
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const NANOS_PER_SEC: u64 = 1_000_000_000;
const BYTES_PER_KIB: u64 = 1024;
const DISKSTAT_SECTOR_BYTES: u64 = 512;
const FILESYSTEM_STAT_TIMEOUT: Duration = Duration::from_millis(100);
const FILESYSTEM_SCRAPE_TIMEOUT: Duration = Duration::from_secs(1);
const COUNTER_KEY_SEPARATOR: char = '\x1f';
// A batch holds at most u16::MAX metric rows; keep headroom for host metrics.
const PROCESS_BATCH_METRIC_ROWS: usize = (u16::MAX as usize) - 1024;
// Process metrics that need the Collector-style per-process mode.
const PROCESS_COLLECTOR_METRICS: [&str; 13] = [
    metric::PROCESS_CONTEXT_SWITCHES,
    metric::PROCESS_CPU_TIME,
    metric::PROCESS_CPU_UTILIZATION,
    metric::PROCESS_DISK_IO,
    metric::PROCESS_DISK_OPERATIONS,
    metric::PROCESS_MEMORY_USAGE,
    metric::PROCESS_MEMORY_UTILIZATION,
    metric::PROCESS_MEMORY_VIRTUAL,
    metric::PROCESS_OPEN_FILE_DESCRIPTORS,
    metric::PROCESS_PAGING_FAULTS,
    metric::PROCESS_SIGNALS_PENDING,
    metric::PROCESS_THREADS,
    metric::PROCESS_UPTIME,
];

/// Options for exact metric selection and Collector-compatible collection.
/// The default keeps the historical behavior.
#[derive(Clone, Default)]
pub struct ProcfsOptions {
    /// Selected metrics. `None` keeps the historical defaults and never reads
    /// the sources of opt-in measurements.
    pub selection: Option<MetricSet>,
    /// Emit per-logical-CPU series instead of the aggregate.
    pub cpu_per_cpu: bool,
    /// Collector CPU state semantics.
    pub cpu_collector_compat: bool,
    /// Collector memory state semantics.
    pub memory_collector_compat: bool,
    /// Collector mount selection and filesystem values.
    pub filesystem_collector_compat: bool,
    /// Count processes by every status.
    pub process_status_breakdown: bool,
    /// Report per-process identity as Resource attributes.
    pub process_resource: bool,
}

impl ProcfsOptions {
    /// Returns true when an opt-in metric is selected.
    fn wants(&self, name: &str) -> bool {
        self.selection
            .is_some_and(|selection| selection.contains(name))
    }

    /// Returns true when any of the metrics is selected, or when there is no
    /// explicit selection.
    fn wants_any_or_default(&self, names: &[&str]) -> bool {
        self.selection
            .is_none_or(|selection| names.iter().any(|name| selection.contains(name)))
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(super) struct ProcessKey {
    pub(super) pid: u32,
    pub(super) start_time_unix_nano: u64,
}

#[derive(Clone, Copy)]
struct ProcessCpuSample {
    user_cpu_seconds: f64,
    system_cpu_seconds: f64,
    wait_cpu_seconds: f64,
    observed_unix_nano: u64,
}

struct ProcessCommand {
    command: String,
    executable_name: String,
}

impl ProcessCommand {
    fn from_comm(comm: &str) -> Self {
        Self {
            command: comm.to_owned(),
            executable_name: comm.to_owned(),
        }
    }
}

struct RankedProcessMetrics {
    process: ProcessMetrics,
}

impl Eq for RankedProcessMetrics {}

impl Ord for RankedProcessMetrics {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_process_rank(&self.process, &other.process)
    }
}

impl PartialEq for RankedProcessMetrics {
    fn eq(&self, other: &Self) -> bool {
        compare_process_rank(&self.process, &other.process) == Ordering::Equal
    }
}

impl PartialOrd for RankedProcessMetrics {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Procfs-backed source for host metrics.
pub struct ProcfsSource {
    paths: ProcfsPaths,
    config: ProcfsConfig,
    options: ProcfsOptions,
    buf: String,
    process_text_buf: String,
    process_bytes_buf: Vec<u8>,
    process_file_path: PathBuf,
    clk_tck: f64,
    page_size_bytes: u64,
    process_cpu_count: f64,
    previous_cpu: Option<CpuTimes>,
    previous_per_cpu: Vec<(u32, CpuTimes)>,
    filesystem_worker: FilesystemStatWorker,
    counter_tracker: CounterTracker,
    previous_process_cpu: HashMap<ProcessKey, ProcessCpuSample>,
    boot_time_unix_nano: Option<u64>,
    fallback_start_time_unix_nano: u64,
    resource: Option<HostResource>,
    passwd: HashMap<u32, String>,
    passwd_loaded: bool,
    skipped_process_reads: u64,
    skipped_optional_sources: u64,
}

/// Procfs collection config.
#[derive(Clone)]
pub struct ProcfsConfig {
    /// CPU metrics.
    pub cpu: bool,
    /// Memory metrics.
    pub memory: bool,
    /// Paging metrics.
    pub paging: bool,
    /// System metrics.
    pub system: bool,
    /// Disk metrics.
    pub disk: bool,
    /// Filesystem metrics.
    pub filesystem: bool,
    /// Network metrics.
    pub network: bool,
    /// Process summary metrics.
    pub processes: bool,
    /// Linux load average metrics.
    pub load: bool,
    /// Per-process metrics.
    pub per_processes: bool,
    /// Derived aggregate CPU utilization.
    pub cpu_utilization: bool,
    /// Emit memory limit metric.
    pub memory_limit: bool,
    /// Emit Linux shared memory metric.
    pub memory_shared: bool,
    /// Emit Linux hugepage metrics.
    pub memory_hugepages: bool,
    /// Derived disk limit from sysfs block device size.
    pub disk_limit: bool,
    /// Include virtual filesystems.
    pub filesystem_include_virtual: bool,
    /// Include remote and userspace filesystems.
    pub filesystem_include_remote: bool,
    /// Emit filesystem limit metric.
    pub filesystem_limit: bool,
    /// Disk include filter.
    pub disk_include: Option<CompiledFilter>,
    /// Disk exclude filter.
    pub disk_exclude: Option<CompiledFilter>,
    /// Filesystem device include filter.
    pub filesystem_include_devices: Option<CompiledFilter>,
    /// Filesystem device exclude filter.
    pub filesystem_exclude_devices: Option<CompiledFilter>,
    /// Filesystem type include filter.
    pub filesystem_include_fs_types: Option<CompiledFilter>,
    /// Filesystem type exclude filter.
    pub filesystem_exclude_fs_types: Option<CompiledFilter>,
    /// Filesystem mount point include filter.
    pub filesystem_include_mount_points: Option<CompiledFilter>,
    /// Filesystem mount point exclude filter.
    pub filesystem_exclude_mount_points: Option<CompiledFilter>,
    /// Network include filter.
    pub network_include: Option<CompiledFilter>,
    /// Network exclude filter.
    pub network_exclude: Option<CompiledFilter>,
    /// Process include filter.
    pub process_include: Option<CompiledFilter>,
    /// Process exclude filter.
    pub process_exclude: Option<CompiledFilter>,
    /// Per-process cardinality limit.
    pub process_max_processes: usize,
    /// Per-process label controls.
    pub process_labels: ProcessLabelsConfig,
    /// Per-process metric controls.
    pub process_metrics: ProcessMetricsConfig,
    /// Startup validation mode.
    pub validation: HostViewValidationMode,
}

/// Dedicated worker for procfs/sysfs host inspection.
///
/// The pipeline task owns scheduling, control handling, projection, encoding,
/// and downstream send. This worker owns `ProcfsSource` and performs the
/// synchronous host reads so the current-thread runtime is not blocked by host
/// filesystem traversal.
pub struct ProcfsScrapeWorker {
    tx: mpsc::SyncSender<ScrapeWorkerRequest>,
    accepted: Arc<AtomicBool>,
}

/// Error returned when a scrape cannot be started.
#[derive(Debug)]
pub enum StartScrapeError {
    /// A previous scrape is still running.
    Busy,
    /// The worker has stopped.
    Stopped,
}

struct ScrapeWorkerRequest {
    due: ProcfsFamilies,
    response: oneshot::Sender<io::Result<HostScrape>>,
}

struct AcceptedScrapeGuard {
    accepted: Arc<AtomicBool>,
}

impl AcceptedScrapeGuard {
    fn new(accepted: Arc<AtomicBool>) -> Self {
        Self { accepted }
    }
}

impl Drop for AcceptedScrapeGuard {
    fn drop(&mut self) {
        self.accepted.store(false, AtomicOrdering::Release);
    }
}

impl ProcfsScrapeWorker {
    /// Starts a worker rooted at `/` or at a host root bind mount.
    #[cfg(test)]
    pub fn new(root_path: Option<PathBuf>, config: ProcfsConfig) -> io::Result<Self> {
        Self::new_with_options(root_path, config, ProcfsOptions::default())
    }

    /// Starts a worker with exact metric selection and Collector options.
    pub fn new_with_options(
        root_path: Option<PathBuf>,
        config: ProcfsConfig,
        options: ProcfsOptions,
    ) -> io::Result<Self> {
        let mut source = ProcfsSource::new_with_options(root_path.as_deref(), config, options)?;
        let accepted = Arc::new(AtomicBool::new(false));
        let worker_accepted = Arc::clone(&accepted);
        let (tx, rx) = mpsc::sync_channel::<ScrapeWorkerRequest>(1);
        let _handle = std::thread::Builder::new()
            .name("host-metrics-scraper".to_owned())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    let _accepted = AcceptedScrapeGuard::new(Arc::clone(&worker_accepted));
                    let result = source.scrape_due_blocking(request.due);
                    let _ = request.response.send(result);
                }
            })?;
        Ok(Self { tx, accepted })
    }

    /// Starts one scrape if the worker is idle.
    pub fn try_start_scrape(
        &self,
        due: ProcfsFamilies,
    ) -> Result<oneshot::Receiver<io::Result<HostScrape>>, StartScrapeError> {
        if self
            .accepted
            .compare_exchange(false, true, AtomicOrdering::AcqRel, AtomicOrdering::Acquire)
            .is_err()
        {
            return Err(StartScrapeError::Busy);
        }
        let (response, rx) = oneshot::channel();
        self.tx
            .try_send(ScrapeWorkerRequest { due, response })
            .map_err(|err| match err {
                mpsc::TrySendError::Full(_) => StartScrapeError::Busy,
                mpsc::TrySendError::Disconnected(_) => {
                    self.accepted.store(false, AtomicOrdering::Release);
                    StartScrapeError::Stopped
                }
            })?;
        Ok(rx)
    }
}

/// Families due for one scrape.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ProcfsFamilies {
    /// CPU metrics.
    pub cpu: bool,
    /// Memory metrics.
    pub memory: bool,
    /// Paging metrics.
    pub paging: bool,
    /// System metrics.
    pub system: bool,
    /// Disk metrics.
    pub disk: bool,
    /// Filesystem metrics.
    pub filesystem: bool,
    /// Network metrics.
    pub network: bool,
    /// Process summary metrics.
    pub processes: bool,
    /// Linux load average metrics.
    pub load: bool,
    /// Per-process metrics.
    pub per_processes: bool,
}

impl ProcfsFamilies {
    fn enabled_by(self, config: &ProcfsConfig) -> Self {
        Self {
            cpu: self.cpu && config.cpu,
            memory: self.memory && config.memory,
            paging: self.paging && config.paging,
            system: self.system && config.system,
            disk: self.disk && config.disk,
            filesystem: self.filesystem && config.filesystem,
            network: self.network && config.network,
            processes: self.processes && config.processes,
            load: self.load && config.load,
            per_processes: self.per_processes && config.per_processes,
        }
    }
}

impl ProcfsSource {
    /// Creates a procfs source rooted at `/` or at a host root bind mount.
    #[cfg(test)]
    pub fn new(root_path: Option<&Path>, config: ProcfsConfig) -> io::Result<Self> {
        Self::new_with_options(root_path, config, ProcfsOptions::default())
    }

    /// Creates a procfs source with exact metric selection and Collector
    /// options.
    pub fn new_with_options(
        root_path: Option<&Path>,
        config: ProcfsConfig,
        options: ProcfsOptions,
    ) -> io::Result<Self> {
        let mut source = Self {
            paths: ProcfsPaths::new(root_path),
            config,
            options,
            buf: String::with_capacity(16 * 1024),
            process_text_buf: String::with_capacity(1024),
            process_bytes_buf: Vec::with_capacity(512),
            process_file_path: PathBuf::new(),
            clk_tck: clock_ticks_per_second(),
            page_size_bytes: page_size_bytes(),
            process_cpu_count: 1.0,
            previous_cpu: None,
            previous_per_cpu: Vec::new(),
            filesystem_worker: FilesystemStatWorker::new()?,
            counter_tracker: CounterTracker::default(),
            previous_process_cpu: HashMap::new(),
            boot_time_unix_nano: None,
            fallback_start_time_unix_nano: now_unix_nano(),
            resource: None,
            passwd: HashMap::new(),
            passwd_loaded: false,
            skipped_process_reads: 0,
            skipped_optional_sources: 0,
        };
        source.apply_startup_validation()?;
        Ok(source)
    }

    /// Collects one host snapshot for the due family set on a blocking worker.
    pub fn scrape_due_blocking(&mut self, due: ProcfsFamilies) -> io::Result<HostScrape> {
        let due = due.enabled_by(&self.config);
        let now_unix_nano = now_unix_nano();
        let clk_tck = self.clk_tck;
        let mut partial_errors = 0;
        let mut first_error = None;
        let needs_start_time = due.cpu
            || due.memory
            || due.paging
            || due.disk
            || due.filesystem
            || due.network
            || due.processes
            || due.per_processes;
        let needs_stat = due.cpu
            || due.processes
            || due.per_processes
            || (needs_start_time && self.boot_time_unix_nano.is_none());
        let want_per_cpu = due.cpu && self.options.cpu_per_cpu;
        let cpu_compat = self.options.cpu_collector_compat;
        let mut per_cpu = Vec::new();
        let stat = match needs_stat
            .then(|| self.read_path(PathKind::Stat))
            .transpose()
        {
            Ok(Some(proc_stat)) => {
                if want_per_cpu {
                    per_cpu = parse_stat_per_cpu(proc_stat, clk_tck);
                }
                parse_stat(proc_stat, clk_tck)
            }
            Ok(None) => StatSnapshot::default(),
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                StatSnapshot::default()
            }
        };
        if stat.boot_time_unix_nano != 0 {
            self.boot_time_unix_nano = Some(stat.boot_time_unix_nano);
        }
        let start_time_unix_nano = self
            .boot_time_unix_nano
            .unwrap_or(self.fallback_start_time_unix_nano);
        let cpu_utilization = if due.cpu && self.config.cpu_utilization {
            let utilization = stat.cpu.and_then(|current| {
                self.previous_cpu.and_then(|previous| {
                    if cpu_compat {
                        collector_cpu_utilization(
                            previous.collector_view(),
                            current.collector_view(),
                        )
                    } else {
                        cpu_utilization(previous, current)
                    }
                })
            });
            self.previous_cpu = stat.cpu;
            utilization
        } else {
            None
        };
        let per_cpu_utilization = if want_per_cpu && self.config.cpu_utilization {
            let utilization: Vec<(u32, CpuTimes)> = per_cpu
                .iter()
                .filter_map(|(index, current)| {
                    let previous = self
                        .previous_per_cpu
                        .iter()
                        .find(|(previous_index, _)| previous_index == index)?
                        .1;
                    let utilization = if cpu_compat {
                        collector_cpu_utilization(
                            previous.collector_view(),
                            current.collector_view(),
                        )
                    } else {
                        readings::cpu_utilization(previous, *current)
                    };
                    Some((*index, utilization?))
                })
                .collect();
            self.previous_per_cpu.clone_from(&per_cpu);
            utilization
        } else {
            Vec::new()
        };

        let host_cpuinfo = match (due.cpu || due.per_processes)
            .then(|| self.read_path(PathKind::Cpuinfo))
            .transpose()
        {
            Ok(Some(cpuinfo)) => parse_cpuinfo(cpuinfo),
            Ok(None) => CpuInfo::default(),
            Err(err) => {
                if due.cpu {
                    record_partial_error(&mut partial_errors, &mut first_error, err);
                }
                CpuInfo::default()
            }
        };
        if host_cpuinfo.logical_count != 0 {
            self.process_cpu_count = host_cpuinfo.logical_count as f64;
        }
        let cpuinfo = if due.cpu {
            host_cpuinfo
        } else {
            CpuInfo::default()
        };

        let load = match due
            .load
            .then(|| self.read_path(PathKind::Loadavg))
            .transpose()
        {
            Ok(Some(loadavg)) => parse_loadavg(loadavg),
            Ok(None) => None,
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                None
            }
        };

        let memory = match due
            .memory
            .then(|| self.read_path(PathKind::Meminfo))
            .transpose()
        {
            Ok(Some(meminfo)) => parse_meminfo(meminfo),
            Ok(None) => None,
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                None
            }
        };

        let page_size_bytes = (due.memory && self.options.wants(metric::MEMORY_PAGE_SIZE))
            .then_some(self.page_size_bytes);

        let uptime_seconds = match due
            .system
            .then(|| self.read_path(PathKind::Uptime))
            .transpose()
        {
            Ok(Some(uptime)) => parse_uptime(uptime),
            Ok(None) => None,
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                None
            }
        };

        let paging = match due
            .paging
            .then(|| self.read_path(PathKind::Vmstat))
            .transpose()
        {
            Ok(Some(vmstat)) => Some(parse_vmstat(vmstat)),
            Ok(None) => None,
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                None
            }
        };

        let swaps = match due
            .paging
            .then(|| self.read_path(PathKind::Swaps))
            .transpose()
        {
            Ok(Some(swaps)) => parse_swaps(swaps),
            Ok(None) => Vec::new(),
            Err(err) => {
                record_partial_error(&mut partial_errors, &mut first_error, err);
                Vec::new()
            }
        };

        let disks = if due.disk {
            let disk_include = self.config.disk_include.clone();
            let disk_exclude = self.config.disk_exclude.clone();
            match self.read_path(PathKind::Diskstats) {
                Ok(diskstats) => {
                    let mut disks =
                        parse_diskstats(diskstats, disk_include.as_ref(), disk_exclude.as_ref());
                    if self.config.disk_limit {
                        for disk in &mut disks {
                            disk.limit_bytes = self.read_disk_limit_bytes(&disk.name).ok();
                        }
                    }
                    Some(disks)
                }
                Err(err) => {
                    record_partial_error(&mut partial_errors, &mut first_error, err);
                    None
                }
            }
        } else {
            None
        };

        let networks = if due.network
            && self.options.wants_any_or_default(&[
                metric::NETWORK_ERRORS,
                metric::NETWORK_IO,
                metric::NETWORK_PACKET_COUNT,
                metric::NETWORK_PACKET_DROPPED,
            ]) {
            let network_include = self.config.network_include.clone();
            let network_exclude = self.config.network_exclude.clone();
            match self.read_path(PathKind::NetDev) {
                Ok(netdev) => Some(parse_netdev(
                    netdev,
                    network_include.as_ref(),
                    network_exclude.as_ref(),
                )),
                Err(err) => {
                    record_partial_error(&mut partial_errors, &mut first_error, err);
                    None
                }
            }
        } else {
            None
        };
        let tcp_connections = if due.network && self.options.wants(metric::NETWORK_CONNECTION_COUNT)
        {
            self.read_tcp_connections(&mut partial_errors, &mut first_error)
        } else {
            None
        };
        let conntrack = if due.network
            && (self.options.wants(metric::NETWORK_CONNTRACK_COUNT)
                || self.options.wants(metric::NETWORK_CONNTRACK_MAX))
        {
            self.read_conntrack()
        } else {
            None
        };

        let filesystem_collector = self.options.filesystem_collector_compat;
        let filesystems = if due.filesystem {
            let include_virtual = self.config.filesystem_include_virtual;
            let include_remote = self.config.filesystem_include_remote;
            let emit_limit = self.config.filesystem_limit;
            let include_devices = self.config.filesystem_include_devices.clone();
            let exclude_devices = self.config.filesystem_exclude_devices.clone();
            let include_fs_types = self.config.filesystem_include_fs_types.clone();
            let exclude_fs_types = self.config.filesystem_exclude_fs_types.clone();
            let include_mount_points = self.config.filesystem_include_mount_points.clone();
            let exclude_mount_points = self.config.filesystem_exclude_mount_points.clone();
            // The Collector mount selection needs the block-device filesystem
            // list unless virtual filesystems are included.
            let block_filesystems = if filesystem_collector && !include_virtual {
                match self.read_path(PathKind::Filesystems) {
                    Ok(text) => Some(parse_block_filesystem_types(text)),
                    Err(err) => {
                        record_partial_error(&mut partial_errors, &mut first_error, err);
                        None
                    }
                }
            } else {
                None
            };
            let skip_collector_mounts =
                filesystem_collector && !include_virtual && block_filesystems.is_none();
            match self.read_path(PathKind::Mountinfo) {
                Ok(_) if skip_collector_mounts => Vec::new(),
                Ok(mountinfo) => {
                    let filters = FilesystemFilters {
                        include_devices: include_devices.as_ref(),
                        exclude_devices: exclude_devices.as_ref(),
                        include_fs_types: include_fs_types.as_ref(),
                        exclude_fs_types: exclude_fs_types.as_ref(),
                        include_mount_points: include_mount_points.as_ref(),
                        exclude_mount_points: exclude_mount_points.as_ref(),
                    };
                    let mounts = if filesystem_collector {
                        let candidates = parse_mountinfo_collector(
                            mountinfo,
                            include_virtual,
                            block_filesystems.as_deref().unwrap_or_default(),
                        );
                        self.collector_mounts(candidates, emit_limit, filters)
                    } else {
                        parse_mountinfo(
                            mountinfo,
                            include_virtual,
                            include_remote,
                            emit_limit,
                            filters,
                        )
                    };
                    self.read_filesystems(mounts, &mut partial_errors, &mut first_error)
                }
                Err(err) => {
                    record_partial_error(&mut partial_errors, &mut first_error, err);
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };

        let resource_processes = self.options.process_resource;
        let process_states = if due.processes && self.options.process_status_breakdown {
            self.read_process_states(&mut partial_errors, &mut first_error)
        } else {
            None
        };
        let per_processes = if due.per_processes {
            self.read_processes(
                start_time_unix_nano,
                now_unix_nano,
                &mut partial_errors,
                &mut first_error,
            )
        } else {
            Vec::new()
        };

        let resource = self.read_resource().clone();
        let counter_starts = self.counter_tracker.snapshot(
            start_time_unix_nano,
            now_unix_nano,
            due.cpu.then_some(stat.cpu).flatten().as_ref(),
            paging.as_ref(),
            due.processes.then_some(stat.processes).as_ref(),
            (due.per_processes && !resource_processes).then_some(per_processes.as_slice()),
            disks.as_deref(),
            networks.as_deref(),
        );

        let snapshot = HostSnapshot {
            now_unix_nano,
            start_time_unix_nano,
            counter_starts,
            memory_limit: self.config.memory_limit,
            memory_shared: self.config.memory_shared,
            memory_hugepages: self.config.memory_hugepages,
            process_metrics: self.config.process_metrics,
            cpu: due.cpu.then_some(stat.cpu).flatten(),
            cpu_utilization,
            cpuinfo,
            load,
            memory,
            uptime_seconds,
            paging,
            swaps,
            processes: due.processes.then_some(stat.processes),
            per_processes,
            disks: disks.unwrap_or_default(),
            filesystems,
            networks: networks.unwrap_or_default(),
            resource,
            selection: self.options.selection,
            cpu_collector_compat: cpu_compat,
            memory_collector_compat: self.options.memory_collector_compat,
            filesystem_collector_compat: filesystem_collector,
            per_cpu,
            per_cpu_utilization,
            page_size_bytes,
            tcp_connections,
            conntrack,
            process_states: process_states
                .map(|states| states.effective(stat.processes.running, stat.processes.blocked)),
            process_resource: resource_processes,
        };
        if !snapshot.has_metrics() {
            return Err(first_error
                .unwrap_or_else(|| io::Error::other("host metrics scrape produced no metrics")));
        }
        Ok(HostScrape {
            snapshot,
            partial_errors,
            skipped_process_reads: std::mem::take(&mut self.skipped_process_reads),
            skipped_optional_sources: std::mem::take(&mut self.skipped_optional_sources),
        })
    }

    fn apply_startup_validation(&mut self) -> io::Result<()> {
        match self.config.validation {
            HostViewValidationMode::None => Ok(()),
            HostViewValidationMode::FailSelected => self.validate_selected_paths(),
            HostViewValidationMode::WarnSelected => {
                self.disable_unavailable_sources();
                Ok(())
            }
        }
    }

    fn read_processes(
        &mut self,
        host_start_time_unix_nano: u64,
        now_unix_nano: u64,
        partial_errors: &mut u64,
        first_error: &mut Option<io::Error>,
    ) -> Vec<ProcessMetrics> {
        let configured_limit = self.config.process_max_processes;
        if configured_limit == 0 {
            return Vec::new();
        }
        let collector = self.options.process_resource;
        // One Resource and its metric rows per process must fit in one batch.
        let batch_limit = if collector {
            PROCESS_BATCH_METRIC_ROWS / self.selected_process_metric_rows().max(1)
        } else {
            usize::MAX
        };
        let process_limit = configured_limit.min(batch_limit);
        let memory_total_bytes =
            if collector && self.options.wants(metric::PROCESS_MEMORY_UTILIZATION) {
                match self.read_path(PathKind::Meminfo) {
                    Ok(meminfo) => parse_meminfo(meminfo).map_or(0, |memory| memory.total),
                    Err(_) => 0,
                }
            } else {
                0
            };
        self.passwd_loaded = false;
        let mut eligible_processes = 0_usize;
        let mut processes = BinaryHeap::with_capacity(process_limit.min(1024));
        let proc_dir = self.paths.proc_path();
        let entries = match fs::read_dir(proc_dir) {
            Ok(entries) => entries,
            Err(err) => {
                record_partial_error(partial_errors, first_error, err);
                return Vec::new();
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            match self.read_process(
                entry.path(),
                pid,
                host_start_time_unix_nano,
                now_unix_nano,
                memory_total_bytes,
                partial_errors,
                first_error,
            ) {
                Ok(Some(process)) => {
                    eligible_processes += 1;
                    push_top_process(&mut processes, process, process_limit);
                }
                Ok(None) => {}
                Err(err) => record_partial_error(partial_errors, first_error, err),
            }
        }
        if configured_limit > batch_limit && eligible_processes > batch_limit {
            self.skipped_process_reads = self
                .skipped_process_reads
                .saturating_add((eligible_processes - batch_limit) as u64);
        }
        let mut processes: Vec<_> = processes
            .into_iter()
            .map(|ranked_process| ranked_process.process)
            .collect();
        processes.sort_by(compare_process_rank);
        let current_keys: HashSet<ProcessKey> =
            processes.iter().map(|process| process.key).collect();
        self.previous_process_cpu
            .retain(|key, _| current_keys.contains(key));
        processes
    }

    fn selected_process_metric_rows(&self) -> usize {
        PROCESS_COLLECTOR_METRICS
            .iter()
            .filter(|name| self.options.wants(name))
            .count()
    }

    /// Counts processes by status, reading the state of every process.
    fn read_process_states(
        &mut self,
        partial_errors: &mut u64,
        first_error: &mut Option<io::Error>,
    ) -> Option<ProcessStateCounts> {
        let entries = match fs::read_dir(self.paths.proc_path()) {
            Ok(entries) => entries,
            Err(err) => {
                record_partial_error(partial_errors, first_error, err);
                return None;
            }
        };
        let mut counts = ProcessStateCounts::default();
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_none_or(|name| name.parse::<u64>().is_err())
            {
                continue;
            }
            counts.total += 1;
            match self.read_process_file_text(&entry.path(), "stat") {
                Ok(stat) => counts.record(parse_process_stat_extra(stat).state),
                Err(err) if Self::is_expected_process_read_error(&err) => {}
                Err(err) => record_partial_error(partial_errors, first_error, err),
            }
        }
        Some(counts)
    }

    fn read_process(
        &mut self,
        process_dir: PathBuf,
        pid: u32,
        host_start_time_unix_nano: u64,
        now_unix_nano: u64,
        memory_total_bytes: u64,
        partial_errors: &mut u64,
        first_error: &mut Option<io::Error>,
    ) -> io::Result<Option<ProcessMetrics>> {
        let clk_tck = self.clk_tck;
        let collector = self.options.process_resource;
        let (stat, stat_extra) = match self.read_process_file_text(&process_dir, "stat") {
            Ok(stat) => (
                parse_process_stat(stat, pid, clk_tck),
                collector.then(|| parse_process_stat_extra(stat)),
            ),
            Err(err) if Self::is_expected_process_read_error(&err) => {
                self.skipped_process_reads += 1;
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        let Some(stat) = stat else {
            return Ok(None);
        };
        let mut process_command = self
            .read_process_command(&process_dir)
            .unwrap_or_else(|| ProcessCommand::from_comm(&stat.command));
        let mut collector_command_line = None;
        if collector {
            let (command, command_line) = collector_command(&self.process_bytes_buf);
            process_command.executable_name = collector_process_name(
                &stat.command,
                self.process_bytes_buf
                    .split(|byte| *byte == 0)
                    .next()
                    .and_then(|argv0| std::str::from_utf8(argv0).ok()),
            );
            process_command.command = command;
            collector_command_line = Some(command_line);
        }
        if !process_filter_allows(
            &process_command,
            self.config.process_include.as_ref(),
            self.config.process_exclude.as_ref(),
        ) {
            return Ok(None);
        }
        let start_offset_nano = if collector {
            // The Collector derives the create time in whole seconds.
            (stat.start_time_ticks / (self.clk_tck as u64).max(1)).saturating_mul(NANOS_PER_SEC)
        } else {
            (stat.start_time_ticks as f64 / self.clk_tck * NANOS_PER_SEC as f64) as u64
        };
        let start_time_unix_nano = host_start_time_unix_nano.saturating_add(start_offset_nano);
        let key = ProcessKey {
            pid: stat.pid,
            start_time_unix_nano,
        };
        let wait_cpu_seconds = stat_extra
            .as_ref()
            .map_or(0.0, |extra| ticks_to_seconds(extra.wait_ticks, clk_tck));
        let previous = self.previous_process_cpu.insert(
            key,
            ProcessCpuSample {
                user_cpu_seconds: stat.user_cpu_seconds,
                system_cpu_seconds: stat.system_cpu_seconds,
                wait_cpu_seconds,
                observed_unix_nano: now_unix_nano,
            },
        );
        let user_cpu_utilization = previous.and_then(|previous| {
            process_cpu_utilization(
                previous.user_cpu_seconds,
                stat.user_cpu_seconds,
                previous.observed_unix_nano,
                now_unix_nano,
                self.process_cpu_count,
            )
        });
        let system_cpu_utilization = previous.and_then(|previous| {
            process_cpu_utilization(
                previous.system_cpu_seconds,
                stat.system_cpu_seconds,
                previous.observed_unix_nano,
                now_unix_nano,
                self.process_cpu_count,
            )
        });
        let needs_io = self.config.process_metrics.disk_io
            || (collector && self.options.wants(metric::PROCESS_DISK_OPERATIONS));
        let io = if needs_io {
            match self.read_process_file_text(&process_dir, "io") {
                Ok(content) => Some(parse_process_io(content)),
                Err(err) if Self::is_expected_process_read_error(&err) => {
                    self.skipped_process_reads += 1;
                    None
                }
                Err(err) => {
                    record_partial_error(partial_errors, first_error, err);
                    None
                }
            }
        } else {
            None
        };
        let memory_usage_bytes = stat.resident_pages.saturating_mul(self.page_size_bytes);
        let collector_data = match (&stat_extra, collector_command_line) {
            (Some(extra), Some(command_line)) => Some(Box::new(self.read_collector_process_data(
                &process_dir,
                &stat,
                extra,
                command_line,
                io.as_ref(),
                memory_usage_bytes,
                memory_total_bytes,
                previous,
                now_unix_nano,
            ))),
            _ => None,
        };
        // The Collector reports `rchar` and `wchar` as process disk IO.
        let (read_bytes, write_bytes) = match (&io, collector) {
            (Some(io), true) => (Some(io.read_chars), Some(io.write_chars)),
            (Some(io), false) => (Some(io.read_bytes), Some(io.write_bytes)),
            (None, _) => (None, None),
        };
        Ok(Some(ProcessMetrics {
            key,
            labels: self.config.process_labels,
            command: process_command.command,
            executable_name: process_command.executable_name,
            parent_pid: stat.parent_pid,
            user_cpu_seconds: stat.user_cpu_seconds,
            system_cpu_seconds: stat.system_cpu_seconds,
            user_cpu_utilization,
            system_cpu_utilization,
            memory_usage_bytes,
            memory_virtual_bytes: stat.virtual_memory_bytes,
            read_bytes,
            write_bytes,
            threads: stat.threads,
            uptime_seconds: now_unix_nano.saturating_sub(start_time_unix_nano) as f64
                / NANOS_PER_SEC as f64,
            collector: collector_data,
        }))
    }

    /// Reads the identity and extra measurements the Collector-style
    /// per-process mode reports. Unreadable fields are skipped and counted.
    #[allow(clippy::too_many_arguments)]
    fn read_collector_process_data(
        &mut self,
        process_dir: &Path,
        stat: &ProcessStat,
        stat_extra: &ProcessStatExtra,
        command_line: String,
        io: Option<&ProcessIo>,
        memory_usage_bytes: u64,
        memory_total_bytes: u64,
        previous: Option<ProcessCpuSample>,
        now_unix_nano: u64,
    ) -> ProcessCollectorData {
        let labels = self.config.process_labels;
        let wants_switches = self.options.wants(metric::PROCESS_CONTEXT_SWITCHES);
        let wants_signals = self.options.wants(metric::PROCESS_SIGNALS_PENDING);
        let needs_status = labels.owner || wants_signals || (wants_switches && stat.threads <= 1);
        let status = if needs_status {
            match self.read_process_file_text(process_dir, "status") {
                Ok(text) => Some(parse_process_status(text)),
                Err(_) => {
                    self.skipped_process_reads += 1;
                    None
                }
            }
        } else {
            None
        };
        let executable_path = if labels.executable_path {
            match fs::read_link(process_dir.join("exe")) {
                Ok(path) => path.to_string_lossy().into_owned(),
                Err(_) => {
                    self.skipped_process_reads += 1;
                    String::new()
                }
            }
        } else {
            String::new()
        };
        let cgroup = if labels.cgroup {
            match self.read_process_file_text(process_dir, "cgroup") {
                Ok(text) => Some(text.strip_suffix('\n').unwrap_or(text).to_owned()),
                Err(_) => {
                    self.skipped_process_reads += 1;
                    None
                }
            }
        } else {
            None
        };
        let owner = status
            .as_ref()
            .filter(|_| labels.owner)
            .and_then(|status| status.uid)
            .and_then(|uid| self.lookup_owner(uid));
        let open_file_descriptors = if self.options.wants(metric::PROCESS_OPEN_FILE_DESCRIPTORS) {
            match fs::read_dir(process_dir.join("fd")) {
                Ok(entries) => Some(entries.count() as u64),
                Err(_) => {
                    self.skipped_process_reads += 1;
                    None
                }
            }
        } else {
            None
        };
        let (voluntary_switches, involuntary_switches) = if !wants_switches {
            (None, None)
        } else if stat.threads <= 1 {
            (
                status.as_ref().and_then(|status| status.voluntary_switches),
                status
                    .as_ref()
                    .and_then(|status| status.involuntary_switches),
            )
        } else {
            self.sum_thread_context_switches(process_dir)
        };
        ProcessCollectorData {
            executable_path,
            command_line,
            owner,
            cgroup,
            wait_cpu_seconds: ticks_to_seconds(stat_extra.wait_ticks, self.clk_tck),
            wait_cpu_utilization: previous.and_then(|previous| {
                process_cpu_utilization(
                    previous.wait_cpu_seconds,
                    ticks_to_seconds(stat_extra.wait_ticks, self.clk_tck),
                    previous.observed_unix_nano,
                    now_unix_nano,
                    self.process_cpu_count,
                )
            }),
            minor_faults: stat_extra.minor_faults,
            major_faults: stat_extra.major_faults,
            read_ops: io.map(|io| io.read_ops),
            write_ops: io.map(|io| io.write_ops),
            open_file_descriptors,
            signals_pending: status
                .as_ref()
                .filter(|_| wants_signals)
                .and_then(|status| status.shared_pending_mask),
            voluntary_switches,
            involuntary_switches,
            memory_ratio: (memory_total_bytes > 0)
                .then(|| memory_usage_bytes as f64 / memory_total_bytes as f64),
        }
    }

    /// Sums the context switches of every thread, as the Collector does for
    /// multi-threaded processes.
    fn sum_thread_context_switches(&mut self, process_dir: &Path) -> (Option<u64>, Option<u64>) {
        let Ok(tasks) = fs::read_dir(process_dir.join("task")) else {
            self.skipped_process_reads += 1;
            return (None, None);
        };
        let (mut voluntary, mut involuntary) = (0_u64, 0_u64);
        for task in tasks.flatten() {
            match self.read_process_file_text(&task.path(), "status") {
                Ok(text) => {
                    let status = parse_process_status(text);
                    voluntary += status.voluntary_switches.unwrap_or_default();
                    involuntary += status.involuntary_switches.unwrap_or_default();
                }
                // A thread that exits during the scrape is skipped.
                Err(_) => self.skipped_process_reads += 1,
            }
        }
        (Some(voluntary), Some(involuntary))
    }

    /// Resolves a user id through the host `/etc/passwd`, loaded once per scrape.
    fn lookup_owner(&mut self, uid: u32) -> Option<String> {
        if !self.passwd_loaded {
            self.passwd_loaded = true;
            self.passwd.clear();
            if let Ok(passwd) = self.read_path(PathKind::Passwd) {
                let entries: Vec<(u32, String)> = passwd
                    .lines()
                    .filter_map(|line| {
                        let mut fields = line.split(':');
                        let name = fields.next()?;
                        let uid = fields.nth(1)?.parse::<u32>().ok()?;
                        Some((uid, name.to_owned()))
                    })
                    .collect();
                for (uid, name) in entries {
                    let _ = self.passwd.entry(uid).or_insert(name);
                }
            }
        }
        self.passwd.get(&uid).cloned()
    }

    fn read_tcp_connections(
        &mut self,
        partial_errors: &mut u64,
        first_error: &mut Option<io::Error>,
    ) -> Option<TcpStateCounts> {
        let mut counts = TcpStateCounts::default();
        match self.read_path(PathKind::NetTcp) {
            Ok(table) => parse_tcp_states(table, &mut counts),
            Err(err) => {
                record_partial_error(partial_errors, first_error, err);
                return None;
            }
        }
        // IPv6 can be disabled; the IPv4 table alone is then complete.
        match self.read_path(PathKind::NetTcp6) {
            Ok(table) => parse_tcp_states(table, &mut counts),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                self.skipped_optional_sources += 1;
            }
            Err(err) => record_partial_error(partial_errors, first_error, err),
        }
        Some(counts)
    }

    /// Reads the conntrack table size. The files are absent when the
    /// conntrack module is not loaded; that skips the metrics quietly.
    fn read_conntrack(&mut self) -> Option<(u64, u64)> {
        let count = self
            .read_path(PathKind::ConntrackCount)
            .ok()
            .and_then(parse_single_int);
        let max = self
            .read_path(PathKind::ConntrackMax)
            .ok()
            .and_then(parse_single_int);
        match (count, max) {
            (Some(count), Some(max)) => Some((count, max)),
            _ => {
                self.skipped_optional_sources += 1;
                None
            }
        }
    }

    /// Applies device-name resolution, de-duplication and filters to mounts
    /// selected with the Collector rules.
    fn collector_mounts(
        &self,
        candidates: Vec<CollectorMount>,
        emit_limit: bool,
        filters: FilesystemFilters<'_>,
    ) -> Vec<FilesystemMount> {
        let mut seen: Vec<(String, String)> = Vec::with_capacity(candidates.len());
        let mut mounts = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            let device = self.resolve_collector_device(&candidate.device, &candidate.block_id);
            let key = (candidate.mountpoint.clone(), device.clone());
            if !candidate.mountpoint.is_empty() && seen.contains(&key) {
                continue;
            }
            seen.push(key);
            if !filter_allows(&device, filters.include_devices, filters.exclude_devices)
                || !filter_allows(
                    &candidate.fs_type,
                    filters.include_fs_types,
                    filters.exclude_fs_types,
                )
                || !filter_allows(
                    &candidate.mountpoint,
                    filters.include_mount_points,
                    filters.exclude_mount_points,
                )
            {
                continue;
            }
            mounts.push(FilesystemMount {
                device,
                mountpoint: candidate.mountpoint,
                fs_type: candidate.fs_type,
                mode: candidate.mode,
                emit_limit,
            });
        }
        mounts
    }

    /// Resolves `/dev/mapper/*` links and `/dev/root` to the kernel device
    /// name, like gopsutil.
    fn resolve_collector_device(&self, device: &str, block_id: &str) -> String {
        if device.starts_with("/dev/mapper/") {
            if let Ok(resolved) = fs::canonicalize(self.paths.host_path(device))
                && let Some(host_path) = self.paths.host_relative(&resolved)
            {
                return host_path;
            }
        } else if device == "/dev/root"
            && let Ok(target) = fs::read_link(self.paths.host_path("/sys/dev/block").join(block_id))
            && let Some(name) = target.file_name().and_then(|name| name.to_str())
        {
            return format!("/dev/{name}");
        }
        device.to_owned()
    }

    fn read_process_command(&mut self, process_dir: &Path) -> Option<ProcessCommand> {
        self.read_process_file_bytes(process_dir, "cmdline").ok()?;
        let argv0 = self
            .process_bytes_buf
            .split(|byte| *byte == 0)
            .find(|arg| !arg.is_empty())?;
        let command = String::from_utf8_lossy(argv0).into_owned();
        let executable_path = command.trim_end_matches('/');
        let executable_source = if executable_path.is_empty() {
            command.as_str()
        } else {
            executable_path
        };
        let executable_name = Path::new(executable_source)
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or(&command)
            .to_owned();
        Some(ProcessCommand {
            command,
            executable_name,
        })
    }

    fn read_process_file_text(&mut self, process_dir: &Path, file_name: &str) -> io::Result<&str> {
        self.process_text_buf.clear();
        self.process_file_path.clear();
        self.process_file_path.push(process_dir);
        self.process_file_path.push(file_name);
        let mut file = File::open(&self.process_file_path)?;
        let _ = file.read_to_string(&mut self.process_text_buf)?;
        Ok(self.process_text_buf.as_str())
    }

    fn read_process_file_bytes(&mut self, process_dir: &Path, file_name: &str) -> io::Result<()> {
        self.process_bytes_buf.clear();
        self.process_file_path.clear();
        self.process_file_path.push(process_dir);
        self.process_file_path.push(file_name);
        let mut file = File::open(&self.process_file_path)?;
        let _ = file.read_to_end(&mut self.process_bytes_buf)?;
        Ok(())
    }

    fn is_expected_process_read_error(err: &io::Error) -> bool {
        matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
        )
    }

    fn validate_selected_paths(&self) -> io::Result<()> {
        if self.config.cpu
            || self.config.memory
            || self.config.paging
            || self.config.disk
            || self.config.filesystem
            || self.config.network
            || self.config.processes
            || self.config.per_processes
        {
            let _ = File::open(self.paths.path(PathKind::Stat))?;
        }
        if self.config.cpu {
            let _ = File::open(self.paths.path(PathKind::Cpuinfo))?;
        }
        if self.config.memory {
            let _ = File::open(self.paths.path(PathKind::Meminfo))?;
        }
        if self.config.load {
            let _ = File::open(self.paths.path(PathKind::Loadavg))?;
        }
        if self.config.system {
            let _ = File::open(self.paths.path(PathKind::Uptime))?;
        }
        if self.config.paging {
            let _ = File::open(self.paths.path(PathKind::Vmstat))?;
            let _ = File::open(self.paths.path(PathKind::Swaps))?;
        }
        if self.config.disk {
            let _ = File::open(self.paths.path(PathKind::Diskstats))?;
        }
        if self.config.filesystem {
            let _ = File::open(self.paths.path(PathKind::Mountinfo))?;
        }
        if self.config.network {
            let _ = File::open(self.paths.path(PathKind::NetDev))?;
        }
        Ok(())
    }

    fn disable_unavailable_sources(&mut self) {
        if (self.config.cpu
            || self.config.system
            || self.config.processes
            || self.config.per_processes)
            && !self.source_available(PathKind::Stat)
        {
            self.config.cpu = false;
            self.config.system = false;
            self.config.processes = false;
            self.config.per_processes = false;
        }
        if self.config.cpu && !self.source_available(PathKind::Cpuinfo) {
            self.config.cpu = false;
        }
        if self.config.memory && !self.source_available(PathKind::Meminfo) {
            self.config.memory = false;
        }
        if self.config.load && !self.source_available(PathKind::Loadavg) {
            self.config.load = false;
        }
        if self.config.system && !self.source_available(PathKind::Uptime) {
            self.config.system = false;
        }
        if self.config.paging
            && (!self.source_available(PathKind::Vmstat) || !self.source_available(PathKind::Swaps))
        {
            self.config.paging = false;
        }
        if self.config.disk && !self.source_available(PathKind::Diskstats) {
            self.config.disk = false;
        }
        if self.config.filesystem && !self.source_available(PathKind::Mountinfo) {
            self.config.filesystem = false;
        }
        if self.config.network && !self.source_available(PathKind::NetDev) {
            self.config.network = false;
        }
    }

    fn source_available(&self, kind: PathKind) -> bool {
        File::open(self.paths.path(kind)).is_ok()
    }

    fn read_path(&mut self, kind: PathKind) -> io::Result<&str> {
        self.buf.clear();
        let mut file = File::open(self.paths.path(kind))?;
        let _ = file.read_to_string(&mut self.buf)?;
        Ok(self.buf.as_str())
    }

    fn read_disk_limit_bytes(&mut self, disk_name: &str) -> io::Result<u64> {
        self.buf.clear();
        let mut file = File::open(self.paths.sys_block.join(disk_name).join("size"))?;
        let _ = file.read_to_string(&mut self.buf)?;
        let sectors = parse_u64(self.buf.trim());
        Ok(sectors.saturating_mul(DISKSTAT_SECTOR_BYTES))
    }

    fn read_filesystems(
        &mut self,
        mounts: Vec<FilesystemMount>,
        partial_errors: &mut u64,
        first_error: &mut Option<io::Error>,
    ) -> Vec<FilesystemStats> {
        let started = Instant::now();
        let mut filesystems = Vec::with_capacity(mounts.len());
        for mount in mounts {
            let Some(remaining) = FILESYSTEM_SCRAPE_TIMEOUT.checked_sub(started.elapsed()) else {
                record_partial_error(
                    partial_errors,
                    first_error,
                    io::Error::new(
                        io::ErrorKind::TimedOut,
                        "filesystem scrape budget exhausted",
                    ),
                );
                break;
            };
            let path = self.paths.host_path(&mount.mountpoint);
            let stat = match self
                .filesystem_worker
                .statvfs(path, remaining.min(FILESYSTEM_STAT_TIMEOUT))
            {
                Ok(stat) => stat,
                Err(err) => {
                    record_partial_error(partial_errors, first_error, err);
                    continue;
                }
            };
            let free = stat.available_bytes;
            let reserved = stat.free_bytes.saturating_sub(stat.available_bytes);
            let used = stat.total_bytes.saturating_sub(stat.free_bytes);
            filesystems.push(FilesystemStats {
                device: mount.device,
                mountpoint: mount.mountpoint,
                fs_type: mount.fs_type,
                mode: mount.mode,
                used,
                free,
                reserved,
                limit_bytes: mount.emit_limit.then_some(stat.total_bytes),
                inodes_used: Some(stat.inodes_total.saturating_sub(stat.inodes_free)),
                inodes_free: Some(stat.inodes_free),
            });
        }
        filesystems
    }

    fn read_resource(&mut self) -> &HostResource {
        if self.resource.is_none() {
            let host_id = self
                .read_trimmed_optional(PathKind::MachineId)
                .or_else(|| self.read_trimmed_optional(PathKind::DbusMachineId));
            let host_name = self.read_trimmed_optional(PathKind::Hostname);
            self.resource = Some(HostResource {
                host_id,
                host_name,
                host_arch: host_arch(),
            });
        }
        self.resource.as_ref().expect("resource is initialized")
    }

    fn read_trimmed_optional(&mut self, kind: PathKind) -> Option<String> {
        self.read_path(kind)
            .ok()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }
}

fn push_top_process(
    processes: &mut BinaryHeap<RankedProcessMetrics>,
    process: ProcessMetrics,
    process_limit: usize,
) {
    if processes.len() < process_limit {
        processes.push(RankedProcessMetrics { process });
        return;
    }
    if processes
        .peek()
        .is_some_and(|worst_process| compare_process_rank(&process, &worst_process.process).is_lt())
    {
        let _ = processes.pop();
        processes.push(RankedProcessMetrics { process });
    }
}

fn compare_process_rank(a: &ProcessMetrics, b: &ProcessMetrics) -> Ordering {
    b.total_cpu_seconds()
        .total_cmp(&a.total_cpu_seconds())
        .then_with(|| b.memory_usage_bytes.cmp(&a.memory_usage_bytes))
        .then_with(|| a.key.pid.cmp(&b.key.pid))
}

fn process_filter_allows(
    command: &ProcessCommand,
    include: Option<&CompiledFilter>,
    exclude: Option<&CompiledFilter>,
) -> bool {
    let matches = |filter: &CompiledFilter| {
        filter.matches(&command.command) || filter.matches(&command.executable_name)
    };
    include.is_none_or(matches) && !exclude.is_some_and(matches)
}

fn process_cpu_utilization(
    previous_cpu_seconds: f64,
    current_cpu_seconds: f64,
    previous_unix_nano: u64,
    now_unix_nano: u64,
    process_cpu_count: f64,
) -> Option<f64> {
    let cpu_delta = counter_delta(previous_cpu_seconds, current_cpu_seconds)?;
    let elapsed = now_unix_nano.saturating_sub(previous_unix_nano) as f64 / NANOS_PER_SEC as f64;
    (elapsed > 0.0).then_some(cpu_delta / elapsed / process_cpu_count)
}

#[cfg(test)]
mod collector_tests;
#[cfg(all(test, feature = "transform"))]
mod parity_tests;
#[cfg(test)]
mod tests;
