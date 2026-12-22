// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Drive a real OTLP -> retry -> OTLP/HTTP pipeline through a transient refusal.
//! The backend witnesses what crossed the wire. The processor counters establish
//! which node scheduled the retry and observed its downstream acknowledgement.
mod recipe;
#[cfg(test)]
mod tests;

use super::scenario::{
    Delivery, Diagnostic,
    Phase::{Recovered, Refused},
    Pipeline, Rule, Trace, verify_delivery,
};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::telemetry::{
    AttributeValue, MetricValue, MetricsOptions, MetricsResponse,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value, logs::v1::LogRecord,
};
use otel_arrow_dfe_validation::deployment::{Engine, EngineSession, wait_for};
use prost::Message;
use recipe::Recipe;
use serde_json::json;

/// Record both the backend decision and the single log that caused it.
struct Attempt {
    status: u16,
    record: Result<LogRecord>,
}

fn decode_log(bytes: &[u8]) -> Result<LogRecord> {
    let mut logs = ExportLogsServiceRequest::decode(bytes)?
        .resource_logs
        .into_iter()
        .flat_map(|resource| resource.scope_logs)
        .flat_map(|scope| scope.log_records);
    let log = logs.next().context("empty log export")?;
    ensure!(logs.next().is_none(), "expected one log per attempt");
    Ok(log)
}

/// Verify every request after shutdown so a late duplicate cannot escape the count.
fn verify_attempts(attempts: &[Attempt], ids: &[String], statuses: &[u16]) -> Result<()> {
    let actual: Vec<_> = attempts.iter().map(|a| a.status).collect();
    let expected = statuses.repeat(ids.len());
    ensure!(
        actual == expected,
        "expected HTTP {expected:?}, observed {actual:?}"
    );
    for (id, group) in ids.iter().zip(attempts.chunks_exact(statuses.len())) {
        let mut first = None;
        for attempt in group {
            let log = attempt
                .record
                .as_ref()
                .map_err(|e| anyhow::anyhow!("invalid OTLP export: {e:#}"))?;
            ensure!(
                matches!(log.body.as_ref().and_then(|v| v.value.as_ref()),
                Some(any_value::Value::StringValue(body)) if body == id),
                "HTTP {} did not carry the submitted log {id}",
                attempt.status
            );
            ensure!(
                *first.get_or_insert(log) == log,
                "log {id} changed across retry"
            );
        }
        ensure!(
            group.iter().filter(|a| a.status == 200).count() == 1,
            "expected exactly one acceptance of {id}"
        );
    }
    Ok(())
}

/// Only the subject's logs series in this pipeline can establish recovery.
fn counter(snapshot: &MetricsResponse, name: &str) -> Result<Option<u64>> {
    let mut found = None;
    for set in &snapshot.metric_sets {
        let matches = |key: &str, value: &str| matches!(set.attributes.get(key), Some(AttributeValue::String(v)) if v == value);
        if set.name != "processor.retry"
            || !matches("pipeline.id", "retry")
            || !matches("node.id", "subject")
        {
            continue;
        }
        for point in &set.metrics {
            if name.strip_prefix("processor.retry.") != Some(point.metadata.name.as_str())
                || !matches!(point.attributes.get("signal"), Some(AttributeValue::String(v)) if v == "logs")
            {
                continue;
            }
            let MetricValue::U64(value) = point.value else {
                anyhow::bail!("{name} is not an integer counter");
            };
            ensure!(
                found.replace(value).is_none(),
                "ambiguous logs counter {name}"
            );
        }
    }
    Ok(found)
}

/// The fresh engine may omit a zero-valued series until the first log arrives.
async fn increases(
    session: &EngineSession,
    before: &MetricsResponse,
    counters: &[(&str, u64)],
    trace: &mut Trace,
) -> Result<Vec<String>> {
    let initial = counters
        .iter()
        .map(|(name, _)| Ok(counter(before, name)?.unwrap_or(0)))
        .collect::<Result<Vec<_>>>()?;
    let mut samples = Vec::new();
    let result = wait_for("retry processor counters to increase", async || {
        let after = session
            .client()
            .telemetry()
            .metrics(&MetricsOptions::default())
            .await?;
        samples = counters
            .iter()
            .zip(&initial)
            .map(|(&(name, expected), &base)| {
                let current = counter(&after, name)?;
                Ok((name, expected, base, current))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(samples.iter().all(|&(_, expected, base, current)| {
            current.and_then(|n| n.checked_sub(base)) == Some(expected)
        }))
    })
    .await;
    let mut evidence = Vec::new();
    let mut missing = Vec::new();
    for (name, expected, base, current) in samples {
        let measured = current.and_then(|n| n.checked_sub(base));
        let proof = if measured == Some(expected) {
            evidence.push(format!("{name} +{expected}"));
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "{name} expected +{expected} from {base}, observed {current:?}"
            ))
        };
        if let Err(error) = trace.assertion(Recovered, recipe::metric(name), proof) {
            missing.push(error.to_string());
        }
    }
    result.with_context(|| format!("retry evidence missing: {}", missing.join(", ")))?;
    Ok(evidence)
}

/// Run the same bounded experiment in full, component and standalone plans.
pub(super) async fn run(engine: &Engine, yaml: &str, trace: &mut Trace) -> Result<String> {
    let recipe = Recipe::parse(yaml, trace)?;
    let server = recipe.backend.start(usize::from(recipe.records)).await?;
    let pipeline = Pipeline::start(
        engine,
        "retry",
        &recipe.pipeline,
        json!({"backend":{"url":server.url}}),
    )
    .await?;
    let before = pipeline
        .session
        .client()
        .telemetry()
        .metrics(&MetricsOptions::default())
        .await?;
    let ids = (0..usize::from(recipe.records))
        .map(|i| pipeline.marker(i))
        .collect::<Vec<_>>();
    let sent = pipeline.send_ids(recipe.records).await;
    let counters = match sent {
        Ok(_) => increases(&pipeline.session, &before, &recipe.counters, trace).await,
        Err(error) => Err(error),
    };
    let shutdown = pipeline.shutdown().await;
    let attempts: Vec<_> = server
        .attempts()
        .await?
        .into_iter()
        .map(|(status, body)| Attempt {
            status,
            record: decode_log(&body),
        })
        .collect();
    trace.sample(
        Recovered,
        Diagnostic::ExportRequests {
            service: "backend".into(),
        },
        Some(attempts.len() as u64),
    );
    let refused = attempts
        .first()
        .is_some_and(|a| a.status == recipe.statuses[0]);
    trace.condition(Refused, recipe::refusal(), refused)?;
    ensure!(
        refused,
        "backend did not record the initial refusal, expected HTTP {}",
        recipe.statuses[0]
    );
    let sequence = trace.assertion(
        Recovered,
        recipe::sequence(&recipe.statuses),
        verify_attempts(&attempts, &ids, &recipe.statuses),
    );
    let accepted = attempts
        .iter()
        .filter(|a| a.status == 200)
        .filter_map(|a| a.record.as_ref().ok())
        .filter_map(|log| match log.body.as_ref()?.value.as_ref()? {
            any_value::Value::StringValue(id) => Some(id.clone()),
            _ => None,
        })
        .collect();
    let delivery = trace.assertion(
        Recovered,
        Rule::delivery("backend", Delivery::ExactlyOnce),
        verify_delivery(ids, accepted),
    );
    sequence?;
    delivery?;
    shutdown?;
    let evidence = counters?;
    Ok(format!(
        "Backend HTTP {:?} per log, {} accepted exactly once. {}.",
        recipe.statuses,
        recipe.records,
        evidence.join(", ")
    ))
}
