// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Generic metrics used in the OTAP pipeline.
//!
//! Note: We try as much as possible to follow the following
//! [RFC Pipeline Component Telemetry](https://github.com/open-telemetry/opentelemetry-collector/blob/main/docs/rfcs/component-universal-telemetry.md).
//!
//! Receiver and exporter observations follow external-work cardinality, which
//! is not necessarily the same as PData message cardinality. See
//! [Shared receiver and exporter boundary metrics][boundary-metrics] before
//! instrumenting fan-out, aggregation, many-to-many batching, or retries.
//!
//! [boundary-metrics]: https://github.com/open-telemetry/otel-arrow/blob/main/rust/otap-dataflow/docs/telemetry/metrics-guide.md#shared-receiver-and-exporter-boundary-metrics

use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::policy::DistributionTier;
use otel_arrow_dfe_engine::Interests;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_telemetry::common_attributes::{
    ErrorType, ErrorTypeAttributes, OptionalSignalStatusAttributes, OutcomeStatus,
    SignalAttributes, SignalOutcomeAttributes, SignalStatusAttributes, StatusAttributes,
};
use otel_arrow_dfe_telemetry::error::Error as TelemetryError;
use otel_arrow_dfe_telemetry::instrument::{Counter, HistogramDetailed, HistogramNormal, Mmsc};
use otel_arrow_dfe_telemetry::metrics::MetricSetRegistrar;
use otel_arrow_dfe_telemetry::metrics::{MeasurementMetricSet, MetricSetSnapshot};
use otel_arrow_dfe_telemetry::reporter::{MetricsReporter, ReportOutcome};
use otel_arrow_dfe_telemetry_macros::metric_set;
use std::cell::{Cell, RefCell};
use std::ops::AsyncFnOnce;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tokio::time::Instant as TokioInstant;

/// Accepted receiver-initiated collection attempts, completed before downstream handoff.
///
/// One scrape or bounded query page is one attempt, independent of result rows,
/// signal classification, and emitted PData. Skipped opportunities are not attempts.
#[metric_set(name = "receiver.pulled", measurement_attributes = StatusAttributes)]
#[derive(Debug, Default, Clone)]
pub struct ReceiverPulledMetrics {
    /// Number of accepted collection attempts reaching a terminal local outcome.
    #[metric(unit = "{attempt}")]
    pub attempts: Counter<u64>,
}

/// Shared, node-interest-gated telemetry for receiver-initiated collection.
///
/// Start one attempt per accepted bounded collection, not per output message.
/// Complete it before downstream handoff. Receivers own admission, partial-result
/// policy, cancellation decisions, and worker cleanup.
///
/// Attempts may overlap on the same core. Each has independent completion state;
/// no mutable metric borrow is held across source work or control handling.
///
/// Before final snapshots, finish, cancel, or drop every outstanding attempt,
/// including attempts owned by pending [`ReceiverPullAttempt::run`] futures.
#[derive(Default)]
pub struct ReceiverPullMetrics {
    inner: Option<Rc<RefCell<PullMetricSets>>>,
    report_duration: bool,
}

impl ReceiverPullMetrics {
    /// Registers only the count and duration sets enabled by node policy.
    #[must_use]
    pub fn register(pipeline: &PipelineContext) -> Self {
        let interests = pipeline.node_interests();
        Self {
            report_duration: false,
            inner: interests
                .intersects(Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION)
                .then(|| {
                    Rc::new(RefCell::new(PullMetricSets {
                        attempts: interests
                            .contains(Interests::NODE_OUTPUT_METRICS)
                            .then(|| ReceiverPulledMetrics::register(pipeline)),
                        duration: interests.contains(Interests::NODE_LOCAL_DURATION).then(|| {
                            ReceiverProcessingMetricSet::register(
                                pipeline,
                                pipeline.node_duration_distribution(),
                            )
                        }),
                    }))
                }),
        }
    }

    /// Starts an accepted attempt, reading the monotonic clock only when enabled.
    #[must_use = "retain the attempt until collection succeeds or fails"]
    pub fn processing(&self) -> ReceiverPullAttempt {
        ReceiverPullAttempt(self.inner.as_ref().map(|metrics| {
            Rc::new(PullAttemptState {
                metrics: Rc::clone(metrics),
                started: metrics.borrow().duration.is_some().then(TokioInstant::now),
                finished: Cell::new(false),
            })
        }))
    }

    /// Reports completed attempts while retaining deltas deferred by backpressure.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.report_with_outcome(reporter).map(|_| ())
    }

    /// Reports completed attempts, resuming the first deferred set on the next call.
    pub fn report_with_outcome(
        &mut self,
        reporter: &mut MetricsReporter,
    ) -> Result<ReportOutcome, TelemetryError> {
        if let Some(inner) = &self.inner {
            let mut metrics = inner.borrow_mut();
            if !self.report_duration {
                if let Some(attempts) = &mut metrics.attempts
                    && reporter.report_measurement_with_outcome(attempts)?
                        == ReportOutcome::Deferred
                {
                    return Ok(ReportOutcome::Deferred);
                }
                self.report_duration = true;
            }
            if let Some(duration) = &mut metrics.duration
                && duration.report_with_outcome(reporter)? == ReportOutcome::Deferred
            {
                return Ok(ReportOutcome::Deferred);
            }
        }
        self.report_duration = false;
        Ok(ReportOutcome::Sent)
    }

    /// Takes completed observations for terminal handoff; active attempts stay active.
    ///
    /// Finish, cancel, or drop every outstanding attempt before calling this for
    /// the final handoff. In particular, do not take snapshots in a return
    /// expression while an unfinished guard or owning `run()` future is still
    /// alive: its later drop records failure after the snapshots were captured.
    #[must_use]
    pub fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        self.report_duration = false;
        let mut snapshots = Vec::new();
        if let Some(inner) = &self.inner {
            let mut metrics = inner.borrow_mut();
            if let Some(attempts) = &mut metrics.attempts {
                snapshots.extend(attempts.terminal_snapshots());
            }
            if let Some(duration) = &mut metrics.duration {
                snapshots.extend(duration.terminal_snapshots());
            }
        }
        snapshots
    }
}

struct PullMetricSets {
    attempts: Option<MeasurementMetricSet<ReceiverPulledMetrics>>,
    duration: Option<ReceiverProcessingMetricSet>,
}

struct PullAttemptState {
    metrics: Rc<RefCell<PullMetricSets>>,
    started: Option<TokioInstant>,
    finished: Cell<bool>,
}

impl PullAttemptState {
    fn finish(&self, status: OutcomeStatus) {
        if self.finished.replace(true) {
            return;
        }
        let duration = self.started.map(|started| started.elapsed());
        let mut metrics = self.metrics.borrow_mut();
        if let Some(attempts) = &mut metrics.attempts {
            attempts.with(StatusAttributes { status }).attempts.inc();
        }
        if let (Some(elapsed), Some(duration)) = (duration, &mut metrics.duration) {
            duration.record(elapsed, status.error_type());
        }
    }
}

/// One accepted collection attempt; dropping it unfinished records failure.
///
/// Keep this guard on the receiver's local core, including when source work is
/// dispatched to a worker. Finish before handoff, or cancel before joining work.
/// On shutdown, finish, cancel, or drop it before taking final metric snapshots.
#[must_use = "retain the attempt until collection succeeds or fails"]
pub struct ReceiverPullAttempt(Option<Rc<PullAttemptState>>);

impl ReceiverPullAttempt {
    /// Runs async collection and finishes the attempt from its result.
    ///
    /// `Ok(value)` records success. Return errors through [`Self::error`] to
    /// record their shared error type; a plain error converted with `?` or
    /// `.into()` records failure without an error type, as does dropping the
    /// pending future.
    ///
    /// The closure may obtain an attempt-specific cancellation handle to end
    /// accounting before cleanup. It still owns suppressing abandoned output.
    /// Use [`Self::success`] or [`Self::fail`] directly for externally driven
    /// collection.
    pub async fn run<T, E>(
        self,
        work: impl AsyncFnOnce(&ReceiverPullAttempt) -> Result<T, ErrorWithOutcome<E>>,
    ) -> Result<T, E> {
        match work(&self).await {
            Ok(value) => {
                self.finish(OutcomeStatus::Success);
                Ok(value)
            }
            Err(ErrorWithOutcome { status, error, .. }) => {
                self.finish(status);
                Err(error)
            }
        }
    }

    /// Classifies an error from the [`Self::run`] closure with a shared error type.
    ///
    /// The outcome follows [`ErrorType::outcome`]. Pass the returned error
    /// directly to `Err`.
    pub fn error<E>(&self, error_type: ErrorType, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: None,
            status: OutcomeStatus::from(error_type),
            error,
        }
    }

    /// Records successful collection, including valid empty or permitted partial results.
    ///
    /// Does nothing if this attempt already failed through its cancellation handle.
    pub fn success(self) {
        self.finish(OutcomeStatus::Success);
    }

    /// Records failed or refused collection with a shared error type.
    ///
    /// The outcome follows the error type. Dropping an unfinished attempt
    /// still records failure without an error type.
    pub fn fail(self, error_type: ErrorType) {
        self.finish(OutcomeStatus::from(error_type));
    }

    fn finish(&self, status: OutcomeStatus) {
        if let Some(state) = &self.0 {
            state.finish(status);
        }
    }

    /// Creates an attempt-specific handle for control-driven timeout or cancellation.
    #[must_use]
    pub fn cancellation_handle(&self) -> ReceiverPullCancellation {
        ReceiverPullCancellation(self.0.clone())
    }
}

impl Drop for ReceiverPullAttempt {
    fn drop(&mut self) {
        if let Some(state) = &self.0 {
            state.finish(OutcomeStatus::UnclassifiedFailure);
        }
    }
}

/// A local cancellation handle that cannot terminate any other collection attempt.
///
/// Dropping the handle does not finish the attempt. Cancellation records failure
/// immediately, but does not stop source work, release capacity, or join workers.
///
/// This is an accounting handle, not a cancellation token. Receivers must use
/// their own cancellation state to skip preparation or suppress abandoned output.
/// Accounting state is absent when metrics are disabled and cannot drive behavior.
#[derive(Clone)]
pub struct ReceiverPullCancellation(Option<Rc<PullAttemptState>>);

impl ReceiverPullCancellation {
    /// Ends accounting before cleanup; repeated cancellation and late results are ignored.
    pub fn cancel(&self) {
        if let Some(state) = &self.0 {
            state.finish(OutcomeStatus::UnclassifiedFailure);
        }
    }

    /// Ends accounting with a shared error type, such as
    /// [`ErrorType::Timeout`].
    ///
    /// Repeated cancellation and late results are ignored.
    pub fn cancel_with(&self, error_type: ErrorType) {
        if let Some(state) = &self.0 {
            state.finish(OutcomeStatus::from(error_type));
        }
    }
}

/// Receiver-local handling of messages received at the external boundary.
#[metric_set(
    name = "receiver.received",
    measurement_attributes = OptionalSignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ReceiverReceivedMetrics {
    /// Number of external messages whose receiver-local handling terminated.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

impl ReceiverReceivedMetrics {
    /// Records one external message when receiver-local handling terminates.
    #[inline]
    pub fn record(&mut self) {
        self.messages.inc();
    }
}

/// Optional payload-size accounting for received messages.
#[metric_set(
    name = "receiver.received",
    measurement_attributes = OptionalSignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ReceiverReceivedPayloadMetrics {
    /// Encoded application payload size observed before receiver decoding.
    #[metric(name = "payload.size", unit = "By")]
    payload_size: Counter<u64>,
}

impl ReceiverReceivedPayloadMetrics {
    /// Records the encoded application payload size for one received message.
    #[inline]
    pub fn record(&mut self, payload_size: u64) {
        self.payload_size.add(payload_size);
    }
}

/// Basic receiver-local processing duration, independent of signal and outcome.
#[metric_set(
    name = "receiver.processing",
    measurement_attributes = ErrorTypeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ReceiverProcessingBasicMetrics {
    /// Node-defined receiver-local processing time.
    #[metric(unit = "s")]
    duration: Mmsc,
}

/// Normal-resolution receiver-local processing duration.
#[metric_set(
    name = "receiver.processing",
    measurement_attributes = ErrorTypeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ReceiverProcessingNormalMetrics {
    /// Node-defined receiver-local processing time.
    ///
    /// Each receiver documents its stable start and end boundary. Downstream
    /// processing, batching wait, handoff wait, and Ack/Nack completion are
    /// excluded.
    #[metric(unit = "s")]
    duration: HistogramNormal,
}

/// Detailed-resolution receiver-local processing duration.
#[metric_set(
    name = "receiver.processing",
    measurement_attributes = ErrorTypeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ReceiverProcessingDetailedMetrics {
    /// Node-defined receiver-local processing time.
    #[metric(unit = "s")]
    duration: HistogramDetailed,
}

/// Receiver-local duration shared by message processing and source collection.
///
/// Callers gate registration and clock reads with `NODE_LOCAL_DURATION` and
/// document their operation boundary. One operation records one duration,
/// regardless of its signal classification or terminal outcome. Classified
/// failures and refusals add `error.type`.
#[derive(Debug)]
pub enum ReceiverProcessingMetricSet {
    /// Basic min/max/sum/count aggregation.
    Basic(MeasurementMetricSet<ReceiverProcessingBasicMetrics>),
    /// Normal-resolution exponential histogram aggregation.
    Normal(MeasurementMetricSet<ReceiverProcessingNormalMetrics>),
    /// Detailed-resolution exponential histogram aggregation.
    Detailed(MeasurementMetricSet<ReceiverProcessingDetailedMetrics>),
}

impl ReceiverProcessingMetricSet {
    /// Registers the receiver duration with its entity context and configured tier.
    #[must_use]
    pub fn register(registrar: &impl MetricSetRegistrar, tier: DistributionTier) -> Self {
        match tier {
            DistributionTier::Basic => {
                Self::Basic(ReceiverProcessingBasicMetrics::register(registrar))
            }
            DistributionTier::Normal => {
                Self::Normal(ReceiverProcessingNormalMetrics::register(registrar))
            }
            DistributionTier::Detailed => {
                Self::Detailed(ReceiverProcessingDetailedMetrics::register(registrar))
            }
        }
    }

    /// Records one locally completed operation, including failure or cancellation.
    ///
    /// Pass the error type of a classified failure or refusal, or `None` otherwise.
    pub fn record(&mut self, duration: Duration, error_type: Option<ErrorType>) {
        let value = duration.as_secs_f64();
        let attributes = ErrorTypeAttributes { error_type };
        match self {
            Self::Basic(metrics) => metrics.with(attributes).duration.record(value),
            Self::Normal(metrics) => metrics.with(attributes).duration.record(value),
            Self::Detailed(metrics) => metrics.with(attributes).duration.record(value),
        }
    }

    /// Reports pending durations, retaining them when the reporter is full.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        self.report_with_outcome(reporter).map(|_| ())
    }

    /// Reports pending durations and indicates whether they were deferred.
    pub fn report_with_outcome(
        &mut self,
        reporter: &mut MetricsReporter,
    ) -> Result<ReportOutcome, TelemetryError> {
        match self {
            Self::Basic(metrics) => reporter.report_measurement_with_outcome(metrics),
            Self::Normal(metrics) => reporter.report_measurement_with_outcome(metrics),
            Self::Detailed(metrics) => reporter.report_measurement_with_outcome(metrics),
        }
    }

    /// Takes recorded durations for terminal handoff without emitting empty intervals.
    #[must_use]
    pub fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        match self {
            Self::Basic(metrics) => metrics.terminal_snapshots(),
            Self::Normal(metrics) => metrics.terminal_snapshots(),
            Self::Detailed(metrics) => metrics.terminal_snapshots(),
        }
    }
}

/// Receiver-local processing state for one external message.
///
/// One external message may emit zero, one, or several PData messages. This
/// state owns the external-message observation; engine-managed `node.output`
/// metrics own the emitted PData observations.
#[derive(Debug)]
pub struct ReceiverProcessing {
    measure_duration: bool,
    payload_size: Option<u64>,
    accepts_payload_size: bool,
}

/// Operation error paired with its terminal status and optional receiver signal.
///
/// The status carries the outcome and, for errors classified with a
/// [`ErrorType`], the shared `error.type`.
#[derive(Debug)]
pub struct ErrorWithOutcome<E> {
    signal: Option<SignalType>,
    status: OutcomeStatus,
    error: E,
}

impl<E> From<E> for ErrorWithOutcome<E> {
    fn from(error: E) -> Self {
        Self {
            signal: None,
            status: OutcomeStatus::UnclassifiedFailure,
            error,
        }
    }
}

/// Completed receiver processing ready to be recorded.
#[derive(Debug)]
#[must_use = "completed receiver processing must be recorded"]
pub struct CompletedReceiverProcessing<T, E> {
    signal: Option<SignalType>,
    status: OutcomeStatus,
    duration: Option<Duration>,
    payload_size: Option<u64>,
    result: Result<T, E>,
}

/// Shared receiver metrics with node-interest-gated processing duration.
#[derive(Debug)]
pub struct ReceiverMetrics {
    received: Option<MeasurementMetricSet<ReceiverReceivedMetrics>>,
    payload: Option<MeasurementMetricSet<ReceiverReceivedPayloadMetrics>>,
    processing: Option<ReceiverProcessingMetricSet>,
    interests: Interests,
}

impl ReceiverMetrics {
    /// Registers only the shared receiver metric sets enabled by node policy.
    #[must_use]
    pub fn register(pipeline_ctx: &PipelineContext) -> Self {
        Self::register_with_distribution(
            pipeline_ctx,
            pipeline_ctx.node_interests(),
            pipeline_ctx.node_duration_distribution(),
        )
    }

    /// Registers only the shared receiver metric sets enabled by `interests`,
    /// with an entity-bound registrar and duration tier.
    #[must_use]
    pub fn register_with_distribution(
        registrar: &impl MetricSetRegistrar,
        interests: Interests,
        duration_distribution: DistributionTier,
    ) -> Self {
        Self {
            received: interests
                .contains(Interests::NODE_OUTPUT_METRICS)
                .then(|| ReceiverReceivedMetrics::register(registrar)),
            payload: interests
                .contains(Interests::NODE_SIZE)
                .then(|| ReceiverReceivedPayloadMetrics::register(registrar)),
            processing: interests
                .contains(Interests::NODE_LOCAL_DURATION)
                .then(|| ReceiverProcessingMetricSet::register(registrar, duration_distribution)),
            interests,
        }
    }

    /// Creates receiver-local processing instrumentation for one external message.
    ///
    /// Do not create one instance per emitted PData message when receiver work
    /// fans out, and do not merge several external messages into one instance
    /// when receiver work aggregates.
    #[must_use]
    pub fn processing(&self) -> ReceiverProcessing {
        ReceiverProcessing {
            measure_duration: self.interests.contains(Interests::NODE_LOCAL_DURATION),
            payload_size: None,
            accepts_payload_size: self.interests.contains(Interests::NODE_SIZE),
        }
    }

    /// Records one completed receiver processing observation.
    pub fn record<T, E>(&mut self, completed: CompletedReceiverProcessing<T, E>) -> Result<T, E> {
        if let Some(duration) = completed.duration {
            self.processing
                .as_mut()
                .expect("duration collection requires a registered receiver duration metric")
                .record(duration, completed.status.error_type());
        }
        let attributes = OptionalSignalStatusAttributes {
            signal: completed.signal,
            status: completed.status,
        };
        if let Some(received) = &mut self.received {
            received.with(attributes).record();
        }
        if let (Some(payload_size), Some(payload)) = (completed.payload_size, &mut self.payload) {
            payload.with(attributes).record(payload_size);
        }
        completed.result
    }

    /// Reports every touched shared receiver metric bucket.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        if let Some(received) = &mut self.received {
            reporter.report_measurement(received)?;
        }
        if let Some(payload) = &mut self.payload {
            reporter.report_measurement(payload)?;
        }
        if let Some(processing) = &mut self.processing {
            processing.report(reporter)?;
        }
        Ok(())
    }

    /// Takes every touched shared receiver metric bucket for terminal handoff.
    #[must_use]
    pub fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = Vec::new();
        if let Some(received) = &mut self.received {
            snapshots.extend(received.terminal_snapshots());
        }
        if let Some(payload) = &mut self.payload {
            snapshots.extend(payload.terminal_snapshots());
        }
        if let Some(processing) = &mut self.processing {
            snapshots.extend(processing.terminal_snapshots());
        }
        snapshots
    }
}

impl ReceiverProcessing {
    /// Classifies and returns an error from the processing closure as failed.
    ///
    /// Records no `error.type`. Prefer [`Self::error`] when the failure maps
    /// to a [`ErrorType`].
    pub fn failed<E>(&self, signal: SignalType, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: Some(signal),
            status: OutcomeStatus::UnclassifiedFailure,
            error,
        }
    }

    /// Classifies and returns an error from the processing closure as refused.
    ///
    /// Records no `error.type`. Prefer [`Self::error`] when the refusal maps
    /// to a [`ErrorType`]. Pass the returned error directly to `Err`.
    pub fn refused<E>(&self, signal: SignalType, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: Some(signal),
            status: OutcomeStatus::UnclassifiedRefusal,
            error,
        }
    }

    /// Classifies an error from the processing closure with a shared error type.
    ///
    /// The outcome follows [`ErrorType::outcome`]. Pass the returned
    /// error directly to `Err`.
    pub fn error<E>(
        &self,
        signal: SignalType,
        error_type: ErrorType,
        error: E,
    ) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: Some(signal),
            status: OutcomeStatus::from(error_type),
            error,
        }
    }

    /// Classifies an error that occurred before signal classification.
    ///
    /// Records `receiver.received.*` without a `signal` attribute, plus enabled
    /// processing duration. Use this, for example, when a request is refused
    /// by admission or authentication, or cannot be decoded far enough to
    /// identify its signal.
    pub fn unclassified_error<E>(&self, error_type: ErrorType, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: None,
            status: OutcomeStatus::from(error_type),
            error,
        }
    }

    /// Sets the encoded application payload size without evaluating it when disabled.
    pub fn set_payload_size_with(&mut self, payload_size: impl FnOnce() -> usize) {
        if self.accepts_payload_size {
            self.payload_size = Some(u64::try_from(payload_size()).unwrap_or(u64::MAX));
        }
    }

    /// Runs receiver-local processing and captures its terminal result.
    ///
    /// `Ok((signal, value))` records success. Return errors through
    /// [`Self::error`], [`Self::failed`], or [`Self::refused`] after signal
    /// classification. Errors without a signal, from [`Self::unclassified_error`]
    /// or a plain `Err(error)`, record `receiver.received.*` without `signal`.
    #[must_use = "the completed receiver processing observation must be recorded"]
    pub fn run<T, E>(
        mut self,
        work: impl FnOnce(&mut ReceiverProcessing) -> Result<(SignalType, T), ErrorWithOutcome<E>>,
    ) -> CompletedReceiverProcessing<T, E> {
        let started_at = self.measure_duration.then(Instant::now);
        let result = work(&mut self);
        let (signal, status, result) = match result {
            Ok((signal, value)) => (Some(signal), OutcomeStatus::Success, Ok(value)),
            Err(ErrorWithOutcome {
                signal,
                status,
                error,
            }) => (signal, status, Err(error)),
        };
        CompletedReceiverProcessing {
            signal,
            status,
            duration: started_at.map(|started_at| started_at.elapsed()),
            payload_size: self.payload_size,
            result,
        }
    }
}

/// Individual node-local delivery attempts from an exporter.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedMetrics {
    /// Number of node-local delivery attempts.
    ///
    /// Retries represented as shared attempts count again. This differs from
    /// `node.input.messages`, which counts PData messages entering the exporter.
    #[metric(unit = "{message}")]
    messages: Counter<u64>,
}

impl ExporterAttemptedMetrics {
    /// Records one export attempt.
    #[inline]
    pub fn record(&mut self) {
        self.messages.inc();
    }
}

/// Optional duration accounting for individual exporter attempts.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedDurationBasicMetrics {
    /// Time spent performing export attempts, including backend latency.
    #[metric(unit = "s")]
    duration: Mmsc,
}

/// Normal-resolution duration accounting for individual exporter attempts.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedDurationNormalMetrics {
    /// Time spent performing export attempts, including backend latency.
    #[metric(unit = "s")]
    duration: HistogramNormal,
}

/// Detailed-resolution duration accounting for individual exporter attempts.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedDurationDetailedMetrics {
    /// Time spent performing export attempts, including backend latency.
    #[metric(unit = "s")]
    duration: HistogramDetailed,
}

#[derive(Debug)]
enum ExporterAttemptedDurationMetricSet {
    Basic(MeasurementMetricSet<ExporterAttemptedDurationBasicMetrics>),
    Normal(MeasurementMetricSet<ExporterAttemptedDurationNormalMetrics>),
    Detailed(MeasurementMetricSet<ExporterAttemptedDurationDetailedMetrics>),
}

impl ExporterAttemptedDurationMetricSet {
    fn register(registrar: &impl MetricSetRegistrar, tier: DistributionTier) -> Self {
        match tier {
            DistributionTier::Basic => {
                Self::Basic(ExporterAttemptedDurationBasicMetrics::register(registrar))
            }
            DistributionTier::Normal => {
                Self::Normal(ExporterAttemptedDurationNormalMetrics::register(registrar))
            }
            DistributionTier::Detailed => Self::Detailed(
                ExporterAttemptedDurationDetailedMetrics::register(registrar),
            ),
        }
    }

    fn record(&mut self, attributes: SignalStatusAttributes, duration: Duration) {
        let value = duration.as_secs_f64();
        match self {
            Self::Basic(metrics) => metrics.with(attributes).duration.record(value),
            Self::Normal(metrics) => metrics.with(attributes).duration.record(value),
            Self::Detailed(metrics) => metrics.with(attributes).duration.record(value),
        }
    }

    fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        match self {
            Self::Basic(metrics) => reporter.report_measurement(metrics),
            Self::Normal(metrics) => reporter.report_measurement(metrics),
            Self::Detailed(metrics) => reporter.report_measurement(metrics),
        }
    }

    fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        match self {
            Self::Basic(metrics) => metrics.terminal_snapshots(),
            Self::Normal(metrics) => metrics.terminal_snapshots(),
            Self::Detailed(metrics) => metrics.terminal_snapshots(),
        }
    }
}

/// Optional payload-size accounting for individual exporter attempts.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedPayloadMetrics {
    /// Encoded application payload size produced or submitted across export attempts.
    #[metric(name = "payload.size", unit = "By")]
    payload_size: Counter<u64>,
}

impl ExporterAttemptedPayloadMetrics {
    /// Records the encoded application payload size for one export attempt.
    #[inline]
    pub fn record(&mut self, payload_size: u64) {
        self.payload_size.add(payload_size);
    }
}

/// Optional item accounting for individual exporter attempts.
#[metric_set(
    name = "exporter.attempted",
    measurement_attributes = SignalStatusAttributes
)]
#[derive(Debug, Default, Clone)]
struct ExporterAttemptedItemsMetrics {
    /// Number of signal items handled across export attempts.
    #[metric(unit = "{item}")]
    items: Counter<u64>,
}

impl ExporterAttemptedItemsMetrics {
    /// Records the item count for one export attempt.
    #[inline]
    pub fn record(&mut self, items: u64) {
        self.items.add(items);
    }
}

/// Prepared instrumentation for one node-local export attempt.
///
/// An attempt usually owns one external submission, but it can terminate
/// during preparation or as a successful no-op. Fan-out creates one attempt
/// per external submission; aggregation creates one attempt per external
/// batch. Retries represented as shared attempts create new attempts.
#[derive(Debug)]
pub struct ExporterAttempt {
    signal: SignalType,
    started_at: Option<Instant>,
    items: Option<u64>,
    accepts_item_count: bool,
    payload_size: Option<u64>,
    accepts_payload_size: bool,
}

/// Completed exporter attempt ready to be recorded.
#[derive(Debug)]
#[must_use = "completed exporter attempts must be recorded"]
pub struct CompletedExporterAttempt<T, E> {
    signal: SignalType,
    status: OutcomeStatus,
    duration: Option<Duration>,
    payload_size: Option<u64>,
    items: Option<u64>,
    result: Result<T, E>,
}

/// Shared exporter attempt metrics with node-interest-gated optional measurements.
#[derive(Debug)]
pub struct ExporterMetrics {
    attempted: Option<MeasurementMetricSet<ExporterAttemptedMetrics>>,
    duration: Option<ExporterAttemptedDurationMetricSet>,
    payload: Option<MeasurementMetricSet<ExporterAttemptedPayloadMetrics>>,
    items: Option<MeasurementMetricSet<ExporterAttemptedItemsMetrics>>,
    interests: Interests,
}

impl ExporterMetrics {
    /// Registers only the shared exporter metric sets enabled by node policy.
    #[must_use]
    pub fn register(pipeline_ctx: &PipelineContext) -> Self {
        let interests = pipeline_ctx.node_interests();
        Self::register_with_distribution(
            pipeline_ctx,
            interests,
            pipeline_ctx.node_duration_distribution(),
        )
    }

    /// Registers only the shared exporter metric sets enabled by `interests`,
    /// with an entity-bound registrar and duration tier.
    #[must_use]
    pub fn register_with_distribution(
        registrar: &impl MetricSetRegistrar,
        interests: Interests,
        duration_distribution: DistributionTier,
    ) -> Self {
        Self {
            attempted: interests
                .contains(Interests::NODE_INPUT_METRICS)
                .then(|| ExporterAttemptedMetrics::register(registrar)),
            duration: interests.contains(Interests::NODE_LOCAL_DURATION).then(|| {
                ExporterAttemptedDurationMetricSet::register(registrar, duration_distribution)
            }),
            payload: interests
                .contains(Interests::NODE_SIZE)
                .then(|| ExporterAttemptedPayloadMetrics::register(registrar)),
            items: interests
                .contains(Interests::NODE_ITEM_COUNTS)
                .then(|| ExporterAttemptedItemsMetrics::register(registrar)),
            interests,
        }
    }

    /// Starts instrumentation for one node-local export attempt.
    ///
    /// Start before preparation owned by this attempt. Shared preparation that
    /// precedes discovery of fan-out submissions requires separate
    /// node-specific telemetry. A retry represented as a shared attempt starts
    /// a new attempt with a fresh timing origin.
    #[must_use]
    pub fn attempt(&self, signal: SignalType) -> ExporterAttempt {
        ExporterAttempt {
            signal,
            started_at: self
                .interests
                .contains(Interests::NODE_LOCAL_DURATION)
                .then(Instant::now),
            items: None,
            accepts_item_count: self.interests.contains(Interests::NODE_ITEM_COUNTS),
            payload_size: None,
            accepts_payload_size: self.interests.contains(Interests::NODE_SIZE),
        }
    }

    /// Records one completed exporter attempt.
    pub fn record<T, E>(&mut self, completed: CompletedExporterAttempt<T, E>) -> Result<T, E> {
        let attributes = SignalStatusAttributes {
            signal: completed.signal,
            status: completed.status,
        };
        if let Some(attempted) = &mut self.attempted {
            attempted.with(attributes).record();
        }
        if let Some(duration) = completed.duration {
            self.duration
                .as_mut()
                .expect("duration collection requires a registered exporter duration metric")
                .record(attributes, duration);
        }
        if let (Some(payload_size), Some(payload)) = (completed.payload_size, &mut self.payload) {
            payload.with(attributes).record(payload_size);
        }
        if let (Some(item_count), Some(items)) = (completed.items, &mut self.items) {
            items.with(attributes).record(item_count);
        }
        completed.result
    }

    /// Reports every touched shared exporter metric bucket.
    pub fn report(&mut self, reporter: &mut MetricsReporter) -> Result<(), TelemetryError> {
        if let Some(attempted) = &mut self.attempted {
            reporter.report_measurement(attempted)?;
        }
        if let Some(duration) = &mut self.duration {
            duration.report(reporter)?;
        }
        if let Some(payload) = &mut self.payload {
            reporter.report_measurement(payload)?;
        }
        if let Some(items) = &mut self.items {
            reporter.report_measurement(items)?;
        }
        Ok(())
    }

    /// Takes every touched shared exporter metric bucket for terminal handoff.
    #[must_use]
    pub fn terminal_snapshots(&mut self) -> Vec<MetricSetSnapshot> {
        let mut snapshots = Vec::new();
        if let Some(attempted) = &mut self.attempted {
            snapshots.extend(attempted.terminal_snapshots());
        }
        if let Some(duration) = &mut self.duration {
            snapshots.extend(duration.terminal_snapshots());
        }
        if let Some(payload) = &mut self.payload {
            snapshots.extend(payload.terminal_snapshots());
        }
        if let Some(items) = &mut self.items {
            snapshots.extend(items.terminal_snapshots());
        }
        snapshots
    }
}

impl ExporterAttempt {
    pub(crate) const fn signal(&self) -> SignalType {
        self.signal
    }

    /// Classifies and returns an error from the attempt closure as failed.
    ///
    /// Records no `error.type`. Prefer [`Self::error`] when the failure maps
    /// to a [`ErrorType`].
    pub fn failed<E>(&self, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: None,
            status: OutcomeStatus::UnclassifiedFailure,
            error,
        }
    }

    /// Classifies and returns an error from the attempt closure as refused.
    ///
    /// Records no `error.type`. Prefer [`Self::error`] when the refusal maps
    /// to a [`ErrorType`]. Pass the returned error directly to `Err`.
    /// Other errors are classified as failures, while successful results are
    /// classified as successes.
    pub fn refused<E>(&self, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: None,
            status: OutcomeStatus::UnclassifiedRefusal,
            error,
        }
    }

    /// Classifies an error from the attempt closure with a shared error type.
    ///
    /// The outcome follows [`ErrorType::outcome`]: refused only when
    /// the destination, downstream pipeline, or a policy said no. Pass the
    /// returned error directly to `Err`.
    pub fn error<E>(&self, error_type: ErrorType, error: E) -> ErrorWithOutcome<E> {
        ErrorWithOutcome {
            signal: None,
            status: OutcomeStatus::from(error_type),
            error,
        }
    }

    /// Sets the signal item count without evaluating it when disabled.
    pub fn set_item_count_with(&mut self, item_count: impl FnOnce() -> u64) {
        if self.accepts_item_count {
            self.items = Some(item_count());
        }
    }

    /// Sets the encoded application payload size without evaluating it when disabled.
    pub fn set_payload_size_with(&mut self, payload_size: impl FnOnce() -> usize) {
        if self.accepts_payload_size {
            self.payload_size = Some(u64::try_from(payload_size()).unwrap_or(u64::MAX));
        }
    }

    /// Runs async work and completes the attempt from its terminal result.
    ///
    /// `Ok(value)` records success. Return errors through [`Self::error`],
    /// [`Self::failed`], or [`Self::refused`] to classify their terminal outcome.
    ///
    /// Use [`Self::complete`] instead when the operation is driven externally
    /// and its terminal result is already available.
    #[must_use = "the completed exporter attempt must be recorded"]
    pub async fn run<T, E>(
        mut self,
        work: impl AsyncFnOnce(&mut ExporterAttempt) -> Result<T, ErrorWithOutcome<E>>,
    ) -> CompletedExporterAttempt<T, E> {
        let result = work(&mut self).await;
        self.complete(result)
    }

    /// Completes an attempt from a terminal result produced by externally
    /// managed control flow.
    ///
    /// This preserves timing from when the attempt was created. Prefer
    /// [`Self::run`] when this attempt can directly own and await the operation.
    #[must_use = "the completed exporter attempt must be recorded"]
    pub fn complete<T, E>(
        self,
        result: Result<T, ErrorWithOutcome<E>>,
    ) -> CompletedExporterAttempt<T, E> {
        let (status, result) = match result {
            Ok(value) => (OutcomeStatus::Success, Ok(value)),
            Err(ErrorWithOutcome { status, error, .. }) => (status, Err(error)),
        };
        CompletedExporterAttempt {
            signal: self.signal,
            status,
            duration: self.started_at.map(|started_at| started_at.elapsed()),
            payload_size: self.payload_size,
            items: self.items,
            result,
        }
    }
}

/// Completed export operations.
///
/// This set will be deprecated after exporters migrate to
/// the shared exporter attempt metrics and node-input terminal accounting.
#[metric_set(
    name = "exporter.exports",
    measurement_attributes = SignalOutcomeAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ExporterExportMetrics {
    /// Number of messages whose export reached a terminal outcome.
    #[metric(unit = "{message}")]
    pub messages: Counter<u64>,
    /// Time from dequeuing PData through its terminal local or backend export result.
    /// Ack/Nack notification time is excluded.
    #[metric(name = "duration", unit = "s")]
    pub duration_seconds: HistogramNormal,
}

impl ExporterExportMetrics {
    /// Records one terminal export outcome and its end-to-end duration.
    #[inline]
    pub fn record(&mut self, duration: Duration) {
        self.messages.inc();
        self.duration_seconds.record(duration.as_secs_f64());
    }
}

/// Lifecycle and wire bytes for messages admitted by a receiver.
///
/// This set will be deprecated after receivers migrate to the shared receiver metrics.
#[metric_set(
    name = "receiver.messages",
    measurement_attributes = SignalAttributes
)]
#[derive(Debug, Default, Clone)]
pub struct ReceiverMessageMetrics {
    /// Number of decoded messages admitted to the pipeline send path.
    #[metric(unit = "{message}")]
    pub started: Counter<u64>,
    /// Number of admitted messages whose receiver work terminated.
    #[metric(unit = "{message}")]
    pub completed: Counter<u64>,
    /// Encoded transport payload bytes admitted to the pipeline send path.
    #[metric(unit = "By")]
    pub bytes: Counter<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::testing::{
        test_pipeline_ctx_with_interests,
        test_pipeline_ctx_with_interests_and_duration_distribution,
    };
    use otel_arrow_dfe_telemetry::common_attributes::Outcome;
    use otel_arrow_dfe_telemetry::descriptor::Instrument;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::cell::Cell;

    /// Scenario: Success and guard-drop failure occur under every count/duration policy and distribution tier.
    /// Guarantees: Only enabled sets emit, attempts count once, and duration has neither signal nor outcome.
    #[tokio::test(start_paused = true)]
    async fn pull_policy_controls_counts_duration_and_distribution() {
        for tier in [
            DistributionTier::Basic,
            DistributionTier::Normal,
            DistributionTier::Detailed,
        ] {
            for interests in [
                Interests::empty(),
                Interests::NODE_OUTPUT_METRICS,
                Interests::NODE_LOCAL_DURATION,
                Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
            ] {
                let (pipeline, _registry) =
                    test_pipeline_ctx_with_interests_and_duration_distribution(interests, tier);
                let mut metrics = ReceiverPullMetrics::register(&pipeline);
                let success = metrics.processing();
                tokio::time::sleep(Duration::from_millis(20)).await;
                success.success();
                let failure = metrics.processing();
                tokio::time::sleep(Duration::from_millis(30)).await;
                drop(failure);
                let snapshots = metrics.terminal_snapshots();
                assert_eq!(
                    snapshots.len(),
                    2 * usize::from(interests.contains(Interests::NODE_OUTPUT_METRICS))
                        + usize::from(interests.contains(Interests::NODE_LOCAL_DURATION)),
                    "{interests:?}, {tier:?}"
                );
                for snapshot in snapshots {
                    assert_eq!(snapshot.measurement_attribute_value("signal"), None);
                    match &snapshot.get_metrics()[0] {
                        MetricValue::U64(value) => {
                            assert_eq!(*value, 1);
                            assert!(matches!(
                                snapshot.measurement_attribute_value("outcome"),
                                Some("success" | "failure")
                            ));
                        }
                        MetricValue::Distribution(value) => {
                            assert_eq!(value.summary(), (2, 0.05, 0.02, 0.03));
                            assert_eq!(snapshot.measurement_attribute_value("outcome"), None);
                            let expected = match tier {
                                DistributionTier::Basic => Instrument::Mmsc,
                                _ => Instrument::ExponentialHistogram,
                            };
                            assert_eq!(snapshot.descriptor().metrics[0].instrument, expected);
                        }
                        _ => panic!("pull counter or duration"),
                    }
                }
                assert!(metrics.terminal_snapshots().is_empty());
            }
        }
    }

    /// Scenario: Async collection succeeds, fails, cancels before cleanup, or is dropped while pending.
    /// Guarantees: The closure result is preserved, every attempt records once, and cleanup time is excluded.
    #[tokio::test(start_paused = true)]
    async fn pull_run_records_results_cancellation_and_dropped_futures() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        let result = metrics
            .processing()
            .run(async |_| {
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok::<_, ErrorWithOutcome<&str>>("collected")
            })
            .await;
        assert_eq!(result, Ok("collected"));
        let result = metrics
            .processing()
            .run(async |_| {
                tokio::time::sleep(Duration::from_secs(2)).await;
                Err::<(), _>("source failed".into())
            })
            .await;
        assert_eq!(result, Err("source failed"));
        let result = metrics
            .processing()
            .run(async |attempt| {
                tokio::time::sleep(Duration::from_secs(3)).await;
                attempt.cancellation_handle().cancel();
                tokio::time::sleep(Duration::from_secs(10)).await;
                Err::<(), _>("cancelled".into())
            })
            .await;
        assert_eq!(result, Err("cancelled"));
        let mut pending = Box::pin(
            metrics
                .processing()
                .run(async |_| std::future::pending::<Result<(), ErrorWithOutcome<&str>>>().await),
        );
        assert!(futures::poll!(&mut pending).is_pending());
        tokio::time::sleep(Duration::from_secs(4)).await;
        drop(pending);
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 3);
        for snapshot in snapshots {
            match &snapshot.get_metrics()[0] {
                MetricValue::U64(value) => {
                    let expected = match snapshot.measurement_attribute_value("outcome") {
                        Some("success") => 1,
                        Some("failure") => 3,
                        other => panic!("unexpected pull outcome: {other:?}"),
                    };
                    assert_eq!(*value, expected);
                }
                MetricValue::Distribution(value) => {
                    assert_eq!(value.summary(), (4, 10.0, 1.0, 4.0));
                }
                _ => panic!("pull counter or duration"),
            }
        }
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: Two pulls overlap; one is cancelled, then its late result and stale handle outlive a newer pull.
    /// Guarantees: Each attempt terminates once, cancellation excludes cleanup, and reports do not end active pulls.
    #[tokio::test(start_paused = true)]
    async fn pull_cancellation_is_attempt_scoped_and_excludes_cleanup() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        let cancelled = metrics.processing();
        let cancellation = cancelled.cancellation_handle();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let overlapping = metrics.processing();
        tokio::time::sleep(Duration::from_millis(10)).await;
        cancellation.cancel();
        cancellation.clone().cancel();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(4);
        metrics
            .report(&mut reporter)
            .expect("report cancelled pull");
        let snapshots: Vec<_> = receiver.try_iter().collect();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            snapshots[0].measurement_attribute_value("outcome"),
            Some("failure")
        );
        assert_eq!(snapshots[0].get_metrics()[0].to_u64_lossy(), 1);
        let MetricValue::Distribution(duration) = &snapshots[1].get_metrics()[0] else {
            panic!("cancelled pull duration");
        };
        assert_eq!(duration.summary(), (1, 0.02, 0.02, 0.02));
        tokio::time::sleep(Duration::from_secs(1)).await;
        overlapping.success();
        let newer = metrics.processing();
        cancelled.success();
        cancellation.cancel();
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2, "only the overlapping success completed");
        assert_eq!(
            snapshots[0].measurement_attribute_value("outcome"),
            Some("success")
        );
        assert_eq!(snapshots[0].get_metrics()[0].to_u64_lossy(), 1);
        let MetricValue::Distribution(duration) = &snapshots[1].get_metrics()[0] else {
            panic!("overlapping pull duration");
        };
        assert_eq!(duration.summary(), (1, 1.01, 1.01, 1.01));
        drop(newer);
        cancellation.cancel();
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2, "new pull failed independently");
        assert_eq!(
            snapshots[0].measurement_attribute_value("outcome"),
            Some("failure")
        );
        assert_eq!(snapshots[0].get_metrics()[0].to_u64_lossy(), 1);
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: Shutdown completes, cancels, or drops every outstanding attempt before capturing final snapshots.
    /// Guarantees: The final batch contains every attempt's count and duration, and later guard cleanup cannot add unexported observations.
    #[tokio::test(start_paused = true)]
    async fn pull_shutdown_finishes_attempts_before_terminal_snapshots() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        let completed = metrics.processing();
        let cancelled = metrics.processing();
        let cancellation = cancelled.cancellation_handle();
        let abandoned = metrics.processing();
        let mut pending = Box::pin(
            metrics
                .processing()
                .run(async |_| std::future::pending::<Result<(), ErrorWithOutcome<()>>>().await),
        );
        assert!(futures::poll!(&mut pending).is_pending());
        tokio::time::advance(Duration::from_secs(1)).await;

        let snapshots = {
            completed.success();
            cancellation.cancel();
            drop(abandoned);
            drop(pending);
            metrics.terminal_snapshots()
        };
        assert_eq!(snapshots.len(), 3);
        for snapshot in snapshots {
            match &snapshot.get_metrics()[0] {
                MetricValue::U64(value) => {
                    let expected = match snapshot.measurement_attribute_value("outcome") {
                        Some("success") => 1,
                        Some("failure") => 3,
                        other => panic!("unexpected pull outcome: {other:?}"),
                    };
                    assert_eq!(*value, expected);
                }
                MetricValue::Distribution(value) => {
                    assert_eq!(value.summary(), (4, 4.0, 1.0, 1.0));
                }
                _ => panic!("pull counter or duration"),
            }
        }

        tokio::time::advance(Duration::from_secs(10)).await;
        cancelled.success();
        cancellation.cancel();
        assert!(
            metrics.terminal_snapshots().is_empty(),
            "cleanup after the final handoff must not leave new observations"
        );
    }

    /// Scenario: A periodic report fills its channel with the attempt counter before duration can be sent.
    /// Guarantees: Deferred duration survives until capacity is available, without repeating accepted counters.
    #[test]
    fn pull_reporting_retains_deferred_deltas() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        metrics.processing().success();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(1);
        metrics.report(&mut reporter).expect("counter accepted");
        let counter = receiver.try_recv().expect("attempt count");
        assert_eq!(counter.descriptor().name, "receiver.pulled");
        metrics.report(&mut reporter).expect("duration accepted");
        let duration = receiver.try_recv().expect("deferred duration");
        assert_eq!(duration.descriptor().name, "receiver.processing");
        let MetricValue::Distribution(value) = &duration.get_metrics()[0] else {
            panic!("processing duration");
        };
        assert_eq!(value.summary().0, 1);
        metrics.report(&mut reporter).expect("empty report");
        assert!(receiver.is_empty(), "accepted deltas must not repeat");
    }

    /// Scenario: The metrics channel closes before a completed attempt is reported.
    /// Guarantees: Reporting returns an explicit error and retains both deltas for terminal handoff.
    #[test]
    fn pull_reporting_preserves_deltas_on_closed_channel() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        metrics.processing().success();
        let (receiver, mut reporter) = MetricsReporter::create_new_and_receiver(1);
        drop(receiver);
        assert!(matches!(
            metrics.report(&mut reporter),
            Err(TelemetryError::MetricsChannelClosed)
        ));
        assert_eq!(metrics.terminal_snapshots().len(), 2);
    }

    /// Scenario: Collection attempts terminate with different outcomes before any signal is known.
    /// Guarantees: Reporting preserves disjoint outcome counts without a signal dimension and drains each bucket once.
    #[test]
    fn receiver_pulled_attempts_report_disjoint_outcomes() {
        let (pipeline_ctx, _registry) = test_pipeline_ctx_with_interests(Interests::empty());
        let mut metrics = ReceiverPulledMetrics::register(&pipeline_ctx);
        let outcomes = [
            (OutcomeStatus::Success, "success", 2),
            (OutcomeStatus::UnclassifiedFailure, "failure", 3),
        ];
        for (status, _, count) in outcomes {
            let attributes = StatusAttributes { status };
            metrics.with(attributes).attempts.add(count);
            metrics.with(attributes).attempts.inc();
        }

        let (rx, mut reporter) = MetricsReporter::create_new_and_receiver(4);
        reporter
            .report_measurement(&mut metrics)
            .expect("report attempts");
        let snapshots: Vec<_> = rx.try_iter().collect();
        assert_eq!(snapshots.len(), outcomes.len());
        for (_, wire_outcome, count) in outcomes {
            let snapshot = snapshots
                .iter()
                .find(|snapshot| {
                    snapshot.measurement_attribute_value("outcome") == Some(wire_outcome)
                })
                .expect("recorded outcome");
            assert_eq!(snapshot.descriptor().name, "receiver.pulled");
            assert_eq!(snapshot.measurement_attribute_value("signal"), None);
            let descriptor = &snapshot.descriptor().metrics[0];
            assert_eq!(descriptor.name, "attempts");
            assert_eq!(descriptor.unit, "{attempt}");
            assert_eq!(snapshot.get_metrics()[0].to_u64_lossy(), count + 1);
        }
        assert!(metrics.terminal_snapshots().is_empty());
    }

    fn new_attempted_metrics() -> MeasurementMetricSet<ExporterAttemptedMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ExporterAttemptedMetrics::register(&pipeline_ctx)
    }

    fn new_attempted_items_metrics() -> MeasurementMetricSet<ExporterAttemptedItemsMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ExporterAttemptedItemsMetrics::register(&pipeline_ctx)
    }

    fn new_attempted_duration_metrics(
        tier: DistributionTier,
    ) -> ExporterAttemptedDurationMetricSet {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ExporterAttemptedDurationMetricSet::register(&pipeline_ctx, tier)
    }

    fn new_attempted_payload_metrics() -> MeasurementMetricSet<ExporterAttemptedPayloadMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ExporterAttemptedPayloadMetrics::register(&pipeline_ctx)
    }

    fn new_received_metrics() -> MeasurementMetricSet<ReceiverReceivedMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ReceiverReceivedMetrics::register(&pipeline_ctx)
    }

    fn new_received_payload_metrics() -> MeasurementMetricSet<ReceiverReceivedPayloadMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ReceiverReceivedPayloadMetrics::register(&pipeline_ctx)
    }

    fn new_processing_metrics(tier: DistributionTier) -> ReceiverProcessingMetricSet {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ReceiverProcessingMetricSet::register(&pipeline_ctx, tier)
    }

    fn new_receiver_duration_metrics(tier: DistributionTier) -> ReceiverMetrics {
        let (pipeline_ctx, _registry) = test_pipeline_ctx_with_interests_and_duration_distribution(
            Interests::NODE_LOCAL_DURATION,
            tier,
        );
        ReceiverMetrics::register(&pipeline_ctx)
    }

    fn new_exporter_duration_metrics(tier: DistributionTier) -> ExporterMetrics {
        let (pipeline_ctx, _registry) = test_pipeline_ctx_with_interests_and_duration_distribution(
            Interests::NODE_LOCAL_DURATION,
            tier,
        );
        ExporterMetrics::register(&pipeline_ctx)
    }

    fn new_export_metrics() -> MeasurementMetricSet<ExporterExportMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ExporterExportMetrics::register(&pipeline_ctx)
    }

    fn new_receiver_metrics() -> MeasurementMetricSet<ReceiverMessageMetrics> {
        let registry = TelemetryRegistryHandle::new();
        let controller = ControllerContext::new(registry);
        let pipeline_ctx =
            controller.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        ReceiverMessageMetrics::register(&pipeline_ctx)
    }

    /// Scenario: Shared receiver and exporter sets produce boundary snapshots.
    /// Guarantees: Metric namespaces, units, and bounded dimensions match the external-boundary contract.
    #[test]
    fn external_boundary_metric_descriptors_are_stable() {
        let mut received = new_received_metrics();
        received
            .with(OptionalSignalStatusAttributes {
                signal: Some(SignalType::Metrics),
                status: OutcomeStatus::Success,
            })
            .record();
        let received_snapshot = received
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("received snapshot");
        assert_eq!(received_snapshot.descriptor().name, "receiver.received");
        assert_eq!(
            received_snapshot.measurement_attribute_value("signal"),
            Some("metrics")
        );
        assert_eq!(
            received_snapshot.measurement_attribute_value("outcome"),
            Some("success")
        );
        assert!(
            received_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "messages" && metric.unit == "{message}")
        );
        assert!(
            received_snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "payload.size")
        );
        assert!(
            received_snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "duration")
        );

        let mut received_payload = new_received_payload_metrics();
        received_payload
            .with(OptionalSignalStatusAttributes {
                signal: Some(SignalType::Metrics),
                status: OutcomeStatus::Success,
            })
            .record(64);
        let received_payload_snapshot = received_payload
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("received payload snapshot");
        assert_eq!(
            received_payload_snapshot.descriptor().name,
            "receiver.received"
        );
        assert!(
            received_payload_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "payload.size" && metric.unit == "By")
        );

        let mut processing = new_processing_metrics(DistributionTier::Normal);
        processing.record(Duration::from_millis(10), None);
        let processing_snapshot = processing
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("processing snapshot");
        assert_eq!(processing_snapshot.descriptor().name, "receiver.processing");
        assert_eq!(
            processing_snapshot.measurement_attribute_value("signal"),
            None
        );
        assert_eq!(
            processing_snapshot.measurement_attribute_value("outcome"),
            None
        );
        assert!(
            processing_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "duration" && metric.unit == "s")
        );

        let mut attempted = new_attempted_metrics();
        attempted
            .with(SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::Success,
            })
            .record();
        let attempted_snapshot = attempted
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("attempted snapshot");
        assert_eq!(attempted_snapshot.descriptor().name, "exporter.attempted");
        assert_eq!(
            attempted_snapshot.measurement_attribute_value("signal"),
            Some("logs")
        );
        assert_eq!(
            attempted_snapshot.measurement_attribute_value("outcome"),
            Some("success")
        );
        assert!(
            attempted_snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "items")
        );
        assert!(
            attempted_snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "payload.size")
        );
        assert!(
            attempted_snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "duration")
        );

        let mut attempted_duration = new_attempted_duration_metrics(DistributionTier::Normal);
        attempted_duration.record(
            SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::Success,
            },
            Duration::from_millis(20),
        );
        let attempted_duration_snapshot = attempted_duration
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("attempted duration snapshot");
        assert_eq!(
            attempted_duration_snapshot.descriptor().name,
            "exporter.attempted"
        );
        assert!(
            attempted_duration_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "duration" && metric.unit == "s")
        );

        let mut attempted_payload = new_attempted_payload_metrics();
        attempted_payload
            .with(SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::Success,
            })
            .record(96);
        let attempted_payload_snapshot = attempted_payload
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("attempted payload snapshot");
        assert_eq!(
            attempted_payload_snapshot.descriptor().name,
            "exporter.attempted"
        );
        assert!(
            attempted_payload_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "payload.size" && metric.unit == "By")
        );

        let mut attempted_items = new_attempted_items_metrics();
        attempted_items
            .with(SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::Success,
            })
            .record(2);
        let attempted_items_snapshot = attempted_items
            .terminal_snapshots()
            .into_iter()
            .next()
            .expect("attempted items snapshot");
        assert_eq!(
            attempted_items_snapshot.descriptor().name,
            "exporter.attempted"
        );
        assert!(
            attempted_items_snapshot
                .descriptor()
                .metrics
                .iter()
                .any(|metric| metric.name == "items" && metric.unit == "{item}")
        );
    }

    /// Scenario: Shared receiver and exporter duration metrics use every configured distribution tier.
    /// Guarantees: Basic emits MMSC while normal and detailed emit matching exponential-histogram values with identical summaries.
    #[test]
    fn boundary_duration_distribution_selects_matching_instruments() {
        for (tier, expected_instrument, expected_tier) in [
            (DistributionTier::Basic, Instrument::Mmsc, "basic"),
            (
                DistributionTier::Normal,
                Instrument::ExponentialHistogram,
                "normal",
            ),
            (
                DistributionTier::Detailed,
                Instrument::ExponentialHistogram,
                "detailed",
            ),
        ] {
            let mut receiver = new_receiver_duration_metrics(tier);
            receiver
                .processing
                .as_mut()
                .expect("receiver duration metric")
                .record(Duration::from_millis(1250), None);
            let processing_snapshot = receiver
                .terminal_snapshots()
                .into_iter()
                .next()
                .expect("processing duration snapshot");
            assert_eq!(
                processing_snapshot.descriptor().metrics[0].instrument,
                expected_instrument,
                "receiver tier: {tier:?}"
            );
            let [MetricValue::Distribution(processing_value)] = processing_snapshot.get_metrics()
            else {
                panic!("expected receiver distribution value");
            };
            assert_eq!(processing_value.tier_name(), expected_tier);
            assert_eq!(processing_value.summary(), (1, 1.25, 1.25, 1.25));
            assert_eq!(
                processing_snapshot.measurement_attribute_value("signal"),
                None
            );
            assert_eq!(
                processing_snapshot.measurement_attribute_value("outcome"),
                None
            );
            assert!(receiver.terminal_snapshots().is_empty());

            let mut exporter = new_exporter_duration_metrics(tier);
            exporter
                .duration
                .as_mut()
                .expect("exporter duration metric")
                .record(
                    SignalStatusAttributes {
                        signal: SignalType::Logs,
                        status: OutcomeStatus::Success,
                    },
                    Duration::from_millis(2750),
                );
            let attempted_snapshot = exporter
                .terminal_snapshots()
                .into_iter()
                .next()
                .expect("attempted duration snapshot");
            assert_eq!(
                attempted_snapshot.descriptor().metrics[0].instrument,
                expected_instrument,
                "exporter tier: {tier:?}"
            );
            let [MetricValue::Distribution(attempted_value)] = attempted_snapshot.get_metrics()
            else {
                panic!("expected exporter distribution value");
            };
            assert_eq!(attempted_value.tier_name(), expected_tier);
            assert_eq!(attempted_value.summary(), (1, 2.75, 2.75, 2.75));
        }
    }

    /// Scenario: Detailed duration aggregation is selected while local duration telemetry is disabled.
    /// Guarantees: Receiver and exporter duration metric sets are not registered or allocated.
    #[test]
    fn disabled_duration_does_not_allocate_selected_distribution() {
        let (pipeline_ctx, _registry) = test_pipeline_ctx_with_interests_and_duration_distribution(
            Interests::empty(),
            DistributionTier::Detailed,
        );

        let receiver = ReceiverMetrics::register(&pipeline_ctx);
        assert!(receiver.processing.is_none());

        let entity_bound_receiver = ReceiverMetrics::register_with_distribution(
            &pipeline_ctx,
            Interests::empty(),
            DistributionTier::Detailed,
        );
        assert!(entity_bound_receiver.processing.is_none());

        let exporter = ExporterMetrics::register(&pipeline_ctx);
        assert!(exporter.duration.is_none());
    }

    /// Scenario: all exporter measurements are disabled for one node.
    /// Guarantees: item inspection, message counting, clock timing, and payload-size snapshots are skipped.
    #[tokio::test]
    async fn exporter_helper_skips_disabled_optional_measurements() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::empty());
        let mut metrics = ExporterMetrics::register(&pipeline_ctx);
        let item_count_called = Cell::new(false);
        let payload_size_called = Cell::new(false);

        let completed = metrics
            .attempt(SignalType::Logs)
            .run(async |attempt| {
                attempt.set_item_count_with(|| {
                    item_count_called.set(true);
                    5
                });
                attempt.set_payload_size_with(|| {
                    payload_size_called.set(true);
                    128
                });
                Ok::<(), ErrorWithOutcome<()>>(())
            })
            .await;
        metrics.record(completed).expect("attempt succeeds");

        assert!(!item_count_called.get());
        assert!(!payload_size_called.get());
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: All optional exporter measurements are enabled for one node.
    /// Guarantees: One attempt records duration, encoded payload size, and lazily counted items under the same signal and outcome.
    #[tokio::test]
    async fn exporter_helper_records_enabled_optional_measurements() {
        let interests = Interests::NODE_INPUT_METRICS
            | Interests::NODE_LOCAL_DURATION
            | Interests::NODE_ITEM_COUNTS
            | Interests::NODE_SIZE;
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(interests);
        let mut metrics = ExporterMetrics::register(&pipeline_ctx);
        let item_count_called = Cell::new(false);
        let payload_size_called = Cell::new(false);

        let completed = metrics
            .attempt(SignalType::Metrics)
            .run(async |attempt| {
                attempt.set_item_count_with(|| {
                    item_count_called.set(true);
                    5
                });
                attempt.set_payload_size_with(|| {
                    payload_size_called.set(true);
                    128
                });
                Err::<(), _>(attempt.failed("export failed"))
            })
            .await;
        assert!(metrics.record(completed).is_err());

        assert!(item_count_called.get());
        assert!(payload_size_called.get());
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 4);
        for metric_name in ["messages", "duration", "payload.size", "items"] {
            assert!(snapshots.iter().any(|snapshot| {
                snapshot.descriptor().name == "exporter.attempted"
                    && snapshot.measurement_attribute_value("signal") == Some("metrics")
                    && snapshot.measurement_attribute_value("outcome") == Some("failure")
                    && snapshot
                        .descriptor()
                        .metrics
                        .iter()
                        .any(|metric| metric.name == metric_name)
            }));
        }
    }

    /// Scenario: all receiver measurements are disabled for one node.
    /// Guarantees: message counting, clock timing, and payload-size snapshots are skipped.
    #[test]
    fn receiver_helper_skips_disabled_optional_measurements() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::empty());
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);
        let payload_size_called = Cell::new(false);

        let completed = metrics.processing().run(|processing| {
            processing.set_payload_size_with(|| {
                payload_size_called.set(true);
                128
            });
            Ok::<_, ErrorWithOutcome<()>>((SignalType::Logs, ()))
        });
        metrics.record(completed).expect("processing succeeds");

        assert!(!payload_size_called.get());
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: Receiver duration and payload-size measurements are enabled for one node.
    /// Guarantees: Processing and terminal received metrics remain separate and preserve their intended attributes.
    #[test]
    fn receiver_helper_records_enabled_optional_measurements() {
        let interests =
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION | Interests::NODE_SIZE;
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(interests);
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);
        let payload_size_called = Cell::new(false);

        let completed = metrics.processing().run(|processing| {
            processing.set_payload_size_with(|| {
                payload_size_called.set(true);
                128
            });
            Err::<(SignalType, ()), _>(processing.failed(SignalType::Traces, "processing failed"))
        });
        assert!(metrics.record(completed).is_err());

        assert!(payload_size_called.get());
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 3);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "receiver.processing"
                && snapshot.measurement_attribute_value("signal").is_none()
                && snapshot.measurement_attribute_value("outcome").is_none()
        }));
        for metric_name in ["messages", "payload.size"] {
            assert!(snapshots.iter().any(|snapshot| {
                snapshot.descriptor().name == "receiver.received"
                    && snapshot.measurement_attribute_value("signal") == Some("traces")
                    && snapshot.measurement_attribute_value("outcome") == Some("failure")
                    && snapshot
                        .descriptor()
                        .metrics
                        .iter()
                        .any(|metric| metric.name == metric_name)
            }));
        }
    }

    /// Scenario: Receiver payload-size measurement is enabled but the boundary size is unavailable.
    /// Guarantees: The received message and processing duration are recorded without a synthetic zero-byte payload observation.
    #[test]
    fn receiver_helper_omits_unavailable_payload_size() {
        let interests =
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION | Interests::NODE_SIZE;
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(interests);
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);

        let completed = metrics
            .processing()
            .run(|_| Ok::<_, ErrorWithOutcome<()>>((SignalType::Logs, ())));
        metrics.record(completed).expect("processing succeeds");

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);
        assert!(
            snapshots
                .iter()
                .any(|snapshot| { snapshot.descriptor().name == "receiver.processing" })
        );
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "receiver.received"
                && snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .any(|metric| metric.name == "messages")
        }));
        assert!(snapshots.iter().all(|snapshot| {
            snapshot
                .descriptor()
                .metrics
                .iter()
                .all(|metric| metric.name != "payload.size")
        }));
    }

    /// Scenario: Receiver processing fails before the message signal can be classified.
    /// Guarantees: The original error is preserved, receiver.received counts one
    /// failure without signal or error.type, and duration stays unattributed.
    #[test]
    fn receiver_helper_allows_failure_before_signal_classification() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::all());
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);

        let completed = metrics
            .processing()
            .run(|_| Err::<(SignalType, ()), ErrorWithOutcome<_>>("invalid envelope".into()));
        assert_eq!(metrics.record(completed), Err("invalid envelope"));
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 2);

        let received = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "receiver.received")
            .expect("received snapshot");
        assert_eq!(received.measurement_attribute_value("signal"), None);
        assert_eq!(
            received.measurement_attribute_value("outcome"),
            Some("failure")
        );
        assert_eq!(received.measurement_attribute_value("error.type"), None);

        let processing = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "receiver.processing")
            .expect("processing snapshot");
        assert_eq!(processing.measurement_attribute_value("signal"), None);
        assert_eq!(processing.measurement_attribute_value("outcome"), None);
        assert_eq!(processing.measurement_attribute_value("error.type"), None);
        let [MetricValue::Distribution(duration)] = processing.get_metrics() else {
            panic!("expected unclassified processing duration");
        };
        assert_eq!(duration.summary().0, 1);
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: One receiver processes messages of two different signals with timing enabled.
    /// Guarantees: Durations share one operation-level distribution while received counters retain separate signal buckets.
    #[test]
    fn receiver_processing_duration_combines_signals_without_merging_counts() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);
        for signal in [SignalType::Logs, SignalType::Metrics] {
            let completed = metrics
                .processing()
                .run(|_| Ok::<_, ErrorWithOutcome<()>>((signal, ())));
            metrics.record(completed).expect("classified processing");
        }

        let (reports, mut reporter) = MetricsReporter::create_new_and_receiver(3);
        metrics
            .report(&mut reporter)
            .expect("report receiver metrics");
        let snapshots: Vec<_> = reports.try_iter().collect();
        assert_eq!(snapshots.len(), 3);
        for signal in ["logs", "metrics"] {
            let received = snapshots
                .iter()
                .find(|snapshot| {
                    snapshot.descriptor().name == "receiver.received"
                        && snapshot.measurement_attribute_value("signal") == Some(signal)
                })
                .expect("separate received signal");
            assert_eq!(
                received.measurement_attribute_value("outcome"),
                Some("success")
            );
            assert_eq!(received.get_metrics()[0].to_u64_lossy(), 1);
        }
        let processing = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "receiver.processing")
            .expect("shared processing distribution");
        assert_eq!(processing.measurement_attribute_value("signal"), None);
        assert_eq!(processing.measurement_attribute_value("outcome"), None);
        let [MetricValue::Distribution(duration)] = processing.get_metrics() else {
            panic!("expected receiver processing distribution");
        };
        assert_eq!(duration.summary().0, 2);
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: A classified receiver operation is refused by local policy.
    /// Guarantees: The error and optional measurements are recorded with the refused outcome.
    #[test]
    fn receiver_helper_records_explicit_refused_outcome() {
        let interests =
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION | Interests::NODE_SIZE;
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(interests);
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);

        let completed = metrics.processing().run(|processing| {
            processing.set_payload_size_with(|| 128);
            Err::<(SignalType, ()), _>(processing.refused(SignalType::Logs, "capacity"))
        });
        assert_eq!(metrics.record(completed), Err("capacity"));

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 3);
        assert!(snapshots.iter().all(|snapshot| {
            (snapshot.descriptor().name == "receiver.processing"
                || snapshot.measurement_attribute_value("signal") == Some("logs"))
                && snapshot.measurement_attribute_value("outcome") != Some("failure")
        }));
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "receiver.received"
                && snapshot.measurement_attribute_value("outcome") == Some("refused")
        }));
    }

    /// Scenario: An exporter attempt is refused by local policy before delivery.
    /// Guarantees: The original error is returned and the attempt is recorded as refused.
    #[tokio::test]
    async fn exporter_helper_records_explicit_refused_outcome() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = ExporterMetrics::register(&pipeline_ctx);

        let completed = metrics
            .attempt(SignalType::Metrics)
            .run(async |attempt| Err::<(), _>(attempt.refused("policy")))
            .await;
        assert_eq!(metrics.record(completed), Err("policy"));
        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 1);
        let snapshot = &snapshots[0];
        assert_eq!(snapshot.descriptor().name, "exporter.attempted");
        assert_eq!(
            snapshot.measurement_attribute_value("signal"),
            Some("metrics")
        );
        assert_eq!(
            snapshot.measurement_attribute_value("outcome"),
            Some("refused")
        );
        assert_eq!(snapshot.measurement_attribute_value("error.type"), None);
        let messages = snapshot
            .descriptor()
            .metrics
            .iter()
            .position(|metric| metric.name == "messages")
            .expect("messages metric");
        assert_eq!(snapshot.get_metrics()[messages].to_u64_lossy(), 1);
    }

    /// Scenario: An exporter handles a refused primary error before a fallback fails.
    /// Guarantees: The discarded refusal cannot classify the returned fallback error as refused.
    #[tokio::test]
    async fn exporter_helper_keeps_outcome_attached_to_returned_error() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
        let mut metrics = ExporterMetrics::register(&pipeline_ctx);

        let completed = metrics
            .attempt(SignalType::Logs)
            .run(async |attempt| {
                let primary = Err::<(), _>(attempt.refused("primary refused"));
                assert!(primary.is_err());
                Err::<(), _>(attempt.failed("fallback failed"))
            })
            .await;
        assert_eq!(metrics.record(completed), Err("fallback failed"));

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(
            snapshots[0].measurement_attribute_value("outcome"),
            Some("failure")
        );
    }

    /// Scenario: One logical export requires a failed attempt followed by a successful retry.
    /// Guarantees: Every attempt records its own message under its attempt outcome.
    #[test]
    fn exporter_attempts_are_recorded_independently() {
        let mut metrics = new_attempted_metrics();
        metrics
            .with(SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::UnclassifiedFailure,
            })
            .record();
        metrics
            .with(SignalStatusAttributes {
                signal: SignalType::Logs,
                status: OutcomeStatus::Success,
            })
            .record();

        let failed = metrics.get(SignalStatusAttributes {
            signal: SignalType::Logs,
            status: OutcomeStatus::UnclassifiedFailure,
        });
        assert_eq!(failed.messages.get(), 1);

        let succeeded = metrics.get(SignalStatusAttributes {
            signal: SignalType::Logs,
            status: OutcomeStatus::Success,
        });
        assert_eq!(succeeded.messages.get(), 1);
    }

    /// Scenario: An exporter completes successful and failed exports for multiple signals.
    /// Guarantees: Terminal counts and durations are recorded together and isolated by signal and outcome.
    #[test]
    fn exporter_metrics_are_partitioned_by_signal_and_outcome() {
        let mut metrics = new_export_metrics();
        metrics
            .with(SignalOutcomeAttributes {
                signal: SignalType::Logs,
                outcome: Outcome::Success,
            })
            .record(Duration::from_millis(250));
        metrics
            .with(SignalOutcomeAttributes {
                signal: SignalType::Logs,
                outcome: Outcome::Failure,
            })
            .record(Duration::from_millis(500));

        assert_eq!(
            metrics
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Logs,
                    outcome: Outcome::Success,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Logs,
                    outcome: Outcome::Failure,
                })
                .messages
                .get(),
            1
        );
        assert_eq!(
            metrics
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Metrics,
                    outcome: Outcome::Success,
                })
                .messages
                .get(),
            0
        );
        assert_eq!(
            metrics
                .get(SignalOutcomeAttributes {
                    signal: SignalType::Logs,
                    outcome: Outcome::Success,
                })
                .duration_seconds
                .get()
                .count(),
            1
        );
    }

    /// Scenario: Export outcome metrics are handed off during terminal shutdown twice.
    /// Guarantees: Only touched buckets are emitted and each bucket is cleared after handoff.
    #[test]
    fn terminal_snapshots_emit_touched_buckets_once() {
        let mut metrics = new_export_metrics();
        metrics
            .with(SignalOutcomeAttributes {
                signal: SignalType::Traces,
                outcome: Outcome::Success,
            })
            .record(Duration::from_millis(250));

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 1);
        assert!(snapshots.iter().any(|snapshot| {
            snapshot.descriptor().name == "exporter.exports"
                && snapshot.measurement_attribute_value("signal") == Some("traces")
                && snapshot.measurement_attribute_value("outcome") == Some("success")
        }));
        assert!(metrics.terminal_snapshots().is_empty());
    }

    /// Scenario: A receiver admits and completes a logs message with an encoded payload.
    /// Guarantees: Lifecycle and wire-byte counters share one signal-isolated receiver bucket.
    #[test]
    fn receiver_message_metrics_track_lifecycle_and_wire_bytes() {
        let mut metrics = new_receiver_metrics();
        let messages = metrics.with(SignalAttributes {
            signal: SignalType::Logs,
        });
        messages.started.inc();
        messages.completed.inc();
        messages.bytes.add(42);

        let messages = metrics.get(SignalAttributes {
            signal: SignalType::Logs,
        });
        assert_eq!(messages.started.get(), 1);
        assert_eq!(messages.completed.get(), 1);
        assert_eq!(messages.bytes.get(), 42);
        assert_eq!(
            metrics
                .get(SignalAttributes {
                    signal: SignalType::Metrics,
                })
                .started
                .get(),
            0
        );
    }

    /// Returns the rendered `(outcome, error.type)` of every snapshot with the given name.
    fn outcome_error_types(
        snapshots: &[MetricSetSnapshot],
        name: &str,
    ) -> Vec<(Option<&'static str>, Option<&'static str>)> {
        let mut rendered: Vec<_> = snapshots
            .iter()
            .filter(|snapshot| snapshot.descriptor().name == name)
            .map(|snapshot| {
                (
                    snapshot.measurement_attribute_value("outcome"),
                    snapshot.measurement_attribute_value("error.type"),
                )
            })
            .collect();
        rendered.sort_unstable();
        rendered
    }

    /// Scenario: An exporter records a success, a throttled refusal, and a timeout with every optional measurement enabled.
    /// Guarantees: Every exporter.attempted instrument carries the category's fixed outcome and error.type, and success carries no error.type.
    #[tokio::test]
    async fn exporter_helper_records_error_type_on_every_instrument() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::all());
        let mut metrics = ExporterMetrics::register(&pipeline_ctx);
        for error_type in [
            None,
            Some(ErrorType::ResourceExhausted),
            Some(ErrorType::Timeout),
        ] {
            let completed = metrics
                .attempt(SignalType::Logs)
                .run(async |attempt| {
                    attempt.set_item_count_with(|| 2);
                    attempt.set_payload_size_with(|| 8);
                    match error_type {
                        Some(error_type) => Err(attempt.error(error_type, "export")),
                        None => Ok(()),
                    }
                })
                .await;
            assert_eq!(metrics.record(completed).is_err(), error_type.is_some());
        }

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(snapshots.len(), 4 * 3);
        let mut expected = Vec::new();
        for rendered in [
            (Some("failure"), Some("timeout")),
            (Some("refused"), Some("resource_exhausted")),
            (Some("success"), None),
        ] {
            expected.extend([rendered; 4]);
        }
        assert_eq!(
            outcome_error_types(&snapshots, "exporter.attempted"),
            expected
        );
    }

    /// Scenario: A receiver classifies one message as refused with an error type and rejects another before signal classification.
    /// Guarantees: Both record receiver.received and duration with error.type; only the classified one carries a signal.
    #[test]
    fn receiver_helper_records_classified_and_unclassified_error_types() {
        let (pipeline_ctx, _) = test_pipeline_ctx_with_interests(Interests::all());
        let mut metrics = ReceiverMetrics::register(&pipeline_ctx);

        let completed = metrics.processing().run(|processing| {
            Err::<(SignalType, ()), _>(processing.error(
                SignalType::Traces,
                ErrorType::ResourceExhausted,
                "too large",
            ))
        });
        assert_eq!(metrics.record(completed), Err("too large"));
        let completed = metrics.processing().run(|processing| {
            Err::<(SignalType, ()), _>(
                processing.unclassified_error(ErrorType::Decoding, "undecodable"),
            )
        });
        assert_eq!(metrics.record(completed), Err("undecodable"));

        let snapshots = metrics.terminal_snapshots();
        let mut received: Vec<_> = snapshots
            .iter()
            .filter(|snapshot| snapshot.descriptor().name == "receiver.received")
            .map(|snapshot| {
                (
                    snapshot.measurement_attribute_value("signal"),
                    snapshot.measurement_attribute_value("outcome"),
                    snapshot.measurement_attribute_value("error.type"),
                )
            })
            .collect();
        received.sort();
        assert_eq!(
            received,
            [
                (None, Some("failure"), Some("decoding")),
                (Some("traces"), Some("refused"), Some("resource_exhausted")),
            ]
        );
        assert_eq!(
            outcome_error_types(&snapshots, "receiver.processing"),
            [(None, Some("decoding")), (None, Some("resource_exhausted"))]
        );
    }

    /// Scenario: Pull attempts finish through run() with error(), fail(), cancel_with(), and an unfinished drop.
    /// Guarantees: Classified attempts record the category's outcome and error.type on attempts and duration, run() returns the original error, and drop records failure without error.type.
    #[tokio::test(start_paused = true)]
    async fn pull_records_error_types_for_failed_and_cancelled_attempts() {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        let result = metrics
            .processing()
            .run(async |attempt| Err::<(), _>(attempt.error(ErrorType::Authorization, "denied")))
            .await;
        assert_eq!(result, Err("denied"));
        metrics.processing().fail(ErrorType::Unavailable);
        let cancelled = metrics.processing();
        cancelled
            .cancellation_handle()
            .cancel_with(ErrorType::Timeout);
        drop(cancelled);
        drop(metrics.processing());

        let snapshots = metrics.terminal_snapshots();
        assert_eq!(
            outcome_error_types(&snapshots, "receiver.pulled"),
            [
                (Some("failure"), None),
                (Some("failure"), Some("timeout")),
                (Some("failure"), Some("unavailable")),
                (Some("refused"), Some("authorization")),
            ]
        );
        assert_eq!(
            outcome_error_types(&snapshots, "receiver.processing"),
            [
                (None, None),
                (None, Some("authorization")),
                (None, Some("timeout")),
                (None, Some("unavailable")),
            ]
        );
    }

    /// Scenario: Shared receiver and exporter metrics register under each single node interest and under none.
    /// Guarantees: Only metric sets enabled by node policy are registered, so disabled sets preallocate no buckets in the node or the registry.
    #[test]
    fn shared_metrics_register_only_enabled_sets() {
        for (interests, receiver_sets, exporter_sets) in [
            (Interests::empty(), 0, 0),
            (Interests::NODE_OUTPUT_METRICS, 1, 0),
            (Interests::NODE_INPUT_METRICS, 0, 1),
            (Interests::NODE_SIZE, 1, 1),
            (Interests::NODE_ITEM_COUNTS, 0, 1),
            (Interests::NODE_LOCAL_DURATION, 1, 1),
        ] {
            let (pipeline, registry) = test_pipeline_ctx_with_interests(interests);
            let baseline = registry.metric_set_count();
            let _receiver = ReceiverMetrics::register(&pipeline);
            assert_eq!(
                registry.metric_set_count() - baseline,
                receiver_sets,
                "receiver {interests:?}"
            );
            let baseline = registry.metric_set_count();
            let _exporter = ExporterMetrics::register(&pipeline);
            assert_eq!(
                registry.metric_set_count() - baseline,
                exporter_sets,
                "exporter {interests:?}"
            );
        }
    }
}
