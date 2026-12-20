// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Startup-only Azure Key Vault-backed Basic Auth credential provider.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = AZURE_KEY_VAULT_USER_PASS_AUTH_URN,
    target = "otel.extension.azure_key_vault_user_pass_auth",
);

mod auth;

/// Protocol-neutral acquisition configuration; both values must come from AKV.
pub mod config {
    pub use crate::common::azure_identity::{AuthMethod, IdentityConfig};
    pub use crate::common::azure_key_vault::config::{Config, SecretReference};
}

/// Redacted acquisition error categories.
pub mod error {
    pub use crate::common::azure_key_vault::error::{Error, FailureKind, Stage};
}

#[cfg(test)]
mod tests;

use std::sync::Arc;

use linkme::distributed_slice;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::extension::ExtensionUserConfig;
use otel_arrow_dfe_engine::capability::auth::{
    BasicAuthCredential, basic_auth_provider::BasicAuthProvider,
};
use otel_arrow_dfe_engine::config::ExtensionConfig;
use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_engine::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_engine::extension::{ExtensionBundle, ExtensionWrapper};
use otel_arrow_dfe_engine::extension_capabilities;
use otel_arrow_dfe_engine::{ExtensionFactory, ExtensionKind};
use otel_arrow_dfe_otap::OTAP_EXTENSION_FACTORIES;
use tokio::sync::watch;

use self::auth::Auth;
use self::config::Config;
use crate::common::background_refresh::{
    AuthExtensionMetrics, BackgroundProviderExtension, BackgroundProviderMetricsTracker,
    BackgroundProviderRefreshPolicy, register_auth_extension_metrics,
};

/// Shared startup snapshot; reconnects and late subscribers reuse the same pair.
pub type AzureKeyVaultUserPassAuthExtension =
    BackgroundProviderExtension<Auth, AuthExtensionMetrics, BasicAuthCredential, BasicAuthProvider>;

/// Registered extension identifier.
pub const AZURE_KEY_VAULT_USER_PASS_AUTH_URN: &str =
    "urn:otel:extension:azure_key_vault_user_pass_auth";

fn parse_config(value: &serde_json::Value) -> Result<Config, ConfigError> {
    let config: Config =
        serde_json::from_value(value.clone()).map_err(|_| ConfigError::InvalidUserConfig {
            error: "invalid Azure Key Vault config: missing, unknown, or incorrectly typed option"
                .to_owned(),
        })?;
    config
        .validate()
        .map_err(|error| ConfigError::InvalidUserConfig { error })?;
    Ok(config)
}

fn validate_config(value: &serde_json::Value) -> Result<(), ConfigError> {
    parse_config(value).map(|_| ())
}

fn create(
    ext_ctx: &ExtensionContext,
    name: otel_arrow_dfe_config::ExtensionId,
    ext_config: Arc<ExtensionUserConfig>,
    extension_config: &ExtensionConfig,
) -> Result<ExtensionBundle, ConfigError> {
    let config = parse_config(&ext_config.config)?;
    let startup_timeout = config.startup_timeout;
    let auth = Auth::new(config).map_err(|error| ConfigError::InvalidUserConfig {
        error: error.to_string(),
    })?;
    let telemetry = ext_ctx.extension_telemetry_handle(name.clone(), ExtensionVariant::Shared);
    let metrics = register_auth_extension_metrics(&telemetry, AZURE_KEY_VAULT_USER_PASS_AUTH_URN);
    let (tx, _rx) = watch::channel(None);
    let extension = AzureKeyVaultUserPassAuthExtension::new(
        &name,
        auth,
        BackgroundProviderRefreshPolicy::once(),
        tx,
        BackgroundProviderMetricsTracker::new(metrics),
    );
    ExtensionWrapper::builder(name, ext_config, extension_config)
        .active()
        .with_readiness_probe_timeout_override(startup_timeout)
        .shared::<AzureKeyVaultUserPassAuthExtension>(extension)
        .with_telemetry(telemetry)
        .build()
        .map_err(|error| ConfigError::InvalidUserConfig {
            error: error.to_string(),
        })
}

/// Factory registration for the opt-in startup Basic Auth provider.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Extension)]
#[distributed_slice(OTAP_EXTENSION_FACTORIES)]
pub static AZURE_KEY_VAULT_USER_PASS_AUTH_EXTENSION: ExtensionFactory = ExtensionFactory {
    name: AZURE_KEY_VAULT_USER_PASS_AUTH_URN,
    description: "Active+Shared startup Basic Auth credential provider backed by Azure Key Vault",
    documentation_url: "",
    kind: ExtensionKind::Provider(extension_capabilities!(
        shared: AzureKeyVaultUserPassAuthExtension => [BasicAuthProvider]
    )),
    create,
    validate_config,
};
