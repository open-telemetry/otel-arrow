// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared deployment boundary for YAML behavior checks. Each scenario supplies
//! a real DFE pipeline, drives its own workload and judges its own observations.

mod backend;
mod expect;
mod pipeline;
pub use backend::{Backend, Service};
use expect::Phases;
pub use expect::Trace;
use otel_arrow_dfe_conformance_model::experiment::Status;
pub use otel_arrow_dfe_conformance_model::experiment::{Delivery, Diagnostic, Phase, Rule};
pub(crate) use pipeline::{Deployment, InputViolation, Pipeline};

use anyhow::{Context, Result, bail, ensure};
use otel_arrow_dfe_conformance_model::Scenario;
use otel_arrow_dfe_validation::deployment::Engine;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;

/// An ID names the workload file. Its catalog scenario selects the reusable
/// Rust orchestration. Two cases can exercise the same component independently.
pub fn recipe(id: &str) -> Result<&'static str> {
    static RECIPES: include_dir::Dir<'_> =
        include_dir::include_dir!("$CARGO_MANIFEST_DIR/scenarios");
    RECIPES
        .get_file(format!("{id}.yaml"))
        .and_then(|f| f.contents_utf8())
        .with_context(|| format!("missing scenarios/{id}.yaml"))
}

/// Bound setup, traffic and pipeline shutdown. Keep the engine owner outside
/// the timeout so even a cancelled workload gets a bounded process shutdown.
pub async fn run(
    engine: &Engine,
    id: &str,
    scenario: Scenario,
    trace: &mut Trace,
) -> Result<String> {
    let yaml = recipe(id)?;
    let mut deployment = Deployment::new(engine);
    let result = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        match scenario {
            Scenario::FiniteIdDrain => {
                crate::drain::finite_id_drain(&mut deployment, yaml, trace).await
            }
            Scenario::WireFidelity => crate::wire_fidelity::run(&mut deployment, yaml, trace).await,
            Scenario::RetryRecovery => {
                crate::retry_recovery::run(&mut deployment, yaml, trace).await
            }
            Scenario::BackpressureFanout
            | Scenario::BackpressureContentRouter
            | Scenario::BackpressureTypeRouter => {
                crate::backpressure::run(&mut deployment, scenario, yaml, trace).await
            }
            _ => bail!("no YAML runner for {scenario:?}"),
        }
    })
    .await
    .with_context(|| format!("{id} timed out"))
    .and_then(|r| r);
    let result = deployment.finish(result).await;
    // An interrupted run cannot earn a pass, even if cleanup was the
    // only remaining step. Reserve failure for an observed violation.
    trace.0.verdict = match trace.0.assessed_status() {
        Status::Passed if result.is_err() => Status::Inconclusive,
        status => status,
    };
    result
        .and_then(|summary| {
            ensure!(
                trace.0.verdict == Status::Passed,
                "required scenario evidence missing"
            );
            Ok(summary)
        })
        .with_context(|| format!("scenarios/{id}.yaml"))
}

/// All recipes use the same phase vocabulary. Only the pipeline is interpreted by DFE.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Experiment<Services, Traffic> {
    pub services: Services,
    pub pipeline: Value,
    pub traffic: Traffic,
    pub establish: Phases<Rule>,
    pub expect: Phases<Rule>,
    #[serde(default)]
    pub observe: Phases<Diagnostic>,
}

impl<S: DeserializeOwned, T: DeserializeOwned> Experiment<S, T> {
    /// Decode through a YAML value so duplicate phase keys cannot replace earlier rules.
    pub fn parse(yaml: &str) -> Result<Self> {
        Ok(serde_yaml::from_value(serde_yaml::from_str(yaml)?)?)
    }
}

/// Shared OTLP log workload. A recipe specifies either a count or structured examples.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Traffic<R> {
    protocol: String,
    signal: String,
    client_retries: bool,
    pub concurrency: Option<u8>,
    pub records: R,
}

impl<R> Traffic<R> {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.concurrency.unwrap_or(1) == 1,
            "expected sequential submission"
        );
        self.validate_logs()
    }

    pub fn validate_logs(&self) -> Result<()> {
        ensure!(
            self.protocol == "otlp-http" && self.signal == "logs" && !self.client_retries,
            "expected OTLP/HTTP logs with client_retries: false"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Services {
    pub backend: Service,
}

/// Compare IDs with multiplicity. Reordering is allowed, while a duplicate cannot stand in for a lost record.
pub fn verify_delivery(mut admitted: Vec<String>, mut delivered: Vec<String>) -> Result<()> {
    delivered.sort_unstable();
    admitted.sort_unstable();
    ensure!(
        delivered == admitted,
        "admitted {admitted:?}, delivered {delivered:?}"
    );
    Ok(())
}
