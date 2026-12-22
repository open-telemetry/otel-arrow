// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::pipeline_node::otlp_payload;

/// Scenario: an author changes the workload or adds a second transient refusal.
/// Guarantees: the recipe controls the workload, while missing evidence, retries at ingress and unknown fields fail closed.
#[test]
fn recipe_preserves_the_recovery_contract() -> Result<()> {
    let yaml = recipe::YAML;
    let extended = yaml
        .replace("[503, 200]", "[429, 503, 200]")
        .replace("records: 1", "records: 2");
    let parsed = Recipe::parse(&extended)?;
    assert_eq!(parsed.statuses, [429, 503, 200]);
    assert_eq!(parsed.records, 2);
    assert_eq!(
        parsed.counters,
        [
            ("processor.retry.messages.recovered", 2),
            ("processor.retry.retries.scheduled", 4),
        ]
    );
    for (from, to) in [
        ("client_retries: false", "client_retries: true"),
        ("same_record: true", "same_record: false"),
        ("records: 1", "records: 0"),
        ("records: 1", "records: 1\n  typo: 1"),
        ("[503, 200]", "[200]"),
        ("[503, 200]", "[400, 200]"),
        ("statuses: [503, 200]", "statuses: [502, 200]"),
        ("delivery: exactly-once", "delivery: any"),
        (
            "/expect/2/name",
            json!("processor.retry.messages.recovered"),
        ),
        (
            "/pipeline/nodes/input/config/protocols/http/wait_for_result",
            json!(false),
        ),
    ] {
        let mut changed = yaml.clone();
        *changed.pointer_mut(path).unwrap() = value;
        assert!(Recipe::parse(&changed.to_string()).is_err(), "{path}");
    }
    let mut changed = yaml;
    changed["traffic"]["typo"] = json!(true);
    assert!(Recipe::parse(&changed.to_string()).is_err());
    Ok(())
}

fn attempt(status: u16, id: &str) -> Attempt {
    Attempt {
        status,
        record: decode_log(&otlp_payload(id, "retry", false).1),
    }
}

/// Scenario: a backend observes a missing retry, duplicate acceptance, changed record, or successful first attempt.
/// Guarantees: only the original log refused and subsequently accepted once can pass.
#[test]
fn every_attempt_must_carry_the_original_log() -> Result<()> {
    let check = |attempts: &[Attempt]| verify_attempts(attempts, &["A".to_owned()], &[503, 200]);
    check(&[attempt(503, "A"), attempt(200, "A")])?;
    assert!(check(&[attempt(503, "A")]).is_err());
    assert!(check(&[attempt(200, "A"), attempt(200, "A")]).is_err());
    assert!(check(&[attempt(503, "A"), attempt(200, "A"), attempt(200, "A")]).is_err());
    assert!(check(&[attempt(503, "A"), attempt(200, "B")]).is_err());
    let mut changed = attempt(200, "A");
    changed.record.as_mut().unwrap().resource_logs[0].resource = None;
    assert!(check(&[attempt(503, "A"), changed]).is_err());
    let mut changed = attempt(200, "A");
    changed.record.as_mut().unwrap().resource_logs[0].scope_logs[0].scope = None;
    assert!(check(&[attempt(503, "A"), changed]).is_err());
    let mut batch = otlp_payload("A", "retry", false).1;
    batch.extend(otlp_payload("B", "retry", false).1);
    assert!(decode_log(&batch).is_err());
    assert!(decode_log(&[]).is_err());
    Ok(())
}

/// Scenario: another node, signal or pipeline has retry counters while the subject has none.
/// Guarantees: the observer only credits the subject's single logs series and rejects ambiguous evidence.
#[test]
fn counter_selection_is_scoped_to_the_retry_experiment() -> Result<()> {
    let sample = |pipeline: &str, node: &str, signal: &str| {
        json!({
            "name": "processor.retry", "brief": "retry",
            "attributes": {"pipeline.id":{"String":pipeline}, "node.id":{"String":node}},
            "metrics": [{"name":"messages.recovered", "brief":"recovered", "unit":"{message}",
                "instrument":"counter", "value_type":"u64", "value":1, "attributes":{"signal":{"String":signal}}}]
        })
    };
    let name = "processor.retry.messages.recovered";
    let mut snapshot: MetricsResponse = serde_json::from_value(json!({
        "timestamp":"now", "metric_sets": [
            sample("other","subject","logs"), sample("retry","out","logs"),
            sample("retry","subject","metrics")
        ]
    }))?;
    assert_eq!(counter(&snapshot, name)?, None);
    let point = serde_json::from_value(sample("retry", "subject", "logs"))?;
    snapshot.metric_sets.push(point);
    assert_eq!(counter(&snapshot, name)?, Some(1));
    assert_eq!(
        counter(&snapshot, "processor.retry.retries.scheduled")?,
        None
    );
    snapshot
        .metric_sets
        .push(snapshot.metric_sets.last().unwrap().clone());
    assert!(counter(&snapshot, name).is_err());
    Ok(())
}
