// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bind each scenario to its production processor and check the two observation phases.

use crate::scenario::{
    Delivery, Diagnostic, Experiment,
    Phase::{Recovered, Saturated},
    Rule, Service, Trace, Traffic,
};
use anyhow::{Context, Result, bail, ensure};
use otel_arrow_dfe_conformance_model::Scenario;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Services {
    pub healthy: Service,
    pub slow: Service,
}

/// One wave must exceed the admission limit and fit within the ingress budget.
pub(super) struct Recipe {
    pub pipeline: Value,
    pub services: Services,
    pub records: usize,
    pub condition: Condition,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Condition {
    Fanout { limit: u64 },
    Router { capacity: u64 },
}

impl Condition {
    pub fn boundary(self) -> Rule {
        match self {
            Self::Fanout { limit } => Rule::gauge("processor.fanout.active", limit),
            Self::Router { .. } => Rule::RouteFull {
                node: "slow".into(),
            },
        }
    }
}

pub(super) fn held() -> Rule {
    Rule::ResponseHeld {
        service: "slow".into(),
    }
}

pub(super) fn backlog() -> Rule {
    Rule::UpstreamBacklog {
        node: "subject".into(),
        minimum: 1,
    }
}

pub(super) fn parse(scenario: Scenario, yaml: &str, trace: &mut Trace) -> Result<Recipe> {
    let subject = match scenario {
        Scenario::BackpressureFanout => "processor:fanout",
        Scenario::BackpressureContentRouter => "processor:content_router",
        Scenario::BackpressureTypeRouter => "processor:type_router",
        _ => bail!("unsupported backpressure scenario {scenario:?}"),
    };
    let experiment: Experiment<Services, Traffic<u8>> = Experiment::parse(yaml)?;
    let Experiment {
        pipeline,
        services,
        traffic,
        ..
    } = &experiment;
    traffic.validate_logs()?;
    ensure!(
        traffic.concurrency == Some(traffic.records) && (1..=64).contains(&traffic.records),
        "backpressure requires one concurrent wave of up to 64 logs"
    );
    let records = u64::from(traffic.records);
    let capacity = pipeline["policies"]["channel_capacity"]["pdata"]
        .as_u64()
        .context("set a finite pdata capacity")?;
    let nodes = &pipeline["nodes"];
    let cfg = &nodes["subject"]["config"];
    ensure!(
        nodes["subject"]["type"] == subject
            && nodes["input"]["config"]["protocols"]["http"]["wait_for_result"] == true
            && nodes["slow"]["config"]["max_in_flight"] == 1
            && nodes["slow"]["config"]["endpoint"] == "{{ slow.url }}"
            && nodes["healthy"]["config"]["endpoint"] == "{{ healthy.url }}"
            && services.slow == Service::Hold
            && services.healthy == Service::Accept,
        "expected {subject}, acknowledged input and separate healthy and held OTLP outputs"
    );
    // Bind the observations to the actual edges, including which output is idle.
    use serde_json::json;
    let (input, healthy, slow) = match scenario {
        Scenario::BackpressureFanout => {
            ensure!(
                cfg["destinations"] == json!([{"port":"slow"},{"port":"healthy"}]),
                "put the held destination first to distinguish parallel from serial dispatch"
            );
            (json!("input"), "healthy", "slow")
        }
        Scenario::BackpressureTypeRouter => (json!(["input", "second"]), "metrics", "logs"),
        Scenario::BackpressureContentRouter => {
            ensure!(
                cfg["routing_key"] == json!({"resource_attribute":"service.name"})
                    && cfg["routes"] == json!({"pressure":"hit"})
                    && cfg["default_output"] == "miss",
                "pressure logs must match the hit route"
            );
            (json!(["input", "second"]), "miss", "hit")
        }
        _ => anyhow::bail!("expected a pressure recipe"),
    };
    let edges = pipeline["connections"]
        .as_array()
        .context("missing connections")?;
    let required = [
        json!({"from":input, "to":"subject"}),
        json!({"from":format!("subject[\"{healthy}\"]"),"to":"healthy"}),
        json!({"from":format!("subject[\"{slow}\"]"),"to":"slow"}),
    ];
    ensure!(
        edges.len() == required.len() && required.iter().all(|edge| edges.contains(edge)),
        "connect both subject outputs to the expected backends"
    );
    let mut saturated = vec![
        Rule::AdmissionPaused {
            node: "subject".into(),
        },
        Rule::ControlResponsive {
            node: "subject".into(),
        },
        Rule::NoUpstreamNack {},
        Rule::NoPrematureAck {},
    ];
    let mut recovered = vec![
        Rule::AllInputsAcknowledged {},
        Rule::AdmissionResumed {
            node: "subject".into(),
        },
        Rule::delivery("slow", Delivery::ExactlyOnce),
    ];
    let condition = if scenario == Scenario::BackpressureFanout {
        let limit = cfg["max_inflight"]
            .as_u64()
            .context("missing max_inflight")?;
        ensure!(
            cfg["await_ack"] == "all"
                && cfg["mode"] == "parallel"
                && limit > 0
                && limit < records
                && records <= capacity,
            "fan-out needs parallel acknowledgements from both outputs and more records than max_inflight"
        );
        saturated.push(Rule::gauge("processor.fanout.throttled", 1));
        saturated.push(Rule::RouteProgress {
            service: "healthy".into(),
        });
        recovered.push(Rule::delivery("healthy", Delivery::ExactlyOnce));
        recovered.push(Rule::gauge("processor.fanout.active", 0));
        recovered.push(Rule::gauge("processor.fanout.throttled", 0));
        Condition::Fanout { limit }
    } else {
        ensure!(
            cfg["admission_policy"]["on_full"] == "backpressure"
                && nodes["second"]["type"] == "receiver:otlp"
                && nodes["second"]["config"]["protocols"]["http"]["wait_for_result"] == true
                // One request in flight, one parked at the router, and one queued upstream.
                && records >= capacity.saturating_add(3)
                && records <= capacity.saturating_mul(2),
            "router requires two acknowledged inputs, one full route, one idle route and queued input"
        );
        saturated.push(Rule::RouteIdle {
            node: "healthy".into(),
        });
        recovered.push(Rule::delivery("healthy", Delivery::None));
        Condition::Router { capacity }
    };
    *trace = experiment.validate(
        [
            (Saturated, held()),
            (Saturated, backlog()),
            (Saturated, condition.boundary()),
        ],
        saturated
            .into_iter()
            .map(|rule| (Saturated, rule))
            .chain(recovered.into_iter().map(|rule| (Recovered, rule))),
        &[
            (
                Saturated,
                Diagnostic::QueueDepth {
                    node: "subject".into(),
                },
            ),
            (
                Saturated,
                Diagnostic::QueueDepth {
                    node: "slow".into(),
                },
            ),
            (
                Saturated,
                Diagnostic::AdmittedRecords {
                    node: "subject".into(),
                },
            ),
            (
                Saturated,
                Diagnostic::PendingRequests {
                    service: "slow".into(),
                },
            ),
            (Recovered, Diagnostic::RecoveryDuration {}),
            (
                Recovered,
                Diagnostic::QueueDepth {
                    node: "subject".into(),
                },
            ),
        ],
    )?;
    Ok(Recipe {
        pipeline: experiment.pipeline,
        services: experiment.services,
        records: records as usize,
        condition,
    })
}
