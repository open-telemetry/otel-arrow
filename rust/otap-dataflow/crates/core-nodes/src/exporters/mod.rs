// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

/// Noop exporter.
pub mod noop_exporter;

/// Console exporter.
pub mod console_exporter;

/// OTLP JSON file exporter.
#[cfg(feature = "file")]
pub mod file_exporter;

/// Syslog CEF exporter.
#[cfg(feature = "syslog-cef")]
pub mod syslog_cef_exporter;

/// Topic exporter.
#[cfg(feature = "topic")]
pub mod topic_exporter;

/// Parquet exporter.
#[cfg(feature = "parquet")]
pub mod parquet_exporter;

/// OTAP exporter.
#[cfg(feature = "otap")]
pub mod otap_exporter;

/// OTLP gRPC exporter.
#[cfg(feature = "otlp")]
pub mod otlp_grpc_exporter;

/// OTLP HTTP exporter.
#[cfg(feature = "otlp")]
pub mod otlp_http_exporter;

// Both transports select a single adapter in new_http_client_auth_provider.
#[cfg(feature = "otlp")]
const OTLP_WIRING: otel_arrow_dfe_engine::wiring_contract::WiringContract = {
    use otel_arrow_dfe_engine::capability::ExtensionCapability;
    use otel_arrow_dfe_engine::capability::auth::{
        agent_fed_credential_provider::AgentFedCredentialProvider,
        api_key_provider::ApiKeyProvider, basic_auth_provider::BasicAuthProvider,
        bearer_token_provider::BearerTokenProvider,
    };
    use otel_arrow_dfe_engine::wiring_contract::WiringContract;

    WiringContract {
        exclusive_capabilities: &[
            BearerTokenProvider::NAME,
            AgentFedCredentialProvider::NAME,
            ApiKeyProvider::NAME,
            BasicAuthProvider::NAME,
        ],
        ..WiringContract::UNRESTRICTED
    }
};
