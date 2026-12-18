// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;

/// Explicit TLS reload policy. Consumers retain their historical behavior when
/// this policy is omitted; it does not change legacy reload defaults.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum TlsReloadPolicy {
    /// Load TLS material only at startup or reconfiguration.
    Disabled {},
    /// Check file-backed TLS material periodically.
    Poll {
        /// Positive interval between checks, defaulting to five minutes.
        #[serde(default = "default_poll_interval", with = "humantime_serde")]
        #[schemars(with = "String")]
        interval: Duration,
    },
}

impl TlsReloadPolicy {
    /// Resolves the polling interval, rejecting a busy-loop configuration.
    pub fn poll_interval(self) -> Result<Option<Duration>, &'static str> {
        match self {
            Self::Disabled {} => Ok(None),
            Self::Poll { interval } if interval.is_zero() => {
                Err("tls.reload.interval must be greater than zero")
            }
            Self::Poll { interval } => Ok(Some(interval)),
        }
    }
}

const fn default_poll_interval() -> Duration {
    Duration::from_secs(300)
}

/// Common TLS configuration for both client and server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
pub struct TlsConfig {
    /// Path to the TLS cert to use for TLS required connections.
    pub cert_file: Option<PathBuf>,

    /// In memory PEM encoded TLS cert to use for TLS required connections.
    pub cert_pem: Option<String>,

    /// Path to the TLS key to use for TLS required connections.
    pub key_file: Option<PathBuf>,

    /// In memory PEM encoded TLS key to use for TLS required connections.
    pub key_pem: Option<String>,

    /// Validate local leaf certificate dates, TLS key/extended-key usage, and
    /// certificate/key pairing before startup or reload activation, and reject
    /// X.509 v1/v2 leaves. Defaults to false for compatibility.
    /// Does not change peer verification or disable active identities at expiry.
    /// The separate admin HTTP client rejects this option when true.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict_identity_validation: bool,
    // TODO: Implement these fields
    // /// MinVersion sets the minimum TLS version that is acceptable.
    // /// If not set, TLS 1.2 will be used.
    // pub min_version: Option<String>,

    // /// MaxVersion sets the maximum TLS version that is acceptable.
    // pub max_version: Option<String>,

    // /// CipherSuites is a list of TLS cipher suites that the TLS transport can use.
    // pub cipher_suites: Option<Vec<String>>,

    // /// Trusted platform module configuration
    // pub tpm_config: Option<TpmConfig>,
    /// Minimum interval between checks for file-backed TLS material.
    /// Change detection and explicit `null` behavior are consumer-specific.
    /// Defaults to 5 minutes ("5m").
    /// Format: Standard duration string (e.g., "30s", "5m", "1h").
    #[serde(default = "default_reload_interval", with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub reload_interval: Option<Duration>,
}

const fn default_reload_interval() -> Option<Duration> {
    Some(Duration::from_secs(300))
}

/// TLS configuration specific to client connections.
///
/// This configuration is used by components that initiate TLS connections, such as:
/// - **Exporters**: When sending telemetry to a backend.
/// - **Scrapers/clients**: When pulling data from a target (e.g., Prometheus scrape, OTLP/HTTP client).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
pub struct TlsClientConfig {
    /// Common TLS configuration (client certificate + key for mTLS).
    #[serde(flatten)]
    pub config: TlsConfig,

    /// Path to a PEM bundle of CA certificates to trust when verifying the server.
    pub ca_file: Option<PathBuf>,

    /// In-memory PEM bundle of CA certificates to trust when verifying the server.
    pub ca_pem: Option<String>,

    /// Controls whether system CA certificates are loaded for server certificate verification.
    ///
    /// Defaults to true when omitted.
    pub include_system_ca_certs_pool: Option<bool>,

    /// Override the server name used for TLS SNI and certificate verification.
    ///
    /// This is typically needed when connecting by IP address or when the endpoint hostname
    /// does not match the certificate.
    #[serde(rename = "server_name_override")]
    pub server_name: Option<String>,

    /// Insecure disables TLS.
    #[serde(default)]
    pub insecure: Option<bool>,

    /// InsecureSkipVerify would enable TLS but skip server certificate verification.
    ///
    /// NOTE: This is currently **not supported** in the Rust collector implementation.
    /// If set to `true`, startup will fail with a clear error instead of silently
    /// proceeding with normal certificate verification.
    ///
    /// TODO: Implement this behind a clearly-labeled "dangerous" option once the
    /// tonic/rustls client stack supports plugging in a custom verifier.
    #[serde(default)]
    pub insecure_skip_verify: Option<bool>,
}

/// TLS configuration specific to server connections (terminating TLS/mTLS).
///
/// This configuration is used by components that accept inbound TLS connections, such as:
/// - **Servers/receivers**: When accepting telemetry from agents or other collectors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, Default)]
pub struct TlsServerConfig {
    /// Common TLS configuration.
    #[serde(flatten)]
    pub config: TlsConfig,

    /// Path to the TLS cert to use by the server to verify a client certificate.
    pub client_ca_file: Option<PathBuf>,

    /// In memory PEM encoded cert to use by the server to verify a client certificate.
    pub client_ca_pem: Option<String>,

    /// Controls whether system CA certificates are loaded for client certificate verification.
    pub include_system_ca_certs_pool: Option<bool>,
    // /// Path to the Certificate Revocation List (CRL) to use by the server to verify a client certificate.
    // pub client_crl_file: Option<PathBuf>,
    /// Enable file watching for client CA certificate hot-reload.
    /// When enabled, changes to `client_ca_file` will be detected and the
    /// client certificate verifier will be automatically updated without restart.
    /// Requires `client_ca_file` to be set. Defaults to false.
    #[serde(default)]
    pub watch_client_ca: bool,

    /// Timeout for TLS handshake. Defaults to 10 seconds.
    /// Prevents slow/malicious clients from holding connection slots.
    #[serde(default = "default_handshake_timeout", with = "humantime_serde")]
    #[schemars(with = "Option<String>")]
    pub handshake_timeout: Option<Duration>,
}

const fn default_handshake_timeout() -> Option<Duration> {
    Some(Duration::from_secs(10))
}
