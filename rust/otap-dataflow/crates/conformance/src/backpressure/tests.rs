// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::scenario::recipe as yaml;

/// Scenario: different buffering strategies leave different amounts of data upstream.
/// Guarantees: a full output and pending input are necessary, but the internal distribution is diagnostic.
#[test]
fn requires_pending_work_at_the_admission_boundary() {
    let router = Condition::Router { capacity: 4 };
    let mut state = State {
        admitted: Some(6),
        queued: Some(2),
        slow: Some(4),
        slow_capacity: Some(4),
        ..State::default()
    };
    assert!(state.at_limit(router) && state.backlog());
    assert!(state.paused(router, Some(6)));
    assert!(!state.paused(router, Some(5)));
    assert!(!state.paused(router, None));
    state.queued = Some(3);
    state.admitted = Some(5);
    assert!(state.at_limit(router) && state.backlog());
    state.queued = Some(0);
    assert!(!state.backlog());
    state.queued = None;
    assert!(!state.backlog());
    state.slow = Some(3);
    assert!(!state.at_limit(router));
    state.active = Some(2);
    assert!(state.at_limit(Condition::Fanout { limit: 2 }));
    state.admitted = Some(1);
    assert!(!state.at_limit(Condition::Fanout { limit: 2 }));
}

/// Parse into a fresh report in each validation test.
fn parse(scenario: Scenario, source: &str) -> Result<recipe::Recipe> {
    recipe::parse(scenario, source, &mut Trace::default())
}

/// Scenario: a workload no longer fills the selected route or accepts errors as successful admission.
/// Guarantees: the three pressure recipes reject weakened observations and invalid load settings.
#[test]
fn protects_both_backpressure_phases() -> Result<()> {
    for (id, scenario) in [
        ("backpressure-fanout", Scenario::BackpressureFanout),
        ("backpressure-type-router", Scenario::BackpressureTypeRouter),
        (
            "backpressure-content-router",
            Scenario::BackpressureContentRouter,
        ),
    ] {
        let source = yaml(id)?;
        let _ = parse(scenario, source)?;
        for (from, to) in [
            ("to: slow}", "to: healthy}"),
            ("concurrency: 8", "concurrency: 2"),
            ("client_retries: false", "client_retries: true"),
            ("hold-response", "immediate"),
            ("control-responsive", "no-upstream-nack"),
            ("wait_for_result: true", "wait_for_result: false"),
            (
                "service: slow, delivery: exactly-once",
                "service: slow, delivery: none",
            ),
            ("no-upstream-nack", "unknown"),
        ] {
            assert!(
                parse(scenario, &source.replace(from, to)).is_err(),
                "{id} {from}"
            );
        }
        if scenario == Scenario::BackpressureContentRouter {
            for (from, to) in [
                ("default_output: miss", "default_output: hit"),
                ("service.name", "service.other"),
                ("pressure: hit", "pressure: miss"),
            ] {
                assert!(
                    parse(scenario, &source.replace(from, to)).is_err(),
                    "{from}"
                );
            }
        }
        if scenario != Scenario::BackpressureFanout {
            for (from, to) in [
                ("pdata: 4", "pdata: 8"),
                ("pdata: 4", "pdata: 6"),
                ("on_full: backpressure", "on_full: reject_immediately"),
                ("route-idle", "route-full"),
            ] {
                assert!(
                    parse(scenario, &source.replace(from, to)).is_err(),
                    "{id} {from}"
                );
            }
        } else {
            assert!(
                parse(
                    scenario,
                    &source.replace("max_inflight: 2", "max_inflight: 8")
                )
                .is_err()
            );
            let more = source
                .replace("max_inflight: 2", "max_inflight: 3")
                .replace("equals: 2", "equals: 3");
            assert!(matches!(
                parse(scenario, &more)?.condition,
                Condition::Fanout { limit: 3 }
            ));
        }
    }
    Ok(())
}

/// Scenario: an author edits the type router recipe and tries to downgrade an assertion.
/// Guarantees: only optional readings can be removed, and they cannot contain predicates.
#[test]
fn separates_pressure_conditions_assertions_and_readings() -> Result<()> {
    let yaml = yaml("backpressure-type-router")?;
    let scenario = Scenario::BackpressureTypeRouter;
    use serde_json::{Value, json};
    for newline in ["\n", "\r\n"] {
        let text = yaml.replace("\r\n", "\n").replace('\n', newline);
        let _ = parse(scenario, &text)?;
        let original: Value = serde_yaml::from_str(&text)?;
        let mut required = original.clone();
        let _ = required.as_object_mut().unwrap().remove("observe");
        let mut trace = Trace::default();
        let _ = recipe::parse(scenario, &serde_yaml::to_string(&required)?, &mut trace)?;
        assert!(trace.0.observe.is_empty());
        assert!(parse(scenario, &format!("establish: {{}}{newline}{text}")).is_err());
        for (section, index) in [("establish", 2), ("expect", 3)] {
            let mut changed = original.clone();
            let _ = changed[section]["saturated"]
                .as_array_mut()
                .unwrap()
                .remove(index);
            assert!(
                parse(scenario, &serde_yaml::to_string(&changed)?).is_err(),
                "{section}"
            );
        }
        for (pointer, value) in [
            ("/establish/saturated", json!([])),
            ("/establish/saturated/1/minimum", json!(0)),
            ("/observe/saturated/1", json!({"kind":"no-upstream-nack"})),
            (
                "/observe/saturated/1",
                json!({"kind":"queue-depth","node":"slow","equals":4}),
            ),
            ("/observe/saturated/1/node", json!("subject")),
            (
                "/observe",
                json!({"delivered":original["observe"]["saturated"]}),
            ),
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(pointer).unwrap() = value;
            assert!(
                parse(scenario, &serde_yaml::to_string(&changed)?).is_err(),
                "{pointer}"
            );
        }
    }
    Ok(())
}

/// Scenario: the probe times out, records a violation early, or samples a different queue depth.
/// Guarantees: diagnostics never decide the verdict and incomplete evidence cannot pass.
#[test]
fn pressure_verdict_requires_evidence_even_without_diagnostics() -> Result<()> {
    use otel_arrow_dfe_conformance_model::experiment::{Evidence, Status};
    let mut trace = Trace::default();
    let _ = recipe::parse(
        Scenario::BackpressureTypeRouter,
        yaml("backpressure-type-router")?,
        &mut trace,
    )?;
    assert_eq!(trace.0.assessed_status(), Status::Inconclusive);
    assert!(
        trace
            .acknowledgement(Recovered, Err(anyhow::anyhow!("decode error")))
            .is_err()
    );
    assert_eq!(trace.0.assessed_status(), Status::Inconclusive);
    assert!(
        trace
            .acknowledgement(
                Recovered,
                Err(crate::scenario::InputViolation("refused").into())
            )
            .is_err()
    );
    assert_eq!(trace.0.assessed_status(), Status::Failed);
    trace.acknowledgement(Recovered, Ok(()))?;
    let nack = Rule::NoUpstreamNack {};
    assert!(
        trace
            .assertion(Saturated, nack, require(false, "refused"))
            .is_err()
    );
    assert_eq!(trace.0.assessed_status(), Status::Failed);
    for step in &mut trace.0.expect {
        step.status = Status::Passed;
    }
    assert_eq!(trace.0.assessed_status(), Status::Inconclusive);
    for step in &mut trace.0.establish {
        step.status = Status::Established;
    }
    for value in [None, Some(0), Some(13)] {
        trace.sample(
            Saturated,
            Diagnostic::QueueDepth {
                node: "subject".into(),
            },
            value,
        );
        trace.0.verdict = trace.0.assessed_status();
        let report: Evidence = serde_json::from_slice(&serde_json::to_vec(&trace.0)?)?;
        assert_eq!(report.observe[0].value, value);
        assert_eq!(report.verdict, Status::Passed);
        assert_eq!(report.assessed_status(), Status::Passed);
    }
    Ok(())
}
