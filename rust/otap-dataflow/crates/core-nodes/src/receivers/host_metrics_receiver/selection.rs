// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Exact metric selection for the host metrics receiver.
//!
//! Every metric the receiver can emit is listed in [`CATALOG`]. The effective
//! selection starts from the metrics the existing family and option flags
//! already emit, then applies `metrics.enable`, `metrics.disable` and
//! `metrics.exclusive`. With no `metrics` configuration the effective
//! selection equals the existing default output.

use super::config::{Config, ProcessMode};
use super::semconv::metric;
use serde::{Deserialize, Serialize};

/// Exact metric selection.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsSelectionConfig {
    /// Metric names to emit in addition to the defaults. Enabling a metric
    /// also enables the family that produces it.
    pub enable: Vec<String>,
    /// Metric names to suppress.
    pub disable: Vec<String>,
    /// Emit only the metrics listed in `enable`; every other metric is off.
    pub exclusive: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MetricFamily {
    Cpu,
    Memory,
    Paging,
    System,
    Disk,
    Filesystem,
    Network,
    Processes,
    Process,
    Load,
}

/// Every metric the receiver can emit, with the family that collects it.
const CATALOG: &[(&str, MetricFamily)] = &[
    (metric::CPU_TIME, MetricFamily::Cpu),
    (metric::CPU_UTILIZATION, MetricFamily::Cpu),
    (metric::CPU_FREQUENCY, MetricFamily::Cpu),
    (metric::CPU_LOGICAL_COUNT, MetricFamily::Cpu),
    (metric::CPU_PHYSICAL_COUNT, MetricFamily::Cpu),
    (metric::CPU_LOAD_AVERAGE_1M, MetricFamily::Load),
    (metric::CPU_LOAD_AVERAGE_5M, MetricFamily::Load),
    (metric::CPU_LOAD_AVERAGE_15M, MetricFamily::Load),
    (metric::MEMORY_USAGE, MetricFamily::Memory),
    (metric::MEMORY_UTILIZATION, MetricFamily::Memory),
    (metric::MEMORY_LIMIT, MetricFamily::Memory),
    (metric::MEMORY_LINUX_AVAILABLE, MetricFamily::Memory),
    (metric::MEMORY_LINUX_DIRTY, MetricFamily::Memory),
    (metric::MEMORY_LINUX_SHARED, MetricFamily::Memory),
    (metric::MEMORY_LINUX_SLAB_USAGE, MetricFamily::Memory),
    (metric::MEMORY_PAGE_SIZE, MetricFamily::Memory),
    (metric::MEMORY_LINUX_HUGEPAGES_LIMIT, MetricFamily::Memory),
    (
        metric::MEMORY_LINUX_HUGEPAGES_PAGE_SIZE,
        MetricFamily::Memory,
    ),
    (
        metric::MEMORY_LINUX_HUGEPAGES_RESERVED,
        MetricFamily::Memory,
    ),
    (metric::MEMORY_LINUX_HUGEPAGES_SURPLUS, MetricFamily::Memory),
    (metric::MEMORY_LINUX_HUGEPAGES_USAGE, MetricFamily::Memory),
    (
        metric::MEMORY_LINUX_HUGEPAGES_UTILIZATION,
        MetricFamily::Memory,
    ),
    (metric::PAGING_FAULTS, MetricFamily::Paging),
    (metric::PAGING_OPERATIONS, MetricFamily::Paging),
    (metric::PAGING_USAGE, MetricFamily::Paging),
    (metric::PAGING_UTILIZATION, MetricFamily::Paging),
    (metric::UPTIME, MetricFamily::System),
    (metric::DISK_IO, MetricFamily::Disk),
    (metric::DISK_IO_TIME, MetricFamily::Disk),
    (metric::DISK_LIMIT, MetricFamily::Disk),
    (metric::DISK_MERGED, MetricFamily::Disk),
    (metric::DISK_OPERATION_TIME, MetricFamily::Disk),
    (metric::DISK_OPERATIONS, MetricFamily::Disk),
    (metric::DISK_PENDING_OPERATIONS, MetricFamily::Disk),
    (metric::DISK_WEIGHTED_IO_TIME, MetricFamily::Disk),
    (metric::FILESYSTEM_INODES_USAGE, MetricFamily::Filesystem),
    (metric::FILESYSTEM_LIMIT, MetricFamily::Filesystem),
    (metric::FILESYSTEM_USAGE, MetricFamily::Filesystem),
    (metric::FILESYSTEM_UTILIZATION, MetricFamily::Filesystem),
    (metric::NETWORK_CONNECTION_COUNT, MetricFamily::Network),
    (metric::NETWORK_CONNTRACK_COUNT, MetricFamily::Network),
    (metric::NETWORK_CONNTRACK_MAX, MetricFamily::Network),
    (metric::NETWORK_ERRORS, MetricFamily::Network),
    (metric::NETWORK_IO, MetricFamily::Network),
    (metric::NETWORK_PACKET_COUNT, MetricFamily::Network),
    (metric::NETWORK_PACKET_DROPPED, MetricFamily::Network),
    (metric::PROCESS_COUNT, MetricFamily::Processes),
    (metric::PROCESS_CREATED, MetricFamily::Processes),
    (metric::PROCESS_CONTEXT_SWITCHES, MetricFamily::Process),
    (metric::PROCESS_CPU_TIME, MetricFamily::Process),
    (metric::PROCESS_CPU_UTILIZATION, MetricFamily::Process),
    (metric::PROCESS_DISK_IO, MetricFamily::Process),
    (metric::PROCESS_DISK_OPERATIONS, MetricFamily::Process),
    (metric::PROCESS_MEMORY_USAGE, MetricFamily::Process),
    (metric::PROCESS_MEMORY_UTILIZATION, MetricFamily::Process),
    (metric::PROCESS_MEMORY_VIRTUAL, MetricFamily::Process),
    (metric::PROCESS_OPEN_FILE_DESCRIPTORS, MetricFamily::Process),
    (metric::PROCESS_PAGING_FAULTS, MetricFamily::Process),
    (metric::PROCESS_SIGNALS_PENDING, MetricFamily::Process),
    (metric::PROCESS_THREADS, MetricFamily::Process),
    (metric::PROCESS_UPTIME, MetricFamily::Process),
];

/// Set of selected metrics, indexed by position in [`CATALOG`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct MetricSet(u128);

const _: () = assert!(CATALOG.len() <= 128, "MetricSet is a 128-bit mask");

impl MetricSet {
    fn index(name: &str) -> Option<usize> {
        CATALOG.iter().position(|(candidate, _)| *candidate == name)
    }

    fn insert(&mut self, name: &str) {
        if let Some(index) = Self::index(name) {
            self.0 |= 1 << index;
        }
    }

    fn remove(&mut self, name: &str) {
        if let Some(index) = Self::index(name) {
            self.0 &= !(1 << index);
        }
    }

    /// Returns true when the metric is selected. Names outside the catalog
    /// are never filtered.
    pub(crate) fn contains(self, name: &str) -> bool {
        Self::index(name).is_none_or(|index| self.0 & (1 << index) != 0)
    }

    pub(super) fn has_family(self, family: MetricFamily) -> bool {
        CATALOG
            .iter()
            .enumerate()
            .any(|(index, (_, candidate))| *candidate == family && self.0 & (1 << index) != 0)
    }

    pub(super) fn is_empty(self) -> bool {
        self.0 == 0
    }
}

fn invalid(error: String) -> otel_arrow_dfe_config::error::Error {
    otel_arrow_dfe_config::error::Error::InvalidUserConfig { error }
}

/// Metrics emitted today for the configured families and option flags.
fn default_set(config: &Config) -> MetricSet {
    let families = &config.families;
    let mut set = MetricSet::default();
    let mut add = |names: &[&str]| {
        for name in names {
            set.insert(name);
        }
    };
    if families.cpu.enabled {
        add(&[
            metric::CPU_TIME,
            metric::CPU_FREQUENCY,
            metric::CPU_LOGICAL_COUNT,
            metric::CPU_PHYSICAL_COUNT,
        ]);
        if families.cpu.utilization {
            add(&[metric::CPU_UTILIZATION]);
        }
    }
    if families.memory.enabled {
        add(&[
            metric::MEMORY_USAGE,
            metric::MEMORY_UTILIZATION,
            metric::MEMORY_LINUX_AVAILABLE,
            metric::MEMORY_LINUX_SLAB_USAGE,
        ]);
        if families.memory.limit {
            add(&[metric::MEMORY_LIMIT]);
        }
        if families.memory.shared {
            add(&[metric::MEMORY_LINUX_SHARED]);
        }
        if families.memory.hugepages {
            add(&[
                metric::MEMORY_LINUX_HUGEPAGES_LIMIT,
                metric::MEMORY_LINUX_HUGEPAGES_PAGE_SIZE,
                metric::MEMORY_LINUX_HUGEPAGES_RESERVED,
                metric::MEMORY_LINUX_HUGEPAGES_SURPLUS,
                metric::MEMORY_LINUX_HUGEPAGES_USAGE,
                metric::MEMORY_LINUX_HUGEPAGES_UTILIZATION,
            ]);
        }
    }
    if families.paging.enabled {
        add(&[
            metric::PAGING_FAULTS,
            metric::PAGING_OPERATIONS,
            metric::PAGING_USAGE,
            metric::PAGING_UTILIZATION,
        ]);
    }
    if families.system.enabled {
        add(&[metric::UPTIME]);
    }
    if families.disk.enabled {
        add(&[
            metric::DISK_IO,
            metric::DISK_IO_TIME,
            metric::DISK_MERGED,
            metric::DISK_OPERATION_TIME,
            metric::DISK_OPERATIONS,
        ]);
        if families.disk.limit {
            add(&[metric::DISK_LIMIT]);
        }
    }
    if families.filesystem.enabled {
        add(&[metric::FILESYSTEM_USAGE, metric::FILESYSTEM_UTILIZATION]);
        if families.filesystem.limit {
            add(&[metric::FILESYSTEM_LIMIT]);
        }
    }
    if families.network.enabled {
        add(&[
            metric::NETWORK_ERRORS,
            metric::NETWORK_IO,
            metric::NETWORK_PACKET_COUNT,
            metric::NETWORK_PACKET_DROPPED,
        ]);
        if families.network.include_connection_count {
            add(&[metric::NETWORK_CONNECTION_COUNT]);
        }
    }
    if families.processes.enabled {
        add(&[metric::PROCESS_COUNT, metric::PROCESS_CREATED]);
        if families.processes.mode != ProcessMode::Summary {
            let process = &families.processes.process.metrics;
            for (enabled, name) in [
                (process.cpu_time, metric::PROCESS_CPU_TIME),
                (process.cpu_utilization, metric::PROCESS_CPU_UTILIZATION),
                (process.memory_usage, metric::PROCESS_MEMORY_USAGE),
                (process.memory_virtual, metric::PROCESS_MEMORY_VIRTUAL),
                (process.disk_io, metric::PROCESS_DISK_IO),
                (process.threads, metric::PROCESS_THREADS),
                (process.uptime, metric::PROCESS_UPTIME),
            ] {
                if enabled {
                    add(&[name]);
                }
            }
        }
    }
    if families.load.enabled {
        add(&[
            metric::CPU_LOAD_AVERAGE_1M,
            metric::CPU_LOAD_AVERAGE_5M,
            metric::CPU_LOAD_AVERAGE_15M,
        ]);
    }
    set
}

fn parse_names(
    key: &str,
    names: &[String],
) -> Result<Vec<&'static str>, otel_arrow_dfe_config::error::Error> {
    names
        .iter()
        .map(|name| {
            CATALOG
                .iter()
                .find(|(candidate, _)| *candidate == name.as_str())
                .map(|(candidate, _)| *candidate)
                .ok_or_else(|| {
                    invalid(format!(
                        "metrics.{key} contains unknown metric '{name}'; use the metric names emitted by the receiver"
                    ))
                })
        })
        .collect()
}

/// Resolves the effective metric selection for a configuration.
pub(crate) fn resolve(config: &Config) -> Result<MetricSet, otel_arrow_dfe_config::error::Error> {
    let selection = &config.metrics;
    let enable = parse_names("enable", &selection.enable)?;
    let disable = parse_names("disable", &selection.disable)?;
    if let Some(name) = enable.iter().find(|name| disable.contains(name)) {
        return Err(invalid(format!(
            "metric '{name}' is listed in both metrics.enable and metrics.disable"
        )));
    }

    let mut set = if selection.exclusive {
        if enable.is_empty() {
            return Err(invalid(
                "metrics.exclusive requires at least one metric in metrics.enable".to_owned(),
            ));
        }
        if !disable.is_empty() {
            return Err(invalid(
                "metrics.disable cannot be combined with metrics.exclusive".to_owned(),
            ));
        }
        MetricSet::default()
    } else {
        default_set(config)
    };
    for name in &enable {
        set.insert(name);
    }
    for name in &disable {
        set.remove(name);
    }

    if set.has_family(MetricFamily::Process)
        && config.families.processes.mode == ProcessMode::Summary
        && (selection.exclusive
            || enable.iter().any(|name| {
                CATALOG.iter().any(|(candidate, family)| {
                    candidate == name && *family == MetricFamily::Process
                })
            }))
    {
        return Err(invalid(
            "per-process metrics require processes.mode to be summary_and_per_process or summary_and_per_process_resource"
                .to_owned(),
        ));
    }
    if set.is_empty() {
        return Err(invalid(
            "the metric selection enables no metrics".to_owned(),
        ));
    }
    if config.families.processes.mode != ProcessMode::SummaryAndPerProcessResource
        && let Some(name) = RESOURCE_MODE_PROCESS_METRICS
            .iter()
            .find(|name| set.contains(name))
    {
        return Err(invalid(format!(
            "metric '{name}' requires processes.mode=summary_and_per_process_resource"
        )));
    }
    Ok(set)
}

/// Per-process metrics that are collected only in the Collector-style
/// per-process mode.
const RESOURCE_MODE_PROCESS_METRICS: [&str; 6] = [
    metric::PROCESS_CONTEXT_SWITCHES,
    metric::PROCESS_DISK_OPERATIONS,
    metric::PROCESS_MEMORY_UTILIZATION,
    metric::PROCESS_OPEN_FILE_DESCRIPTORS,
    metric::PROCESS_PAGING_FAULTS,
    metric::PROCESS_SIGNALS_PENDING,
];

#[cfg(test)]
mod tests {
    use super::*;

    fn config_with(selection: serde_json::Value) -> Config {
        serde_json::from_value(serde_json::json!({ "metrics": selection })).expect("valid config")
    }

    /// Scenario: no `metrics` section is configured.
    /// Guarantees: the effective selection is the existing default output, so
    /// default behavior does not change.
    #[test]
    fn default_selection_matches_existing_defaults() {
        let set = resolve(&Config::default()).expect("selection");

        assert!(set.contains(metric::CPU_TIME));
        assert!(set.contains(metric::MEMORY_LINUX_SLAB_USAGE));
        assert!(set.contains(metric::PROCESS_COUNT));
        assert!(!set.contains(metric::CPU_UTILIZATION));
        assert!(!set.contains(metric::CPU_LOAD_AVERAGE_1M));
        assert!(!set.contains(metric::DISK_PENDING_OPERATIONS));
        assert!(!set.contains(metric::PROCESS_CPU_TIME));
    }

    /// Scenario: `metrics.exclusive` lists a single metric.
    /// Guarantees: only that metric is selected and every default family
    /// that does not produce it is off.
    #[test]
    fn exclusive_selection_emits_only_the_listed_metrics() {
        let set = resolve(&config_with(serde_json::json!({
            "exclusive": true,
            "enable": ["system.disk.pending_operations"]
        })))
        .expect("selection");

        assert!(set.contains(metric::DISK_PENDING_OPERATIONS));
        assert!(!set.contains(metric::DISK_IO));
        assert!(!set.has_family(MetricFamily::Cpu));
        assert!(set.has_family(MetricFamily::Disk));
    }

    /// Scenario: a default-on metric is disabled and an opt-in metric enabled.
    /// Guarantees: the disabled metric disappears while the rest of its family
    /// stays on, and the enabled opt-in metric is added.
    #[test]
    fn enable_and_disable_adjust_the_default_selection() {
        let set = resolve(&config_with(serde_json::json!({
            "enable": ["system.cpu.utilization"],
            "disable": ["system.process.created"]
        })))
        .expect("selection");

        assert!(set.contains(metric::CPU_UTILIZATION));
        assert!(set.contains(metric::PROCESS_COUNT));
        assert!(!set.contains(metric::PROCESS_CREATED));
    }

    /// Scenario: invalid `metrics` sections.
    /// Guarantees: unknown names, conflicting lists, an empty exclusive list,
    /// a selection that enables nothing and per-process metrics without a
    /// per-process mode are rejected with a config error.
    #[test]
    fn invalid_selections_are_rejected() {
        for selection in [
            serde_json::json!({ "enable": ["system.nope"] }),
            serde_json::json!({ "enable": ["system.cpu.time"], "disable": ["system.cpu.time"] }),
            serde_json::json!({ "exclusive": true }),
            serde_json::json!({ "exclusive": true, "enable": ["system.cpu.time"], "disable": ["system.uptime"] }),
            serde_json::json!({ "enable": ["process.cpu.time"] }),
            serde_json::json!({ "exclusive": true, "enable": ["process.cpu.time"] }),
        ] {
            assert!(
                matches!(
                    resolve(&config_with(selection.clone())),
                    Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
                ),
                "expected rejection for {selection}"
            );
        }
    }

    /// Scenario: the catalog is scanned for duplicate names.
    /// Guarantees: every metric name appears once, so index lookups are
    /// unambiguous.
    #[test]
    fn catalog_names_are_unique() {
        let mut names: Vec<_> = CATALOG.iter().map(|(name, _)| *name).collect();
        names.sort_unstable();
        let total = names.len();
        names.dedup();
        assert_eq!(names.len(), total);
    }
}
