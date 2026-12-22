// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::scenario::recipe as yaml;

/// Scenario: the input queue or an idle route is mistaken for evidence of saturation.
/// Guarantees: the admission count, queue depths and processor-specific limit must agree simultaneously.
#[test]
fn requires_pending_work_at_the_admission_boundary() {
    let fanout = Condition::Fanout { limit: 2 };
    let mut state = State {
        admitted: Some(2),
        queued: Some(6),
        active: Some(2),
        throttled: Some(1),
        ..State::default()
    };
    assert!(state.at_limit(fanout, 8));
    state.throttled = Some(0);
    assert!(!state.at_limit(fanout, 8));
    let router = Condition::Router { capacity: 4 };
    let mut state = State {
        admitted: Some(6),
        queued: Some(2),
        slow: Some(4),
        healthy: Some(0),
        slow_capacity: Some(4),
        healthy_capacity: Some(4),
        ..State::default()
    };
    assert!(state.at_limit(router, 8));
    state.healthy = Some(4);
    assert!(!state.at_limit(router, 8));
    state.healthy = None;
    assert!(!state.at_limit(router, 8));
    state.healthy = Some(0);
    state.queued = Some(0);
    assert!(!state.at_limit(router, 8));
    state.queued = Some(2);
    state.admitted = Some(5);
    assert!(!state.at_limit(router, 8));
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
        let _ = recipe::parse(scenario, source)?;
        for (from, to) in [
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
                recipe::parse(scenario, &source.replace(from, to)).is_err(),
                "{id} {from}"
            );
        }
        if scenario != Scenario::BackpressureFanout {
            for (from, to) in [
                ("pdata: 4", "pdata: 6"),
                ("on_full: backpressure", "on_full: reject_immediately"),
                ("route-idle", "route-full"),
            ] {
                assert!(
                    recipe::parse(scenario, &source.replace(from, to)).is_err(),
                    "{id} {from}"
                );
            }
        } else {
            assert!(
                recipe::parse(
                    scenario,
                    &source.replace("max_inflight: 2", "max_inflight: 8")
                )
                .is_err()
            );
            let more = source
                .replace("max_inflight: 2", "max_inflight: 3")
                .replace("equals: 2", "equals: 3");
            assert!(matches!(
                recipe::parse(scenario, &more)?.condition,
                Condition::Fanout { limit: 3 }
            ));
        }
    }
    Ok(())
}
