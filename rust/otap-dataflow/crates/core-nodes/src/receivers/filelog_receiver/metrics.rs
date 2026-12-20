// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    delivery::{AttemptOutput, Delivery, PauseReason, RetainedBatch, SendOutcome},
    identity::IdentityOwner,
};
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_filelog_checkpoint::store::WalStats;
use otel_arrow_dfe_telemetry::{
    instrument::{Counter, Gauge, ObserveCounter},
    metrics::{MeasurementMetricSet, MetricSet, MetricSetSnapshot},
    reporter::MetricsReporter,
};
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::Notify;

#[metric_set(name = "receiver.filelog")]
#[derive(Debug, Default, Clone)]
struct DeliveryMetrics {
    /// Records in each batch's first accepted publication.
    #[metric(unit = "{record}")]
    records_emitted: Counter<u64>,
    /// Log body bytes in each batch's first accepted publication.
    #[metric(unit = "By")]
    body_bytes_emitted: Counter<u64>,
    /// First attempts accepted by the downstream route.
    #[metric(unit = "{batch}")]
    batches_emitted: Counter<u64>,
    /// Matching aggregate downstream acknowledgements.
    #[metric(unit = "{batch}")]
    batches_acked: Counter<u64>,
    /// Matching aggregate downstream negative acknowledgements.
    #[metric(unit = "{batch}")]
    batches_nacked: Counter<u64>,
    /// Retry attempts accepted by the downstream route.
    #[metric(unit = "{batch}")]
    batches_resent: Counter<u64>,
    /// Resends attempted, including a closed output but excluding cancellation.
    #[metric(unit = "{attempt}")]
    retry_attempts: Counter<u64>,
    /// Stale or malformed downstream completions ignored by the receiver.
    #[metric(unit = "{completion}")]
    stale_completions: Counter<u64>,
}

#[metric_set(name = "receiver.filelog.worker")]
#[derive(Debug, Default, Clone)]
struct WorkerMetrics {
    /// Bytes read by the source scheduler, including scheduler revalidation and rereads.
    #[metric(unit = "By")]
    source_bytes_read: ObserveCounter<u64>,
    /// Batches that reached their initial delivery attempt budget.
    #[metric(unit = "{batch}")]
    retry_exhausted: ObserveCounter<u64>,
    /// Elapsed time source reads were gated by memory pressure, delivery retry, or a full retained window.
    #[metric(unit = "s")]
    read_paused_time: ObserveCounter<f64>,
    /// Fraction of the retained batch window occupied, including Acked but unapplied batches.
    #[metric(unit = "1")]
    in_flight_utilization: Gauge<f64>,
    /// Bytes accounted for in the active WAL, excluding the snapshot prefix and unknown write suffixes.
    #[metric(unit = "By")]
    wal_bytes: Gauge<u64>,
}

#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct PauseAttributes {
    #[attribute_key = "filelog.delivery.pause.reason"]
    reason: PauseReason,
}

#[metric_set(name = "receiver.filelog.delivery", measurement_attributes = PauseAttributes)]
#[derive(Debug, Default, Clone)]
struct PauseMetrics {
    /// Whether delivery is paused after exhausting the initial retry budget.
    #[metric(unit = "1")]
    paused: Gauge<u64>,
    /// Age of the current delivery pause, or zero when not paused.
    #[metric(unit = "s")]
    pause_duration: Gauge<f64>,
}

#[derive(Debug, Clone, Copy, AttributeEnum)]
enum WalOperation {
    Append,
    Sync,
}

#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct WalOperationAttributes {
    #[attribute_key = "filelog.checkpoint.operation"]
    operation: WalOperation,
}

#[metric_set(name = "receiver.filelog.checkpoint", measurement_attributes = WalOperationAttributes)]
#[derive(Debug, Default, Clone)]
struct CheckpointMetrics {
    /// Successful active WAL frame writes or file sync calls.
    #[metric(unit = "{operation}")]
    persists: ObserveCounter<u64>,
    /// Failed active WAL frame writes or file sync calls.
    #[metric(unit = "{operation}")]
    failures: ObserveCounter<u64>,
    /// Time spent in active WAL frame writes or file sync calls, including failures.
    #[metric(unit = "s")]
    duration: ObserveCounter<f64>,
}

#[derive(Debug, Clone, Copy, AttributeEnum)]
enum TransactionKind {
    Progress,
    Registration,
    Other,
}

#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
struct TransactionAttributes {
    #[attribute_key = "filelog.checkpoint.transaction.kind"]
    kind: TransactionKind,
}

#[metric_set(name = "receiver.filelog.checkpoint.wal", measurement_attributes = TransactionAttributes)]
#[derive(Debug, Default, Clone)]
struct TransactionMetrics {
    /// Logical WAL transactions confirmed by the live store, including resolved appends.
    #[metric(unit = "{transaction}")]
    transactions: ObserveCounter<u64>,
}

pub(super) struct Metrics {
    delivery: MetricSet<DeliveryMetrics>,
    worker: MetricSet<WorkerMetrics>,
    pause: MeasurementMetricSet<PauseMetrics>,
    checkpoint: MeasurementMetricSet<CheckpointMetrics>,
    transactions: MeasurementMetricSet<TransactionMetrics>,
}

impl Metrics {
    pub(super) fn register(pipeline: &PipelineContext) -> Self {
        Self {
            delivery: DeliveryMetrics::register(pipeline),
            worker: WorkerMetrics::register(pipeline),
            pause: PauseMetrics::register(pipeline),
            checkpoint: CheckpointMetrics::register(pipeline),
            transactions: TransactionMetrics::register(pipeline),
        }
    }

    pub(super) fn sent(&mut self, output: AttemptOutput, outcome: SendOutcome) {
        if output.retry && outcome != SendOutcome::Cancelled {
            self.delivery.retry_attempts.inc();
        }
        if outcome != SendOutcome::Accepted {
            return;
        }
        if output.retry {
            self.delivery.batches_resent.inc();
        } else {
            self.delivery.batches_emitted.inc();
        }
        if output.first_publication {
            self.delivery.records_emitted.add(output.record_count);
            self.delivery.body_bytes_emitted.add(output.body_bytes);
        }
    }

    pub(super) fn completion(&mut self, matched: bool, ack: bool) {
        if !matched {
            self.delivery.stale_completions.inc();
        } else if ack {
            self.delivery.batches_acked.inc();
        } else {
            self.delivery.batches_nacked.inc();
        }
    }

    pub(super) fn observe(&mut self, value: WorkerSnapshot) {
        self.worker
            .source_bytes_read
            .observe(value.source_bytes_read);
        self.worker.retry_exhausted.observe(value.retry_exhausted);
        self.worker
            .read_paused_time
            .observe(value.read_paused.as_secs_f64());
        self.worker.in_flight_utilization.set(value.utilization);
        self.worker.wal_bytes.set(value.wal_bytes);
        for reason in [PauseReason::DownstreamNack, PauseReason::ClosedOutput] {
            let metrics = self.pause.with(PauseAttributes { reason });
            let duration = value.pause.filter(|(active, _)| *active == reason);
            metrics.paused.set(u64::from(duration.is_some()));
            metrics
                .pause_duration
                .set(duration.map_or(0.0, |(_, age)| age.as_secs_f64()));
        }
        for (operation, stats) in [
            (WalOperation::Append, value.wal.append),
            (WalOperation::Sync, value.wal.sync),
        ] {
            let metrics = self.checkpoint.with(WalOperationAttributes { operation });
            metrics.persists.observe(stats.successes);
            metrics.failures.observe(stats.failures);
            metrics.duration.observe(stats.elapsed.as_secs_f64());
        }
        for (kind, count) in [
            (TransactionKind::Progress, value.wal.progress),
            (TransactionKind::Registration, value.wal.registration),
            (TransactionKind::Other, value.wal.other),
        ] {
            self.transactions
                .with(TransactionAttributes { kind })
                .transactions
                .observe(count);
        }
    }

    pub(super) fn report(&mut self, reporter: &mut MetricsReporter) {
        let _ = reporter.report(&mut self.delivery);
        let _ = reporter.report(&mut self.worker);
        let _ = reporter.report_measurement(&mut self.pause);
        let _ = reporter.report_measurement(&mut self.checkpoint);
        let _ = reporter.report_measurement(&mut self.transactions);
    }

    pub(super) fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = self.delivery.terminal_snapshots();
        snapshots.extend(self.worker.terminal_snapshots());
        snapshots.extend(self.pause.terminal_snapshots());
        snapshots.extend(self.checkpoint.terminal_snapshots());
        snapshots.extend(self.transactions.terminal_snapshots());
        snapshots
    }
}

#[derive(Clone, Copy)]
pub(super) struct WorkerSnapshot {
    source_bytes_read: u64,
    retry_exhausted: u64,
    read_paused: Duration,
    utilization: f64,
    pause: Option<(PauseReason, Duration)>,
    wal_bytes: u64,
    wal: WalStats,
}

// Only low-frequency snapshots cross cores. Both sides use try_lock, and a
// skipped publication cannot lose counts because the snapshot is cumulative.
#[derive(Default)]
pub(super) struct WorkerSamples {
    latest: Mutex<Option<WorkerSnapshot>>,
    refresh: Notify,
}

impl WorkerSamples {
    pub(super) fn collect(&self) -> Option<WorkerSnapshot> {
        let snapshot = self.latest.try_lock().ok().and_then(|sample| *sample);
        self.refresh.notify_one();
        snapshot
    }
}

const SNAPSHOT_INTERVAL: Duration = Duration::from_secs(1);

pub(super) struct WorkerTelemetry {
    samples: Arc<WorkerSamples>,
    pub(super) final_snapshot: Option<WorkerSnapshot>,
    pub(super) source_bytes_read: u64,
    read_pause_started: Option<Instant>,
    read_paused: Duration,
    next: Option<Instant>,
    capacity: f64,
}

impl WorkerTelemetry {
    pub(super) fn new(samples: Arc<WorkerSamples>, capacity: usize) -> Self {
        Self {
            samples,
            final_snapshot: None,
            source_bytes_read: 0,
            read_pause_started: None,
            read_paused: Duration::ZERO,
            next: None,
            capacity: capacity as f64,
        }
    }

    pub(super) fn read_gate(&mut self, paused: bool, now: impl FnOnce() -> Instant) {
        match (self.read_pause_started, paused) {
            (None, true) => self.read_pause_started = Some(now()),
            (Some(started), false) => {
                self.read_pause_started = None;
                self.read_paused = self
                    .read_paused
                    .saturating_add(now().saturating_duration_since(started));
            }
            _ => {}
        }
    }

    fn snapshot(
        &self,
        now: Instant,
        owner: &IdentityOwner,
        delivery: &Delivery<impl RetainedBatch>,
    ) -> WorkerSnapshot {
        WorkerSnapshot {
            source_bytes_read: self.source_bytes_read,
            retry_exhausted: delivery.retry_exhausted,
            read_paused: self.read_paused.saturating_add(
                self.read_pause_started
                    .map_or(Duration::ZERO, |start| now.saturating_duration_since(start)),
            ),
            utilization: delivery.builder().retained_len() as f64 / self.capacity,
            pause: delivery
                .pause
                .map(|(reason, start)| (reason, now.saturating_duration_since(start))),
            wal_bytes: owner.wal_bytes(),
            wal: owner.wal_stats(),
        }
    }

    pub(super) fn publish_if_due(
        &mut self,
        now: Instant,
        owner: &IdentityOwner,
        delivery: &Delivery<impl RetainedBatch>,
    ) {
        if let Some(next) = self.next
            && now < next
        {
            return;
        }
        if let Ok(mut latest) = self.samples.latest.try_lock() {
            *latest = Some(self.snapshot(now, owner, delivery));
        }
        self.next = Some(now + SNAPSHOT_INTERVAL);
    }

    pub(super) fn refresh(&self) -> &Notify {
        &self.samples.refresh
    }

    pub(super) fn finish(
        &mut self,
        now: Instant,
        owner: &IdentityOwner,
        delivery: &Delivery<impl RetainedBatch>,
    ) {
        self.final_snapshot = Some(self.snapshot(now, owner, delivery));
    }
}
