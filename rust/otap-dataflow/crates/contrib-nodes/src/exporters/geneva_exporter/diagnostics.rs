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
                target: "otel.exporter.geneva", emit: otel_info,
                name: "geneva.exporter.export_recovered", report: &report,
                error = report.detail.as_str(), signal = signal.as_str(),
                diagnostic_kind = "recovery"
            );
        } else {
            otel_arrow_dfe_telemetry::otel_diagnostic_report!(
                target: "otel.exporter.geneva", emit: otel_warn,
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
            target: "otel.exporter.geneva", emit: otel_warn,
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
            target: "otel.exporter.geneva", emit: otel_warn,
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
    use std::time::Duration;

    #[test]
    fn delivery_diagnostic_transitions_degraded_summary_recovered() {
        let t0 = Instant::now();
        let mut diag = DeliveryDiagnostic::default();

        let first = diag
            .failure(
                t0,
                GenevaExporterErrorType::Transport,
                false,
                || "connection refused",
            )
            .expect("first failure emits degraded");
        assert_eq!(first.kind, ReportKind::Degraded);
        assert_eq!(first.detail.as_str(), "connection refused");

        // Suppressed within SUMMARY_INTERVAL
        assert!(
            diag.failure(
                t0 + Duration::from_secs(5),
                GenevaExporterErrorType::AccountRouting,
                false,
                || "missing account group",
            )
            .is_none()
        );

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

        // Recovery after RECOVERY_INTERVAL of failure-free success
        let fail_time = t0 + SUMMARY_INTERVAL + Duration::from_secs(1);
        let ok_start = fail_time + Duration::from_secs(1);
        let ok_end = fail_time + RECOVERY_INTERVAL + Duration::from_secs(2);
        let recovered = diag
            .success(ok_start, ok_end)
            .expect("recovery after failure-free interval");
        assert_eq!(recovered.kind, ReportKind::Recovered);
    }
}
