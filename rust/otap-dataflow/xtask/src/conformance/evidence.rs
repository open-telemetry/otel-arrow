// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validate native deployment observations before reporting them.
use super::DFE;
use super::coverage;
use anyhow::{Context, Result, ensure};
use otel_arrow_dfe_conformance_model::releases::{self, Outcome};
use otel_arrow_dfe_conformance_model::{
    Catalog, Checks,
    experiment::{Evidence, Phase, Rule, Status, Step},
};
use otel_arrow_dfe_conformance_model::{Observations, Operation, OperationOutcome, Scenario};
use std::{collections::BTreeMap, path::Path};

/// A successful deployment must account for every mandatory YAML rule exactly
/// once. The contents and availability of diagnostic samples are irrelevant.
pub(super) fn verify_experiments(
    root: &Path,
    catalog: &Catalog,
    checks: &Checks,
    experiments: &BTreeMap<String, Evidence>,
) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Required {
        establish: BTreeMap<Phase, Vec<Rule>>,
        expect: BTreeMap<Phase, Vec<Rule>>,
    }
    fn complete(required: &BTreeMap<Phase, Vec<Rule>>, actual: &[Step]) -> bool {
        !required.is_empty()
            && actual.len() == required.values().map(Vec::len).sum::<usize>()
            && required.iter().all(|(phase, rules)| {
                !rules.is_empty()
                    && rules.iter().enumerate().all(|(index, rule)| {
                        !rules[..index].contains(rule)
                            && actual
                                .iter()
                                .filter(|s| s.phase == *phase && s.rule == *rule)
                                .count()
                                == 1
                    })
            })
    }
    for (id, proof) in experiments {
        ensure!(
            catalog
                .get(id)
                .and_then(|contract| contract.scenario)
                .and_then(Scenario::recipe_subjects)
                .is_some(),
            "{id}: unexpected deployment evidence"
        );
        let assessed = proof.assessed_status();
        // Cleanup may interrupt a deployment after its last passing assertion.
        ensure!(
            checks.get(id) == Some(&(proof.verdict == Status::Passed))
                && (proof.verdict == assessed
                    || (assessed == Status::Passed && proof.verdict == Status::Inconclusive)),
            "{id}: scenario verdict disagrees with the recorded checks"
        );
    }
    for (id, contract) in catalog {
        if contract
            .scenario
            .and_then(Scenario::recipe_subjects)
            .is_none()
            || checks.get(id) != Some(&true)
        {
            continue;
        }
        let proof = experiments
            .get(id)
            .with_context(|| format!("{id}: missing deployment evidence"))?;
        let path = root
            .join(DFE)
            .join("crates/conformance/scenarios")
            .join(format!("{id}.yaml"));
        let rules: Required = serde_yaml::from_value(serde_yaml::from_slice(
            &std::fs::read(&path).with_context(|| path.display().to_string())?,
        )?)?;
        ensure!(
            proof.verdict == Status::Passed
                && proof.assessed_status() == Status::Passed
                && complete(&rules.establish, &proof.establish)
                && complete(&rules.expect, &proof.expect),
            "{id}: passing deployment requires evidence for every condition and assertion"
        );
    }
    Ok(())
}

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
    verify_experiments(root, &catalog, &report.checks, &report.experiments)?;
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

    /// Scenario: a passing result omits evidence or loses an assertion during report transport.
    /// Guarantees: neither a missing row nor a stale green summary can pass, even if all remaining rows passed.
    #[test]
    fn passing_experiment_requires_each_yaml_rule() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join(DFE).join("crates/conformance/scenarios");
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join("wire-fidelity.yaml"),
            "establish:\n  ready: [{kind: pipeline-ready}]\nexpect:\n  delivered: [{kind: accepted-records, service: backend, delivery: exactly-once}, {kind: all-inputs-acknowledged}]\n",
        )?;
        let catalog = otel_arrow_dfe_conformance_model::catalog()?;
        let checks = [("wire-fidelity".into(), true)].into();
        let verify = |rows: &BTreeMap<String, Evidence>| {
            verify_experiments(dir.path(), &catalog, &checks, rows)
        };
        assert!(verify(&BTreeMap::new()).is_err());
        let mut rows: BTreeMap<String, Evidence> = serde_json::from_value(serde_json::json!({
            "wire-fidelity":{"verdict":"passed","observe":[],
            "establish":[{"phase":"ready","rule":{"kind":"pipeline-ready"},"status":"established"}],
            "expect":[{"phase":"delivered","rule":{"kind":"all-inputs-acknowledged"},"status":"passed"},
            {"phase":"delivered","rule":{"kind":"accepted-records","service":"backend","delivery":"exactly-once"},"status":"passed"}]}
        }))?;
        verify(&rows)?;
        let failed = [("wire-fidelity".into(), false)].into();
        assert!(verify_experiments(dir.path(), &catalog, &failed, &rows).is_err());
        let path = folder.join("wire-fidelity.yaml");
        let source = fs::read_to_string(&path)?;
        for replacement in [
            "  delivered: []\n  delivered:",
            "  saturated: []\n  delivered:",
            "  delivered: [{kind: all-inputs-acknowledged}, {kind: all-inputs-acknowledged}]\n#",
        ] {
            fs::write(&path, source.replace("  delivered:", replacement))?;
            assert!(verify(&rows).is_err(), "{replacement}");
        }
        fs::write(&path, source)?;
        rows.get_mut("wire-fidelity").unwrap().establish[0].status = Status::Inconclusive;
        assert!(verify(&rows).is_err());
        let proof = rows.get_mut("wire-fidelity").unwrap();
        proof.establish[0].status = Status::Established;
        let _ = proof.expect.pop();
        assert_eq!(proof.assessed_status(), Status::Passed);
        assert!(verify(&rows).is_err());
        Ok(())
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
