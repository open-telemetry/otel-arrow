// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(missing_docs)]

use otel_arrow_dfe_config::tls::{TlsClientConfig, TlsConfig, TlsServerConfig};
use std::time::Duration;

#[test]
fn test_tls_config_defaults() {
    let yaml = r#"
    cert_file: /tmp/cert.pem
    key_file: /tmp/key.pem
    "#;

    let config: TlsConfig = serde_yaml::from_str(yaml).expect("Failed to parse YAML");

    assert_eq!(config.reload_interval, Some(Duration::from_secs(300)));
}

#[test]
fn test_tls_config_explicit_value() {
    let yaml = r#"
    cert_file: /tmp/cert.pem
    key_file: /tmp/key.pem
    reload_interval: 10s
    "#;

    let config: TlsConfig = serde_yaml::from_str(yaml).expect("Failed to parse YAML");

    assert_eq!(config.reload_interval, Some(Duration::from_secs(10)));
}

#[test]
fn test_tls_config_explicit_null() {
    let yaml = r#"
    cert_file: /tmp/cert.pem
    key_file: /tmp/key.pem
    reload_interval: null
    "#;

    let config: TlsConfig = serde_yaml::from_str(yaml).expect("Failed to parse YAML");

    assert_eq!(config.reload_interval, None);
}

/// Scenario: existing TLS blocks omit validation policy, or explicitly enable/disable it.
/// Guarantees: client/server flattened configuration opts in only with true and preserves old output.
#[test]
fn strict_identity_validation_is_opt_in() {
    for (yaml, expected) in [
        ("{}", false),
        ("strict_identity_validation: false", false),
        ("strict_identity_validation: true", true),
    ] {
        let client: TlsClientConfig = serde_yaml::from_str(yaml).expect("Client TLS config");
        let server: TlsServerConfig = serde_yaml::from_str(yaml).expect("Server TLS config");
        assert_eq!(client.config.strict_identity_validation, expected);
        assert_eq!(server.config.strict_identity_validation, expected);
        for value in [
            serde_json::to_value(client).expect("Serialize client"),
            serde_json::to_value(server).expect("Serialize server"),
        ] {
            assert_eq!(value.get("strict_identity_validation").is_some(), expected);
        }
    }
}
