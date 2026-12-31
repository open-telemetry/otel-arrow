// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validates every example config shipped in the repository.

use super::{ControllerRunOptions, OtelDataflowSpec, validate_engine_config_for_startup};
use std::path::{Path, PathBuf};

/// Examples that need a node, feature or platform that not every test build has:
/// (path relative to rust/otap-dataflow, available in this build, reason).
/// An example is validated only when it is available in the current build.
const REQUIREMENTS: &[(&str, bool, &str)] = &[
    (
        "configs/etw-console.yaml",
        cfg!(all(windows, feature = "etw")),
        "Windows-only etw receiver",
    ),
    (
        "configs/etw-console-otlp.yaml",
        cfg!(all(windows, feature = "etw")),
        "Windows-only etw receiver",
    ),
    (
        "configs/etw-multi-session.yaml",
        cfg!(all(windows, feature = "etw")),
        "Windows-only etw receiver",
    ),
    (
        "configs/windows-perf-counters-console.yaml",
        cfg!(all(windows, feature = "windows-perf-counters")),
        "Windows-only receiver",
    ),
    (
        "configs/windows-perf-counters-wildcard-console.yaml",
        cfg!(all(windows, feature = "windows-perf-counters")),
        "Windows-only receiver",
    ),
    (
        "configs/oracle-akv-console.yaml",
        cfg!(feature = "oracle"),
        "needs the oracle feature",
    ),
    (
        "configs/oracle-oci-console.yaml",
        cfg!(feature = "oracle"),
        "needs the oracle feature",
    ),
    (
        "configs/postgresql-akv-console.yaml",
        cfg!(feature = "postgresql"),
        "needs the postgresql feature",
    ),
    (
        "configs/postgresql-console.yaml",
        cfg!(feature = "postgresql"),
        "needs the postgresql feature",
    ),
    (
        "configs/sql-server-akv-console.yaml",
        cfg!(feature = "sql-server"),
        "needs the sql-server feature",
    ),
    (
        "configs/sql-server-console.yaml",
        cfg!(feature = "sql-server"),
        "needs the sql-server feature",
    ),
    (
        "configs/trafficgen-parquet-azure.yaml",
        cfg!(feature = "azure"),
        "needs the azure feature",
    ),
    (
        "configs/trafficgen-parquet-s3.yaml",
        cfg!(feature = "aws"),
        "needs the aws feature",
    ),
    (
        "configs/trafficgen-parquet-local-s3.yaml",
        cfg!(feature = "aws"),
        "needs the aws feature",
    ),
    (
        "configs/trafficgen-clickhouse.yaml",
        cfg!(feature = "clickhouse"),
        "needs the clickhouse feature",
    ),
    (
        "configs/trafficgen-kql-debug-noop.yaml",
        cfg!(feature = "recordset-kql"),
        "needs the recordset-kql feature",
    ),
    (
        "configs/user-events-eventheader-debug.yaml",
        cfg!(all(target_os = "linux", feature = "user-events")),
        "Linux-only user_events receiver",
    ),
    (
        "configs/user-events-tracefs-debug.yaml",
        cfg!(all(target_os = "linux", feature = "user-events")),
        "Linux-only user_events receiver",
    ),
];

fn collect(dir: &Path, in_configs: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            if name == "target" || name == ".git" {
                continue;
            }
            collect(&path, in_configs || name == "configs", out);
        } else if in_configs && name.ends_with(".yaml") {
            out.push(path);
        }
    }
}

fn example_configs() -> Vec<(String, PathBuf)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = Vec::new();
    collect(&root.join("configs"), true, &mut found);
    collect(&root.join("crates"), false, &mut found);
    let mut named: Vec<_> = found
        .into_iter()
        .map(|p| {
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            (rel, p)
        })
        .collect();
    named.sort();
    named
}

fn available(rel: &str) -> bool {
    REQUIREMENTS
        .iter()
        .find(|(p, _, _)| *p == rel)
        .is_none_or(|(_, ok, _)| *ok)
}

/// Scenario: every example config under configs/ and crates/**/configs/ is loaded and
/// run through startup validation, unless this build lacks a node it requires.
/// Guarantees: a broken or stale example fails CI and the message names the file.
#[test]
fn every_example_config_validates() {
    let mut failures = Vec::new();
    for (rel, path) in example_configs() {
        if !available(&rel) {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("readable example config");
        let result: Result<(), Box<dyn std::error::Error>> = OtelDataflowSpec::from_yaml(&text)
            .map_err(Into::into)
            .and_then(|spec| {
                validate_engine_config_for_startup(&spec, &ControllerRunOptions::default())
            });
        if let Err(e) = result {
            failures.push(format!("{rel}: {e}"));
        }
    }
    assert!(
        failures.is_empty(),
        "invalid example configs:\n{}",
        failures.join("\n")
    );
}

/// Scenario: an entry in REQUIREMENTS refers to a file that no longer exists.
/// Guarantees: the requirements list cannot silently go stale after moves or deletions.
#[test]
fn requirements_point_to_existing_examples() {
    let known: Vec<String> = example_configs().into_iter().map(|(r, _)| r).collect();
    for (path, _, reason) in REQUIREMENTS {
        assert!(
            known.iter().any(|k| k == path),
            "stale requirement {path} ({reason})"
        );
    }
}
