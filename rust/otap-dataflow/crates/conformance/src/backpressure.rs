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
    scenario::{Backend, Pipeline, verify_delivery},
};
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, TryStreamExt, stream};
use otel_arrow_dfe_admin_api::telemetry::{
    AttributeValue, MetricValue, MetricsOptions, MetricsResponse,
};
use otel_arrow_dfe_conformance_model::Scenario;
use otel_arrow_dfe_validation::deployment::{Engine, wait_for};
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

    fn at_limit(&self, condition: Condition, records: usize) -> bool {
        let admitted = match condition {
            Condition::Fanout { limit }
                if self.active == Some(limit) && self.throttled == Some(1) =>
            {
                limit
            }
            // One held request, a full exporter queue and one router-local parked log.
            Condition::Router { capacity }
                if self.slow == Some(capacity)
                    && self.slow_capacity == Some(capacity)
                    && self.healthy == Some(0)
                    && self.healthy_capacity.is_some_and(|n| n > 0) =>
            {
                capacity + 2
            }
            _ => return false,
        };
        admitted < records as u64
            && self.admitted == Some(admitted)
            && self.queued == Some(records as u64 - admitted)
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

/// Wait for a witnessed blocked request and a second metrics report from the
/// subject while its admission count and the number of queued logs stay fixed.
async fn saturated(
    pipeline: &Pipeline,
    slow: &Backend,
    healthy: &Backend,
    condition: Condition,
    records: usize,
) -> Result<State> {
    let mut last = State::default();
    let mut first = None;
    let expected_healthy = match condition {
        Condition::Fanout { limit } => limit as usize,
        Condition::Router { .. } => 0,
    };
    wait_for("saturation and control progress", async || {
        last = state(pipeline).await?;
        if slow.requests() != 1
            || healthy.requests() != expected_healthy
            || !last.at_limit(condition, records)
        {
            first = None;
            return Ok(false);
        }
        let Some(control) = last.control else { return Ok(false) };
        Ok(control > *first.get_or_insert(control))
    })
    .await
    .with_context(|| {
        format!(
            "expected {condition:?} under load, observed {last:?}, slow requests {}, healthy requests {}",
            slow.requests(), healthy.requests()
        )
    })?;
    Ok(last)
}

/// Drive one bounded wave. Polling both futures together ensures that no early
/// completion, upstream refusal or timeout can be mistaken for throttling.
pub(super) async fn run(engine: &Engine, scenario: Scenario, yaml: &str) -> Result<String> {
    let recipe = recipe::parse(scenario, yaml)?;
    let healthy = recipe.services.healthy.start(recipe.records).await?;
    let slow = recipe.services.slow.start(recipe.records).await?;
    let pipeline = Pipeline::start(
        engine,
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
    let blocked = tokio::select! {
        biased;
        response = sends.try_next() => {
            let _ = response.context("upstream refusal before release")?;
            anyhow::bail!("input acknowledged before the held export was released");
        }
        result = saturated(&pipeline, &slow, &healthy, recipe.condition, recipe.records) => result?,
    };
    slow.release();
    while sends
        .try_next()
        .await
        .context("upstream refusal after release")?
        .is_some()
    {}
    drop(sends);
    wait_for("empty queues after release", async || {
        let s = state(&pipeline).await?;
        Ok(s.admitted == Some(recipe.records as u64)
            && s.queued == Some(0)
            && s.slow == Some(0)
            && match recipe.condition {
                Condition::Fanout { .. } => s.active == Some(0) && s.throttled == Some(0),
                Condition::Router { .. } => true,
            })
    })
    .await?;
    pipeline.shutdown().await?;
    let (proof, destination) = match recipe.condition {
        Condition::Fanout { limit } => {
            verify_delivery(ids.clone(), healthy.ids().await?).context("healthy destination")?;
            (
                format!("Fan-out throttled at {limit} active and drained to zero."),
                "each destination",
            )
        }
        Condition::Router { capacity } => {
            ensure!(
                healthy.attempts().await?.is_empty(),
                "unexpected traffic on the idle route"
            );
            (
                format!("Selected queue full ({capacity}/{capacity}), other route idle."),
                "the selected route",
            )
        }
    };
    verify_delivery(ids, slow.ids().await?).context("held destination")?;
    Ok(format!(
        "{proof} {} logs queued while admission paused and control messages advanced. All {} logs acknowledged and delivered once to {destination}.",
        blocked.queued.unwrap_or_default(),
        recipe.records
    ))
}
