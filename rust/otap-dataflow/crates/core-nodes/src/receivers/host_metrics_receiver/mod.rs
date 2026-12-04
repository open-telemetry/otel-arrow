// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Host metrics receiver.
//!
//! Most implementation is Linux-only (`#[cfg(target_os = "linux")]`).
//! Structs and filters defined here are dead on other platforms by design.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = HOST_METRICS_RECEIVER_URN,
    target = "otel.receiver.host_metrics",
);

#[cfg(target_os = "linux")]
use async_trait::async_trait;
use linkme::distributed_slice;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_channel::error::SendError;
use otel_arrow_dfe_config::node::NodeUserConfig;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_engine::MessageSourceLocalEffectHandlerExtension;
use otel_arrow_dfe_engine::ReceiverFactory;
use otel_arrow_dfe_engine::config::ReceiverConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_engine::control::NodeControlMsg;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_engine::error::{Error, ReceiverErrorKind, TypedError};
#[cfg(target_os = "linux")]
use otel_arrow_dfe_engine::local::receiver as local;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_otap::metrics::ReceiverPullAttempt;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_otap::pdata::Context;
use otel_arrow_dfe_otap::pdata::OtapPdata;
#[cfg(target_os = "linux")]
use otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot;
#[cfg(target_os = "linux")]
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::pin::Pin;
use std::sync::Arc;
use std::sync::{LazyLock, Mutex};
#[cfg(any(target_os = "linux", test))]
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::time::Instant as StdInstant;
#[cfg(target_os = "linux")]
use tokio::sync::oneshot;
#[cfg(target_os = "linux")]
use tokio::time::{Instant, Timeout, sleep_until, timeout};

mod config;
pub mod metrics;
#[cfg(target_os = "linux")]
mod otap_builder;
#[cfg(target_os = "linux")]
mod procfs;
#[cfg(target_os = "linux")]
mod semconv;

#[cfg(target_os = "linux")]
use procfs::{
    HostScrape, HostSnapshot, ProcfsConfig, ProcfsFamilies, ProcfsScrapeWorker, ReservedScrape,
    StartScrapeError,
};

#[cfg(any(target_os = "linux", test))]
pub(crate) use config::CompiledFilter;
use config::RuntimeConfig;
#[cfg(any(target_os = "linux", test))]
use config::validate_config;
pub use config::{
    Config, CpuFamilyConfig, DeviceFilterConfig, DiskFamilyConfig, FamiliesConfig, FamilyConfig,
    FilesystemFamilyConfig, FilesystemTypeFilterConfig, HostViewConfig, HostViewValidationMode,
    InterfaceFilterConfig, LoadFamilyConfig, MatchType, MemoryFamilyConfig, MountPointFilterConfig,
    NetworkFamilyConfig, PerProcessConfig, ProcessFilterConfig, ProcessLabelsConfig,
    ProcessMetricsConfig, ProcessMode, ProcessesFamilyConfig,
};
#[cfg(target_os = "linux")]
use config::{RuntimeFamily, effective_root_path, normalized_root_path};

/// The URN for the host metrics receiver.
pub const HOST_METRICS_RECEIVER_URN: &str = "urn:otel:receiver:host_metrics";

pub use metrics::HostMetricsReceiverMetrics;

/// Host metrics receiver.
pub struct HostMetricsReceiver {
    config: RuntimeConfig,
    _lease: HostMetricsLease,
    metrics: Option<HostMetricsReceiverMetrics>,
}

#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
/// Declares the host metrics receiver as a local receiver factory.
pub static HOST_METRICS_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: HOST_METRICS_RECEIVER_URN,
    create:
        |pipeline: PipelineContext,
         node: NodeId,
         node_config: Arc<NodeUserConfig>,
         receiver_config: &ReceiverConfig,
         _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
            create_host_metrics_receiver(pipeline, node, node_config, receiver_config)
        },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: validate_host_metrics_config,
};

#[cfg(target_os = "linux")]
fn create_host_metrics_receiver(
    pipeline: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    receiver_config: &ReceiverConfig,
) -> Result<ReceiverWrapper<OtapPdata>, otel_arrow_dfe_config::error::Error> {
    if pipeline.num_cores() > 1 {
        return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: "host-wide collection must run in a one-core source pipeline; use receiver:host_metrics -> exporter:topic and fan out downstream".to_owned(),
        });
    }
    let mut receiver = HostMetricsReceiver::from_config(&node_config.config)?;
    receiver.metrics = Some(HostMetricsReceiverMetrics::register(&pipeline));
    Ok(ReceiverWrapper::local(
        receiver,
        node,
        node_config,
        receiver_config,
    ))
}

#[cfg(not(target_os = "linux"))]
fn create_host_metrics_receiver(
    _pipeline: PipelineContext,
    _node: NodeId,
    _node_config: Arc<NodeUserConfig>,
    _receiver_config: &ReceiverConfig,
) -> Result<ReceiverWrapper<OtapPdata>, otel_arrow_dfe_config::error::Error> {
    Err(unsupported_platform_error())
}

#[cfg(target_os = "linux")]
fn validate_host_metrics_config(config: &Value) -> Result<(), otel_arrow_dfe_config::error::Error> {
    let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
        otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: e.to_string(),
        }
    })?;
    RuntimeConfig::try_from(config).map(|_| ())
}

#[cfg(not(target_os = "linux"))]
fn validate_host_metrics_config(
    _config: &serde_json::Value,
) -> Result<(), otel_arrow_dfe_config::error::Error> {
    Err(unsupported_platform_error())
}

#[cfg(target_os = "linux")]
impl HostMetricsReceiver {
    /// Creates a new host metrics receiver.
    pub fn new(config: Config) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let root_path = normalized_root_path(Some(effective_root_path(&config)?))?;
        let lease = HostMetricsLease::acquire(root_path)?;
        let config = RuntimeConfig::try_from(config)?;
        Ok(Self {
            config,
            _lease: lease,
            metrics: None,
        })
    }

    /// Creates a host metrics receiver from JSON config.
    pub fn from_config(config: &Value) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let config: Config = serde_json::from_value(config.clone()).map_err(|e| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: e.to_string(),
            }
        })?;
        validate_config(&config)?;
        Self::new(config)
    }
}

#[cfg(not(target_os = "linux"))]
fn unsupported_platform_error() -> otel_arrow_dfe_config::error::Error {
    otel_arrow_dfe_config::error::Error::InvalidUserConfig {
        error: "host_metrics receiver is supported only on Linux".to_owned(),
    }
}

#[cfg(target_os = "linux")]
fn duration_nanos(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1e9
}

#[cfg(target_os = "linux")]
fn terminal_state(
    deadline: StdInstant,
    metrics: &mut Option<HostMetricsReceiverMetrics>,
) -> TerminalState {
    if let Some(metrics) = metrics {
        TerminalState::new(deadline, metrics.terminal_snapshots())
    } else {
        TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, [])
    }
}

#[cfg(target_os = "linux")]
fn due_family_count(due: ProcfsFamilies) -> u64 {
    u64::from(due.cpu)
        + u64::from(due.memory)
        + u64::from(due.paging)
        + u64::from(due.system)
        + u64::from(due.disk)
        + u64::from(due.filesystem)
        + u64::from(due.network)
        + u64::from(due.processes)
        + u64::from(due.load)
}

#[cfg(target_os = "linux")]
type PendingScrapeFuture = Pin<Box<Timeout<oneshot::Receiver<std::io::Result<HostScrape>>>>>;

#[cfg(target_os = "linux")]
struct InFlightScrape {
    result: PendingScrapeFuture,
    attempt: Option<ReceiverPullAttempt>,
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScheduledFamilyKind {
    Cpu,
    Memory,
    Paging,
    System,
    Disk,
    Filesystem,
    Network,
    Processes { per_process: bool },
    Load,
}

#[cfg(target_os = "linux")]
struct ScheduledFamily {
    kind: ScheduledFamilyKind,
    interval: Duration,
    next_due: Instant,
}

#[cfg(target_os = "linux")]
struct FamilyScheduler {
    entries: Vec<ScheduledFamily>,
}

#[cfg(target_os = "linux")]
impl FamilyScheduler {
    fn new(config: &RuntimeConfig, now: Instant) -> Self {
        let first_due = now + config.initial_delay;
        let mut entries = Vec::with_capacity(9);
        push_scheduled(
            &mut entries,
            ScheduledFamilyKind::Cpu,
            &config.families.cpu,
            first_due,
        );
        push_scheduled(
            &mut entries,
            ScheduledFamilyKind::Memory,
            &config.families.memory,
            first_due,
        );
        push_scheduled(
            &mut entries,
            ScheduledFamilyKind::Paging,
            &config.families.paging,
            first_due,
        );
        push_scheduled(
            &mut entries,
            ScheduledFamilyKind::System,
            &config.families.system,
            first_due,
        );
        if config.families.disk.enabled {
            entries.push(ScheduledFamily {
                kind: ScheduledFamilyKind::Disk,
                interval: config.families.disk.interval,
                next_due: first_due,
            });
        }
        if config.families.filesystem.enabled {
            entries.push(ScheduledFamily {
                kind: ScheduledFamilyKind::Filesystem,
                interval: config.families.filesystem.interval,
                next_due: first_due,
            });
        }
        if config.families.network.enabled {
            entries.push(ScheduledFamily {
                kind: ScheduledFamilyKind::Network,
                interval: config.families.network.interval,
                next_due: first_due,
            });
        }
        if config.families.processes.enabled {
            entries.push(ScheduledFamily {
                kind: ScheduledFamilyKind::Processes {
                    per_process: config.families.processes.per_process,
                },
                interval: config.families.processes.interval,
                next_due: first_due,
            });
        }
        push_scheduled(
            &mut entries,
            ScheduledFamilyKind::Load,
            &config.families.load,
            first_due,
        );
        Self { entries }
    }

    fn next_due(&self, now: Instant) -> Instant {
        self.entries
            .iter()
            .map(|entry| entry.next_due)
            .min()
            .unwrap_or(now)
    }

    fn due_at(&self, now: Instant) -> ProcfsFamilies {
        let mut due = ProcfsFamilies::default();
        for entry in &self.entries {
            if entry.next_due <= now {
                match entry.kind {
                    ScheduledFamilyKind::Cpu => due.cpu = true,
                    ScheduledFamilyKind::Memory => due.memory = true,
                    ScheduledFamilyKind::Paging => due.paging = true,
                    ScheduledFamilyKind::System => due.system = true,
                    ScheduledFamilyKind::Disk => due.disk = true,
                    ScheduledFamilyKind::Filesystem => due.filesystem = true,
                    ScheduledFamilyKind::Network => due.network = true,
                    ScheduledFamilyKind::Processes { per_process } => {
                        due.processes = true;
                        due.per_processes = per_process;
                    }
                    ScheduledFamilyKind::Load => due.load = true,
                }
            }
        }
        due
    }

    fn timeout_for(&self, due: ProcfsFamilies) -> Duration {
        self.entries
            .iter()
            .filter(|entry| match entry.kind {
                ScheduledFamilyKind::Cpu => due.cpu,
                ScheduledFamilyKind::Memory => due.memory,
                ScheduledFamilyKind::Paging => due.paging,
                ScheduledFamilyKind::System => due.system,
                ScheduledFamilyKind::Disk => due.disk,
                ScheduledFamilyKind::Filesystem => due.filesystem,
                ScheduledFamilyKind::Network => due.network,
                ScheduledFamilyKind::Processes { .. } => due.processes,
                ScheduledFamilyKind::Load => due.load,
            })
            .map(|entry| entry.interval)
            .min()
            .expect("due families should match scheduler entries")
    }

    #[cfg(test)]
    fn mark_due(&mut self, now: Instant) -> ProcfsFamilies {
        let due = self.due_at(now);
        self.advance_due(now);
        due
    }

    fn advance_due(&mut self, now: Instant) {
        for entry in &mut self.entries {
            if entry.next_due <= now {
                let elapsed = now.duration_since(entry.next_due);
                let missed_ticks = elapsed.as_nanos() / entry.interval.as_nanos() + 1;
                let advance = entry
                    .interval
                    .saturating_mul(u32::try_from(missed_ticks).unwrap_or(u32::MAX));
                entry.next_due += advance;
                if entry.next_due <= now {
                    entry.next_due = now + entry.interval;
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn push_scheduled(
    entries: &mut Vec<ScheduledFamily>,
    kind: ScheduledFamilyKind,
    family: &RuntimeFamily,
    first_due: Instant,
) {
    if family.enabled {
        entries.push(ScheduledFamily {
            kind,
            interval: family.interval,
            next_due: first_due,
        });
    }
}

static HOST_METRICS_LEASES: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

struct HostMetricsLease {
    key: PathBuf,
}

impl HostMetricsLease {
    fn acquire(key: PathBuf) -> Result<Self, otel_arrow_dfe_config::error::Error> {
        let mut leases = HOST_METRICS_LEASES.lock().map_err(|_| {
            otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: "host metrics lease registry is unavailable".to_owned(),
            }
        })?;
        if !leases.insert(key.clone()) {
            return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
                error: format!(
                    "another host_metrics receiver already collects host root {}",
                    key.display()
                ),
            });
        }
        Ok(Self { key })
    }
}

impl Drop for HostMetricsLease {
    fn drop(&mut self) {
        if let Ok(mut leases) = HOST_METRICS_LEASES.lock() {
            let _ = leases.remove(&self.key);
        }
    }
}

#[cfg(target_os = "linux")]
const TERMINAL_METRICS_REPORT_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(target_os = "linux")]
trait ScrapeBackend {
    type Slot<'a>
    where
        Self: 'a;

    fn try_reserve_scrape(&self) -> Result<Self::Slot<'_>, StartScrapeError>;

    fn dispatch<'a>(
        &self,
        slot: Self::Slot<'a>,
        due: ProcfsFamilies,
    ) -> Result<oneshot::Receiver<std::io::Result<HostScrape>>, StartScrapeError>
    where
        Self: 'a;
}

#[cfg(target_os = "linux")]
impl ScrapeBackend for ProcfsScrapeWorker {
    type Slot<'a> = ReservedScrape<'a>;

    fn try_reserve_scrape(&self) -> Result<Self::Slot<'_>, StartScrapeError> {
        ProcfsScrapeWorker::try_reserve_scrape(self)
    }

    fn dispatch<'a>(
        &self,
        slot: Self::Slot<'a>,
        due: ProcfsFamilies,
    ) -> Result<oneshot::Receiver<std::io::Result<HostScrape>>, StartScrapeError>
    where
        Self: 'a,
    {
        slot.dispatch(due)
    }
}

#[cfg(target_os = "linux")]
fn try_start_in_flight_scrape<W: ScrapeBackend>(
    scrape_worker: &W,
    due: ProcfsFamilies,
    scrape_timeout: Duration,
    metrics: &mut Option<HostMetricsReceiverMetrics>,
) -> Result<InFlightScrape, StartScrapeError> {
    let slot = scrape_worker.try_reserve_scrape()?;
    // Start pull boundary timing as soon as the worker slot is reserved, before dispatch.
    let attempt = metrics.as_ref().map(|m| m.boundary.processing());
    let scrape = scrape_worker.dispatch(slot, due)?;
    Ok(InFlightScrape {
        result: Box::pin(timeout(scrape_timeout, scrape)),
        attempt,
    })
}

#[cfg(target_os = "linux")]
async fn run_with_backend<W, F>(
    config: &RuntimeConfig,
    metrics: &mut Option<HostMetricsReceiverMetrics>,
    scrape_worker: &W,
    encode: F,
    ctrl_msg_recv: &mut local::ControlChannel<OtapPdata>,
    effect_handler: &local::EffectHandler<OtapPdata>,
) -> Result<TerminalState, Error>
where
    W: ScrapeBackend,
    F: FnMut(HostSnapshot) -> Result<OtapPdata, arrow::error::ArrowError>,
{
    let result = run_scrape_loop(
        config,
        metrics,
        scrape_worker,
        encode,
        ctrl_msg_recv,
        effect_handler,
    )
    .await;
    let completion = match result {
        Ok((deadline, true)) => effect_handler
            .notify_receiver_drained()
            .await
            .map(|()| deadline),
        Ok((deadline, false)) => Ok(deadline),
        Err(err) => Err(err),
    };
    match completion {
        Ok(deadline) => Ok(terminal_state(deadline, metrics)),
        Err(err) => {
            let terminal =
                terminal_state(StdInstant::now() + TERMINAL_METRICS_REPORT_TIMEOUT, metrics);
            if let Err(report_err) = effect_handler.report_terminal_metrics(terminal).await {
                otel_warn!(
                    "host_metrics_receiver.terminal_metrics.fail",
                    error = %report_err
                );
            }
            Err(err)
        }
    }
}

#[cfg(target_os = "linux")]
async fn run_scrape_loop<W, F>(
    config: &RuntimeConfig,
    metrics: &mut Option<HostMetricsReceiverMetrics>,
    scrape_worker: &W,
    mut encode: F,
    ctrl_msg_recv: &mut local::ControlChannel<OtapPdata>,
    effect_handler: &local::EffectHandler<OtapPdata>,
) -> Result<(StdInstant, bool), Error>
where
    W: ScrapeBackend,
    F: FnMut(HostSnapshot) -> Result<OtapPdata, arrow::error::ArrowError>,
{
    let mut scheduler = FamilyScheduler::new(config, Instant::now());
    let mut in_flight: Option<InFlightScrape> = None;

    loop {
        tokio::select! {
            biased;

            msg = ctrl_msg_recv.recv() => {
                match msg {
                    Ok(NodeControlMsg::CollectTelemetry { mut metrics_reporter }) => {
                        if let Some(metrics) = metrics.as_mut() {
                            let _ = metrics.report(&mut metrics_reporter);
                        }
                    }
                    Ok(NodeControlMsg::DrainIngress { deadline, .. }) => {
                        otel_info!("host_metrics_receiver.drain_ingress");
                        drop(in_flight.take());
                        return Ok((deadline, true));
                    }
                    Ok(NodeControlMsg::Shutdown { deadline, .. }) => {
                        otel_info!("host_metrics_receiver.shutdown");
                        drop(in_flight.take());
                        return Ok((deadline, false));
                    }
                    Err(e) => return Err(Error::ChannelRecvError(e)),
                    _ => {}
                }
            }

            _ = sleep_until(scheduler.next_due(Instant::now())), if in_flight.is_none() => {
                let scheduled_due = scheduler.next_due(Instant::now());
                let now = Instant::now();
                let due = scheduler.due_at(now);
                let scrape_timeout = scheduler.timeout_for(due);
                if let Some(metrics) = metrics.as_mut() {
                    metrics
                        .general
                        .scrape_lag_ns
                        .record(duration_nanos(now.saturating_duration_since(scheduled_due)));
                }
                match try_start_in_flight_scrape(scrape_worker, due, scrape_timeout, metrics) {
                    Ok(started) => {
                        scheduler.advance_due(now);
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.general.scrapes_started.add(1);
                            metrics.general.families_scraped.add(due_family_count(due));
                        }
                        in_flight = Some(started);
                    }
                    Err(StartScrapeError::Busy) => {
                        // Busy here means the worker is still processing an accepted scrape
                        // after the receiver-side future was cleared, typically after timeout.
                        // Treat this due tick as skipped so the scheduler does not spin.
                        scheduler.advance_due(now);
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.general.scrapes_skipped.add(1);
                        }
                        otel_warn!(
                            "host_metrics.scraper_busy",
                            message = "host metrics scraper worker is still busy"
                        );
                    }
                    Err(StartScrapeError::Stopped) => {
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.record_error(metrics::HostMetricsErrorType::ScraperFailure);
                        }
                        return Err(Error::ReceiverError {
                            receiver: effect_handler.receiver_id(),
                            kind: ReceiverErrorKind::Other,
                            error: "host metrics scraper worker stopped".to_owned(),
                            source_detail: String::new(),
                        });
                    }
                }
            }

            scrape_result = async {
                match in_flight.as_mut() {
                    Some(scrape) => Some(scrape.result.as_mut().await),
                    None => std::future::pending().await,
                }
            } => {
                let Some(mut in_flight_scrape) = in_flight.take() else {
                    continue;
                };
                match scrape_result.expect("pending scrape result should be present") {
                    Ok(Ok(Ok(scrape))) => {
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.record_error_count(
                                metrics::HostMetricsErrorType::PartialError,
                                scrape.partial_errors,
                            );
                        }
                        tokio::task::consume_budget().await;
                        let pdata = match encode(scrape.snapshot) {
                            Ok(pdata) => {
                                // Finish attempt accounting as soon as encoding succeeds,
                                // before yielding or handing off downstream.
                                if let Some(attempt) = in_flight_scrape.attempt.take() {
                                    attempt.success();
                                }
                                pdata
                            }
                            Err(err) => {
                                // Drop the unfinished attempt so ReceiverPullAttempt::drop
                                // records Outcome::Failure before terminal snapshots are taken.
                                drop(in_flight_scrape);
                                return Err(Error::ReceiverError {
                                    receiver: effect_handler.receiver_id(),
                                    kind: ReceiverErrorKind::Other,
                                    error: format!("failed to encode host metrics: {err}"),
                                    source_detail: String::new(),
                                });
                            }
                        };
                        tokio::task::consume_budget().await;
                        match effect_handler.try_send_message_with_source_node(pdata) {
                            Ok(()) => {
                                if let Some(metrics) = metrics.as_mut() {
                                    metrics.general.batches_sent.add(1);
                                }
                            }
                            Err(TypedError::ChannelSendError(SendError::Full(_))) => {
                                if let Some(metrics) = metrics.as_mut() {
                                    metrics.record_error(metrics::HostMetricsErrorType::SendFailure);
                                }
                                otel_warn!(
                                    "host_metrics.dropped_backpressure",
                                    message = "host metrics dropped due to downstream backpressure"
                                );
                            }
                            Err(other) => {
                                if let Some(metrics) = metrics.as_mut() {
                                    metrics.record_error(metrics::HostMetricsErrorType::SendFailure);
                                }
                                return Err(Error::ReceiverError {
                                    receiver: effect_handler.receiver_id(),
                                    kind: ReceiverErrorKind::Other,
                                    error: format!("failed to send host metrics: {other}"),
                                    source_detail: String::new(),
                                });
                            }
                        }
                    }
                    Ok(Ok(Err(err))) => {
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.record_error(metrics::HostMetricsErrorType::SourceReadError);
                        }
                        otel_warn!(
                            "host_metrics.scrape_failed",
                            message = "host metrics scrape failed; receiver will retry",
                            error = err.to_string()
                        );
                    }
                    Ok(Err(_)) => {
                        drop(in_flight_scrape);
                        if let Some(metrics) = metrics.as_mut() {
                            metrics.record_error(metrics::HostMetricsErrorType::ScraperFailure);
                        }
                        otel_warn!(
                            "host_metrics.scraper_stopped",
                            message = "host metrics scraper worker stopped before returning a result"
                        );
                        return Err(Error::ReceiverError {
                            receiver: effect_handler.receiver_id(),
                            kind: ReceiverErrorKind::Other,
                            error: "host metrics scraper worker stopped before returning a result"
                                .to_owned(),
                            source_detail: String::new(),
                        });
                    }
                    Err(_) => {
                        otel_warn!(
                            "host_metrics.scrape_timeout",
                            message = "host metrics scrape timed out; receiver will retry"
                        );
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for HostMetricsReceiver {
    async fn start(
        self: Box<Self>,
        mut ctrl_msg_recv: local::ControlChannel<OtapPdata>,
        effect_handler: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let HostMetricsReceiver {
            config,
            _lease,
            mut metrics,
        } = *self;
        let scrape_worker = ProcfsScrapeWorker::new(
            Some(config.root_path.clone()),
            ProcfsConfig {
                cpu: config.families.cpu.enabled,
                memory: config.families.memory.enabled,
                paging: config.families.paging.enabled,
                system: config.families.system.enabled,
                disk: config.families.disk.enabled,
                filesystem: config.families.filesystem.enabled,
                network: config.families.network.enabled,
                processes: config.families.processes.enabled,
                load: config.families.load.enabled,
                per_processes: config.families.processes.per_process,
                cpu_utilization: config.cpu_utilization,
                memory_limit: config.memory_limit,
                memory_shared: config.memory_shared,
                memory_hugepages: config.memory_hugepages,
                disk_limit: config.families.disk.limit,
                filesystem_include_virtual: config.families.filesystem.include_virtual_filesystems,
                filesystem_include_remote: config.families.filesystem.include_remote_filesystems,
                filesystem_limit: config.families.filesystem.limit,
                disk_include: config.families.disk.include.clone(),
                disk_exclude: config.families.disk.exclude.clone(),
                filesystem_include_devices: config.families.filesystem.include_devices.clone(),
                filesystem_exclude_devices: config.families.filesystem.exclude_devices.clone(),
                filesystem_include_fs_types: config.families.filesystem.include_fs_types.clone(),
                filesystem_exclude_fs_types: config.families.filesystem.exclude_fs_types.clone(),
                filesystem_include_mount_points: config
                    .families
                    .filesystem
                    .include_mount_points
                    .clone(),
                filesystem_exclude_mount_points: config
                    .families
                    .filesystem
                    .exclude_mount_points
                    .clone(),
                network_include: config.families.network.include.clone(),
                network_exclude: config.families.network.exclude.clone(),
                process_include: config.families.processes.include.clone(),
                process_exclude: config.families.processes.exclude.clone(),
                process_max_processes: config.families.processes.max_processes,
                process_labels: config.families.processes.labels,
                process_metrics: config.families.processes.metrics,
                validation: config.validation,
            },
        )
        .map_err(|err| Error::ReceiverError {
            receiver: effect_handler.receiver_id(),
            kind: ReceiverErrorKind::Configuration,
            error: format!("failed to start host metrics scraper worker: {err}"),
            source_detail: String::new(),
        })?;

        run_with_backend(
            &config,
            &mut metrics,
            &scrape_worker,
            encode_snapshot,
            &mut ctrl_msg_recv,
            &effect_handler,
        )
        .await
    }
}

#[cfg(target_os = "linux")]
fn encode_snapshot(snapshot: HostSnapshot) -> Result<OtapPdata, arrow::error::ArrowError> {
    let records = snapshot.into_otap_records()?;
    Ok(OtapPdata::new(Context::default(), records.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zero_collection_interval() {
        let config = Config {
            collection_interval: Duration::ZERO,
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn rejects_all_families_disabled() {
        let config = Config {
            families: FamiliesConfig {
                cpu: CpuFamilyConfig {
                    enabled: false,
                    ..CpuFamilyConfig::default()
                },
                memory: MemoryFamilyConfig {
                    enabled: false,
                    ..MemoryFamilyConfig::default()
                },
                paging: FamilyConfig {
                    enabled: false,
                    ..FamilyConfig::default()
                },
                system: FamilyConfig {
                    enabled: false,
                    ..FamilyConfig::default()
                },
                disk: DiskFamilyConfig {
                    enabled: false,
                    ..DiskFamilyConfig::default()
                },
                filesystem: FilesystemFamilyConfig {
                    enabled: false,
                    ..FilesystemFamilyConfig::default()
                },
                network: NetworkFamilyConfig {
                    enabled: false,
                    ..NetworkFamilyConfig::default()
                },
                processes: ProcessesFamilyConfig {
                    enabled: false,
                    ..ProcessesFamilyConfig::default()
                },
                load: LoadFamilyConfig {
                    enabled: false,
                    ..LoadFamilyConfig::default()
                },
            },
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn rejects_v1_network_connection_counts() {
        let config = Config {
            families: FamiliesConfig {
                network: NetworkFamilyConfig {
                    include_connection_count: true,
                    ..NetworkFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn rejects_zero_enabled_family_interval() {
        let config = Config {
            families: FamiliesConfig {
                cpu: CpuFamilyConfig {
                    interval: Some(Duration::ZERO),
                    ..CpuFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn accepts_disabled_cpu_per_cpu_flag() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "cpu": {
                    "per_cpu": false
                }
            }
        }))
        .expect("valid cpu config");

        assert!(!config.families.cpu.per_cpu);
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn accepts_cpu_utilization_opt_in() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "cpu": {
                    "utilization": true
                }
            }
        }))
        .expect("valid cpu config");

        assert!(config.families.cpu.utilization);
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn accepts_memory_opt_ins() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "memory": {
                    "limit": true,
                    "shared": true,
                    "hugepages": true
                }
            }
        }))
        .expect("valid memory config");

        assert!(config.families.memory.limit);
        assert!(config.families.memory.shared);
        assert!(config.families.memory.hugepages);
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn accepts_load_opt_in() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "load": {
                    "enabled": true,
                    "interval": "30s"
                }
            }
        }))
        .expect("valid load config");

        assert!(config.families.load.enabled);
        assert_eq!(config.families.load.interval, Some(Duration::from_secs(30)));
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn accepts_disk_limit_opt_in() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "disk": {
                    "limit": true
                }
            }
        }))
        .expect("valid disk config");

        assert!(config.families.disk.limit);
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn accepts_per_process_opt_in_config() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "processes": {
                    "mode": "summary_and_per_process",
                    "process": {
                        "include": {
                            "names": ["df_engine", "otelcol"],
                            "match_type": "regexp"
                        },
                        "max_processes": 10,
                        "labels": {
                            "pid": true,
                            "command": true,
                            "executable_name": true,
                            "parent_pid": true
                        },
                        "metrics": {
                            "cpu_time": true,
                            "cpu_utilization": true,
                            "memory_usage": true,
                            "memory_virtual": true,
                            "disk_io": true,
                            "threads": true,
                            "uptime": true
                        }
                    }
                }
            }
        }))
        .expect("valid process config");

        assert_eq!(
            config.families.processes.mode,
            ProcessMode::SummaryAndPerProcess
        );
        assert_eq!(config.families.processes.process.max_processes, 10);
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn rejects_per_process_config_without_pid_label() {
        let mut config = Config::default();
        config.families.processes.mode = ProcessMode::SummaryAndPerProcess;
        config.families.processes.process.labels.pid = false;

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn accepts_filesystem_options() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "families": {
                "filesystem": {
                    "interval": "5m",
                    "include_virtual_filesystems": true,
                    "include_remote_filesystems": true,
                    "limit": true,
                    "exclude_fs_types": {
                        "fs_types": ["tmpfs"],
                        "match_type": "strict"
                    },
                    "include_mount_points": {
                        "mount_points": ["/", "/data*"],
                        "match_type": "glob"
                    }
                }
            }
        }))
        .expect("valid filesystem config");

        assert_eq!(
            config.families.filesystem.interval,
            Some(Duration::from_secs(300))
        );
        assert!(config.families.filesystem.include_virtual_filesystems);
        assert!(config.families.filesystem.include_remote_filesystems);
        assert!(config.families.filesystem.limit);
        assert_eq!(
            config
                .families
                .filesystem
                .exclude_fs_types
                .as_ref()
                .expect("exclude fs types")
                .fs_types,
            vec!["tmpfs".to_owned()]
        );
        assert_eq!(
            config
                .families
                .filesystem
                .include_mount_points
                .as_ref()
                .expect("include mount points")
                .mount_points,
            vec!["/".to_owned(), "/data*".to_owned()]
        );
        validate_config(&config).expect("valid config");
    }

    #[test]
    fn rejects_v1_cpu_per_cpu() {
        let config = Config {
            families: FamiliesConfig {
                cpu: CpuFamilyConfig {
                    per_cpu: true,
                    ..CpuFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn duplicate_lease_rejects_same_root_until_drop() {
        let root = PathBuf::from("/tmp/otap-host-metrics-lease-test");
        let lease = HostMetricsLease::acquire(root.clone()).expect("first lease");

        assert!(matches!(
            HostMetricsLease::acquire(root.clone()),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));

        drop(lease);
        let _lease = HostMetricsLease::acquire(root).expect("lease released on drop");
    }

    #[test]
    fn rejects_conflicting_root_paths() {
        let config = Config {
            root_path: Some(PathBuf::from("/host")),
            host_view: HostViewConfig {
                root_path: PathBuf::from("/container"),
                ..HostViewConfig::default()
            },
            ..Config::default()
        };

        assert!(matches!(
            validate_config(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[test]
    fn accepts_host_view_validation_modes() {
        let config: Config = serde_json::from_value(serde_json::json!({
            "host_view": {
                "validation": "warn_selected"
            }
        }))
        .expect("valid host view config");

        assert_eq!(
            config.host_view.validation,
            HostViewValidationMode::WarnSelected
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scheduler_honors_initial_delay_and_family_intervals() {
        let config = Config {
            collection_interval: Duration::from_secs(10),
            initial_delay: Duration::from_secs(1),
            families: FamiliesConfig {
                cpu: CpuFamilyConfig {
                    interval: Some(Duration::from_secs(5)),
                    ..CpuFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        };
        let config = RuntimeConfig::try_from(config).expect("valid config");
        let now = Instant::now();
        let mut scheduler = FamilyScheduler::new(&config, now);

        assert_eq!(scheduler.next_due(now), now + Duration::from_secs(1));
        assert_eq!(
            scheduler.mark_due(now),
            ProcfsFamilies::default(),
            "nothing is due before initial_delay"
        );

        let first_due = scheduler.mark_due(now + Duration::from_secs(1));
        assert!(first_due.cpu);
        assert!(first_due.memory);
        assert!(first_due.disk);
        assert!(first_due.filesystem);

        let second_due = scheduler.mark_due(now + Duration::from_secs(6));
        assert!(second_due.cpu);
        assert!(!second_due.memory);
        assert!(!second_due.disk);
        assert!(!second_due.filesystem);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scheduler_marks_per_processes_when_mode_is_summary_and_per_process() {
        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            families: FamiliesConfig {
                processes: ProcessesFamilyConfig {
                    mode: ProcessMode::SummaryAndPerProcess,
                    ..ProcessesFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        })
        .expect("valid config");
        let now = Instant::now();
        let mut scheduler = FamilyScheduler::new(&config, now);

        let due = scheduler.mark_due(now);
        assert!(due.processes);
        assert!(due.per_processes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scheduler_keeps_per_processes_disabled_in_summary_mode() {
        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            ..Config::default()
        })
        .expect("valid config");
        let now = Instant::now();
        let mut scheduler = FamilyScheduler::new(&config, now);

        let due = scheduler.mark_due(now);
        assert!(due.processes);
        assert!(!due.per_processes);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scheduler_due_at_does_not_advance_due_families() {
        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            ..Config::default()
        })
        .expect("valid config");
        let now = Instant::now();
        let mut scheduler = FamilyScheduler::new(&config, now);

        let due = scheduler.due_at(now);
        assert!(due.cpu);
        assert!(due.memory);
        assert_eq!(scheduler.next_due(now), now);

        let marked_due = scheduler.mark_due(now);
        assert_eq!(marked_due, due);
        assert!(scheduler.next_due(now) > now);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn scheduler_timeout_uses_due_family_interval() {
        let config = Config {
            collection_interval: Duration::from_secs(10),
            families: FamiliesConfig {
                cpu: CpuFamilyConfig {
                    interval: Some(Duration::from_secs(2)),
                    ..CpuFamilyConfig::default()
                },
                filesystem: FilesystemFamilyConfig {
                    interval: Some(Duration::from_secs(30)),
                    ..FilesystemFamilyConfig::default()
                },
                ..FamiliesConfig::default()
            },
            ..Config::default()
        };
        let config = RuntimeConfig::try_from(config).expect("valid config");
        let now = Instant::now();
        let mut scheduler = FamilyScheduler::new(&config, now);

        let first_due = scheduler.mark_due(now);
        assert!(first_due.cpu);
        assert!(first_due.filesystem);
        assert_eq!(
            scheduler.timeout_for(first_due),
            Duration::from_secs(2),
            "the timeout uses the shortest interval among the due families"
        );

        let cpu_due = scheduler.mark_due(now + Duration::from_secs(2));
        assert!(cpu_due.cpu);
        assert!(!cpu_due.filesystem);
        assert_eq!(scheduler.timeout_for(cpu_due), Duration::from_secs(2));

        assert_eq!(
            scheduler.timeout_for(ProcfsFamilies {
                filesystem: true,
                ..ProcfsFamilies::default()
            }),
            Duration::from_secs(30)
        );
    }

    #[test]
    fn glob_filter_matches_without_regex_allocations() {
        let filter = CompiledFilter::compile(MatchType::Glob, vec!["loop*".to_owned()])
            .expect("valid filter")
            .expect("non-empty filter");

        assert!(filter.matches("loop0"));
        assert!(!filter.matches("nvme0n1"));
    }

    #[test]
    fn regexp_filter_is_compiled_once() {
        let filter = CompiledFilter::compile(MatchType::Regexp, vec![r"^eth[0-9]+$".to_owned()])
            .expect("valid filter")
            .expect("non-empty filter");

        assert!(filter.matches("eth0"));
        assert!(!filter.matches("lo"));
    }

    #[test]
    fn factory_validation_rejects_invalid_regex_filter() {
        let config = serde_json::json!({
            "families": {
                "disk": {
                    "include": {
                        "devices": ["["],
                        "match_type": "regexp"
                    }
                }
            }
        });

        assert!(matches!(
            (HOST_METRICS_RECEIVER.validate_config)(&config),
            Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { .. })
        ));
    }

    #[cfg(target_os = "linux")]
    struct ScriptedScrapeBackend<R, D> {
        on_reserve: R,
        on_dispatch: D,
    }

    #[cfg(target_os = "linux")]
    impl<R, D> ScrapeBackend for ScriptedScrapeBackend<R, D>
    where
        R: Fn() -> Result<(), StartScrapeError>,
        D: Fn(
            ProcfsFamilies,
        ) -> Result<oneshot::Receiver<std::io::Result<HostScrape>>, StartScrapeError>,
    {
        type Slot<'a>
            = ()
        where
            Self: 'a;

        fn try_reserve_scrape(&self) -> Result<Self::Slot<'_>, StartScrapeError> {
            (self.on_reserve)()
        }

        fn dispatch<'a>(
            &self,
            _slot: Self::Slot<'a>,
            due: ProcfsFamilies,
        ) -> Result<oneshot::Receiver<std::io::Result<HostScrape>>, StartScrapeError>
        where
            Self: 'a,
        {
            (self.on_dispatch)(due)
        }
    }

    #[cfg(target_os = "linux")]
    fn test_receiver_harness(
        output_capacity: usize,
        metrics_reporter: otel_arrow_dfe_telemetry::reporter::MetricsReporter,
    ) -> (
        HostMetricsReceiverMetrics,
        otel_arrow_dfe_channel::mpsc::Sender<NodeControlMsg<OtapPdata>>,
        local::ControlChannel<OtapPdata>,
        local::EffectHandler<OtapPdata>,
        otel_arrow_dfe_channel::mpsc::Sender<OtapPdata>,
        otel_arrow_dfe_channel::mpsc::Receiver<OtapPdata>,
    ) {
        use otel_arrow_dfe_channel::mpsc::Channel;
        use otel_arrow_dfe_engine::Interests;
        use otel_arrow_dfe_engine::control::runtime_ctrl_msg_channel;
        use otel_arrow_dfe_engine::local::message::{LocalReceiver, LocalSender};
        use otel_arrow_dfe_engine::message::{Receiver, Sender};
        use otel_arrow_dfe_engine::testing::{
            test_node, test_pipeline_ctx_with_interests, test_pipeline_runtime_services,
        };
        use std::collections::HashMap;

        let (pipeline_ctx, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let metrics = HostMetricsReceiverMetrics::register(&pipeline_ctx);
        let (output_tx, output_rx) = Channel::new(output_capacity);
        let output_tx_clone = output_tx.clone();
        let mut outputs = HashMap::new();
        let _ = outputs.insert("".into(), Sender::Local(LocalSender::mpsc(output_tx)));
        let (runtime_tx, _) = runtime_ctrl_msg_channel(4);
        let effect_handler = local::EffectHandler::new(
            test_node("host-metrics"),
            outputs,
            None,
            runtime_tx,
            metrics_reporter,
            test_pipeline_runtime_services(),
        );
        let (control_tx, control_rx) = Channel::new(4);
        let control = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(control_rx)));
        (
            metrics,
            control_tx,
            control,
            effect_handler,
            output_tx_clone,
            output_rx,
        )
    }

    #[cfg(target_os = "linux")]
    fn find_metric_value(
        snapshots: &[MetricSetSnapshot],
        scope: &str,
        instrument: &str,
        attr: Option<(&str, &str)>,
    ) -> Option<u64> {
        snapshots.iter().find_map(|snap| {
            if snap.descriptor().name != scope {
                return None;
            }
            if let Some((k, v)) = attr
                && snap.measurement_attribute_value(k) != Some(v)
            {
                return None;
            }
            let idx = snap
                .descriptor()
                .metrics
                .iter()
                .position(|m| m.name == instrument)?;
            Some(snap.get_metrics()[idx].to_u64_lossy())
        })
    }

    /// Scenario: A scrape completes, then encoding fails fatally.
    /// Guarantees: The unfinished attempt is dropped before terminal snapshots are
    /// captured and handed off via `report_terminal_metrics`, so the collector
    /// receives `receiver.pulled` (`outcome=failure`) before the receiver exits.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "local")]
    async fn fatal_encode_error_reports_terminal_failure_outcome_to_collector() {
        use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            ..Config::default()
        })
        .expect("valid config");
        let (reports, metrics_reporter) = MetricsReporter::create_new_and_receiver(32);
        let (metrics, _ctrl_tx, mut control, effect_handler, _out_tx, _out_rx) =
            test_receiver_harness(4, metrics_reporter);
        let mut metrics = Some(metrics);
        let backend = ScriptedScrapeBackend {
            on_reserve: || Ok(()),
            on_dispatch: |_| {
                let (tx, rx) = oneshot::channel();
                let _ = tx.send(Ok(HostScrape {
                    snapshot: HostSnapshot::default(),
                    partial_errors: 0,
                }));
                Ok(rx)
            },
        };

        let result = run_with_backend(
            &config,
            &mut metrics,
            &backend,
            |_| {
                Err(arrow::error::ArrowError::InvalidArgumentError(
                    "forced encode error".into(),
                ))
            },
            &mut control,
            &effect_handler,
        )
        .await;

        assert!(result.is_err(), "encode failure must exit with an error");
        let snapshots: Vec<_> = reports.try_iter().collect();
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.pulled",
                "attempts",
                Some(("outcome", "failure"))
            ),
            Some(1),
            "collector must receive outcome=failure before fatal exit"
        );
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.pulled",
                "attempts",
                Some(("outcome", "success"))
            ),
            None
        );
        assert_eq!(
            find_metric_value(&snapshots, "receiver.host_metrics", "scrapes.started", None),
            Some(1)
        );
        assert!(
            snapshots
                .iter()
                .any(|s| s.descriptor().name == "receiver.processing"),
            "collector must receive duration snapshot for the failed attempt"
        );
    }

    /// Scenario: The scrape worker stops mid-scrape before returning a result.
    /// Guarantees: Both `outcome=failure` and `error.type=scraper_failure` are
    /// reported to the collector before the receiver exits with an error.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "local")]
    async fn worker_stopped_mid_scrape_reports_terminal_failure_and_scraper_error() {
        use otel_arrow_dfe_telemetry::reporter::MetricsReporter;

        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            ..Config::default()
        })
        .expect("valid config");
        let (reports, metrics_reporter) = MetricsReporter::create_new_and_receiver(32);
        let (metrics, _ctrl_tx, mut control, effect_handler, _out_tx, _out_rx) =
            test_receiver_harness(4, metrics_reporter);
        let mut metrics = Some(metrics);
        let backend = ScriptedScrapeBackend {
            on_reserve: || Ok(()),
            on_dispatch: |_| {
                let (tx, rx) = oneshot::channel();
                drop(tx);
                Ok(rx)
            },
        };

        let result = run_with_backend(
            &config,
            &mut metrics,
            &backend,
            encode_snapshot,
            &mut control,
            &effect_handler,
        )
        .await;

        assert!(result.is_err(), "worker stop must exit with an error");
        let snapshots: Vec<_> = reports.try_iter().collect();
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.pulled",
                "attempts",
                Some(("outcome", "failure"))
            ),
            Some(1)
        );
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.host_metrics.errors",
                "errors",
                Some(("error.type", "scraper_failure"))
            ),
            Some(1)
        );
    }

    /// Scenario: Slot reservation precedes dispatch, encoding succeeds, and the
    /// downstream channel is already full.
    /// Guarantees: Reservation runs before dispatch, `attempt.success()` completes
    /// right after encoding even when downstream drops the batch with `SendFailure`,
    /// and `batches.sent` remains 0.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "local")]
    async fn timer_starts_on_reservation_and_succeeds_before_backpressure_drop() {
        use otel_arrow_dfe_telemetry::metrics::MetricValue;
        use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
        use std::cell::RefCell;

        let config = RuntimeConfig::try_from(Config {
            initial_delay: Duration::ZERO,
            collection_interval: Duration::from_secs(60),
            ..Config::default()
        })
        .expect("valid config");
        let (_reports, metrics_reporter) = MetricsReporter::create_new_and_receiver(32);
        let (metrics, ctrl_tx, mut control, effect_handler, out_tx, _out_rx) =
            test_receiver_harness(1, metrics_reporter);
        out_tx
            .send(encode_snapshot(HostSnapshot::default()).expect("valid pdata"))
            .expect("fill downstream channel");

        let mut metrics = Some(metrics);
        let events = RefCell::new(Vec::<&'static str>::new());
        let shutdown_tx = ctrl_tx.clone();
        let backend = ScriptedScrapeBackend {
            on_reserve: || {
                events.borrow_mut().push("reserve");
                Ok(())
            },
            on_dispatch: |_| {
                events.borrow_mut().push("dispatch");
                let (tx, rx) = oneshot::channel();
                // Sleep slightly before sending so measured duration is non-zero.
                drop(tokio::task::spawn_local(async move {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    let _ = tx.send(Ok(HostScrape {
                        snapshot: HostSnapshot::default(),
                        partial_errors: 0,
                    }));
                }));
                Ok(rx)
            },
        };

        let shutdown_task = tokio::task::spawn_local(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = shutdown_tx
                .send_async(NodeControlMsg::Shutdown {
                    deadline: StdInstant::now() + Duration::from_secs(1),
                    reason: "test complete".to_owned(),
                })
                .await;
        });

        let terminal = run_with_backend(
            &config,
            &mut metrics,
            &backend,
            encode_snapshot,
            &mut control,
            &effect_handler,
        )
        .await
        .expect("shutdown should return terminal state");
        shutdown_task.await.expect("shutdown task finishes");

        assert_eq!(*events.borrow(), vec!["reserve", "dispatch"]);
        let snapshots = terminal.into_metrics();
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.pulled",
                "attempts",
                Some(("outcome", "success"))
            ),
            Some(1),
            "encoding completion must record outcome=success even on downstream backpressure"
        );
        assert_eq!(
            find_metric_value(
                &snapshots,
                "receiver.host_metrics.errors",
                "errors",
                Some(("error.type", "send_failure"))
            ),
            Some(1)
        );
        assert_eq!(
            find_metric_value(&snapshots, "receiver.host_metrics", "batches.sent", None),
            Some(0)
        );
        let duration_count = snapshots.iter().find_map(|snap| {
            if snap.descriptor().name != "receiver.processing" {
                return None;
            }
            match &snap.get_metrics()[0] {
                MetricValue::Distribution(dist) => Some(dist.summary().0),
                _ => None,
            }
        });
        assert_eq!(duration_count, Some(1));
    }
}
