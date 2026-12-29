// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Keep one export unacknowledged until the subject stops admitting data.
//! A second observation of the same queue with control progress separates
//! real backpressure from a stalled engine or a quiet sender.
mod recipe;
#[cfg(test)]
mod tests;

use crate::{
    pipeline_node::otlp_payload,
    scenario::{
        Backend, Delivery, Deployment, Diagnostic,
        Phase::{Recovered, Saturated},
        Pipeline, Rule, Trace, verify_delivery,
    },
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use otel_arrow_dfe_admin_api::telemetry::{
    AttributeValue, MetricValue, MetricsOptions, MetricsResponse,
};
use otel_arrow_dfe_conformance_model::Scenario;
use otel_arrow_dfe_validation::deployment::wait_for;
use recipe::Condition;
use serde_json::json;

/// Observations for a single pipeline instance on one core.
#[derive(Debug, Default)]
struct State {
    admitted: Option<u64>,
    queued: Option<u64>,
    control: Option<u64>,
    slow: Option<u64>,
    healthy: Option<u64>,
    active: Option<u64>,
    slow_capacity: Option<u64>,
    healthy_capacity: Option<u64>,
    throttled: Option<u64>,
}

impl State {
    fn read(snapshot: &MetricsResponse) -> Self {
        let mut state = Self::default();
        for set in &snapshot.metric_sets {
            let attr = |key: &str| match set.attributes.get(key) {
                Some(AttributeValue::String(s)) => s.as_str(),
                _ => "",
            };
            if attr("pipeline.id") != "pressure" {
                continue;
            }
            for point in &set.metrics {
                let MetricValue::U64(n) = point.value else {
                    continue;
                };
                match (
                    set.name.as_str(),
                    attr("node.id"),
                    attr("channel.kind"),
                    point.metadata.name.as_str(),
                ) {
                    ("channel.receiver", "subject", "pdata", "messages") if matches!(point.attributes.get("signal"), Some(AttributeValue::String(s)) if s == "logs") => {
                        state.admitted = Some(n)
                    }
                    ("channel.receiver", "subject", "pdata", "queue.depth") => {
                        state.queued = Some(n)
                    }
                    ("channel.receiver", "subject", "control", "messages") => {
                        state.control = Some(n)
                    }
                    ("channel.receiver", "slow", "pdata", "capacity") => {
                        state.slow_capacity = Some(n)
                    }
                    ("channel.receiver", "healthy", "pdata", "capacity") => {
                        state.healthy_capacity = Some(n)
                    }
                    ("channel.receiver", "slow", "pdata", "queue.depth") => state.slow = Some(n),
                    ("channel.receiver", "healthy", "pdata", "queue.depth") => {
                        state.healthy = Some(n)
                    }
                    ("processor.fanout", "subject", _, "active") => state.active = Some(n),
                    ("processor.fanout", "subject", _, "throttled") => state.throttled = Some(n),
                    _ => {}
                }
            }
        }
        state
    }

    /// The operating point depends on the configured limit. How many
    /// messages sit between the router and exporter is implementation-specific.
    fn at_limit(&self, condition: Condition) -> bool {
        match condition {
            Condition::Fanout { limit } => {
                self.active == Some(limit) && self.admitted.is_some_and(|n| n >= limit)
            }
            Condition::Router { capacity } => {
                self.slow == Some(capacity) && self.slow_capacity == Some(capacity)
            }
        }
    }

    fn backlog(&self) -> bool {
        self.queued.is_some_and(|depth| depth > 0)
    }

    fn paused(&self, condition: Condition, before: Option<u64>) -> bool {
        self.at_limit(condition)
            && self.backlog()
            && before.is_some_and(|n| n > 0)
            && self.admitted == before
    }

    fn capture(&self, trace: &mut Trace, pending: usize) {
        trace.sample(
            Saturated,
            Diagnostic::QueueDepth {
                node: "subject".into(),
            },
            self.queued,
        );
        trace.sample(
            Saturated,
            Diagnostic::QueueDepth {
                node: "slow".into(),
            },
            self.slow,
        );
        trace.sample(
            Saturated,
            Diagnostic::AdmittedRecords {
                node: "subject".into(),
            },
            self.admitted,
        );
        trace.sample(
            Saturated,
            Diagnostic::PendingRequests {
                service: "slow".into(),
            },
            Some(pending as u64),
        );
    }
}

async fn state(pipeline: &Pipeline) -> Result<State> {
    let snapshot = pipeline
        .session
        .client()
        .telemetry()
        .metrics(&MetricsOptions::default())
        .await?;
    Ok(State::read(&snapshot))
}

/// Require a backlog and a held export at the same time as a full
/// route. A later control message witnesses progress across the pause.
async fn saturated(
    pipeline: &Pipeline,
    slow: &Backend,
    healthy: &Backend,
    condition: Condition,
    trace: &mut Trace,
) -> Result<()> {
    let mut last = State::default();
    let mut pending = 0;
    let reached = wait_for(
        "a held response, full route and pending input",
        async || {
            last = state(pipeline).await?;
            pending = slow.requests();
            last.capture(trace, pending);
            Ok(pending > 0 && last.at_limit(condition) && last.backlog())
        },
    )
    .await;
    trace.condition(Saturated, recipe::held(), pending > 0)?;
    trace.condition(Saturated, recipe::backlog(), last.backlog())?;
    trace.condition(Saturated, condition.boundary(), last.at_limit(condition))?;
    reached?;

    // The router can park one more log after the first full-queue sample.
    // Let one collection interval settle, then measure over a second interval.
    let mut admitted = None;
    let mut baseline = last.control;
    let progress = wait_for("control progress under pressure", async || {
        last = state(pipeline).await?;
        last.capture(trace, slow.requests());
        let Some(control) = last.control else {
            return Ok(false);
        };
        if control <= *baseline.get_or_insert(control) {
            return Ok(false);
        }
        if admitted.is_none() {
            baseline = Some(control);
            admitted = last.admitted;
            return Ok(false);
        }
        Ok(true)
    })
    .await;
    if let Err(error) = &progress
        && (!error.is::<tokio::time::error::Elapsed>()
            || last.control.is_none()
            || last.admitted.is_none())
    {
        return progress;
    }
    trace.assertion(
        Saturated,
        Rule::ControlResponsive {
            node: "subject".into(),
        },
        progress,
    )?;
    trace.assertion(
        Saturated,
        Rule::AdmissionPaused {
            node: "subject".into(),
        },
        require(
            last.paused(condition, admitted),
            "expected stable admission with pending input while the destination remained blocked",
        ),
    )?;
    match condition {
        Condition::Fanout { .. } => {
            trace.assertion(
                Saturated,
                Rule::gauge("processor.fanout.throttled", 1),
                require(
                    last.throttled == Some(1),
                    "fan-out did not report throttling at its configured limit",
                ),
            )?;
            trace.assertion(
                Saturated,
                Rule::RouteProgress {
                    service: "healthy".into(),
                },
                wait_for("healthy fan-out delivery while blocked", async || {
                    Ok(healthy.requests() > 0)
                })
                .await,
            )?;
        }
        Condition::Router { .. } => trace.assertion(
            Saturated,
            Rule::RouteIdle {
                node: "healthy".into(),
            },
            require(
                last.healthy == Some(0)
                    && last.healthy_capacity.is_some_and(|n| n > 0)
                    && healthy.requests() == 0,
                "the other route was not idle and writable",
            ),
        )?,
    }
    Ok(())
}

fn require(ok: bool, reason: &str) -> Result<()> {
    ensure!(ok, "{reason}");
    Ok(())
}

/// Drive one bounded wave. Polling both futures together ensures that no early
/// completion, upstream refusal or timeout can be mistaken for throttling.
pub(super) async fn run(
    deployment: &mut Deployment<'_>,
    scenario: Scenario,
    yaml: &str,
    trace: &mut Trace,
) -> Result<String> {
    let recipe = recipe::parse(scenario, yaml, trace)?;
    let healthy = recipe.services.healthy.start(recipe.records).await?;
    let slow = recipe.services.slow.start(recipe.records).await?;
    let pipeline = deployment
        .start(
            "pressure",
            &recipe.pipeline,
            json!({
                "healthy":{"url":healthy.url}, "slow":{"url":slow.url}
            }),
        )
        .await?;
    let ids = (0..recipe.records)
        .map(|i| pipeline.marker(i))
        .collect::<Vec<_>>();
    let mut sends = stream::iter(ids.iter().enumerate())
        .map(|(i, id)| pipeline.send_at(i, id, otlp_payload(id, "pressure", false).1))
        .buffer_unordered(recipe.records);
    tokio::select! {
        biased;
        response = sends.try_next() => {
            let (rule,error) = match response {
                Ok(_) => (Rule::NoPrematureAck {},anyhow::anyhow!("input acknowledged before release")),
                Err(error) if !error.is::<crate::scenario::InputViolation>() => return Err(error),
                Err(error) => (Rule::NoUpstreamNack {},error.context("upstream refusal before release")),
            };
            trace.assertion(Saturated,rule,Err::<(),_>(error))?;
        }
        result = saturated(pipeline, &slow, &healthy, recipe.condition, trace) => result?,
    }
    trace.assertion(Saturated, Rule::NoUpstreamNack {}, Ok(()))?;
    trace.assertion(Saturated, Rule::NoPrematureAck {}, Ok(()))?;
    let start = std::time::Instant::now();
    slow.release();
    let completed = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        while sends
            .try_next()
            .await
            .context("upstream refusal after release")?
            .is_some()
        {}
        Ok(())
    })
    .await
    .unwrap_or_else(|_| {
        Err(crate::scenario::InputViolation(
            "input acknowledgement deadline exceeded after release",
        )
        .into())
    });
    trace.sample(
        Recovered,
        Diagnostic::RecoveryDuration {},
        Some(start.elapsed().as_millis() as u64),
    );
    trace.acknowledgement(Recovered, completed)?;
    drop(sends);
    let mut last = State::default();
    let drained = wait_for("admission of all logs after release", async || {
        last = state(pipeline).await?;
        trace.sample(
            Recovered,
            Diagnostic::QueueDepth {
                node: "subject".into(),
            },
            last.queued,
        );
        Ok(last.admitted == Some(recipe.records as u64)
            && (matches!(recipe.condition, Condition::Router { .. })
                || (last.active == Some(0) && last.throttled == Some(0))))
    })
    .await;
    if drained
        .as_ref()
        .is_err_and(|e| !e.is::<tokio::time::error::Elapsed>())
    {
        drained?;
    }
    let resumed = trace.assertion(
        Recovered,
        Rule::AdmissionResumed {
            node: "subject".into(),
        },
        require(
            last.admitted == Some(recipe.records as u64),
            "admission did not resume after release",
        ),
    );
    if matches!(recipe.condition, Condition::Fanout { .. }) {
        let active = trace.assertion(
            Recovered,
            Rule::gauge("processor.fanout.active", 0),
            require(
                last.active == Some(0),
                "fan-out active count did not return to zero",
            ),
        );
        let throttle = trace.assertion(
            Recovered,
            Rule::gauge("processor.fanout.throttled", 0),
            require(
                last.throttled == Some(0),
                "fan-out remained throttled after release",
            ),
        );
        active?;
        throttle?;
    }
    resumed?;
    pipeline.shutdown().await?;
    let (delivery, other, destination) = match recipe.condition {
        Condition::Fanout { .. } => (
            Delivery::ExactlyOnce,
            healthy
                .ids()
                .await
                .and_then(|actual| verify_delivery(ids.clone(), actual)),
            "each destination",
        ),
        Condition::Router { .. } => (
            Delivery::None,
            healthy
                .attempts()
                .await
                .and_then(|a| require(a.is_empty(), "unexpected traffic on the idle route")),
            "the selected route",
        ),
    };
    let other = trace.assertion(Recovered, Rule::delivery("healthy", delivery), other);
    trace.assertion(
        Recovered,
        Rule::delivery("slow", Delivery::ExactlyOnce),
        slow.ids()
            .await
            .and_then(|actual| verify_delivery(ids, actual)),
    )?;
    other?;
    Ok(format!(
        "Admission paused while control messages advanced. All {} logs acknowledged and delivered once to {destination}.",
        recipe.records
    ))
}
