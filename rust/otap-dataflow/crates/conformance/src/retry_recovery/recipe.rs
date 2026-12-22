// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Parse the experiment before launching the engine. Keep DFE node settings in
//! their native format so the deployed candidate validates its own configuration.
use crate::scenario::{Delivery, Expect, Experiment, Rules, Service, Services, Traffic};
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

impl Recipe {
    /// An edited recipe cannot earn recovery credit for a healthy-only path,
    /// client-side retries, missing processor evidence or duplicate acceptance.
    pub fn parse(yaml: &str) -> Result<Self> {
        let Experiment {
            services,
            pipeline,
            traffic,
            expect,
        }: Experiment<Services, Traffic<u8>, Rules> = serde_yaml::from_str(yaml)?;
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
        let mut required = vec![
            Expect::DeliveryAttempts {
                service: "backend".into(),
                statuses: statuses.clone(),
                same_record: true,
            },
            Expect::delivery("backend", Delivery::ExactlyOnce),
        ];
        required.extend(counters.iter().map(|&(name, _)| Expect::MetricIncrease {
            node: "subject".into(),
            name: name.to_owned(),
        }));
        expect.require("retry recovery", required)?;
        Ok(Self {
            pipeline,
            backend: services.backend,
            statuses,
            records: traffic.records,
            counters,
        })
    }
}
