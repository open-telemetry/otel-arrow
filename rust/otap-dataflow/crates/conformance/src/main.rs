// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Deployment driver for `cargo xtask conformance`.
//!
//! [`plan::ExecutionPlan`] selects contracts for the whole engine or one component URN.
//! For a component rollout, follow [`fixtures::Fixture`] from the YAML catalog into
//! [`live::exercise`], which changes a running pipeline and observes each operation.
//! [`scenario`] loads YAML workloads and dispatches the corresponding deployment checks.
//! [`dashboard`] and [`reconfiguration`] coordinate their own engine-wide experiments.
//! The driver writes observations as JSON. The xtask uses them for coverage and reporting.
#![allow(clippy::print_stderr)]
mod backpressure;
mod dashboard;
mod drain;
mod fixture_session;
mod fixtures;
mod live;
mod pipeline_node;
mod plan;
mod reconfiguration;
mod released;
mod retry_recovery;
mod scenario;
mod tls;
mod wire_fidelity;
// Link the production component registrations exercised by this build.
use otel_arrow_dfe_contrib_extensions as _;
use otel_arrow_dfe_contrib_nodes as _;
#[cfg(feature = "offline-fixtures")]
use otel_arrow_dfe_wasm_host as _;

use anyhow::{Result, ensure};
use otel_arrow_dfe_conformance_model::catalog as contracts;
use otel_arrow_dfe_validation::deployment::Engine;
use plan::ExecutionPlan;
use std::collections::BTreeSet;

/// Run the selected plan and write its observations before returning a failing exit status.
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [flag, binary, output, revision, options @ ..] = args.as_slice() else {
        anyhow::bail!(
            "usage: conformance --binary PATH OUTPUT.json REVISION [--component FULL_URN | --check ID] [--with PREREQUISITE]..."
        );
    };
    ensure!(flag == "--binary", "expected --binary PATH");
    let engine = Engine::new(binary)?;
    let catalog = fixtures::catalog()?;
    let contracts = contracts()?;
    let mut selected = None;
    let mut check = None;
    let mut enabled = BTreeSet::new();
    if cfg!(target_os = "linux") {
        let _ = enabled.insert("linux".to_owned());
    }
    for pair in options.chunks(2) {
        let [flag, name] = pair else {
            anyhow::bail!("expected --with PREREQUISITE");
        };
        if flag == "--check" {
            ensure!(check.replace(name.as_str()).is_none(), "select one check");
            continue;
        }
        if flag == "--component" {
            ensure!(
                selected.replace(name.as_str()).is_none(),
                "select one component"
            );
            continue;
        }
        ensure!(
            flag == "--with" && catalog.values().any(|f| f.requires.contains(name)),
            "unknown fixture prerequisite {pair:?}"
        );
        let _ = enabled.insert(name.clone());
    }
    let plan = if let Some(id) = check {
        ensure!(
            selected.is_none(),
            "--check selects a standalone deployment"
        );
        ExecutionPlan::standalone(id, &contracts, &enabled)?
    } else {
        ExecutionPlan::new(selected, &contracts, &catalog, &enabled)?
    };
    let observed = plan.run(&engine, revision).await;
    if let Some(urn) = selected {
        let report = plan.component_report(urn, observed);
        std::fs::write(output, serde_json::to_vec_pretty(&report)?)?;
        ensure!(
            report.blocking_findings().is_empty(),
            "component observations incomplete for {urn}"
        );
    } else {
        std::fs::write(output, serde_json::to_vec_pretty(&observed)?)?;
        ensure!(
            observed.checks.values().all(|&passed| passed),
            "one or more conformance checks failed or were inconclusive"
        );
    }
    Ok(())
}
