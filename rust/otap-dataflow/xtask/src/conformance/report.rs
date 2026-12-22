// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Presentation of evaluated evidence. Renderers only borrow the result.
use super::{DOCS, coverage, experiment, html};
use crate::semconv::RegistrySummary;
use anyhow::{Result, ensure};
use otel_arrow_dfe_conformance_model::{
    Catalog, ComponentReport, Observations, Operation, OperationOutcome, Rollout,
    experiment::{Evidence, Status},
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::{fmt::Write, path::Path};

#[derive(Serialize)]
pub(super) struct OperationGroup<'a> {
    title: String,
    rows: Vec<(&'a str, &'a Rollout)>,
}

pub(super) fn operation_groups(rollouts: &BTreeMap<String, Rollout>) -> Vec<OperationGroup<'_>> {
    let mut groups = BTreeMap::new();
    for (urn, rollout) in rollouts {
        let namespace = crate::component_inventory::component_namespace(urn);
        // Present the OTel namespace first, then each external namespace in key order.
        groups
            .entry((namespace != Some("otel"), namespace))
            .or_insert_with(Vec::new)
            .push((urn.as_str(), rollout));
    }
    groups
        .into_iter()
        .map(|((_, namespace), rows)| {
            let title = match namespace {
                Some("otel") => "OpenTelemetry (urn:otel)".to_owned(),
                Some(company) => format!("Company components (urn:{company})"),
                None => "Unrecognized namespace".to_owned(),
            };
            OperationGroup { title, rows }
        })
        .collect()
}

pub(super) struct Report<'a> {
    pub commit: &'a str,
    /// Source checks never contribute to the driver's deployment observations.
    pub registry: Option<Result<RegistrySummary, String>>,
    pub observed: Observations,
    pub coverage: Option<coverage::CoverageReport>,
    pub blocking_findings: Vec<String>,
    pub elapsed_seconds: f64,
}

#[derive(Serialize)]
struct Check<'a> {
    name: &'a str,
    passed: Option<bool>,
    status: &'static str,
    gap: Option<&'a otel_arrow_dfe_conformance_model::DeploymentGap>,
    error: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    registry: Option<&'a RegistrySummary>,
}

/// Give an unmet operating condition its own label in the findings list.
fn finding(problem: &str, experiments: &BTreeMap<String, Evidence>) -> String {
    let verdict = problem
        .split_once(": ")
        .and_then(|(id, _)| experiments.get(id));
    if verdict.is_some_and(|e| e.verdict == Status::Inconclusive) {
        format!("INCONCLUSIVE {problem}")
    } else {
        format!("FAIL {problem}")
    }
}

pub(super) fn print_component(report: &ComponentReport) {
    for problem in report.blocking_findings() {
        println!("{}", finding(&problem, &report.experiments));
    }
    println!(
        "Component {}\nFactory configuration preflight: {}",
        report.component,
        match report.factory_validation {
            Some(true) => "passed",
            Some(false) => "failed",
            None => "unexercised",
        }
    );
    if report.released_inputs.is_empty() {
        println!("No released configuration checked");
    }
    for (path, result) in &report.released_inputs {
        println!("Released configuration {path}: {}", result.label());
    }
    if let Some(error) = report.check_errors.get("released-inputs") {
        println!("{error}");
    }
    if let Some(ops) = &report.operations {
        for op in Operation::names() {
            println!(
                "{op}: {}",
                ops.get(op).map_or("missing", OperationOutcome::label)
            );
        }
    } else {
        println!("Controller extension: startup validation only");
    }
    for (id, passed) in &report.behavior_checks {
        let proof = report.experiments.get(id);
        let verdict = proof.map_or(if *passed { "passed" } else { "failed" }, |e| {
            e.verdict.label()
        });
        println!("{id}: {verdict}");
        if let Some(proof) = proof {
            print!("{}", experiment::terminal(proof));
        }
        if let Some(detail) = report.check_details.get(id) {
            println!("  {detail}");
        }
        if let Some(reason) = report.check_errors.get(id) {
            println!("{reason}");
        }
    }
    for id in &report.unexercised_checks {
        println!("{id}: unexercised");
    }
    for (id, gap) in &report.deployment_gaps {
        println!(
            "{id}: not yet validated in deployment ({}: {})",
            gap.owner, gap.follow_up
        );
    }
}

impl Report<'_> {
    pub fn output(
        &self,
        root: &Path,
        catalog: &Catalog,
        base: Option<&str>,
        metrics: Option<&Path>,
        page: Option<&Path>,
        open: bool,
    ) -> Result<()> {
        let mut checks: Vec<_> = catalog
            .iter()
            .filter(|(_, c)| c.selected(None) || c.gap.is_some())
            .map(|(id, contract)| Check {
                gap: contract.gap.as_ref(),
                status: if contract.gap.is_some() {
                    "not yet validated in deployment"
                } else if self
                    .observed
                    .experiments
                    .get(id)
                    .is_some_and(|e| e.verdict == Status::Inconclusive)
                {
                    "inconclusive"
                } else if self.observed.checks.get(id) == Some(&false) {
                    "failed"
                } else if !self.observed.checks.contains_key(id) {
                    "evidence missing"
                } else if contract.scenario.is_some_and(|s| s.preflight()) {
                    "preflight passed"
                } else {
                    "tested"
                },
                name: id,
                passed: self.observed.checks.get(id).copied(),
                error: self.observed.check_errors.get(id),
                detail: self.observed.check_details.get(id),
                registry: None,
            })
            .collect();
        if let Some(result) = &self.registry {
            checks.push(Check {
                name: "semconv",
                passed: Some(result.is_ok()),
                status: if result.is_ok() {
                    "preflight passed"
                } else {
                    "failed"
                },
                gap: None,
                error: result.as_ref().err(),
                detail: None,
                registry: result.as_ref().ok(),
            });
        }
        let groups = operation_groups(&self.observed.rollouts);
        let support = format!("{DOCS}/live-support.md");
        let passed = self.blocking_findings.is_empty();
        let mut summary = String::new();
        for problem in &self.blocking_findings {
            writeln!(summary, "{}", finding(problem, &self.observed.experiments))?;
        }
        summary.push_str("\n## Conformance checks\n\n");
        for check in &checks {
            writeln!(summary, "- **{}** {}", check.status, check.name)?;
            if let Some(detail) = check.detail {
                writeln!(summary, "  - {detail}")?;
            }
            if let Some(proof) = self.observed.experiments.get(check.name) {
                summary.push_str(&experiment::terminal(proof));
            }
            if let Some(registry) = check.registry {
                writeln!(summary, "  - {registry}")?;
            }
            if let Some(gap) = check.gap {
                writeln!(summary, "  - {}: {}", gap.owner, gap.follow_up)?;
            }
        }
        for signal in &self.observed.ui_signals {
            let prefix = if signal.missed_pending() {
                "**INFO** "
            } else {
                ""
            };
            writeln!(
                summary,
                "- {prefix}{} / {}: {}",
                signal.consumer, signal.signal, signal.result
            )?;
        }
        for group in &groups {
            writeln!(
                summary,
                "\n### {}\n\n| Component | Add | Change | Remove |\n| --- | --- | --- | --- |",
                group.title
            )?;
            for (urn, row) in &group.rows {
                write!(summary, "| `{urn}` |")?;
                for op in Operation::names() {
                    write!(
                        summary,
                        " {} |",
                        row.operations
                            .get(op)
                            .map_or("missing", OperationOutcome::label)
                    )?;
                }
                writeln!(summary)?;
            }
        }
        if let Some(c) = &self.coverage {
            writeln!(
                summary,
                "\n{} components in source, {} linked in the conformance driver. {} of {} required operations have executable coverage, {} exercised here.",
                c.source_components.len(),
                c.linked_validators.len(),
                c.scenario_linked_operations,
                c.registered_operations,
                c.exercised_operations
            )?;
            writeln!(
                summary,
                "\n### Released configuration preflight by component\n"
            )?;
            for (urn, inputs) in &c.released_configurations {
                if inputs.is_empty() {
                    writeln!(summary, "- `{urn}`: no released configuration checked")?;
                } else {
                    for (path, result) in inputs {
                        writeln!(
                            summary,
                            "- `{urn}` / {path}: {}",
                            result.as_ref().map_or("unexercised", |r| r.label())
                        )?;
                    }
                }
            }
            for urn in &c.unlinked_components {
                writeln!(summary, "- `{urn}`: not linked in this build")?;
            }
            for urn in &c.startup_only {
                writeln!(summary, "- `{urn}`: controller extension, startup only")?;
            }
            for (urn, reason) in &c.deferred_fixtures {
                writeln!(summary, "- `{urn}` unexercised ({reason})")?;
            }
            if !c.components_without_live_fixture.is_empty() {
                writeln!(
                    summary,
                    "\n### {} ({} components)\n",
                    coverage::NO_LIVE_FIXTURE,
                    c.components_without_live_fixture.len()
                )?;
                for urn in &c.components_without_live_fixture {
                    writeln!(
                        summary,
                        "- `{urn}`: {}",
                        c.fixture_gap_reasons
                            .get(urn)
                            .map_or("no fixture", String::as_str)
                    )?;
                }
            }
            writeln!(
                summary,
                "\n[Coverage by component and open gaps](<{support}>). Owner: {}.",
                c.gap_owner
            )?;
        }
        let elapsed = format!("{:.2}", self.elapsed_seconds);
        println!("{summary}\nExecution after build: {elapsed}s");
        if let Some(path) = metrics {
            super::write_metrics(
                path,
                &serde_json::to_vec_pretty(&serde_json::json!({
                    "commit": self.commit, "seed_results": self.observed.checks, "checks": checks, "ui_signals": self.observed.ui_signals, "coverage": self.coverage,
                    "rollouts": self.observed.rollouts, "experiments": self.observed.experiments,
                    "blocking_findings": self.blocking_findings, "elapsed_seconds": self.elapsed_seconds,
                }))?,
            )?;
        }
        if let Some(path) = page {
            let follow_up = self
                .coverage
                .as_ref()
                .map(|c| format!("{DOCS}/{}", c.follow_up));
            let issues = html::FindingGroups::new(
                &self.blocking_findings,
                &self.observed.rollouts,
                self.coverage
                    .as_ref()
                    .map_or(&[][..], |c| c.missing_evidence.as_slice()),
            );
            html::export(
                path,
                open,
                root,
                minijinja::context!(commit => self.commit, passed, issues, finding_count => self.blocking_findings.len(), dashboard => html::DashboardRows::from(self.observed.ui_signals.as_slice()), experiments => experiment::rows(&self.observed.experiments), checks, coverage => self.coverage, groups, elapsed, base, follow_up, support),
            )?;
        }
        ensure!(
            passed,
            "{} blocking conformance finding(s)",
            self.blocking_findings.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// Scenario: A standalone retry run includes a downstream capture summary.
    /// Guarantees: Both the machine-readable check and the standalone page preserve it.
    #[test]
    fn retry_report_preserves_observations() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = dir.path().join("nested/result.json");
        let page = dir.path().join("result.html");
        let mut catalog = otel_arrow_dfe_conformance_model::catalog().unwrap();
        catalog.retain(|id, _| id == "retry-recovery");
        let detail = "HTTP 503 followed by 200";
        let report = Report {
            commit: "candidate",
            registry: None,
            observed: Observations {
                checks: BTreeMap::from([("retry-recovery".into(), true)]),
                check_details: BTreeMap::from([("retry-recovery".into(), detail.into())]),
                ..Default::default()
            },
            coverage: None,
            blocking_findings: vec![],
            elapsed_seconds: 1.0,
        };
        report
            .output(
                dir.path(),
                &catalog,
                None,
                Some(&metrics),
                Some(&page),
                false,
            )
            .unwrap();
        let result: serde_json::Value =
            serde_json::from_slice(&fs::read(metrics).unwrap()).unwrap();
        assert_eq!(result["checks"][0]["detail"], detail);
        let html = fs::read_to_string(page).unwrap();
        assert!(html.contains("Retry recovery") && html.contains(detail));
    }

    /// Scenario: Rust declarations match the registry but the dashboard cannot observe a signal.
    /// Guarantees: a successful preflight reports counts without replacing or satisfying deployment evidence.
    #[test]
    fn registry_success_cannot_mask_a_missing_ui_signal() {
        let dir = tempfile::tempdir().unwrap();
        let metrics = dir.path().join("result.json");
        let page = dir.path().join("result.html");
        let mut catalog = otel_arrow_dfe_conformance_model::catalog().unwrap();
        catalog.retain(|id, _| id == "embedded-ui");
        let report = Report {
            commit: "candidate",
            registry: Some(Ok(RegistrySummary {
                metrics: 3,
                attribute_sets: 2,
                events: 4,
            })),
            observed: Observations {
                checks: BTreeMap::from([("embedded-ui".into(), false)]),
                ..Default::default()
            },
            coverage: None,
            blocking_findings: vec!["embedded-ui: missing sample".into()],
            elapsed_seconds: 1.0,
        };
        report
            .output(
                dir.path(),
                &catalog,
                None,
                Some(&metrics),
                Some(&page),
                false,
            )
            .unwrap_err();
        let result: serde_json::Value =
            serde_json::from_slice(&fs::read(metrics).unwrap()).unwrap();
        assert_eq!(result["seed_results"], json!({"embedded-ui": false}));
        let checks = result["checks"].as_array().unwrap();
        let registry = checks.iter().find(|row| row["name"] == "semconv").unwrap();
        assert_eq!(registry["status"], "preflight passed");
        assert_eq!(
            registry["registry"],
            json!({"metrics": 3, "attribute_sets": 2, "events": 4})
        );
        let html = fs::read_to_string(page).unwrap();
        assert!(html.contains("missing sample"));
        assert!(html.contains("3 metrics, 2 attribute sets, 4 events"));
        assert!(html.contains("0 tested in deployment"));
    }
}
