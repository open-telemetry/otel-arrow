// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::{fs, path::Path, process::Command};

fn xtask() -> Command {
    // Nextest sets the runtime path when CI unpacks a test archive on another worker.
    let binary = std::env::var_os("NEXTEST_BIN_EXE_xtask")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_xtask").into());
    Command::new(binary)
}

/// Scenario: an author looks up conformance in the task list and opens its help.
/// Guarantees: both entry points advertise component selection and coverage comparison.
#[test]
fn conformance_is_the_advertised_entry_point() {
    for args in [vec!["help"], vec!["conformance", "--help"]] {
        let out = xtask().args(&args).output().unwrap();
        assert!(out.status.success());
        let help = String::from_utf8(out.stdout).unwrap();
        let usage = help
            .lines()
            .find(|line| line.contains("conformance ["))
            .unwrap();
        assert!(usage.contains("--component FULL_URN"));
        assert!(usage.contains("--base REF"));
        if args == ["conformance", "--help"] {
            assert!(help.contains("--metrics PATH writes"));
            assert!(help.contains("origin/main"));
            assert!(help.contains("tag"));
            assert!(help.contains("commit SHA"));
        }
        assert!(usage.contains("--check ID"));
        if args == ["conformance", "--help"] {
            for id in [
                "embedded-ui",
                "retry-recovery",
                "wire-fidelity",
                "backpressure-fanout",
                "backpressure-type-router",
                "backpressure-content-router",
                "finite-id-drain",
                "semconv",
            ] {
                assert!(help.contains(&format!("--check {id}")));
            }
        }
    }
}

/// Scenario: a contributor selects the registry check alongside a deployment or a coverage comparison.
/// Guarantees: contradictory scopes are rejected before building the engine or starting a scan.
#[test]
fn semconv_rejects_conflicting_selectors() {
    for other in [
        &["--component", "urn:otel:processor:attribute"][..],
        &["--base", "HEAD"],
        &["--check", "embedded-ui"],
        &["--check", "semconv"],
        &["--with", "linux"],
        &["--write-support"],
    ] {
        let out = xtask()
            .args(["conformance", "--check", "semconv"])
            .args(other)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8(out.stderr).unwrap().contains("--check"));
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .current_dir(root)
        .env("GIT_CONFIG_GLOBAL", root.join("unused-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap().trim().to_owned()
}

/// Scenario: a registry in a tiny workspace without an engine lists an attribute missing from Rust.
/// Guarantees: the standalone and focused scans diagnose the same drift, write both reports on
/// failure and give no credit for deployment, component coverage or UI emission.
#[test]
fn semconv_drift_is_a_blocking_source_finding() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("rust/otap-dataflow");
    fs::create_dir_all(workspace.join("src")).unwrap();
    fs::create_dir_all(workspace.join("semconv/registry")).unwrap();
    fs::create_dir_all(workspace.join("semconv-codegen")).unwrap();
    fs::write(
        workspace.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(workspace.join("src/lib.rs"), "").unwrap();
    fs::write(
        workspace.join("semconv-codegen/metric-sets.yaml"),
        "params: {schema: otap-dataflow/metric-sets/1, metric_sets: []}\n",
    )
    .unwrap();
    fs::write(
        workspace.join("semconv/registry/attributes.yaml"),
        "file_format: definition/2\nattributes:\n  - {key: stale_key, type: int, stability: development, brief: Removed}\n",
    )
    .unwrap();
    git(root, &["init", "-b", "baseline"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "registry fixture"]);
    let standalone = xtask()
        .current_dir(&workspace)
        .arg("semconv-check")
        .output()
        .unwrap();
    assert!(!standalone.status.success());
    let run = xtask()
        .current_dir(root)
        .args([
            "conformance",
            "--check",
            "semconv",
            "--metrics",
            "scan.json",
            "--html",
            "scan.html",
        ])
        .output()
        .unwrap();
    assert!(!run.status.success());
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("scan.json")).unwrap()).unwrap();
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["name"], "semconv");
    assert_eq!(checks[0]["status"], "failed");
    let diagnostic = checks[0]["error"].as_str().unwrap();
    assert!(
        diagnostic.contains("stale attribute definition stale_key"),
        "{diagnostic}"
    );
    assert!(
        String::from_utf8(standalone.stderr)
            .unwrap()
            .contains(diagnostic)
    );
    assert_eq!(
        report["blocking_findings"],
        serde_json::json!([format!("semconv: {diagnostic}")])
    );
    assert!(report["seed_results"].as_object().unwrap().is_empty());
    assert!(report["rollouts"].as_object().unwrap().is_empty());
    assert!(report["ui_signals"].as_array().unwrap().is_empty());
    assert!(report["coverage"].is_null());
    let html = fs::read_to_string(root.join("scan.html")).unwrap();
    assert!(html.contains("Semantic-convention preflight"));
    assert!(html.contains("Needs attention"));
    for output in [html, String::from_utf8(run.stdout).unwrap()] {
        assert!(output.contains("stale attribute definition stale_key"));
    }
}

/// Scenario: a candidate lacks the factory for an unchanged fixture, then drops the fixture itself.
/// Guarantees: the base comparison reports every lost operation in both cases, even if the build fails.
#[test]
fn base_comparison_reports_lost_coverage_from_the_working_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let workspace = root.join("rust/otap-dataflow");
    let fixtures = workspace.join("crates/conformance/fixtures");
    let docs = workspace.join("docs/conformance");
    fs::create_dir_all(&fixtures).unwrap();
    let release = fixtures.join("releases/v0.60.0");
    fs::create_dir_all(&release).unwrap();
    fs::write(
        release.join("syslog-console.yaml"),
        include_bytes!("../../crates/conformance/fixtures/releases/v0.60.0/syslog-console.yaml"),
    )
    .unwrap();
    let batch = release.join("trafficgen-batch-console.yaml");
    let original = include_str!(
        "../../crates/conformance/fixtures/releases/v0.60.0/trafficgen-batch-console.yaml"
    );
    fs::write(&batch, original).unwrap();
    fs::create_dir_all(&docs).unwrap();
    fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    const URN: &str = "urn:otel:processor:attribute";
    fs::write(workspace.join("component-inventory.toml"), "skip_dirs = []").unwrap();
    fs::write(
        workspace.join("crates/attribute.rs"),
        format!(
            r#"#[component_inventory(category = Processor)]
static ATTRIBUTE: ProcessorFactory = ProcessorFactory {{ name: "{URN}" }};"#
        ),
    )
    .unwrap();
    fs::write(
        workspace.join("components-baseline.json"),
        serde_json::json!([{
            "id": URN, "category": "Processor", "description": null, "attributes": {}
        }])
        .to_string(),
    )
    .unwrap();
    fs::write(
        docs.join("coverage.toml"),
        r#"
owner = "fixture owner"
follow_up = "live-support.md"
[evidence.component-rollout]
kind = "scenario"
source = "../../crates/conformance/fixtures/fixtures.yaml"
[components]
"#,
    )
    .unwrap();
    fs::write(docs.join("live-support.md"),
        "<!-- generated by cargo xtask conformance --write-support -->\n<!-- end generated coverage -->\n").unwrap();
    let catalog = fixtures.join("fixtures.yaml");
    fs::write(
        &catalog,
        format!(
            "- urn: {URN}\n  config: {{}}\n  probe: {{kind: pipeline-node, role: processor}}\n"
        ),
    )
    .unwrap();
    fs::write(fixtures.join("prerequisites.yaml"), "{}\n").unwrap();
    git(root, &["init", "-b", "baseline"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "released coverage"]);
    git(root, &["tag", "released"]);
    let revision = git(root, &["rev-parse", "HEAD"]);
    // The source and catalog are unchanged, but no linked factory is available.
    let missing = xtask()
        .current_dir(root)
        .args([
            "conformance",
            "--base",
            "baseline",
            "--metrics",
            "missing.json",
        ])
        .output()
        .unwrap();
    assert!(!missing.status.success());
    let report: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("missing.json")).unwrap()).unwrap();
    let findings = report["blocking_findings"].as_array().unwrap();
    // The source check also fails in this workspace without a Cargo manifest.
    // Its failure must survive the failed build and the coverage diagnostics.
    assert!(
        findings
            .iter()
            .any(|entry| entry.as_str().unwrap().starts_with("semconv: "))
    );
    for op in ["add", "change", "remove"] {
        let gap = format!("{URN} {op}: eligible fixture has no linked factory");
        assert!(
            findings
                .iter()
                .any(|entry| entry.as_str().unwrap().contains(&gap)),
            "{findings:?}"
        );
    }

    let pin = "keep released fixture rust/otap-dataflow/crates/conformance/fixtures/releases/v0.60.0/trafficgen-batch-console.yaml intact";
    assert!(!findings.iter().any(|entry| entry == pin));

    fs::write(catalog, "[]\n").unwrap();
    fs::write(
        fixtures.join("prerequisites.yaml"),
        format!("{URN}: {{needs: offline fixture, verify: deliver a marked record}}\n"),
    )
    .unwrap();
    let update = xtask()
        .current_dir(root)
        .args(["conformance", "--write-support"])
        .output()
        .unwrap();
    assert!(
        update.status.success(),
        "{}",
        String::from_utf8_lossy(&update.stderr)
    );
    for base in ["baseline", "released", revision.as_str()] {
        // Keep the same URNs while weakening the example, then remove it entirely.
        if base == "released" {
            fs::remove_file(&batch).unwrap();
        } else {
            let edited = original.replace("max_batch_duration: 3s", "");
            assert_ne!(edited, original);
            fs::write(&batch, edited).unwrap();
        }
        let run = xtask()
            .current_dir(root)
            .args([
                "conformance",
                "--base",
                base,
                "--metrics",
                "report.json",
                "--html",
                "report.html",
            ])
            .output()
            .unwrap();
        assert!(!run.status.success());
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("report.json")).unwrap()).unwrap();
        let html = fs::read_to_string(root.join("report.html")).unwrap();
        assert_eq!(report["commit"], revision);
        assert!(
            html.contains("trafficgen-batch-console.yaml intact"),
            "{base}"
        );
        let findings = report["blocking_findings"].as_array().unwrap();
        for op in ["add", "change", "remove"] {
            let gap = format!("{URN} {op}: missing live rollout fixture");
            assert!(
                findings
                    .iter()
                    .any(|entry| entry.as_str().unwrap().contains(&gap))
            );
            assert!(html.contains(&gap), "{base}: {gap}");
        }
        assert!(findings.iter().any(|entry| entry == pin));
        assert_eq!(report["coverage"]["exercised_operations"], 0);
        assert!(findings.iter().any(|finding| {
            finding
                .as_str()
                .unwrap()
                .contains("No passing candidate observation")
        }));
        fs::remove_file(root.join("report.json")).unwrap();
        fs::remove_file(root.join("report.html")).unwrap();
    }
}
