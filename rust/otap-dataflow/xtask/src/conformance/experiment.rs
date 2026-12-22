// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared language for the terminal and HTML. JSON retains the original typed
//! rules, phase names and numeric readings for automated consumers.

use otel_arrow_dfe_conformance_model::experiment::{
    Delivery, Diagnostic, Evidence, Phase, Rule, Step,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Serialize)]
pub(super) struct Row {
    phase: &'static str,
    description: String,
    result: String,
}

#[derive(Serialize)]
pub(super) struct Rows {
    verdict: &'static str,
    establish: Vec<Row>,
    expect: Vec<Row>,
    observe: Vec<Row>,
}

fn phase(p: Phase) -> &'static str {
    match p {
        Phase::Ready => "Ready",
        Phase::Refused => "Refused",
        Phase::Recovered => "Recovered",
        Phase::Delivered => "Delivered",
        Phase::Saturated => "Saturated",
        Phase::BeforeShutdown => "Before shutdown",
        Phase::AfterShutdown => "After shutdown",
    }
}

fn step(s: &Step) -> Row {
    let description = match &s.rule {
        Rule::PipelineReady {} => "Pipeline ready for the structured batch".into(),
        Rule::ResponseHeld { service } => format!("{service} holds an export response"),
        Rule::UpstreamBacklog { node, minimum } => {
            format!("Pending input at {node} (at least {minimum})")
        }
        Rule::TransientRefusal { service } => format!("{service} returns a retryable error"),
        Rule::AdmittedRecords { node, .. } => format!("{node} receives every submitted log"),
        Rule::NoUpstreamNack {} => "No upstream refusal".into(),
        Rule::NoPrematureAck {} => "No acknowledgement before release".into(),
        Rule::AdmissionPaused { node } => format!("{node} pauses data admission"),
        Rule::AdmissionResumed { node } => {
            format!("{node} resumes admission and consumes the backlog")
        }
        Rule::ControlResponsive { node } => format!("Control messages advance at {node}"),
        Rule::AllInputsAcknowledged {} => "Every input request succeeds".into(),
        Rule::RouteFull { node } => format!("The queue at {node} reaches capacity"),
        Rule::RouteProgress { service } => {
            format!("{service} receives traffic while the other destination is blocked")
        }
        Rule::RouteIdle { node } => format!("The route to {node} stays idle and writable"),
        Rule::MetricValue { name, equals, .. } => format!("{name} = {equals}"),
        Rule::MetricIncrease { name, .. } => format!("{name} increases by the expected count"),
        Rule::DeliveryAttempts {
            service, statuses, ..
        } => format!("{service} sees the same log across HTTP {statuses:?}"),
        Rule::AcceptedRecords {
            service,
            delivery: Delivery::ExactlyOnce,
        } => format!("{service} accepts every ID exactly once"),
        Rule::AcceptedRecords {
            service,
            delivery: Delivery::None,
        } => format!("{service} receives no logs"),
        Rule::RecordFidelity { .. } => {
            "Typed bodies, array order, attributes, resource and scope match by ID".into()
        }
        Rule::ShutdownCompleted {} => "Graceful shutdown completes".into(),
        Rule::ObserverContinuity {} => "Observer delivers on its original generation".into(),
    };
    Row {
        phase: phase(s.phase),
        description,
        result: s.status.label().into(),
    }
}

impl From<&Evidence> for Rows {
    fn from(e: &Evidence) -> Self {
        let observe = e
            .observe
            .iter()
            .map(|r| {
                let description = match &r.signal {
                    Diagnostic::QueueDepth { node } => format!("Queue depth at {node}"),
                    Diagnostic::AdmittedRecords { node } => format!("Logs admitted by {node}"),
                    Diagnostic::PendingRequests { service } => {
                        format!("Pending requests at {service}")
                    }
                    Diagnostic::ExportRequests { service } => {
                        format!("Export requests at {service}")
                    }
                    Diagnostic::RecoveryDuration {} => {
                        "Time to acknowledge after release (ms)".into()
                    }
                    Diagnostic::ShutdownDuration {} => "Shutdown duration (ms)".into(),
                };
                Row {
                    phase: phase(r.phase),
                    description,
                    result: r
                        .value
                        .map_or_else(|| "Unavailable".into(), |v| v.to_string()),
                }
            })
            .collect();
        Self {
            verdict: e.verdict.label(),
            establish: e.establish.iter().map(step).collect(),
            expect: e.expect.iter().map(step).collect(),
            observe,
        }
    }
}

pub(super) fn rows(data: &BTreeMap<String, Evidence>) -> BTreeMap<&str, Rows> {
    data.iter()
        .map(|(id, e)| (id.as_str(), Rows::from(e)))
        .collect()
}

pub(super) fn terminal(e: &Evidence) -> String {
    let rows = Rows::from(e);
    let mut out = String::new();
    for (name, section) in [
        ("Establish", rows.establish),
        ("Expect", rows.expect),
        ("Observe (diagnostic only)", rows.observe),
    ] {
        if !section.is_empty() {
            let _ = writeln!(out, "  {name}");
            for row in section {
                let _ = writeln!(
                    out,
                    "    [{}] {}: {}",
                    row.phase, row.description, row.result
                );
            }
        }
    }
    out
}
