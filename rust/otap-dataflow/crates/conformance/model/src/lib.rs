// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Development-only protocol shared by the conformance driver and cargo xtask.
//! [`Catalog`] describes the promises to check. The driver records what happened
//! in [`Observations`] or a focused [`ComponentReport`], which xtask reads for reporting.
pub mod experiment;
mod fixture;
pub mod releases;
mod rollout;
pub mod ui;

pub use fixture::{Fixture, Service};
pub use rollout::{Operation, OperationOutcome, Rollout};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Candidate check IDs and their measured outcomes.
pub type Checks = BTreeMap<String, bool>;
/// Contracts keyed by the stable ID used in reviews and reports.
pub type Catalog = BTreeMap<String, Contract>;

/// One operator promise and the source of its evidence.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Contract {
    /// Operator-visible promise.
    pub contract: String,
    /// How the implementation establishes the promise.
    pub method: String,
    /// Workspace-relative implementation path.
    pub source: String,
    /// Entry points for a native probe.
    #[serde(default)]
    pub functions: Vec<String>,
    /// Full component URNs eligible for this focused check.
    #[serde(default)]
    pub components: Vec<String>,
    /// Registry roles covered by a component-wide probe.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Exclude this check from the full suite.
    #[serde(default)]
    pub focused_only: bool,
    /// Inherited gap in deployed coverage.
    pub gap: Option<DeploymentGap>,
    /// Probe dispatched by the conformance driver.
    pub scenario: Option<Scenario>,
}

impl Contract {
    /// Select a required suite case or an applicable component case.
    #[must_use]
    pub fn selected(&self, component: Option<(&str, &str)>) -> bool {
        component.map_or(!self.focused_only, |(urn, role)| {
            self.components.iter().any(|c| c == urn) || self.roles.iter().any(|r| r == role)
        })
    }
}

/// Accountability for an operator promise awaiting a deployed scenario.
#[derive(Deserialize, Serialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct DeploymentGap {
    /// Maintainers responsible for the follow-up.
    pub owner: String,
    /// Deployment experiment needed to close the gap.
    pub follow_up: String,
}

/// Evidence for one input consumed by the embedded UI.
#[derive(Deserialize, Serialize, Debug, Clone)]
pub struct UiSignal {
    /// Dashboard view or reader.
    pub consumer: String,
    /// Qualified metric, event or stream.
    pub signal: String,
    /// What the probe saw in this deployment.
    pub result: String,
}

/// Native probes implemented by the conformance driver.
#[derive(Deserialize, Serialize, Copy, Clone, Debug, PartialEq, Eq, Ord, PartialOrd)]
#[serde(rename_all = "kebab-case")]
pub enum Scenario {
    /// Reject invalid input at every linked factory.
    FactoryValidation,
    /// Validate release-pinned inputs.
    ReleasedInputs,
    /// Exercise dashboard data sources.
    EmbeddedUi,
    /// Check no-op and failed replacement behavior.
    ReconfigurationConsistency,
    /// Require successful observer delivery while a replacement is held open.
    ObserverContinuity,
    /// Observe admitted IDs across graceful shutdown.
    FiniteIdDrain,
    /// Observe a transient export refusal and recovery of the same record.
    RetryRecovery,
    /// Compare structured records across a real OTAP stream.
    WireFidelity,
    /// Hold one destination at the fan-out in-flight limit.
    BackpressureFanout,
    /// Stall only the selected content route.
    BackpressureContentRouter,
    /// Stall the logs route while the metrics output remains writable.
    BackpressureTypeRouter,
    /// Exercise pipeline node fixtures.
    LiveRollout,
    /// Exercise pipeline extension fixtures.
    ExtensionRollout,
    /// Verify committed service after rejection.
    RejectedUpdate,
    /// Reapply the active component configuration.
    ReconfigurationNoop,
}

/// Historical regression fixtures required in every full deployment run.
pub const REQUIRED_ROLLOUTS: [(&str, Scenario); 2] = [
    ("urn:otel:receiver:syslog_cef", Scenario::LiveRollout),
    (
        "urn:otel:extension:flat_file_api_key_auth",
        Scenario::ExtensionRollout,
    ),
];

impl Scenario {
    /// Reusable experiments get one YAML recipe per catalog ID. Restrict the
    /// credited roles to the subjects actually exercised by each runner.
    #[must_use]
    pub fn recipe_subjects(self) -> Option<&'static [&'static str]> {
        Some(match self {
            Self::RetryRecovery => &["urn:otel:processor:retry"],
            Self::WireFidelity => &["urn:otel:receiver:otap", "urn:otel:exporter:otap"],
            Self::BackpressureFanout => &["urn:otel:processor:fanout"],
            Self::BackpressureContentRouter => &["urn:otel:processor:content_router"],
            Self::BackpressureTypeRouter => &["urn:otel:processor:type_router"],
            Self::FiniteIdDrain => &[
                "urn:otel:processor:batch",
                "urn:otel:processor:durable_buffer",
            ],
            _ => return None,
        })
    }

    /// Deployment checks that can run independently of the rollout inventory.
    #[must_use]
    pub fn standalone(self) -> bool {
        self.recipe_subjects().is_some() || self == Self::EmbeddedUi
    }

    /// Preflight checks run before assessing deployed behavior.
    #[must_use]
    pub fn preflight(self) -> bool {
        matches!(self, Self::FactoryValidation | Self::ReleasedInputs)
    }
}

/// Load the compiled-in catalog and reject ambiguous execution sources.
pub fn catalog() -> Result<Catalog> {
    parse_catalog(include_str!("../../../../docs/conformance/checks.yaml"))
}

/// Validate both the current and base revision catalogs before comparing coverage.
pub fn parse_catalog(yaml: &str) -> Result<Catalog> {
    // Parsing a YAML mapping first rejects duplicate IDs before conversion to BTreeMap.
    let entries: Catalog = serde_yaml::from_value(serde_yaml::from_str(yaml)?)?;
    let mut scenarios = BTreeSet::new();
    for (id, check) in &entries {
        match (&check.gap, check.scenario) {
            (Some(gap), None) => ensure!(
                !gap.owner.trim().is_empty() && !gap.follow_up.trim().is_empty(),
                "{id}: missing gap owner or follow-up"
            ),
            (None, Some(scenario)) => {
                if let Some(subjects) = scenario.recipe_subjects() {
                    ensure!(
                        !id.is_empty()
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                            && id != "semconv"
                            && id != "embedded-ui",
                        "{id}: invalid recipe ID"
                    );
                    ensure!(
                        !check.focused_only
                            && check.roles.is_empty()
                            && check.components.len() == subjects.len()
                            && subjects
                                .iter()
                                .all(|urn| check.components.iter().any(|c| c == urn)),
                        "{id}: expected components {subjects:?} for {scenario:?}"
                    );
                } else {
                    ensure!(
                        scenarios.insert(scenario),
                        "{id}: duplicate deployment scenario"
                    );
                }
            }
            _ => anyhow::bail!("{id}: specify a scenario or an inherited deployment gap"),
        }
    }
    Ok(entries)
}

/// Full-suite observations for one engine build and candidate revision.
#[derive(Deserialize, Serialize, Default)]
pub struct Observations {
    /// Candidate revision supplied to the driver.
    pub commit: String,
    /// Outcomes keyed by catalog ID.
    pub checks: Checks,
    /// Measured outcomes for successful deployments, keyed by check ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub check_details: BTreeMap<String, String>,
    /// Phase results and optional diagnostics keyed by YAML check ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experiments: BTreeMap<String, experiment::Evidence>,
    /// Diagnostics keyed by failed check ID.
    #[serde(default)]
    pub check_errors: BTreeMap<String, String>,
    /// Capabilities used to classify platform-specific UI inputs.
    pub ui_platform: ui::UiPlatform,
    /// Outcomes for the historical pipelines actually checked on this candidate.
    #[serde(default)]
    pub released_inputs: releases::Results,
    /// Per-signal observations from the dashboard deployment.
    pub ui_signals: Vec<UiSignal>,
    /// Factory validation outcomes by linked URN.
    pub linked_validators: BTreeMap<String, bool>,
    /// Executed fixtures keyed by URN.
    pub rollouts: BTreeMap<String, Rollout>,
    /// Environments enabled for this run.
    pub prerequisites: BTreeSet<String>,
}

/// A focused observation that cannot substitute for full-suite evidence.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentReport {
    /// The selected full component URN.
    pub component: String,
    /// Candidate revision supplied to the driver.
    pub commit: String,
    /// Factory result, absent for unlinked components.
    pub factory_validation: Option<bool>,
    /// Results keyed by lifecycle operation.
    pub operations: Option<BTreeMap<String, OperationOutcome>>,
    /// Reason this component could not complete its fixture.
    pub finding: Option<String>,
    /// Historical pipelines containing the selected component, with their validation outcomes.
    #[serde(default)]
    pub released_inputs: releases::Results,
    /// Applicable catalog checks exercised for this component.
    pub behavior_checks: Checks,
    /// Measured outcomes for the selected behavior checks.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub check_details: BTreeMap<String, String>,
    /// Phase results and optional diagnostics keyed by YAML check ID.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experiments: BTreeMap<String, experiment::Evidence>,
    /// Diagnostics keyed by failed check ID.
    pub check_errors: BTreeMap<String, String>,
    /// Inherited gaps applicable to this component.
    pub deployment_gaps: BTreeMap<String, DeploymentGap>,
    /// Applicable checks for which no observation was available.
    pub unexercised_checks: Vec<String>,
}

impl ComponentReport {
    /// The findings shown to the component author and used for the driver's exit status.
    #[must_use]
    pub fn blocking_findings(&self) -> Vec<String> {
        let mut findings: Vec<_> = self.finding.iter().cloned().collect();
        for (name, passed) in &self.behavior_checks {
            if !passed {
                let reason = self.check_errors.get(name).map_or("failed", String::as_str);
                findings.push(format!("{name}: {reason}"));
            }
        }
        if let Some(error) = self.check_errors.get("released-inputs") {
            findings.push(format!("released-inputs: {error}"));
        }
        findings
    }
}

#[cfg(test)]
mod catalog_tests {
    use super::*;

    /// Scenario: an author registers a second workload for an existing scenario.
    /// Guarantees: a new ID is allowed only for the same subjects and cannot overwrite another case.
    #[test]
    fn recipe_variants_keep_their_own_evidence() -> Result<()> {
        let first = "retry-recovery: {scenario: retry-recovery, components: ['urn:otel:processor:retry'], contract: recover, method: observe, source: retry.rs}\n";
        let second = first.replacen("retry-recovery", "retry-repeated", 1);
        assert_eq!(parse_catalog(&format!("{first}{second}"))?.len(), 2);
        assert!(parse_catalog(&first.repeat(2)).is_err());
        assert!(parse_catalog(&second.replace("processor:retry", "processor:batch")).is_err());
        assert!(parse_catalog(&second.replace("retry-repeated", "../retry")).is_err());
        Ok(())
    }
}
