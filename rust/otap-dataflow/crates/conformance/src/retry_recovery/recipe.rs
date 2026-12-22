// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Parse the experiment before launching the engine. Keep DFE node settings in
//! their native format so the deployed candidate validates its own configuration.
use crate::scenario::{
    Delivery, Diagnostic, Experiment,
    Phase::{Recovered, Refused},
    Rule, Service, Services, Trace, Traffic,
};
use anyhow::{Result, ensure};

use serde_json::Value;

#[cfg(test)]
pub(super) const YAML: &str = include_str!("../../scenarios/retry-recovery.yaml");

/// Validated inputs for one sequential workload. Each record starts with a fresh refusal.
pub(super) struct Recipe {
    pub pipeline: Value,
    pub backend: Service,
    pub statuses: Vec<u16>,
    pub records: u8,
    pub counters: [(&'static str, u64); 2],
}

pub(super) fn refusal() -> Rule {
    Rule::TransientRefusal {
        service: "backend".into(),
    }
}
pub(super) fn sequence(statuses: &[u16]) -> Rule {
    Rule::DeliveryAttempts {
        service: "backend".into(),
        statuses: statuses.to_owned(),
        same_record: true,
    }
}
pub(super) fn metric(name: &str) -> Rule {
    Rule::MetricIncrease {
        node: "subject".into(),
        name: name.into(),
    }
}

impl Recipe {
    /// An edited recipe cannot earn recovery credit for a healthy-only path,
    /// client-side retries, missing processor evidence or duplicate acceptance.
    pub fn parse(yaml: &str, trace: &mut Trace) -> Result<Self> {
        let experiment: Experiment<Services, Traffic<u8>> = Experiment::parse(yaml)?;
        let Experiment {
            services,
            pipeline,
            traffic,
            ..
        } = &experiment;
        traffic.validate()?;
        ensure!(
            traffic.records > 0,
            "retry recovery requires an OTLP backend and a positive record count"
        );
        let nodes = &pipeline["nodes"];
        ensure!(
            nodes["subject"]["type"] == "processor:retry"
                && nodes["out"]["type"] == "exporter:otlp_http"
                && nodes["out"]["config"]["endpoint"] == "{{ backend.url }}"
                && nodes["input"]["config"]["protocols"]["http"]["wait_for_result"] == true,
            "retry recovery requires processor:retry and an input that waits for the result"
        );
        let Service::Responses(statuses) = &services.backend else {
            anyhow::bail!("retry recovery needs a finite sequence of backend responses");
        };
        ensure!(
            statuses.len() >= 2
                && statuses.last() == Some(&200)
                && statuses[..statuses.len() - 1]
                    .iter()
                    .all(|s| matches!(s, 429 | 502 | 503 | 504)),
            "expect retryable refusals followed by exactly one accepted response"
        );
        let statuses = statuses.clone();
        // Do not accept a partial scrape from the first log in a longer workload.
        let logs = u64::from(traffic.records);
        let counters = [
            ("processor.retry.messages.recovered", logs),
            (
                "processor.retry.retries.scheduled",
                logs * (statuses.len() - 1) as u64,
            ),
        ];
        *trace = experiment.validate(
            [(Refused, refusal())],
            [
                (Recovered, sequence(&statuses)),
                (Recovered, Rule::delivery("backend", Delivery::ExactlyOnce)),
                (Recovered, metric(counters[0].0)),
                (Recovered, metric(counters[1].0)),
            ],
            &[(
                Recovered,
                Diagnostic::ExportRequests {
                    service: "backend".into(),
                },
            )],
        )?;
        let records = traffic.records;
        Ok(Self {
            pipeline: experiment.pipeline,
            backend: experiment.services.backend,
            statuses,
            records,
            counters,
        })
    }
}
