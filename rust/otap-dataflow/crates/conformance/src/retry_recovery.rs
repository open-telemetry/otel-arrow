// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Drive a real OTLP -> retry -> OTLP/HTTP pipeline through a transient refusal.
//! The backend witnesses what crossed the wire. The processor counters establish
//! which node scheduled the retry and observed its downstream acknowledgement.
mod recipe;
#[cfg(test)]
mod tests;

use super::pipeline_node::otlp_payload;
use super::scenario::{
    Delivery, Deployment, Diagnostic,
    Phase::{Recovered, Refused},
    Rule, Trace, verify_delivery,
};
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_admin_api::telemetry::{
    AttributeValue, MetricValue, MetricsOptions, MetricsResponse,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::{
    collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value,
};
use otel_arrow_dfe_validation::deployment::{EngineSession, wait_for};
use prost::Message;
use recipe::Recipe;
use serde_json::json;

/// Record both the backend decision and the single log that caused it.
struct Attempt {
    status: u16,
    record: Result<ExportLogsServiceRequest>,
}

fn decode_log(bytes: &[u8]) -> Result<ExportLogsServiceRequest> {
    let mut export = ExportLogsServiceRequest::decode(bytes)?;
    let [resource] = export.resource_logs.as_mut_slice() else {
        anyhow::bail!("expected one resource per attempt");
    };
    let [scope] = resource.scope_logs.as_mut_slice() else {
        anyhow::bail!("expected one scope per attempt");
    };
    let [log] = scope.log_records.as_mut_slice() else {
        anyhow::bail!("expected one log per attempt");
    };
    // OTLP attributes are unordered. Resource and scope identity still matter.
    log.attributes.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(export)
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
        let original = decode_log(&otlp_payload(id, "retry", false).1)?;
        for attempt in group {
            let log = attempt
                .record
                .as_ref()
                .map_err(|e| anyhow::anyhow!("invalid OTLP export: {e:#}"))?;
            ensure!(
                log == &original,
                "HTTP {} changed the submitted record, resource or scope for {id}",
                attempt.status
            );
        }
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
        // A cumulative counter that overshoots cannot recover.
        Ok(samples.iter().any(|&(_, expected, base, current)| {
            current.is_some_and(|v| v < base || v - base > expected)
        }) || samples.iter().all(|&(_, expected, base, current)| {
            current.and_then(|n| n.checked_sub(base)) == Some(expected)
        }))
    })
    .await;
    let result = match result {
        Err(error) if !error.is::<tokio::time::error::Elapsed>() => return Err(error),
        other => other,
    };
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
    ensure!(
        missing.is_empty(),
        "retry counter mismatch: {}",
        missing.join(", ")
    );
    Ok(evidence)
}

/// Run the same bounded experiment in full, component and standalone plans.
pub(super) async fn run(
    deployment: &mut Deployment<'_>,
    yaml: &str,
    trace: &mut Trace,
) -> Result<String> {
    let recipe = Recipe::parse(yaml, trace)?;
    let server = recipe.backend.start(usize::from(recipe.records)).await?;
    let pipeline = deployment
        .start(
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
    let sent = async {
        for (n,id) in ids.iter().enumerate() {
            let expected = (n+1)*recipe.statuses.len();
            let request = pipeline.send(id, otlp_payload(id,"retry",false).1);
            tokio::pin!(request);
            tokio::select! {
                biased;
                ack = &mut request => {
                    ack?;
                    return Err(crate::scenario::InputViolation("acknowledged before backend acceptance").into());
                }
                ready = wait_for("final backend attempt", async || Ok(server.requests() >= expected)) => ready?,
            }
            server.release_through(expected);
            request.await?;
        }
        Ok(())
    }.await;
    server.release();
    let counters = match trace.acknowledgement(Recovered, sent) {
        Ok(_) => increases(&pipeline.session, &before, &recipe.counters, trace).await,
        Err(error) if error.is::<crate::scenario::InputViolation>() => Err(error),
        Err(error) => return Err(error),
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
        recipe::sequence(),
        verify_attempts(&attempts, &ids, &recipe.statuses),
    );
    let accepted = attempts
        .iter()
        .filter(|a| a.status == 200)
        .filter_map(|a| a.record.as_ref().ok())
        .filter_map(|log| {
            match log
                .resource_logs
                .first()?
                .scope_logs
                .first()?
                .log_records
                .first()?
                .body
                .as_ref()?
                .value
                .as_ref()?
            {
                any_value::Value::StringValue(id) => Some(id.clone()),
                _ => None,
            }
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
