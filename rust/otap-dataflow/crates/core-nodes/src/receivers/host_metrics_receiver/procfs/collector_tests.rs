// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Fixture tests for exact metric selection and the Collector-compatible
//! options. Every test reads a fake procfs root through the real source and
//! projection code.

use super::*;
use crate::receivers::host_metrics_receiver::Config;
use crate::receivers::host_metrics_receiver::config::RuntimeConfig;
use crate::receivers::host_metrics_receiver::semconv::attr;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue, any_value};
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
    AggregationTemporality, Metric, MetricsData, ResourceMetrics, metric as otlp_metric,
    number_data_point,
};
use otel_arrow_dfe_pdata::testing::round_trip::decode_metrics;
use std::collections::BTreeMap;

const STAT: &str = "cpu  1000 100 300 5000 50 20 10 5 40 4
cpu0 500 50 150 2500 25 10 5 2 20 2
cpu1 500 50 150 2500 25 10 5 3 20 2
ctxt 1
btime 1700000000
processes 500
procs_running 3
procs_blocked 1
";
const CPUINFO: &str = "processor\t: 0\nphysical id\t: 0\ncore id\t: 0\ncpu MHz\t\t: 2400.000\n\nprocessor\t: 1\nphysical id\t: 0\ncore id\t: 1\ncpu MHz\t\t: 2400.000\n";
const MEMINFO: &str = "MemTotal: 1000 kB
MemFree: 100 kB
MemAvailable: 400 kB
Buffers: 50 kB
Cached: 200 kB
Shmem: 10 kB
SReclaimable: 30 kB
SUnreclaim: 20 kB
Dirty: 7 kB
";
const DISKSTATS: &str = "   8       0 sda 100 5 2000 300 200 6 4000 400 3 500 600\n";
const NETDEV: &str = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
  eth0: 1000 10 1 2 0 0 0 0 2000 20 3 4 0 0 0 0
";
const TCP_HEADER: &str = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
const MOUNTINFO: &str = "25 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw,errors=remount-ro
30 25 7:0 / /snap/core/1 ro,nodev,relatime shared:2 - squashfs /dev/loop0 ro
31 25 0:25 / /dev/shm rw,nosuid,nodev shared:3 - tmpfs tmpfs rw
32 25 8:1 /var/lib/bind /mnt/bind rw,relatime shared:4 - ext4 /dev/sda1 rw,errors=remount-ro
33 25 8:16 / /data rw,relatime shared:5 - xfs /dev/mapper/vg-data rw
";
const FILESYSTEMS: &str = "nodev\tsysfs\nnodev\ttmpfs\n\text4\n\txfs\n\tsquashfs\n";
const PASSWD: &str = "root:x:0:0:root:/root:/bin/bash\nsvc:x:1000:1000::/home/svc:/bin/sh\n";

fn tcp_row(slot: u32, local: &str, remote: &str, state: &str, inode: u32) -> String {
    format!(
        "   {slot}: {local} {remote} {state} 00000000:00000000 00:00000000 00000000     0        0 {inode} 1 0000000000000000 100 0 0 10 0\n"
    )
}

pub(super) struct Fixture {
    root: tempfile::TempDir,
}

impl Fixture {
    /// Writes the host-wide files every test shares.
    pub(super) fn new() -> Self {
        let fixture = Self {
            root: tempfile::tempdir().expect("tempdir"),
        };
        fixture.write("proc/stat", STAT);
        fixture.write("proc/cpuinfo", CPUINFO);
        fixture.write("proc/meminfo", MEMINFO);
        fixture.write("proc/uptime", "100.5 200.0\n");
        fixture.write(
            "proc/vmstat",
            "pgfault 1000\npgmajfault 10\npgpgin 5\npgpgout 6\npswpin 1\npswpout 2\n",
        );
        fixture.write(
            "proc/swaps",
            "Filename Type Size Used Priority\n/dev/sda2 partition 1000 100 -2\n",
        );
        fixture.write("proc/diskstats", DISKSTATS);
        fixture.write("proc/1/net/dev", NETDEV);
        fixture.write("proc/1/mountinfo", MOUNTINFO);
        fixture.write("proc/filesystems", FILESYSTEMS);
        fixture.write("etc/passwd", PASSWD);
        for dir in ["snap/core/1", "dev/shm", "mnt/bind", "data"] {
            fs::create_dir_all(fixture.path(dir)).expect("mount dir");
        }
        fixture.write("dev/dm-0", "");
        fs::create_dir_all(fixture.path("dev/mapper")).expect("mapper dir");
        std::os::unix::fs::symlink("../dm-0", fixture.path("dev/mapper/vg-data"))
            .expect("mapper link");
        fixture
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.root.path().join(relative)
    }

    pub(super) fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        fs::write(path, content).expect("fixture file");
    }

    pub(super) fn add_tcp(&self, tcp: &str, tcp6: Option<&str>) {
        self.write("proc/1/net/tcp", &format!("{TCP_HEADER}{tcp}"));
        if let Some(tcp6) = tcp6 {
            self.write("proc/1/net/tcp6", &format!("{TCP_HEADER}{tcp6}"));
        }
    }

    /// Adds `/proc/<pid>` with the files the process readers use.
    pub(super) fn add_process(
        &self,
        pid: u32,
        comm: &str,
        state: char,
        threads: u32,
        cmdline: &str,
    ) {
        let dir = format!("proc/{pid}");
        self.write(
            &format!("{dir}/stat"),
            &format!(
                "{pid} ({comm}) {state} 1 0 0 0 0 0 7 0 2 0 150 25 0 0 0 0 {threads} 0 900 8192 3{} 11 0 0\n",
                " 0".repeat(17)
            ),
        );
        self.write(&format!("{dir}/cmdline"), cmdline);
        self.write(
            &format!("{dir}/status"),
            &format!(
                "Name:\t{comm}\nUid:\t1000\t1000\t1000\t1000\nShdPnd:\t0000000000000200\nvoluntary_ctxt_switches:\t5\nnonvoluntary_ctxt_switches:\t1\n"
            ),
        );
        self.write(
            &format!("{dir}/io"),
            "rchar: 1000\nwchar: 2000\nsyscr: 10\nsyscw: 20\nread_bytes: 300\nwrite_bytes: 400\n",
        );
        self.write(
            &format!("{dir}/cgroup"),
            "0::/system.slice/worker.service\n",
        );
        for fd in 0..4 {
            self.write(&format!("{dir}/fd/{fd}"), "");
        }
        for tid in 0..threads {
            self.write(
                &format!("{dir}/task/{}/status", pid + tid),
                &format!(
                    "voluntary_ctxt_switches:\t{}\nnonvoluntary_ctxt_switches:\t{}\n",
                    5 + 2 * tid,
                    1 + 2 * tid
                ),
            );
        }
    }
}

fn procfs_config(runtime: &RuntimeConfig) -> ProcfsConfig {
    let families = &runtime.families;
    ProcfsConfig {
        cpu: families.cpu.enabled,
        memory: families.memory.enabled,
        paging: families.paging.enabled,
        system: families.system.enabled,
        disk: families.disk.enabled,
        filesystem: families.filesystem.enabled,
        network: families.network.enabled,
        processes: families.processes.enabled,
        load: families.load.enabled,
        per_processes: families.processes.per_process,
        cpu_utilization: runtime.cpu_utilization,
        memory_limit: runtime.memory_limit,
        memory_shared: runtime.memory_shared,
        memory_hugepages: runtime.memory_hugepages,
        disk_limit: families.disk.limit,
        filesystem_include_virtual: families.filesystem.include_virtual_filesystems,
        filesystem_include_remote: families.filesystem.include_remote_filesystems,
        filesystem_limit: families.filesystem.limit,
        filesystem_include_devices: families.filesystem.include_devices.clone(),
        filesystem_exclude_devices: families.filesystem.exclude_devices.clone(),
        filesystem_include_fs_types: families.filesystem.include_fs_types.clone(),
        filesystem_exclude_fs_types: families.filesystem.exclude_fs_types.clone(),
        filesystem_include_mount_points: families.filesystem.include_mount_points.clone(),
        filesystem_exclude_mount_points: families.filesystem.exclude_mount_points.clone(),
        disk_include: families.disk.include.clone(),
        disk_exclude: families.disk.exclude.clone(),
        network_include: families.network.include.clone(),
        network_exclude: families.network.exclude.clone(),
        process_include: families.processes.include.clone(),
        process_exclude: families.processes.exclude.clone(),
        process_max_processes: families.processes.max_processes,
        process_labels: families.processes.labels,
        process_metrics: families.processes.metrics,
        validation: runtime.validation,
    }
}

pub(super) struct Harness {
    source: ProcfsSource,
    due: ProcfsFamilies,
}

impl Harness {
    pub(super) fn new(fixture: &Fixture, settings: serde_json::Value) -> Self {
        let mut settings = settings;
        settings["host_view"] = serde_json::json!({
            "root_path": fixture.root.path(),
            "validation": "none"
        });
        let config: Config = serde_json::from_value(settings).expect("config");
        let runtime = RuntimeConfig::try_from(config).expect("runtime config");
        let families = &runtime.families;
        let due = ProcfsFamilies {
            cpu: families.cpu.enabled,
            memory: families.memory.enabled,
            paging: families.paging.enabled,
            system: families.system.enabled,
            disk: families.disk.enabled,
            filesystem: families.filesystem.enabled,
            network: families.network.enabled,
            processes: families.processes.enabled,
            load: families.load.enabled,
            per_processes: families.processes.per_process,
        };
        let source = ProcfsSource::new_with_options(
            Some(&runtime.root_path),
            procfs_config(&runtime),
            runtime.procfs_options(),
        )
        .expect("source");
        Self { source, due }
    }

    /// Scrapes once and returns the encoded batch, or `None` when the metric
    /// selection leaves nothing to send.
    pub(super) fn scrape_records(
        &mut self,
    ) -> (
        Option<otel_arrow_dfe_pdata::otap::OtapArrowRecords>,
        HostScrape,
    ) {
        let mut scrape = self.source.scrape_due_blocking(self.due).expect("scrape");
        let snapshot = std::mem::take(&mut scrape.snapshot);
        let records = snapshot.into_otap_records().expect("encode");
        let records = records
            .get(ArrowPayloadType::UnivariateMetrics)
            .is_some()
            .then_some(records);
        (records, scrape)
    }

    fn scrape(&mut self) -> (MetricsData, HostScrape) {
        let (records, scrape) = self.scrape_records();
        let data = records.map_or_else(MetricsData::default, decode_metrics);
        (data, scrape)
    }
}

pub(super) type Attrs = BTreeMap<String, String>;

pub(super) struct Point {
    pub(super) attrs: Attrs,
    pub(super) value: f64,
    pub(super) is_int: bool,
    pub(super) start: u64,
}

fn text(value: Option<&AnyValue>) -> String {
    match value.and_then(|value| value.value.as_ref()) {
        Some(any_value::Value::StringValue(text)) => text.clone(),
        Some(any_value::Value::IntValue(number)) => number.to_string(),
        other => panic!("unexpected attribute value {other:?}"),
    }
}

pub(super) fn attrs(attributes: &[KeyValue]) -> Attrs {
    attributes
        .iter()
        .map(|kv| (kv.key.clone(), text(kv.value.as_ref())))
        .collect()
}

pub(super) fn points(metric: &Metric) -> Vec<Point> {
    let points = match metric.data.as_ref().expect("metric data") {
        otlp_metric::Data::Sum(sum) => sum.data_points.clone(),
        otlp_metric::Data::Gauge(gauge) => gauge.data_points.clone(),
        _ => panic!("unexpected metric kind"),
    };
    points
        .iter()
        .map(|point| {
            let (value, is_int) = match point.value.as_ref().expect("value") {
                number_data_point::Value::AsInt(value) => (*value as f64, true),
                number_data_point::Value::AsDouble(value) => (*value, false),
            };
            Point {
                attrs: attrs(&point.attributes),
                value,
                is_int,
                start: point.start_time_unix_nano,
            }
        })
        .collect()
}

pub(super) fn resource_attrs(resource: &ResourceMetrics) -> Attrs {
    attrs(&resource.resource.as_ref().expect("resource").attributes)
}

pub(super) fn metrics_of(resource: &ResourceMetrics) -> Vec<&Metric> {
    resource
        .scope_metrics
        .iter()
        .flat_map(|scope| scope.metrics.iter())
        .collect()
}

fn metric_in<'a>(resource: &'a ResourceMetrics, name: &str) -> Option<&'a Metric> {
    metrics_of(resource)
        .into_iter()
        .find(|metric| metric.name == name)
}

fn host_resource(data: &MetricsData) -> &ResourceMetrics {
    data.resource_metrics
        .iter()
        .find(|resource| !resource_attrs(resource).contains_key(attr::PROCESS_PID))
        .expect("host resource")
}

fn host_points(data: &MetricsData, name: &str) -> Vec<Point> {
    points(metric_in(host_resource(data), name).unwrap_or_else(|| panic!("missing {name}")))
}

fn by_attr(points: &[Point], key: &str) -> BTreeMap<String, f64> {
    points
        .iter()
        .map(|point| (point.attrs[key].clone(), point.value))
        .collect()
}

fn host_metric_names(data: &MetricsData) -> Vec<String> {
    let mut names: Vec<String> = metrics_of(host_resource(data))
        .iter()
        .map(|metric| metric.name.clone())
        .collect();
    names.sort();
    names
}

fn approx(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// Scenario: per-CPU collection with the Collector CPU states is enabled and
/// `/proc/stat` has two logical CPUs.
/// Guarantees: only per-CPU series are emitted, each CPU carries the eight
/// Collector states, `user` keeps guest time, `interrupt` excludes softirq,
/// and there is no host aggregate series.
#[test]
fn per_cpu_collector_states_emit_the_full_state_set_for_every_cpu() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "cpu": { "per_cpu": true, "collector_compat": true } },
            "metrics": { "exclusive": true, "enable": ["system.cpu.time"] }
        }),
    );

    let (data, _) = harness.scrape();
    let series = host_points(&data, metric::CPU_TIME);

    assert_eq!(series.len(), 16);
    assert!(
        series
            .iter()
            .all(|point| point.attrs.contains_key(attr::CPU_LOGICAL_NUMBER))
    );
    let cpu0_points: Vec<_> = series
        .iter()
        .filter(|point| point.attrs[attr::CPU_LOGICAL_NUMBER] == "0")
        .collect();
    let modes: BTreeMap<_, _> = cpu0_points
        .iter()
        .map(|point| (point.attrs[attr::CPU_MODE].clone(), point.value))
        .collect();
    assert_eq!(modes.len(), 8);
    let tck = clock_ticks_per_second();
    approx(modes["user"], 500.0 / tck);
    approx(modes["nice"], 50.0 / tck);
    approx(modes["interrupt"], 10.0 / tck);
    approx(modes["softirq"], 5.0 / tck);
    approx(modes["iowait"], 25.0 / tck);
    approx(modes["steal"], 2.0 / tck);
    assert!(series.iter().all(|point| !point.is_int));
}

/// Scenario: per-CPU utilization is requested and CPU 0 advances between two
/// scrapes while CPU 1 stays idle.
/// Guarantees: utilization is the state delta divided by the total delta of
/// that CPU, a CPU without elapsed time reports nothing, and the first scrape
/// reports no utilization.
#[test]
fn per_cpu_utilization_divides_state_deltas_by_the_cpu_total() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "cpu": { "per_cpu": true, "collector_compat": true, "utilization": true } },
            "metrics": { "exclusive": true, "enable": ["system.cpu.utilization"] }
        }),
    );
    let (first, _) = harness.scrape();
    assert!(first.resource_metrics.is_empty());

    fixture.write(
        "proc/stat",
        &STAT.replace("cpu0 500 50 150 2500", "cpu0 600 50 150 2600"),
    );
    let (second, _) = harness.scrape();
    let series = host_points(&second, metric::CPU_UTILIZATION);

    let cpu0: BTreeMap<String, f64> = series
        .iter()
        .filter(|point| point.attrs[attr::CPU_LOGICAL_NUMBER] == "0")
        .map(|point| (point.attrs[attr::CPU_MODE].clone(), point.value))
        .collect();
    approx(cpu0["user"], 0.5);
    approx(cpu0["idle"], 0.5);
    approx(cpu0["softirq"], 0.0);
    assert!(
        series
            .iter()
            .all(|point| point.attrs[attr::CPU_LOGICAL_NUMBER] == "0")
    );
}

/// Scenario: Collector memory states and the dirty and page size measurements
/// are enabled.
/// Guarantees: usage and utilization gain the slab states, `cached` includes
/// reclaimable slab, `used` is total minus available, and the new gauges have
/// the documented shapes.
#[test]
fn memory_collector_states_add_slab_and_fold_reclaimable_into_cached() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "memory": { "collector_compat": true } },
            "metrics": { "exclusive": true, "enable": [
                "system.memory.usage", "system.memory.utilization",
                "system.linux.memory.dirty", "system.memory.page_size"
            ] }
        }),
    );

    let (data, _) = harness.scrape();
    let usage = by_attr(
        &host_points(&data, metric::MEMORY_USAGE),
        attr::SYSTEM_MEMORY_STATE,
    );
    assert_eq!(usage.len(), 6);
    approx(usage["used"], 600.0 * 1024.0);
    approx(usage["free"], 100.0 * 1024.0);
    approx(usage["cached"], 230.0 * 1024.0);
    approx(usage["buffers"], 50.0 * 1024.0);
    approx(usage["slab_reclaimable"], 30.0 * 1024.0);
    approx(usage["slab_unreclaimable"], 20.0 * 1024.0);
    let utilization = by_attr(
        &host_points(&data, metric::MEMORY_UTILIZATION),
        attr::SYSTEM_MEMORY_STATE,
    );
    approx(utilization["used"], 0.6);
    approx(utilization["cached"], 0.23);

    let dirty = host_points(&data, metric::MEMORY_LINUX_DIRTY);
    assert_eq!(dirty[0].value, 7.0 * 1024.0);
    assert!(dirty[0].is_int);
    let page_size = host_points(&data, metric::MEMORY_PAGE_SIZE);
    assert_eq!(page_size[0].value, page_size_bytes() as f64);
    assert_eq!(page_size[0].start, 0);
    assert_eq!(host_metric_names(&data).len(), 4);
}

/// Scenario: default memory collection with no Collector options.
/// Guarantees: usage keeps the four registered states and `cached` excludes
/// reclaimable slab, so default output does not change.
#[test]
fn default_memory_states_are_unchanged() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(&fixture, serde_json::json!({}));

    let (data, _) = harness.scrape();
    let usage = by_attr(
        &host_points(&data, metric::MEMORY_USAGE),
        attr::SYSTEM_MEMORY_STATE,
    );

    assert_eq!(usage.len(), 4);
    approx(usage["cached"], 200.0 * 1024.0);
    let names = host_metric_names(&data);
    assert!(!names.contains(&metric::MEMORY_LINUX_DIRTY.to_owned()));
    assert!(!names.contains(&metric::MEMORY_PAGE_SIZE.to_owned()));
}

/// Scenario: only the new disk measurements are selected exclusively.
/// Guarantees: pending operations and weighted IO time are the only metrics,
/// with the documented type, unit, device attribute and boot-time start.
#[test]
fn disk_pending_and_weighted_io_time_are_emitted_when_selected() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "metrics": { "exclusive": true, "enable": [
                "system.disk.pending_operations", "system.disk.weighted_io_time"
            ] }
        }),
    );

    let (data, _) = harness.scrape();

    assert_eq!(
        host_metric_names(&data),
        vec![
            metric::DISK_PENDING_OPERATIONS.to_owned(),
            metric::DISK_WEIGHTED_IO_TIME.to_owned()
        ]
    );
    let resource = host_resource(&data);
    let pending = metric_in(resource, metric::DISK_PENDING_OPERATIONS).expect("pending");
    assert_eq!(pending.unit, "{operations}");
    let otlp_metric::Data::Sum(sum) = pending.data.as_ref().expect("data") else {
        panic!("pending operations should be a sum");
    };
    assert!(!sum.is_monotonic);
    assert_eq!(
        sum.aggregation_temporality,
        AggregationTemporality::Cumulative as i32
    );
    let pending = points(pending);
    assert_eq!(pending[0].value, 3.0);
    assert!(pending[0].is_int);
    assert_eq!(pending[0].attrs[attr::SYSTEM_DEVICE], "sda");
    assert_eq!(pending[0].start, 1_700_000_000 * NANOS_PER_SEC);
    let weighted = metric_in(resource, metric::DISK_WEIGHTED_IO_TIME).expect("weighted");
    assert_eq!(weighted.unit, "s");
    let otlp_metric::Data::Sum(sum) = weighted.data.as_ref().expect("data") else {
        panic!("weighted io time should be a sum");
    };
    assert!(sum.is_monotonic);
    let weighted = points(weighted);
    approx(weighted[0].value, 0.6);
    assert!(!weighted[0].is_int);
}

/// Scenario: Collector mount selection and inode usage are enabled for a host
/// with ext4, squashfs, tmpfs, a bind mount and a device-mapper XFS volume.
/// Guarantees: block-device filesystems are kept (including squashfs), tmpfs
/// and the bind mount are dropped, `/dev/mapper` names resolve to the kernel
/// device, read-only mounts report `ro`, utilization has no `state`, and
/// inode usage reports used and free.
#[test]
fn filesystem_collector_compat_selects_block_mounts_and_reports_inodes() {
    let fixture = Fixture::new();
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "filesystem": { "collector_compat": true } },
            "metrics": { "exclusive": true, "enable": [
                "system.filesystem.usage", "system.filesystem.utilization",
                "system.filesystem.inodes.usage"
            ] }
        }),
    );

    let (data, _) = harness.scrape();
    let usage = host_points(&data, metric::FILESYSTEM_USAGE);
    let mounts: BTreeMap<String, (String, String)> = usage
        .iter()
        .map(|point| {
            (
                point.attrs[attr::SYSTEM_FILESYSTEM_MOUNTPOINT].clone(),
                (
                    point.attrs[attr::SYSTEM_DEVICE].clone(),
                    point.attrs[attr::SYSTEM_FILESYSTEM_MODE].clone(),
                ),
            )
        })
        .collect();

    assert_eq!(
        mounts.keys().cloned().collect::<Vec<_>>(),
        vec![
            "/".to_owned(),
            "/data".to_owned(),
            "/snap/core/1".to_owned()
        ]
    );
    assert_eq!(mounts["/"], ("/dev/sda1".to_owned(), "rw".to_owned()));
    assert_eq!(mounts["/data"], ("/dev/dm-0".to_owned(), "rw".to_owned()));
    assert_eq!(
        mounts["/snap/core/1"],
        ("/dev/loop0".to_owned(), "ro".to_owned())
    );
    let utilization = host_points(&data, metric::FILESYSTEM_UTILIZATION);
    assert_eq!(utilization.len(), 3);
    assert!(
        utilization
            .iter()
            .all(|point| !point.attrs.contains_key(attr::SYSTEM_FILESYSTEM_STATE))
    );
    assert!(
        utilization
            .iter()
            .all(|point| (0.0..=1.0).contains(&point.value))
    );
    let inodes = host_points(&data, metric::FILESYSTEM_INODES_USAGE);
    assert_eq!(inodes.len(), 6);
    let states: Vec<_> = inodes
        .iter()
        .map(|point| point.attrs[attr::SYSTEM_FILESYSTEM_STATE].as_str())
        .collect();
    assert!(states.contains(&"used") && states.contains(&"free"));
}

/// Scenario: TCP connection counts and conntrack metrics are selected on a
/// host with duplicate listening rows, IPv4 and IPv6 sockets.
/// Guarantees: every TCP state is reported, duplicates collapse like
/// gopsutil, IPv4 and IPv6 sockets are summed, and conntrack count and max
/// are reported as non-monotonic sums.
#[test]
fn tcp_connection_counts_and_conntrack_use_collector_counting() {
    let fixture = Fixture::new();
    let tcp = [
        tcp_row(0, "0100007F:1F90", "00000000:0000", "0A", 11),
        tcp_row(1, "0100007F:1F90", "00000000:0000", "0A", 12),
        tcp_row(2, "0100007F:0050", "00000000:0000", "0A", 13),
        tcp_row(3, "0A00000A:C350", "0A000001:01BB", "01", 14),
        tcp_row(4, "0A00000A:C351", "0A000001:01BB", "01", 15),
        tcp_row(5, "0A00000A:C352", "0A000001:01BB", "01", 16),
        tcp_row(6, "0A00000A:C353", "0A000001:01BB", "06", 17),
    ]
    .concat();
    let tcp6 = tcp_row(
        0,
        "00000000000000000000000001000000:1F91",
        "00000000000000000000000000000000:0000",
        "01",
        21,
    );
    fixture.add_tcp(&tcp, Some(&tcp6));
    fixture.write("proc/sys/net/netfilter/nf_conntrack_count", "42\n");
    fixture.write("proc/sys/net/netfilter/nf_conntrack_max", "65536\n");
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "metrics": { "exclusive": true, "enable": [
                "system.network.connection.count",
                "system.network.conntrack.count",
                "system.network.conntrack.max"
            ] }
        }),
    );

    let (data, scrape) = harness.scrape();

    let connections = host_points(&data, metric::NETWORK_CONNECTION_COUNT);
    let counts = by_attr(&connections, attr::NETWORK_CONNECTION_STATE);
    assert_eq!(counts.len(), 11);
    assert_eq!(counts["established"], 4.0);
    assert_eq!(counts["listen"], 2.0);
    assert_eq!(counts["time_wait"], 1.0);
    assert_eq!(counts["syn_sent"], 0.0);
    assert!(
        connections
            .iter()
            .all(|point| point.attrs[attr::NETWORK_TRANSPORT] == "tcp" && point.is_int)
    );
    assert_eq!(
        host_points(&data, metric::NETWORK_CONNTRACK_COUNT)[0].value,
        42.0
    );
    assert_eq!(
        host_points(&data, metric::NETWORK_CONNTRACK_MAX)[0].value,
        65536.0
    );
    assert_eq!(scrape.skipped_optional_sources, 0);
}

/// Scenario: conntrack metrics are selected but the conntrack files and the
/// IPv6 TCP table are absent.
/// Guarantees: the scrape still succeeds, the other selected metrics are
/// emitted, the missing optional sources are counted, and no conntrack metric
/// is invented.
#[test]
fn absent_optional_sources_are_skipped_without_failing_the_scrape() {
    let fixture = Fixture::new();
    fixture.add_tcp(
        &tcp_row(0, "0100007F:1F90", "00000000:0000", "0A", 11),
        None,
    );
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "metrics": { "exclusive": true, "enable": [
                "system.uptime",
                "system.network.connection.count",
                "system.network.conntrack.count"
            ] }
        }),
    );

    let (data, scrape) = harness.scrape();

    let names = host_metric_names(&data);
    assert!(names.contains(&metric::UPTIME.to_owned()));
    assert!(names.contains(&metric::NETWORK_CONNECTION_COUNT.to_owned()));
    assert!(!names.contains(&metric::NETWORK_CONNTRACK_COUNT.to_owned()));
    assert_eq!(scrape.skipped_optional_sources, 2);
}

/// Scenario: the process status breakdown is enabled and processes are in
/// running, sleeping, blocked, zombie, idle, stopped and dead states.
/// Guarantees: `running` and `blocked` come from `/proc/stat`, the other
/// statuses come from each process state, statuses without processes are
/// omitted, and unmapped states count as `unknown`.
#[test]
fn process_status_breakdown_counts_every_status() {
    let fixture = Fixture::new();
    for (pid, state) in [
        (100, 'R'),
        (101, 'S'),
        (102, 'S'),
        (103, 'D'),
        (104, 'Z'),
        (105, 'I'),
        (106, 'T'),
        (107, 'X'),
    ] {
        fixture.add_process(pid, "proc", state, 1, "proc\0");
    }
    fixture.write("proc/not-a-pid/stat", "ignored");
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "processes": { "status_breakdown": true } },
            "metrics": { "exclusive": true, "enable": ["system.process.count"] }
        }),
    );

    let (data, _) = harness.scrape();
    let states = by_attr(
        &host_points(&data, metric::PROCESS_COUNT),
        attr::PROCESS_STATE,
    );

    assert_eq!(states["running"], 3.0);
    assert_eq!(states["blocked"], 1.0);
    assert_eq!(states["sleeping"], 2.0);
    assert_eq!(states["defunct"], 1.0);
    assert_eq!(states["idle"], 1.0);
    assert_eq!(states["stopped"], 1.0);
    assert_eq!(states["unknown"], 1.0);
    assert!(!states.contains_key("daemon"));
}

/// Scenario: the process list is shorter than the kernel's total process
/// count after the `/proc/stat` overrides.
/// Guarantees: the remainder is reported as `unknown`, replacing any counted
/// unknown value as the Collector does.
#[test]
fn process_status_effective_reports_the_remainder_as_unknown() {
    let mut counts = ProcessStateCounts::default();
    counts.record(b'S');
    counts.record(b'S');
    counts.record(b'X');
    counts.total = 8;

    let reported = counts.effective(1, 0);

    assert_eq!(reported[7], Some(1));
    assert_eq!(reported[0], Some(0));
    assert_eq!(reported[8], Some(2));
    assert_eq!(reported[11], Some(8 - (2 + 1 + 1)));
}

/// Scenario: Collector-style per-process mode with every per-process metric
/// and the cgroup label, over a multi-threaded process, a process with a
/// truncated command name and a kernel-style process with no command line.
/// Guarantees: each process is its own Resource with the Collector identity
/// attributes, data points carry only metric attributes, every series starts
/// at the whole-second create time, and each metric has the Collector value
/// semantics (`wait`, `rchar`/`wchar`, summed thread context switches,
/// signal mask, descriptor count, faults).
#[test]
fn per_process_resource_mode_emits_collector_identity_and_metrics() {
    let fixture = Fixture::new();
    fixture.add_process(200, "worker", 'S', 2, "/usr/bin/worker\0--flag\0v\0");
    std::os::unix::fs::symlink("/usr/bin/worker", fixture.path("proc/200/exe")).expect("exe link");
    fixture.add_process(
        201,
        "abcdefghijklmno",
        'S',
        1,
        "/usr/sbin/abcdefghijklmnopqrs\0",
    );
    fixture.add_process(202, "kthreadd", 'S', 1, "");
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "processes": {
                "mode": "summary_and_per_process_resource",
                "process": { "max_processes": 0, "resource_labels": { "cgroup": true } }
            } },
            "metrics": { "enable": [
                "process.context_switches", "process.disk.operations",
                "process.memory.utilization", "process.unix.file_descriptor.count",
                "process.paging.faults", "process.signals_pending"
            ] }
        }),
    );

    let (data, scrape) = harness.scrape();

    let mut processes: Vec<(Attrs, &ResourceMetrics)> = data
        .resource_metrics
        .iter()
        .map(|resource| (resource_attrs(resource), resource))
        .filter(|(resource_attrs, _)| resource_attrs.contains_key(attr::PROCESS_PID))
        .collect();
    processes.sort_by_key(|(resource_attrs, _)| resource_attrs[attr::PROCESS_PID].clone());
    assert_eq!(processes.len(), 3);

    let (identity, worker) = &processes[0];
    assert_eq!(identity[attr::PROCESS_PID], "200");
    assert_eq!(identity[attr::PROCESS_PARENT_PID], "1");
    assert_eq!(identity[attr::PROCESS_EXECUTABLE_NAME], "worker");
    assert_eq!(identity[attr::PROCESS_EXECUTABLE_PATH], "/usr/bin/worker");
    assert_eq!(identity[attr::PROCESS_COMMAND], "/usr/bin/worker");
    assert_eq!(
        identity[attr::PROCESS_COMMAND_LINE],
        "/usr/bin/worker --flag v"
    );
    assert_eq!(identity[attr::PROCESS_OWNER], "svc");
    assert_eq!(
        identity[attr::PROCESS_LINUX_CGROUP],
        "0::/system.slice/worker.service"
    );

    let start = (1_700_000_000 + 9) * NANOS_PER_SEC;
    let tck = clock_ticks_per_second();
    let metric_points =
        |name: &str| points(metric_in(worker, name).unwrap_or_else(|| panic!("missing {name}")));
    let cpu = by_attr(&metric_points(metric::PROCESS_CPU_TIME), attr::CPU_MODE);
    approx(cpu["user"], 150.0 / tck);
    approx(cpu["system"], 25.0 / tck);
    approx(cpu["wait"], 11.0 / tck);
    assert!(
        metric_points(metric::PROCESS_CPU_TIME)
            .iter()
            .all(|p| p.start == start)
    );
    assert!(metric_in(worker, metric::PROCESS_CPU_UTILIZATION).is_none());
    let io = by_attr(
        &metric_points(metric::PROCESS_DISK_IO),
        attr::DISK_IO_DIRECTION,
    );
    assert_eq!((io["read"], io["write"]), (1000.0, 2000.0));
    let operations = by_attr(
        &metric_points(metric::PROCESS_DISK_OPERATIONS),
        attr::DISK_IO_DIRECTION,
    );
    assert_eq!((operations["read"], operations["write"]), (10.0, 20.0));
    let faults = by_attr(
        &metric_points(metric::PROCESS_PAGING_FAULTS),
        attr::SYSTEM_PAGING_FAULT_TYPE,
    );
    assert_eq!((faults["major"], faults["minor"]), (2.0, 7.0));
    let switches = by_attr(
        &metric_points(metric::PROCESS_CONTEXT_SWITCHES),
        attr::PROCESS_CONTEXT_SWITCH_TYPE,
    );
    assert_eq!(
        (switches["voluntary"], switches["involuntary"]),
        (12.0, 4.0)
    );
    assert_eq!(
        metric_points(metric::PROCESS_OPEN_FILE_DESCRIPTORS)[0].value,
        4.0
    );
    assert_eq!(
        metric_points(metric::PROCESS_SIGNALS_PENDING)[0].value,
        512.0
    );
    assert_eq!(metric_points(metric::PROCESS_THREADS)[0].value, 2.0);
    approx(
        metric_points(metric::PROCESS_MEMORY_UTILIZATION)[0].value,
        3.0 * page_size_bytes() as f64 / (1000.0 * 1024.0),
    );
    assert!(
        metric_points(metric::PROCESS_MEMORY_USAGE)[0]
            .attrs
            .is_empty()
    );
    assert_eq!(metric_points(metric::PROCESS_MEMORY_USAGE)[0].start, start);
    assert!(metric_points(metric::PROCESS_UPTIME)[0].value > 0.0);
    assert_eq!(metric_points(metric::PROCESS_UPTIME)[0].start, 0);

    let (identity, _) = &processes[1];
    assert_eq!(
        identity[attr::PROCESS_EXECUTABLE_NAME],
        "abcdefghijklmnopqrs"
    );
    assert_eq!(identity[attr::PROCESS_EXECUTABLE_PATH], "");
    let (identity, kernel_thread) = &processes[2];
    assert_eq!(identity[attr::PROCESS_COMMAND], "");
    assert_eq!(identity[attr::PROCESS_COMMAND_LINE], "");
    assert_eq!(
        points(metric_in(kernel_thread, metric::PROCESS_CONTEXT_SWITCHES).expect("switches")).len(),
        2
    );
    assert!(scrape.skipped_process_reads >= 2);
}

/// Scenario: a process disappears between the directory listing and the file
/// reads, and a per-process run asks for more processes than the default cap.
/// Guarantees: the process is skipped without failing the scrape, the skip is
/// counted, and with an unlimited cap every readable process is reported.
#[test]
fn vanished_processes_are_skipped_and_counted() {
    let fixture = Fixture::new();
    fixture.add_process(300, "alive", 'S', 1, "alive\0");
    std::os::unix::fs::symlink("/usr/bin/alive", fixture.path("proc/300/exe")).expect("exe link");
    fs::create_dir_all(fixture.path("proc/301")).expect("vanished process");
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "processes": {
                "mode": "summary_and_per_process_resource",
                "process": { "max_processes": 0 }
            } }
        }),
    );

    let (data, scrape) = harness.scrape();

    let process_resources = data
        .resource_metrics
        .iter()
        .filter(|resource| resource_attrs(resource).contains_key(attr::PROCESS_PID))
        .count();
    assert_eq!(process_resources, 1);
    // `proc/1` exists in every fixture without a stat file, so it is skipped too.
    assert_eq!(scrape.skipped_process_reads, 2);
}

/// Scenario: a scrape selects a process metric but none of the legacy
/// data-point labels.
/// Guarantees: in the default data-point mode the legacy output is unchanged
/// and carries process identity on the data points, not on a Resource.
#[test]
fn per_process_datapoint_mode_keeps_identity_on_data_points() {
    let fixture = Fixture::new();
    fixture.add_process(400, "legacy", 'S', 1, "/usr/bin/legacy\0");
    let mut harness = Harness::new(
        &fixture,
        serde_json::json!({
            "families": { "processes": { "mode": "summary_and_per_process" } },
            "metrics": { "exclusive": true, "enable": ["process.memory.usage"] }
        }),
    );

    let (data, _) = harness.scrape();

    assert_eq!(data.resource_metrics.len(), 1);
    let usage = host_points(&data, metric::PROCESS_MEMORY_USAGE);
    assert_eq!(usage[0].attrs[attr::PROCESS_PID], "400");
    assert_eq!(usage[0].attrs[attr::PROCESS_EXECUTABLE_NAME], "legacy");
}

/// Scenario: the Collector executable-name and command-line helpers get
/// truncated, plain and empty inputs.
/// Guarantees: a 15-byte command name is extended from `argv[0]` only when
/// it is a prefix of the base name, and an empty command line yields empty
/// strings.
#[test]
fn collector_process_naming_helpers_follow_gopsutil() {
    assert_eq!(
        collector_process_name("abcdefghijklmno", Some("/usr/bin/abcdefghijklmnopq")),
        "abcdefghijklmnopq"
    );
    assert_eq!(
        collector_process_name("abcdefghijklmno", Some("/usr/bin/other")),
        "abcdefghijklmno"
    );
    assert_eq!(
        collector_process_name("short", Some("/usr/bin/shortcut")),
        "short"
    );
    assert_eq!(collector_command(b""), (String::new(), String::new()));
    assert_eq!(
        collector_command(b"/bin/a\0b c\0\0"),
        ("/bin/a".to_owned(), "/bin/a b c".to_owned())
    );
}
