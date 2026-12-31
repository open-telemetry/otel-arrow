// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded diagnostics for Geneva exporter delivery, preparation, and
//! upstream notification failures.

use super::metrics::GenevaExporterErrorType;
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_telemetry::attributes::AttributeEnum;
use otel_arrow_dfe_telemetry::diagnostics::{
    DiagnosticErrorKind, DiagnosticReport, DiagnosticTracker, ReportKind,
};
use std::fmt::Display;
use std::time::Instant;

/// A delivery episode and its sample metadata for one signal.
#[derive(Default, Debug)]
pub(super) struct DeliveryDiagnostic {
    tracker: DiagnosticTracker<GenevaExporterErrorType>,
    sample_permanent: bool,
}

impl DeliveryDiagnostic {
    /// Records a failed upload attempt at its completion time, `now`.
    pub(super) fn failure<D: Display>(
        &mut self,
        now: Instant,
        category: GenevaExporterErrorType,
        permanent: bool,
        detail: impl FnOnce() -> D,
    ) -> Option<DiagnosticReport<GenevaExporterErrorType>> {
        let report = self.tracker.failure(now, category, detail);
        if report.is_some() {
            self.sample_permanent = permanent;
        }
        report
    }

    /// Records a successful upload attempt and selects a summary or recovery if due.
    pub(super) fn success(
        &mut self,
        started_at: Instant,
        now: Instant,
    ) -> Option<DiagnosticReport<GenevaExporterErrorType>> {
        self.tracker.success(started_at, now)
    }

    /// Emits a selected delivery report using the Geneva exporter event contract.
    pub(super) fn emit(
        &self,
        report: Option<DiagnosticReport<GenevaExporterErrorType>>,
        signal: SignalType,
    ) {
        let Some(report) = report else { return };
        if report.kind == ReportKind::Recovered {
            otel_arrow_dfe_telemetry::otel_diagnostic_report!(
                target: "microsoft.exporter.geneva", emit: otel_info,
                name: "geneva.exporter.export_recovered", report: &report,
                error = report.detail.as_str(), signal = signal.as_str(),
                diagnostic_kind = "recovery"
            );
        } else {
            otel_arrow_dfe_telemetry::otel_diagnostic_report!(
                target: "microsoft.exporter.geneva", emit: otel_warn,
                name: "geneva.exporter.export_error", report: &report,
                signal = signal.as_str(), permanent = self.sample_permanent,
                diagnostic_kind = diagnostic_kind(report.kind),
                message = %report.detail.as_str()
            );
        }
    }
}

fn diagnostic_kind(kind: ReportKind) -> &'static str {
    match kind {
        ReportKind::Degraded => "first_failure",
        ReportKind::Summary => "summary",
        ReportKind::Recovered => "recovery",
    }
}

/// Emits a WARN selected by the independent preparation failure tracker.
pub(super) fn emit_preparation(
    report: Option<DiagnosticReport<GenevaExporterErrorType>>,
    signal: SignalType,
) {
    if let Some(report) = report {
        otel_arrow_dfe_telemetry::otel_diagnostic_report!(
            target: "microsoft.exporter.geneva", emit: otel_warn,
            name: "geneva.exporter.preparation_error", report: &report,
            error = report.detail.as_str(), signal = signal.as_str(),
            diagnostic_kind = diagnostic_kind(report.kind)
        );
    }
}

/// Upstream notification whose routing failure supplied the report's sample.
#[derive(Clone, Copy)]
pub(super) enum NotificationOperation {
    /// Acknowledgement of a successful export.
    Ack,
    /// Negative acknowledgement of a failed or refused export.
    Nack,
}

/// Emits a WARN selected by the independent Ack/Nack notification failure tracker.
pub(super) fn emit_notification(
    report: Option<DiagnosticReport<DiagnosticErrorKind>>,
    signal: SignalType,
    operation: NotificationOperation,
) {
    if let Some(report) = report {
        let operation = match operation {
            NotificationOperation::Ack => "ack",
            NotificationOperation::Nack => "nack",
        };
        otel_arrow_dfe_telemetry::otel_diagnostic_report!(
            target: "microsoft.exporter.geneva", emit: otel_warn,
            name: "geneva.exporter.notification_error", report: &report,
            error = report.detail.as_str(), operation = operation,
            signal = signal.as_str(), diagnostic_kind = diagnostic_kind(report.kind)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_telemetry::diagnostics::{RECOVERY_INTERVAL, SUMMARY_INTERVAL};
    use serde_json::{Map, Value, json};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::{Layer, layer::Context, prelude::*};

    #[derive(Debug)]
    struct CapturedEvent {
        name: &'static str,
        target: &'static str,
        level: Level,
        fields: Map<String, Value>,
    }

    impl Visit for CapturedEvent {
        fn record_str(&mut self, field: &Field, value: &str) {
            _ = self.fields.insert(field.name().into(), json!(value));
        }

        fn record_bool(&mut self, field: &Field, value: bool) {
            _ = self.fields.insert(field.name().into(), json!(value));
        }

        fn record_u64(&mut self, field: &Field, value: u64) {
            _ = self.fields.insert(field.name().into(), json!(value));
        }

        fn record_f64(&mut self, field: &Field, value: f64) {
            _ = self.fields.insert(field.name().into(), json!(value));
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            _ = self
                .fields
                .insert(field.name().into(), json!(format!("{value:?}")));
        }
    }

    impl CapturedEvent {
        fn assert_contract(&self, name: &str, level: Level, kind: &str) {
            assert_eq!(self.name, name);
            assert_eq!(self.target, "microsoft.exporter.geneva");
            assert_eq!(self.level, level);
            assert_eq!(self.fields["diagnostic_kind"], kind);
            for field in [
                "episode_seconds",
                "interval_seconds",
                "error_sample_age_seconds",
            ] {
                assert!(self.fields[field].is_f64(), "{field} must be a number");
            }
            for field in [
                "successful_attempts",
                "failed_attempts",
                "suppressed_diagnostics",
                "total_successful_attempts",
                "total_failed_attempts",
                "total_suppressed_diagnostics",
            ] {
                assert!(self.fields[field].is_u64(), "{field} must be an integer");
            }
            assert!(self.fields["error_counts"].is_string());
            assert!(self.fields["total_error_counts"].is_string());
        }
    }

    #[derive(Clone, Default)]
    struct Capture(Arc<Mutex<Vec<CapturedEvent>>>);

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
            let metadata = event.metadata();
            let mut captured = CapturedEvent {
                name: metadata.name(),
                target: metadata.target(),
                level: *metadata.level(),
                fields: Map::new(),
            };
            event.record(&mut captured);
            self.0.lock().unwrap().push(captured);
        }
    }

    #[test]
    fn delivery_diagnostic_transitions_degraded_summary_recovered() {
        let capture = Capture::default();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(capture.clone()),
            || {
                let t0 = Instant::now();
                let mut diag = DeliveryDiagnostic::default();

                let first = diag
                    .failure(t0, GenevaExporterErrorType::Client, true, || "bad request")
                    .expect("first failure emits degraded");
                assert_eq!(first.kind, ReportKind::Degraded);
                assert_eq!(first.detail.as_str(), "bad request");
                diag.emit(Some(first), SignalType::Logs);

                // Suppressed within SUMMARY_INTERVAL
                let suppressed = diag.failure(
                    t0 + Duration::from_secs(5),
                    GenevaExporterErrorType::AccountRouting,
                    false,
                    || "missing account group",
                );
                assert!(suppressed.is_none());
                diag.emit(suppressed, SignalType::Logs);

                // Summary after SUMMARY_INTERVAL
                let summary = diag
                    .failure(
                        t0 + SUMMARY_INTERVAL + Duration::from_secs(1),
                        GenevaExporterErrorType::Transport,
                        false,
                        || "timed out",
                    )
                    .expect("summary after interval");
                assert_eq!(summary.kind, ReportKind::Summary);
                assert_eq!(summary.interval.failures, 2);
                diag.emit(Some(summary), SignalType::Logs);

                // Recovery after RECOVERY_INTERVAL of failure-free success
                let fail_time = t0 + SUMMARY_INTERVAL + Duration::from_secs(1);
                let ok_start = fail_time + Duration::from_secs(1);
                let ok_end = fail_time + RECOVERY_INTERVAL + Duration::from_secs(2);
                let recovered = diag
                    .success(ok_start, ok_end)
                    .expect("recovery after failure-free interval");
                assert_eq!(recovered.kind, ReportKind::Recovered);
                diag.emit(Some(recovered), SignalType::Logs);
            },
        );

        let events = capture.0.lock().unwrap();
        assert_eq!(events.len(), 3);

        events[0].assert_contract("geneva.exporter.export_error", Level::WARN, "first_failure");
        assert_eq!(events[0].fields["signal"], "logs");
        assert_eq!(events[0].fields["permanent"], true);
        assert_eq!(events[0].fields["message"], "bad request");
        assert_eq!(events[0].fields["failed_attempts"], 1);
        assert_eq!(events[0].fields["suppressed_diagnostics"], 0);

        events[1].assert_contract("geneva.exporter.export_error", Level::WARN, "summary");
        assert_eq!(events[1].fields["signal"], "logs");
        assert_eq!(events[1].fields["permanent"], false);
        assert_eq!(events[1].fields["message"], "timed out");
        assert_eq!(events[1].fields["failed_attempts"], 2);
        assert_eq!(events[1].fields["suppressed_diagnostics"], 1);

        events[2].assert_contract("geneva.exporter.export_recovered", Level::INFO, "recovery");
        assert_eq!(events[2].fields["signal"], "logs");
        assert_eq!(events[2].fields["error"], "timed out");
        assert!(events[2].fields.get("permanent").is_none());
    }

    #[test]
    fn preparation_diagnostic_emits_warn_and_suppresses_within_interval() {
        let capture = Capture::default();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(capture.clone()),
            || {
                let t0 = Instant::now();
                let mut tracker = DiagnosticTracker::<GenevaExporterErrorType>::default();

                let first = tracker.failure(
                    t0,
                    GenevaExporterErrorType::Encoding,
                    || "protobuf encode failed",
                );
                emit_preparation(first, SignalType::Traces);

                let suppressed = tracker.failure(
                    t0 + Duration::from_secs(5),
                    GenevaExporterErrorType::Encoding,
                    || "suppressed",
                );
                assert!(suppressed.is_none());
                emit_preparation(suppressed, SignalType::Traces);

                let summary = tracker.failure(
                    t0 + SUMMARY_INTERVAL + Duration::from_secs(1),
                    GenevaExporterErrorType::Encoding,
                    || "still failing",
                );
                emit_preparation(summary, SignalType::Traces);
            },
        );

        let events = capture.0.lock().unwrap();
        assert_eq!(events.len(), 2);

        events[0].assert_contract(
            "geneva.exporter.preparation_error",
            Level::WARN,
            "first_failure",
        );
        assert_eq!(events[0].fields["signal"], "traces");
        assert_eq!(events[0].fields["error"], "protobuf encode failed");

        events[1].assert_contract("geneva.exporter.preparation_error", Level::WARN, "summary");
        assert_eq!(events[1].fields["signal"], "traces");
        assert_eq!(events[1].fields["error"], "still failing");
        assert_eq!(events[1].fields["suppressed_diagnostics"], 1);
    }

    #[test]
    fn notification_diagnostic_emits_warn_for_ack_and_nack() {
        let capture = Capture::default();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(capture.clone()),
            || {
                let t0 = Instant::now();
                let mut tracker = DiagnosticTracker::<DiagnosticErrorKind>::default();

                let ack =
                    tracker.failure(t0, DiagnosticErrorKind::Notification, || "ack channel full");
                emit_notification(ack, SignalType::Logs, NotificationOperation::Ack);

                let suppressed = tracker.failure(
                    t0 + Duration::from_secs(5),
                    DiagnosticErrorKind::Notification,
                    || "suppressed",
                );
                assert!(suppressed.is_none());
                emit_notification(suppressed, SignalType::Logs, NotificationOperation::Nack);

                let nack = tracker.failure(
                    t0 + SUMMARY_INTERVAL + Duration::from_secs(1),
                    DiagnosticErrorKind::Notification,
                    || "nack channel closed",
                );
                emit_notification(nack, SignalType::Logs, NotificationOperation::Nack);
            },
        );

        let events = capture.0.lock().unwrap();
        assert_eq!(events.len(), 2);

        events[0].assert_contract(
            "geneva.exporter.notification_error",
            Level::WARN,
            "first_failure",
        );
        assert_eq!(events[0].fields["signal"], "logs");
        assert_eq!(events[0].fields["operation"], "ack");
        assert_eq!(events[0].fields["error"], "ack channel full");

        events[1].assert_contract("geneva.exporter.notification_error", Level::WARN, "summary");
        assert_eq!(events[1].fields["signal"], "logs");
        assert_eq!(events[1].fields["operation"], "nack");
        assert_eq!(events[1].fields["error"], "nack channel closed");
        assert_eq!(events[1].fields["suppressed_diagnostics"], 1);
    }
}
