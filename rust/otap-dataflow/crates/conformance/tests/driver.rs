// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Verify the deployment driver's process exit and saved observations together.

use otel_arrow_dfe_conformance_model::{ComponentReport, Operation, OperationOutcome};
use std::{fs, process::Command};

/// Scenario: an attribute processor passes preflight but its candidate engine cannot start.
/// Guarantees: the driver fails after writing a focused report with no passing operations or no-op evidence.
#[test]
fn engine_start_failure_preserves_the_component_report() {
    let dir = tempfile::tempdir().unwrap();
    let json = dir.path().join("result.json");
    // A directory exists for path resolution but cannot be executed as an engine.
    // Nextest remaps the executable when CI runs from an extracted test archive.
    let binary = std::env::var_os("NEXTEST_BIN_EXE_conformance")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_conformance").into());
    let result = Command::new(binary)
        .arg("--binary")
        .arg(dir.path())
        .arg(&json)
        .args([
            "candidate-revision",
            "--component",
            "urn:otel:processor:attribute",
        ])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let report: ComponentReport = serde_json::from_slice(&fs::read(json).unwrap()).unwrap();
    assert_eq!(report.commit, "candidate-revision");
    assert_eq!(report.component, "urn:otel:processor:attribute");
    assert_eq!(report.factory_validation, Some(true));
    let operations = report.operations.as_ref().unwrap();
    for stage in Operation::names() {
        assert_eq!(operations[stage], OperationOutcome::Unexercised);
    }
    assert!(!report.blocking_findings().is_empty());
    assert!(
        report
            .unexercised_checks
            .iter()
            .any(|id| id == "reconfiguration-noop")
    );
}
