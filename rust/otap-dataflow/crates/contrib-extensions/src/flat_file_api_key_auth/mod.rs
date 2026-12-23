// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Flat file API key authentication extension.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = FLAT_FILE_API_KEY_AUTH_URN,
    target = "otel.extension.flat_file_api_key_auth",
);

mod auth;
pub mod config;
pub mod error;

#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use linkme::distributed_slice;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::extension::ExtensionUserConfig;
use otel_arrow_dfe_engine::capability::auth::api_key_provider::ApiKeyProvider;
use otel_arrow_dfe_engine::capability::auth::{ApiKey, ApiKeyAttributes};
use otel_arrow_dfe_engine::config::ExtensionConfig;
use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_engine::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_engine::extension::{ExtensionBundle, ExtensionWrapper};
use otel_arrow_dfe_engine::extension_capabilities;
use otel_arrow_dfe_engine::{ExtensionFactory, ExtensionKind};
use otel_arrow_dfe_otap::OTAP_EXTENSION_FACTORIES;
use tokio::sync::watch;

use crate::common::background_refresh::{
    AuthExtensionMetrics, BackgroundProviderExtension, BackgroundProviderMetricsTracker,
    BackgroundProviderRefreshPolicy, register_auth_extension_metrics,
};

use self::auth::FlatFileApiKeyAuth;
use self::config::Config;

/// The flat file API key extension using the shared background refresher.
pub type FlatFileApiKeyAuthExtension =
    BackgroundProviderExtension<FlatFileApiKeyAuth, AuthExtensionMetrics, ApiKey, ApiKeyProvider>;

/// URN under which this extension is registered.
pub const FLAT_FILE_API_KEY_AUTH_URN: &str = "urn:otel:extension:flat_file_api_key_auth";

/// Default refresh interval.
const DEFAULT_API_KEY_REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Deserializes and validates the extension's user configuration.
fn parse_config(config: &serde_json::Value) -> Result<(Config, ApiKeyAttributes), ConfigError> {
    let parsed: Config =
        serde_json::from_value(config.clone()).map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })?;
    parsed
        .validate()
        .map_err(|error| ConfigError::InvalidUserConfig { error })?;
    let attributes = ApiKeyAttributes::from_map(parsed.attributes.clone()).map_err(|e| {
        ConfigError::InvalidUserConfig {
            error: format!("failed to initialize flat file api key auth: {e}"),
        }
    })?;
    Ok((parsed, attributes))
}

/// Static config validation hook for the factory.
fn validate_config(config: &serde_json::Value) -> Result<(), ConfigError> {
    parse_config(config).map(|_| ())
}

/// Builds a `FlatFileApiKeyAuthExtension` bundle.
fn create(
    ext_ctx: &ExtensionContext,
    name: otel_arrow_dfe_config::ExtensionId,
    ext_config: Arc<ExtensionUserConfig>,
    extension_config: &ExtensionConfig,
) -> Result<ExtensionBundle, ConfigError> {
    let (config, attributes) = parse_config(&ext_config.config)?;

    let telemetry = ext_ctx.extension_telemetry_handle(name.clone(), ExtensionVariant::Shared);
    let metrics = register_auth_extension_metrics(&telemetry, FLAT_FILE_API_KEY_AUTH_URN);
    let tracker = BackgroundProviderMetricsTracker::new(metrics);

    let (tx, _rx) = watch::channel(None);
    let refresh_policy = if config.key_secret_file.is_some() {
        BackgroundProviderRefreshPolicy::periodic(config.key_secret_file_refresh).map_err(|e| {
            ConfigError::InvalidUserConfig {
                error: format!("failed to initialize flat file API key auth extension: {e}"),
            }
        })?
    } else {
        BackgroundProviderRefreshPolicy::once()
    };

    let extension = FlatFileApiKeyAuthExtension::new(
        &name,
        FlatFileApiKeyAuth::new(config, attributes),
        refresh_policy,
        tx,
        tracker,
    );

    ExtensionWrapper::builder(name, ext_config, extension_config)
        .active()
        .with_readiness_probe()
        .shared::<FlatFileApiKeyAuthExtension>(extension)
        .with_telemetry(telemetry)
        .build()
        .map_err(|e| ConfigError::InvalidUserConfig {
            error: e.to_string(),
        })
}

/// Factory registration for the flat file API key authentication extension.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Extension)]
#[distributed_slice(OTAP_EXTENSION_FACTORIES)]
pub static FLAT_FILE_API_KEY_AUTH_EXTENSION: ExtensionFactory = ExtensionFactory {
    name: FLAT_FILE_API_KEY_AUTH_URN,
    description: "Active+Shared extension exposing ApiKeyProvider via a supplied API key",
    documentation_url: "",
    kind: ExtensionKind::Provider(extension_capabilities!(
        shared: FlatFileApiKeyAuthExtension => [ApiKeyProvider]
    )),
    create,
    validate_config,
};
