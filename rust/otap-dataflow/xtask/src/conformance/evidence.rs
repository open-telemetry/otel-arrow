// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validate native deployment observations before reporting them.
use super::DFE;
use super::coverage;
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_conformance_model::releases::{self, Outcome};
use otel_arrow_dfe_conformance_model::{Observations, Operation, OperationOutcome, Scenario};
use std::path::Path;

/// Cross-check the driver's observations against its linked features and eligible fixtures.
pub(super) fn verify_artifact(root: &Path, report: &Observations) -> Result<()> {
    if report.checks.get("factory-validation") == Some(&true) {
        ensure!(
            !report.linked_validators.is_empty()
                && report.linked_validators.values().all(|passed| *passed),
            "passing inventory preflight requires linked validator observations"
        );
    }
    if report.checks.get("released-inputs") == Some(&true) || !report.released_inputs.is_empty() {
        let workspace = root.join(DFE);
        let expected = releases::corpus(&workspace)?;
        let migrations = releases::migrations(&workspace, &expected)?;
        for (path, result) in &report.released_inputs {
            ensure!(expected.contains_key(path), "unknown released input {path}");
            let migration = migrations.get(path);
            let consistent = match result {
                Outcome::Accepted => migration.is_none(),
                Outcome::Migrated { replacement } => {
                    migration.is_some_and(|m| &m.replacement == replacement)
                        && report.released_inputs.get(replacement) == Some(&Outcome::Accepted)
                }
                Outcome::Failed { reason } => !reason.trim().is_empty(),
            };
            ensure!(consistent, "inconsistent release evidence for {path}");
        }
        if report.checks.get("released-inputs") == Some(&true) {
            ensure!(
                expected.keys().eq(report.released_inputs.keys())
                    && report
                        .released_inputs
                        .values()
                        .all(|result| !matches!(result, Outcome::Failed { .. })),
                "passing release preflight requires a successful observation for every pinned input"
            );
        }
    }
    let catalog = otel_arrow_dfe_conformance_model::catalog()?;
    for (id, contract) in &catalog {
        let Some(scenario @ (Scenario::LiveRollout | Scenario::ExtensionRollout)) =
            contract.scenario
        else {
            continue;
        };
        if report.checks.get(id) != Some(&true) {
            continue;
        }
        for (urn, group) in otel_arrow_dfe_conformance_model::REQUIRED_ROLLOUTS {
            if group != scenario {
                continue;
            }
            ensure!(
                report.rollouts.get(urn).is_some_and(|r| r.error.is_none()),
                "missing required passing deployment for {urn}"
            );
        }
        for (urn, rollout) in &report.rollouts {
            let role = urn.split(':').nth(2);
            if contract.roles.iter().any(|r| Some(r.as_str()) == role) {
                ensure!(
                    rollout.error.is_none(),
                    "{id} reported a pass despite a failed rollout for {urn}"
                );
            }
        }
    }
    if report.checks.get("embedded-ui") == Some(&true) {
        use otel_arrow_dfe_conformance_model::ui::{Inputs, SIGNAL_CATALOG};
        Inputs::parse(SIGNAL_CATALOG)?.verify_success(&report.ui_platform, &report.ui_signals)?;
    }
    let scheduled = coverage::scheduled_fixtures(root, report)?;
    ensure!(
        scheduled.iter().eq(report.rollouts.keys()),
        "live results differ from the fixtures scheduled for this build"
    );
    for (urn, row) in &report.rollouts {
        let mut stopped = false;
        ensure!(
            row.operations.len() == Operation::ALL.len(),
            "{urn}: incomplete operation set"
        );
        for op in Operation::names() {
            let state = row
                .operations
                .get(op)
                .with_context(|| format!("{urn}: missing {op}"))?;
            ensure!(
                !stopped || *state == OperationOutcome::Unexercised,
                "{urn}: {op} reported after a failed or unexercised operation"
            );
            stopped = *state != OperationOutcome::Passed;
        }
        ensure!(
            row.error.is_some() == stopped,
            "{urn}: inconsistent fixture outcome"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::coverage::CATALOG;
    use super::*;
    use std::fs;

    /// Scenario: A release input is retired and the candidate reports partial results.
    /// Guarantees: A migration requires its exact accepted replacement and an unambiguous diagnostic.
    #[test]
    fn migration_evidence_matches_declared_outcomes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let workspace = root.join(DFE);
        let release = workspace.join(releases::FIXTURES).join("v1");
        fs::create_dir_all(root.join(CATALOG).parent().unwrap())?;
        fs::write(root.join(CATALOG), "[]")?;
        let docs = workspace.join("docs/conformance");
        fs::create_dir_all(&release)?;
        fs::create_dir_all(&docs)?;
        for name in ["old.yaml", "new.yaml"] {
            fs::write(
                release.join(name),
                include_bytes!(
                    "../../../crates/conformance/fixtures/releases/v0.60.0/syslog-console.yaml"
                ),
            )?;
        }
        let path = docs.join("release-migrations.json");
        let corpus = releases::corpus(&workspace)?;
        for invalid in [
            r#"{"v1/old.yaml":{"replacement":"v1/new.yaml","diagnostic":"  "}}"#,
            r#"{"v1/old.yaml":{"replacement":"v1/new.yaml","diagnostic":"a","typo":1}}"#,
            r#"{"v1/old.yaml":{"replacement":"v1/new.yaml","diagnostic":"a"},"v1/new.yaml":{"replacement":"v1/old.yaml","diagnostic":"b"}}"#,
        ] {
            fs::write(&path, invalid)?;
            assert!(releases::migrations(&workspace, &corpus).is_err());
        }
        fs::write(
            path,
            r#"{"v1/old.yaml":{"replacement":"v1/new.yaml","diagnostic":"removed"}}"#,
        )?;
        let mut report = Observations::default();
        let _ = report.checks.insert("released-inputs".into(), true);
        let _ = report
            .released_inputs
            .insert("v1/new.yaml".into(), Outcome::Accepted);
        assert!(verify_artifact(root, &report).is_err());
        for invalid in [
            Outcome::Accepted,
            Outcome::Failed {
                reason: String::new(),
            },
            Outcome::Migrated {
                replacement: "bad".into(),
            },
        ] {
            let _ = report.released_inputs.insert("v1/old.yaml".into(), invalid);
            assert!(verify_artifact(root, &report).is_err());
        }
        let _ = report.released_inputs.insert(
            "v1/old.yaml".into(),
            Outcome::Migrated {
                replacement: "v1/new.yaml".into(),
            },
        );
        verify_artifact(root, &report)
    }

    /// Scenario: a valid syslog rollout and a failed processor rollout are summarized as a passing live contract.
    /// Guarantees: a required receiver's success cannot hide another scheduled node's failure, and an honest failure is reportable.
    #[test]
    fn passing_rollout_summary_requires_all_observed_nodes_in_its_scope_to_pass() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let catalog = dir.path().join(CATALOG);
        fs::create_dir_all(catalog.parent().unwrap())?;
        let receiver = "urn:otel:receiver:syslog_cef";
        let processor = "urn:otel:processor:attribute";
        fs::write(
            catalog,
            serde_json::to_vec(&serde_json::json!([
                {"urn": receiver, "config": {}, "probe": {}},
                {"urn": processor, "config": {}, "probe": {}}
            ]))?,
        )?;
        let mut report = Observations {
            checks: [("live-rollout".into(), true)].into(),
            linked_validators: [(receiver.into(), true), (processor.into(), true)].into(),
            rollouts: serde_json::from_value(serde_json::json!({
                (receiver):{"operations":{
                    "add":{"status":"passed"},"change":{"status":"passed"},"remove":{"status":"passed"}
                },"error":null},
                (processor):{"operations":{
                    "add":{"status":"passed"},"change":{"status":"failed","reason":"wrong value"},
                    "remove":{"status":"unexercised"}
                },"error":"change: wrong value"}
            }))?,
            ..Default::default()
        };
        let error = verify_artifact(dir.path(), &report)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("live-rollout") && error.contains(processor),
            "{error}"
        );
        let _ = report.checks.insert("live-rollout".to_owned(), false);
        verify_artifact(dir.path(), &report)
    }

    /// Scenario: two runs link a broker fixture, but only one has the broker available.
    /// Guarantees: only the eligible run owes results, and an omitted row or a pass after a failed stage is rejected.
    #[test]
    fn verify_scheduled_operations_per_run() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CATALOG);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            path,
            r#"[{"urn":"test","config":{},"probe":{},"requires":["broker"]}]"#,
        )
        .unwrap();
        let mut report = Observations::default();
        let _ = report.linked_validators.insert("test".into(), true);
        verify_artifact(dir.path(), &report).unwrap();
        let _ = report.prerequisites.insert("broker".into());
        assert!(verify_artifact(dir.path(), &report).is_err());
        report.rollouts = serde_json::from_value(serde_json::json!({"test":{"operations":{
            "add":{"status":"failed","reason":"refused"},"change":{"status":"passed"},"remove":{"status":"unexercised"}
        },"error":"refused"}})).unwrap();
        assert!(verify_artifact(dir.path(), &report).is_err());
        let _ = report
            .rollouts
            .get_mut("test")
            .unwrap()
            .operations
            .insert("change".into(), OperationOutcome::Unexercised);
        verify_artifact(dir.path(), &report).unwrap();
    }
}
