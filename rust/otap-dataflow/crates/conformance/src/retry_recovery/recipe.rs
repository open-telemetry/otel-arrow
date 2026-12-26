// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Parse the experiment before launching the engine. Keep DFE node settings in
//! their native format so the deployed candidate validates its own configuration.
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;

pub(super) const YAML: &str = include_str!("../../scenarios/retry-recovery.yaml");

/// Validated inputs for one sequential workload. Each record starts with a fresh refusal.
pub(super) struct Recipe {
    pub pipeline: Value,
    pub responses: Vec<u16>,
    pub statuses: Vec<u16>,
    pub records: u8,
    pub counters: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Experiment {
    services: Services,
    pipeline: Value,
    traffic: Traffic,
    expect: Vec<Expectation>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Services {
    backend: Backend,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Backend {
    kind: String,
    responses: Vec<u16>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Traffic {
    protocol: String,
    signal: String,
    records: u8,
    client_retries: bool,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum Expectation {
    DeliveryAttempts {
        service: String,
        statuses: Vec<u16>,
        same_record: bool,
    },
    AcceptedRecords {
        service: String,
        delivery: String,
    },
    MetricIncrease {
        node: String,
        name: String,
    },
}

impl Recipe {
    /// An edited recipe cannot earn recovery credit for a healthy-only path,
    /// client-side retries, missing processor evidence or duplicate acceptance.
    pub fn parse(yaml: &str) -> Result<Self> {
        let Experiment {
            services,
            pipeline,
            traffic,
            expect,
        } = serde_yaml::from_str(yaml)?;
        ensure!(
            services.backend.kind == "otlp-http"
                && traffic.protocol == "otlp-http"
                && traffic.signal == "logs"
                && traffic.records > 0
                && !traffic.client_retries,
            "retry recovery requires OTLP/HTTP logs, a positive record count and client_retries: false"
        );
        let nodes = &pipeline["nodes"];
        ensure!(
            nodes["subject"]["type"] == "processor:retry"
                && nodes["input"]["config"]["protocols"]["http"]["wait_for_result"] == true,
            "retry recovery requires processor:retry and an input that waits for the result"
        );
        let mut attempts = None;
        let mut acceptance = false;
        let mut counters = Vec::new();
        for rule in expect {
            match rule {
                Expectation::DeliveryAttempts {
                    service,
                    statuses,
                    same_record,
                } => {
                    ensure!(
                        service == "backend" && same_record && attempts.is_none(),
                        "expected one backend delivery-attempts rule with same_record: true"
                    );
                    attempts = Some(statuses);
                }
                Expectation::AcceptedRecords { service, delivery } => {
                    ensure!(
                        service == "backend" && delivery == "exactly-once" && !acceptance,
                        "expected one exactly-once backend acceptance rule"
                    );
                    acceptance = true;
                }
                Expectation::MetricIncrease { node, name } => {
                    ensure!(
                        node == "subject" && !counters.contains(&name),
                        "expected a distinct retry counter on subject: {name}"
                    );
                    counters.push(name);
                }
            }
        }
        let statuses = attempts.unwrap_or_default();
        ensure!(
            acceptance
                && statuses.len() >= 2
                && statuses.last() == Some(&200)
                && statuses[..statuses.len() - 1]
                    .iter()
                    .all(|s| matches!(s, 429 | 502 | 503 | 504)),
            "expect retryable refusals followed by exactly one accepted response"
        );
        ensure!(
            services.backend.responses == statuses,
            "backend responses must match the expected attempt sequence"
        );
        counters.sort();
        ensure!(
            counters
                == [
                    "processor.retry.messages.recovered",
                    "processor.retry.retries.scheduled"
                ],
            "expect both the scheduled and recovered retry counters"
        );
        Ok(Self {
            pipeline,
            responses: services.backend.responses,
            statuses,
            records: traffic.records,
            counters,
        })
    }
}
