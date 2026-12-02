// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! CLI validation of the direct Filelog-to-topic contract.

use super::{ControllerRunOptions, OtelDataflowSpec, validate_engine_config_for_startup};

fn validate(mode: &str, selection: &str) -> Result<(), Box<dyn std::error::Error>> {
    let config = topic_config(mode, selection);
    let spec = OtelDataflowSpec::from_yaml(&config).expect("valid Filelog-to-topic fixture");
    validate_engine_config_for_startup(&spec, &ControllerRunOptions::default())
}

fn topic_config(mode: &str, selection: &str) -> String {
    format!(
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
    )
}

/// Scenario: Filelog publishes to a balanced-only topic with subscriber Ack propagation disabled.
/// Guarantees: CLI validation fails before startup and identifies the Ack policy to change.
#[test]
fn validate_rejects_disabled_subscriber_ack() {
    let diagnostic = validate("disabled", "auto")
        .expect_err("subscriber Ack must be enabled")
        .to_string();
    assert!(
        diagnostic.contains("policies.ack_propagation.mode"),
        "{diagnostic}"
    );
}

/// Scenario: A group-local topic has one balanced subscriber but explicitly selects a mixed backend.
/// Guarantees: CLI validation rejects force_mixed even with auto Ack propagation.
#[test]
fn validate_rejects_force_mixed_topic() {
    let diagnostic = validate("auto", "force_mixed")
        .expect_err("topic must be balanced-only")
        .to_string();
    assert!(diagnostic.contains("balanced-only"), "{diagnostic}");
}

/// Scenario: The group-local topic overrides incompatible global settings and uses a single balanced group.
/// Guarantees: CLI validation uses the same scoped declaration and effective selection as runtime.
#[test]
fn validate_accepts_balanced_group_local_topic_with_auto_ack() {
    validate("auto", "auto").expect("group-local balanced topic with subscriber Ack");
}

/// Scenario: Filelog declares no outputs and connects two different named ports.
/// Guarantees: CLI preflight rejects the ambiguous route before constructing workers.
#[test]
fn validate_rejects_two_implicit_filelog_ports() {
    let config = topic_config("auto", "auto").replace(
        "connections: [{ from: source, to: publisher }]",
        r#"connections: [{ from: 'source["a"]', to: publisher }, { from: 'source["b"]', to: publisher }]"#,
    );
    let spec = OtelDataflowSpec::from_yaml(&config).expect("valid pipeline syntax");
    let error = validate_engine_config_for_startup(&spec, &ControllerRunOptions::default())
        .expect_err("two source ports");
    assert!(
        error
            .to_string()
            .contains("requires exactly one connected output port"),
        "{error}"
    );
}
