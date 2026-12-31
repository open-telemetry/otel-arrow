// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Local receiver telemetry, without source, subscription, path, or reason labels.
//!
//! Requests finish when the application prepares a response, not when the peer
//! receives it. Events succeed only after whole-batch commit. Dropped request
//! futures record cancellation; protocol and authorization failures before a
//! request reaches Hyper's service are connection failures instead.
//! Counters are interval deltas; gauges are sampled on CollectTelemetry, even
//! during ingress drain. Source population is retained admission state, not
//! currently connected machines. No source is evicted by a termination notice.
//! Reporting resumes at the deferred metric set so fresh gauge samples cannot
//! starve request counters under backpressure.

use super::wsman::messages::Action;
use otel_arrow_dfe_engine::{context::PipelineContext, terminal_state::TerminalState};
use otel_arrow_dfe_telemetry::{
    instrument::{Counter, Gauge},
    metrics::{MeasurementMetricSet, MetricSet},
    reporter::{MetricsReporter, ReportOutcome},
};
use otel_arrow_dfe_telemetry_macros::{AttributeEnum, attribute_set, metric_set};
use std::cell::{Cell, RefCell};

/// Bounded action classification, including requests without a validated action.
#[derive(Debug, Clone, Copy, AttributeEnum)]
pub(super) enum RequestAction {
    /// HTTP or SOAP validation failed before action classification.
    Unknown,
    /// Subscription discovery.
    Enumerate,
    /// Full-duplex termination.
    End,
    /// Source heartbeat.
    Heartbeat,
    /// Event delivery.
    Events,
    /// Source subscription termination notice.
    SubscriptionEnd,
}

impl From<Action> for RequestAction {
    fn from(action: Action) -> Self {
        match action {
            Action::Enumerate => Self::Enumerate,
            Action::End => Self::End,
            Action::Heartbeat => Self::Heartbeat,
            Action::Events => Self::Events,
            Action::SubscriptionEnd => Self::SubscriptionEnd,
        }
    }
}

/// Terminal application outcome, not a guarantee of successful response delivery.
#[derive(Debug, Clone, Copy, AttributeEnum)]
pub(super) enum RequestOutcome {
    /// A success response was prepared; event deliveries have committed.
    Success,
    /// Validation, admission, downstream, or internal failure.
    Rejected,
    /// Request-body or downstream-feedback deadline expired.
    Timeout,
    /// The request future was dropped before producing a response.
    Cancelled,
}

/// Fixed-cardinality request dimensions.
#[attribute_set(item, measurement)]
#[derive(Debug, Clone, Copy)]
pub(super) struct RequestAttributes {
    /// Validated action, or unknown before validation.
    #[attribute_key = "wef.action"]
    pub action: RequestAction,
    /// Terminal application outcome.
    #[attribute_key = "wef.outcome"]
    pub outcome: RequestOutcome,
}

/// Application requests for one receiver node.
#[metric_set(name = "receiver.windows_event_forwarding", measurement_attributes = RequestAttributes)]
#[derive(Debug, Default, Clone)]
pub(super) struct WefRequestMetrics {
    /// HTTP requests completed by the application or cancelled before a response.
    #[metric(unit = "{request}")]
    pub requests: Counter<u64>,
}

/// Transport failures and sampled bounded state for one receiver node.
#[metric_set(name = "receiver.windows_event_forwarding")]
#[derive(Debug, Default, Clone)]
pub(super) struct WefStateMetrics {
    /// Connections retained by the server, including handshakes and response writes.
    #[metric(unit = "{connection}")]
    pub active_connections: Gauge<u64>,
    /// Source identities retained in memory, including failed first deliveries.
    #[metric(unit = "{source}")]
    pub retained_sources: Gauge<u64>,
    /// Admitted batches awaiting conversion, enqueue, feedback, or commit.
    #[metric(unit = "{batch}")]
    pub in_flight_batches: Gauge<u64>,
    /// Listener accept attempts that failed and entered retry backoff.
    #[metric(unit = "{failure}")]
    pub accept_failures: Counter<u64>,
    /// Connections that failed TLS, authorization, HTTP framing, or transport deadlines.
    #[metric(unit = "{failure}")]
    pub connection_failures: Counter<u64>,
}

pub(super) struct Metrics {
    pub state: RefCell<MetricSet<WefStateMetrics>>,
    pub requests: RefCell<MeasurementMetricSet<WefRequestMetrics>>,
    report_requests: Cell<bool>,
}

impl Metrics {
    pub fn new(context: &PipelineContext) -> Self {
        Self {
            state: RefCell::new(WefStateMetrics::register(context)),
            requests: RefCell::new(WefRequestMetrics::register(context)),
            report_requests: Cell::new(false),
        }
    }

    pub fn report(
        &self,
        reporter: &mut MetricsReporter,
        connections: usize,
        sources: usize,
        pending: usize,
    ) {
        let mut state = self.state.borrow_mut();
        state.active_connections.set(connections as u64);
        state.retained_sources.set(sources as u64);
        state.in_flight_batches.set(pending as u64);
        if !self.report_requests.get() {
            if !matches!(
                reporter.report_with_outcome(&mut state),
                Ok(ReportOutcome::Sent)
            ) {
                return;
            }
            self.report_requests.set(true);
        }
        if matches!(
            reporter.report_measurement_with_outcome(&mut self.requests.borrow_mut()),
            Ok(ReportOutcome::Sent)
        ) {
            self.report_requests.set(false);
        }
    }

    pub fn request(&self) -> RequestObservation<'_> {
        RequestObservation {
            metrics: self,
            action: RequestAction::Unknown,
            outcome: RequestOutcome::Cancelled,
        }
    }

    pub fn terminal_state(&self, deadline: std::time::Instant, sources: usize) -> TerminalState {
        let mut state = self.state.borrow_mut();
        state.active_connections.set(0);
        state.retained_sources.set(sources as u64);
        state.in_flight_batches.set(0);
        let mut snapshots = state.terminal_snapshots();
        snapshots.extend(self.requests.borrow_mut().terminal_snapshots());
        TerminalState::new(deadline, snapshots)
    }
}

pub(super) struct RequestObservation<'a> {
    metrics: &'a Metrics,
    pub action: RequestAction,
    pub outcome: RequestOutcome,
}

impl Drop for RequestObservation<'_> {
    fn drop(&mut self) {
        self.metrics
            .requests
            .borrow_mut()
            .with(RequestAttributes {
                action: self.action,
                outcome: self.outcome,
            })
            .requests
            .add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;

    /// Scenario: a capacity-one reporter is drained between collections while both request buckets keep receiving traffic.
    /// Guarantees: state and every request bucket make progress, and reported plus terminal deltas count each request exactly once.
    #[test]
    fn resumes_deferred_metric_sets() {
        let context = otel_arrow_dfe_engine::testing::exporter::create_test_pipeline_context();
        let metrics = Metrics::new(&context);
        let (snapshots, mut reporter) = MetricsReporter::create_new_and_receiver(1);
        let mut totals = [0_u64; 2];
        for (index, expected_action) in [
            None,
            Some("enumerate"),
            Some("events"),
            None,
            Some("enumerate"),
            Some("events"),
        ]
        .into_iter()
        .enumerate()
        {
            for action in [RequestAction::Enumerate, RequestAction::Events] {
                let mut observation = metrics.request();
                observation.action = action;
                observation.outcome = RequestOutcome::Success;
            }
            metrics.report(&mut reporter, index + 1, 0, 0);
            // Retrying against the still-full queue must preserve both cursors and deltas.
            metrics.report(&mut reporter, index + 1, 0, 0);
            let snapshot = snapshots.try_recv().unwrap();
            assert_eq!(
                snapshot.measurement_attribute_value("wef.action"),
                expected_action
            );
            if let Some(action) = expected_action {
                let [MetricValue::U64(count)] = snapshot.get_metrics() else {
                    panic!("expected one request counter");
                };
                totals[usize::from(action == "events")] += count;
            } else {
                let gauge = snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == "active.connections")
                    .unwrap();
                assert_eq!(
                    snapshot.get_metrics()[gauge],
                    MetricValue::U64((index + 1) as u64)
                );
            }
            assert!(snapshots.is_empty());
        }
        let terminal = metrics.terminal_state(std::time::Instant::now(), 0);
        for snapshot in terminal.metrics() {
            if let Some(action) = snapshot.measurement_attribute_value("wef.action") {
                let [MetricValue::U64(count)] = snapshot.get_metrics() else {
                    panic!("expected one request counter");
                };
                totals[usize::from(action == "events")] += count;
            }
        }
        assert_eq!(totals, [6, 6]);
    }
}
