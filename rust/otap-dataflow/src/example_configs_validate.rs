// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Validates every example config shipped in the repository.

use super::{
    ControllerRunOptions, OTAP_PIPELINE_FACTORY, OtelDataflowSpec,
    validate_engine_config_for_startup,
};
use std::path::{Path, PathBuf};

const FLAT_FILE_AUTH: &str = "urn:otel:extension:flat_file_user_pass_auth";
const AKV_AUTH: &str = "urn:otel:extension:azure_key_vault_user_pass_auth";

/// Examples that need components not every build links in:
/// (path relative to rust/otap-dataflow, required component URNs, reason).
/// An example is validated only when every listed component is registered.
const NEEDS_COMPONENTS: &[(&str, &[&str], &str)] = &[
    (
        "configs/etw-console.yaml",
        &["urn:otel:receiver:etw"],
        "Windows-only etw receiver",
    ),
    (
        "configs/etw-console-otlp.yaml",
        &["urn:otel:receiver:etw"],
        "Windows-only etw receiver",
    ),
    (
        "configs/etw-multi-session.yaml",
        &["urn:otel:receiver:etw"],
        "Windows-only etw receiver",
    ),
    (
        "configs/windows-perf-counters-console.yaml",
        &["urn:otel:receiver:windows_perf_counters"],
        "Windows-only receiver",
    ),
    (
        "configs/windows-perf-counters-wildcard-console.yaml",
        &["urn:otel:receiver:windows_perf_counters"],
        "Windows-only receiver",
    ),
    (
        "configs/oracle-akv-console.yaml",
        &["urn:otel:receiver:oracle", AKV_AUTH],
        "oracle receiver and Key Vault auth",
    ),
    (
        "configs/oracle-oci-console.yaml",
        &["urn:otel:receiver:oracle", FLAT_FILE_AUTH],
        "oracle receiver and flat-file auth",
    ),
    (
        "configs/postgresql-akv-console.yaml",
        &["urn:otel:receiver:postgresql", AKV_AUTH],
        "postgresql receiver and Key Vault auth",
    ),
    (
        "configs/postgresql-console.yaml",
        &["urn:otel:receiver:postgresql", FLAT_FILE_AUTH],
        "postgresql receiver and flat-file auth",
    ),
    (
        "configs/sql-server-akv-console.yaml",
        &["urn:otel:receiver:sql_server", AKV_AUTH],
        "sql_server receiver and Key Vault auth",
    ),
    (
        "configs/sql-server-console.yaml",
        &["urn:otel:receiver:sql_server", FLAT_FILE_AUTH],
        "sql_server receiver and flat-file auth",
    ),
    (
        "configs/trafficgen-clickhouse.yaml",
        &["urn:otel:exporter:clickhouse"],
        "clickhouse exporter",
    ),
    (
        "configs/trafficgen-kql-debug-noop.yaml",
        &["urn:microsoft:processor:recordset_kql"],
        "recordset KQL processor",
    ),
    (
        "configs/user-events-eventheader-debug.yaml",
        &["urn:otel:receiver:user_events"],
        "Linux-only user_events receiver",
    ),
    (
        "configs/user-events-tracefs-debug.yaml",
        &["urn:otel:receiver:user_events"],
        "Linux-only user_events receiver",
    ),
];

/// Examples that need a feature which selects a variant inside a component's config
/// rather than adding a component: (path, feature enabled in this build, reason).
const NEEDS_FEATURES: &[(&str, bool, &str)] = &[
    (
        "configs/trafficgen-parquet-azure.yaml",
        cfg!(feature = "azure"),
        "parquet Azure storage needs the azure feature",
    ),
    (
        "configs/trafficgen-parquet-s3.yaml",
        cfg!(feature = "aws"),
        "parquet S3 storage needs the aws feature",
    ),
    (
        "configs/trafficgen-parquet-local-s3.yaml",
        cfg!(feature = "aws"),
        "parquet S3 storage needs the aws feature",
    ),
];

fn registered(urn: &str) -> bool {
    OTAP_PIPELINE_FACTORY
        .get_receiver_factory_map()
        .contains_key(urn)
        || OTAP_PIPELINE_FACTORY
            .get_processor_factory_map()
            .contains_key(urn)
        || OTAP_PIPELINE_FACTORY
            .get_exporter_factory_map()
            .contains_key(urn)
        || OTAP_PIPELINE_FACTORY
            .get_extension_factory_map()
            .contains_key(urn)
}

fn available(rel: &str) -> bool {
    let components = NEEDS_COMPONENTS
        .iter()
        .filter(|(p, _, _)| *p == rel)
        .all(|(_, urns, _)| urns.iter().all(|u| registered(u)));
    let features = NEEDS_FEATURES
        .iter()
        .filter(|(p, _, _)| *p == rel)
        .all(|(_, ok, _)| *ok);
    components && features
}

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

/// Scenario: every example config under configs/ and crates/**/configs/ is loaded and
/// run through startup validation, unless this build does not link a component it needs.
/// Guarantees: a broken or stale example fails CI and the message names the file;
/// skipped examples are printed, so a silent skip is visible with --nocapture.
#[test]
fn every_example_config_validates() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let mut failures = Vec::new();
    for (rel, path) in example_configs() {
        if !available(&rel) {
            eprintln!("skipping {rel}: required component or feature not in this build");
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

/// Scenario: a NEEDS_COMPONENTS or NEEDS_FEATURES entry names a missing file, or a
/// required component that the example does not mention.
/// Guarantees: the tables cannot go stale or hide an example through a typo in a URN.
#[test]
fn requirement_tables_match_the_examples() {
    let known: Vec<(String, PathBuf)> = example_configs();
    let text_of = |rel: &str| {
        let (_, p) = known
            .iter()
            .find(|(r, _)| r == rel)
            .unwrap_or_else(|| panic!("stale entry {rel}"));
        std::fs::read_to_string(p).expect("readable example config")
    };
    for (path, urns, reason) in NEEDS_COMPONENTS {
        let text = text_of(path);
        for urn in *urns {
            let name = urn.rsplit(':').next().unwrap();
            assert!(text.contains(name), "{path} does not use {urn} ({reason})");
        }
    }
    for (path, _, _) in NEEDS_FEATURES {
        let _ = text_of(path);
    }
}
