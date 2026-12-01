// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! CLI validation of the direct Filelog-to-topic contract.
#![cfg(all(
    target_os = "linux",
    feature = "experimental-filelog",
    any(feature = "topic", feature = "core-nodes")
))]

use std::process::{Command, Output};

fn validate(mode: &str, selection: &str) -> Output {
    let config = format!(
        r#"
version: otel_dataflow/v1
engine:
  state_dir: /var/lib/otel/filelog
  topics: {{ impl_selection: force_mixed }}
topics:
  logs: {{ policies: {{ ack_propagation: {{ mode: disabled }} }} }}
groups:
  app:
    topics:
      logs:
        impl_selection: {selection}
        policies: {{ ack_propagation: {{ mode: {mode} }} }}
    pipelines:
      ingress:
        nodes:
          source:
            type: receiver:filelog
            config: {{ include: [/var/log/app.log], start_at: beginning }}
          publisher:
            type: exporter:topic
            config: {{ topic: logs }}
        connections: [{{ from: source, to: publisher }}]
      egress:
        nodes:
          reader:
            type: receiver:topic
            config: {{ topic: logs, subscription: {{ mode: balanced, group: consumers }} }}
          sink: {{ type: exporter:noop }}
        connections: [{{ from: reader, to: sink }}]
"#
    );
    Command::new(env!("CARGO_BIN_EXE_df_engine"))
        .args([
            "--validate-and-exit",
            "--config",
            "env:FILELOG_VALIDATE_CONFIG",
        ])
        .env("FILELOG_VALIDATE_CONFIG", config)
        .output()
        .expect("run df_engine validation")
}

/// Scenario: Filelog publishes to a balanced-only topic with subscriber Ack propagation disabled.
/// Guarantees: CLI validation fails before startup and identifies the Ack policy to change.
#[test]
fn validate_rejects_disabled_subscriber_ack() {
    let output = validate("disabled", "auto");
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        diagnostic.contains("policies.ack_propagation.mode"),
        "{diagnostic}"
    );
}

/// Scenario: A group-local topic has one balanced subscriber but explicitly selects a mixed backend.
/// Guarantees: CLI validation rejects force_mixed even with auto Ack propagation.
#[test]
fn validate_rejects_force_mixed_topic() {
    let output = validate("auto", "force_mixed");
    let diagnostic = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(diagnostic.contains("balanced-only"), "{diagnostic}");
}

/// Scenario: The group-local topic overrides incompatible global settings and uses a single balanced group.
/// Guarantees: CLI validation uses the same scoped declaration and effective selection as runtime.
#[test]
fn validate_accepts_balanced_group_local_topic_with_auto_ack() {
    let output = validate("auto", "auto");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
