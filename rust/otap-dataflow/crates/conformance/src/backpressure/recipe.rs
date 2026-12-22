// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bind each scenario to its production processor and check the two observation phases.

use crate::scenario::{Delivery, Expect, Experiment, Rules, Service, Traffic};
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Phases {
    saturated: Rules,
    recovered: Rules,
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

pub(super) fn parse(scenario: Scenario, yaml: &str) -> Result<Recipe> {
    let subject = match scenario {
        Scenario::BackpressureFanout => "processor:fanout",
        Scenario::BackpressureContentRouter => "processor:content_router",
        Scenario::BackpressureTypeRouter => "processor:type_router",
        _ => bail!("unsupported backpressure scenario {scenario:?}"),
    };
    let Experiment {
        pipeline,
        services,
        traffic,
        expect,
    }: Experiment<Services, Traffic<u8>, Phases> = serde_yaml::from_str(yaml)?;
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
    let mut saturated = vec![
        Expect::AdmissionPaused {
            node: "subject".into(),
        },
        Expect::ControlResponsive {
            node: "subject".into(),
        },
        Expect::NoUpstreamNack {},
    ];
    let mut recovered = vec![Expect::delivery("slow", Delivery::ExactlyOnce)];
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
        saturated.push(Expect::gauge("processor.fanout.active", limit));
        saturated.push(Expect::gauge("processor.fanout.throttled", 1));
        recovered.push(Expect::delivery("healthy", Delivery::ExactlyOnce));
        recovered.push(Expect::gauge("processor.fanout.active", 0));
        Condition::Fanout { limit }
    } else {
        ensure!(
            cfg["admission_policy"]["on_full"] == "backpressure"
                && nodes["second"]["type"] == "receiver:otlp"
                && nodes["second"]["config"]["protocols"]["http"]["wait_for_result"] == true
                && capacity < records
                && records > capacity + 2
                && records <= 2 * capacity,
            "router requires two acknowledged inputs, one full route, one idle route and queued input"
        );
        saturated.push(Expect::RouteFull {
            node: "slow".into(),
        });
        saturated.push(Expect::RouteIdle {
            node: "healthy".into(),
        });
        recovered.push(Expect::delivery("healthy", Delivery::None));
        Condition::Router { capacity }
    };
    expect.saturated.require("saturated", saturated)?;
    expect.recovered.require("recovered", recovered)?;
    Ok(Recipe {
        pipeline,
        services,
        records: usize::from(traffic.records),
        condition,
    })
}
