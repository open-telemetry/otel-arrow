// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for the flat file user pass extension.

use std::io::Write;

use futures::{FutureExt, StreamExt};
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::extension::wrapper::ExtensionVariant;
use otel_arrow_dfe_engine::shared::capability::auth::basic_auth_provider::BasicAuthProvider;
use otel_arrow_dfe_engine::shared::extension::{ControlChannel, Extension as SharedExtension};
use otel_arrow_dfe_engine::shared::message::SharedReceiver;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use secrecy::{ExposeSecret, SecretString};
use tempfile::NamedTempFile;

use super::config::Config;
use super::*;
use crate::common::background_refresh::BackgroundProviderSource;
use crate::flat_file_user_pass_auth::config::default_password_secret_file_refresh;

// -- Config tests -------------------------------------------

fn config_from_json(value: serde_json::Value) -> Result<Config, ConfigError> {
    parse_config(&value)
}

/// Scenario: A valid config omits the optional file refresh interval.
/// Guarantees: Config parsing preserves supplied values and applies the default refresh interval.
#[test]
fn config_defaults_apply() {
    let cfg = config_from_json(serde_json::json!({
        "username": "<test_username>",
        "password_secret": "<test_secret>",
        "password_secret_file": "<test_secret_path>"
    }))
    .expect("config is valid");
    assert_eq!(
        SecretString::expose_secret(cfg.username.as_ref().expect("inline username")),
        "<test_username>"
    );
    assert_eq!(
        cfg.password_secret
            .as_ref()
            .map(SecretString::expose_secret),
        Some("<test_secret>")
    );
    assert_eq!(
        cfg.password_secret_file.as_ref().and_then(|p| p.to_str()),
        Some("<test_secret_path>")
    );
    assert_eq!(
        cfg.password_secret_file_refresh,
        default_password_secret_file_refresh()
    );
}

/// Scenario: Config parsing receives missing, empty, or invalid usernames.
/// Guarantees: Every invalid username configuration is rejected.
#[test]
fn config_username_required_and_valid() {
    assert!(
        config_from_json(serde_json::json!({
           "username": ""
        }))
        .is_err()
    );

    assert!(
        config_from_json(serde_json::json!({
           "username": "invalid:colon"
        }))
        .is_err()
    );

    assert!(
        config_from_json(serde_json::json!({
           "username": "invalid\tcontrol"
        }))
        .is_err()
    );

    assert!(
        config_from_json(serde_json::json!({
           "password_secret": "<test_secret>",
           "password_secret_file": "<test_secret_path>"
        }))
        .is_err()
    );
}

/// Scenario: Config parsing receives a missing, empty, or invalid password secret.
/// Guarantees: Every invalid password secret configuration is rejected.
#[test]
fn config_secret_required_and_valid() {
    assert!(
        config_from_json(serde_json::json!({
           "username": "<test_username>",
        }))
        .is_err()
    );

    assert!(
        config_from_json(serde_json::json!({
           "username": "<test_username>",
           "password_secret": "",
        }))
        .is_err()
    );

    assert!(
        config_from_json(serde_json::json!({
           "username": "<test_username>",
           "password_secret": "password\tcontrol",
        }))
        .is_err()
    );
}

/// Scenario: Config parsing receives an unsupported password file refresh interval.
/// Guarantees: The invalid refresh interval is rejected.
#[test]
fn config_password_secret_file_refresh_rejects_invalid() {
    assert!(
        config_from_json(serde_json::json!({
        "username": "test",
        "password_secret": "<test_secret>",
        "password_secret_file": "<test_secret_path>",
        "password_secret_file_refresh": "9s" }))
        .is_err()
    )
}

/// Scenario: Config parsing receives the minimum supported password file refresh interval.
/// Guarantees: The inclusive ten-second scheduler boundary is accepted.
#[test]
fn config_password_secret_file_refresh_accepts_minimum() {
    let cfg = config_from_json(serde_json::json!({
        "username": "test",
        "password_secret_file": "<test_secret_path>",
        "password_secret_file_refresh": "10s"
    }))
    .expect("minimum refresh interval is valid");

    assert_eq!(cfg.password_secret_file_refresh, Duration::from_secs(10));
}

/// Scenario: Config validation receives a refresh interval above the practical scheduler maximum.
/// Guarantees: An interval above 365 days is rejected before the extension starts.
#[test]
fn config_password_secret_file_refresh_rejects_unsupported_maximum() {
    let cfg = Config {
        username: Some("test".into()),
        username_file: None,
        password_secret: None,
        password_secret_file: Some("<test_secret_path>".into()),
        password_secret_file_refresh: Duration::from_secs(365 * 24 * 60 * 60 + 1),
    };

    let err = cfg
        .validate()
        .expect_err("an unsupported refresh interval must be rejected");
    assert!(err.contains("no more than 365 days"));
}

/// Scenario: Config parsing receives an unrecognized field.
/// Guarantees: Unknown fields are rejected instead of being silently ignored.
#[test]
fn config_rejects_unknown_fields() {
    assert!(
        config_from_json(serde_json::json!({
            "username": "test",
            "password_secret": "test_pass",
            "unexpected": true
        }))
        .is_err()
    );
}

/// Scenario: Only the username uses a file and its refresh interval is configured.
/// Guarantees: Username-only polling enforces the same ten-second to 365-day bounds as password polling.
#[test]
fn username_file_refresh_interval_is_validated() {
    for (interval, valid) in [
        ("9s", false),
        ("10s", true),
        ("365d", true),
        ("366d", false),
    ] {
        let config = config_from_json(serde_json::json!({
            "username_file": "username",
            "password_secret": "password",
            "password_secret_file_refresh": interval
        }));
        assert_eq!(config.is_ok(), valid, "{interval}");
    }
}

// -- Factory tests ------------------------------------------

/// Scenario: The flat-file authentication factory is registered.
/// Guarantees: Its URN and shared basic authentication capability are advertised.
#[test]
fn factory_is_registered_with_capability() {
    assert_eq!(
        FLAT_FILE_USER_PASS_AUTH_EXTENSION.name,
        FLAT_FILE_USER_PASS_AUTH_URN
    );
    let capabilities = FLAT_FILE_USER_PASS_AUTH_EXTENSION
        .capabilities
        .as_ref()
        .expect("active extension advertises capabilities");
    assert!(
        capabilities.shared.contains(&"basic_auth_provider"),
        "BasicAuthProvider must be advertised as a shared capability"
    );
}

/// Invokes the factory's `create` hook with `config` against a throwaway
/// extension context, mirroring how the engine wires the extension.
fn create_bundle(config: serde_json::Value) -> Result<ExtensionBundle, ConfigError> {
    let (ext_ctx, _registry) = otel_arrow_dfe_engine::testing::test_extension_ctx();
    let name: otel_arrow_dfe_config::ExtensionId = "flat-file-user-pass-auth".into();
    let user_config = Arc::new(ExtensionUserConfig::new(
        FLAT_FILE_USER_PASS_AUTH_URN.into(),
        config,
    ));
    let extension_config = ExtensionConfig::new(name.clone());
    create(&ext_ctx, name, user_config, &extension_config)
}

/// Scenario: The factory receives inline, file-only, or file-preferred credentials.
/// Guarantees: Each configuration creates an active shared provider without reading files or requiring a valid unused inline username.
#[test]
fn create_builds_a_shared_active_bundle() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    for config in [
        serde_json::json!({
            "username": "test_name",
            "password_secret": "test_pass"
        }),
        serde_json::json!({
            "username_file": "username",
            "password_secret_file": "password"
        }),
        serde_json::json!({
            "username": "unused:invalid",
            "username_file": "username",
            "password_secret": "test_pass"
        }),
    ] {
        let bundle = create_bundle(config).expect("valid configuration");
        assert!(bundle.local().is_none(), "no local variant");
        let shared = bundle.shared().expect("shared provider");
        assert_eq!(shared.variant(), ExtensionVariant::Shared);
        assert!(!shared.is_passive(), "active refresh loop");
    }
}

/// Scenario: Production factory registration emits `extension.auth` under its own URN.
/// Guarantees: `FLAT_FILE_USER_PASS_AUTH_URN` is recorded as `extension.type`, and the metric set is
/// removed with the pipeline instance.
#[test]
fn factory_registers_extension_auth_metrics() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    crate::common::background_refresh::assert_factory_registers_extension_auth_metrics(
        &FLAT_FILE_USER_PASS_AUTH_EXTENSION,
        serde_json::json!({
            "username": "test_name",
            "password_secret": "test_pass"
        }),
        FLAT_FILE_USER_PASS_AUTH_URN,
    );
}

/// Scenario: The factory's `create` hook runs against a config that fails validation.
/// Guarantees: Wiring fails fast with InvalidUserConfig instead of building a broken extension.
#[test]
fn create_rejects_an_invalid_config() {
    let Err(err) = create_bundle(serde_json::json!({})) else {
        panic!("expected error");
    };
    assert!(
        matches!(err, ConfigError::InvalidUserConfig { .. }),
        "expected InvalidUserConfig, got {err:?}"
    );
}

// -- Token acquisition / cache tests ---------------------------

/// Scenario: Inline and file usernames are configured, then the preferred file disappears.
/// Guarantees: The file wins, only trailing line endings are trimmed, and read failures never fall back to inline credentials.
#[tokio::test]
async fn username_file_precedence_and_read_failure() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("username");
    std::fs::write(&path, "file-user  \r\n").expect("write username");
    let source = FlatFileUserPassAuth::new(
        config_from_json(serde_json::json!({
            "username": "inline-user",
            "username_file": path,
            "password_secret": "password"
        }))
        .expect("config"),
    );
    let credential = source.fetch().await.expect("file credential");
    assert_eq!(credential.expose_username(), "file-user  ");
    assert_eq!(credential.expose_password(), "password");
    std::fs::remove_file(&path).expect("remove preferred file");
    assert!(source.fetch().await.is_err());
}

/// Scenario: A username file is empty, contains invalid UTF-8, or violates Basic Auth username rules.
/// Guarantees: Invalid content is rejected despite an inline fallback, without echoing the secret.
#[tokio::test]
async fn invalid_username_files_are_rejected_without_echoing_contents() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("username");
    let source = FlatFileUserPassAuth::new(
        config_from_json(serde_json::json!({
            "username": "fallback-user",
            "username_file": path,
            "password_secret": "password"
        }))
        .expect("config"),
    );
    for bytes in [
        b"".as_slice(),
        b"\r\n",
        &[0xff],
        b"PRIVATE_USER:INVALID",
        b"PRIVATE_USER\tINVALID",
    ] {
        std::fs::write(&path, bytes).expect("write invalid username");
        let error = source.fetch().await.expect_err("invalid username");
        assert!(!error.to_string().contains("PRIVATE_USER"));
        assert!(!format!("{error:?}").contains("PRIVATE_USER"));
    }
}

/// Scenario: Both credential files change between acquisitions and one read initially fails.
/// Guarantees: Both files are reread and no partially updated credential is returned.
#[tokio::test]
async fn both_files_are_reloaded_as_a_complete_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    let username = dir.path().join("username");
    let password = dir.path().join("password");
    std::fs::write(&username, "user-1").expect("username");
    std::fs::write(&password, "password-1").expect("password");
    let source = FlatFileUserPassAuth::new(
        config_from_json(serde_json::json!({
            "username_file": username,
            "password_secret_file": password
        }))
        .expect("config"),
    );
    let initial = source.fetch().await.expect("initial pair");
    assert_eq!(initial.expose_username(), "user-1");
    assert_eq!(initial.expose_password(), "password-1");
    std::fs::write(&username, "user-2").expect("rotate username");
    std::fs::remove_file(&password).expect("remove password");
    assert!(source.fetch().await.is_err());
    std::fs::write(&password, "password-2").expect("rotate password");
    let updated = source.fetch().await.expect("updated pair");
    assert_eq!(updated.expose_username(), "user-2");
    assert_eq!(updated.expose_password(), "password-2");
}

/// Scenario: Only the username is file-backed and rotates while the shared extension runs.
/// Guarantees: The production refresh policy publishes the new username after the interval without changing the password.
#[tokio::test(start_paused = true)]
async fn background_refresh_publishes_username_only_file_changes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let username = dir.path().join("username");
    std::fs::write(&username, "user-1").expect("initial username");
    let config = config_from_json(serde_json::json!({
        "username_file": username,
        "password_secret": "password",
        "password_secret_file_refresh": "10s"
    }))
    .expect("config");
    let extension = make_extension_with_config(config);
    let mut stream = extension.credential_stream();
    let (control_tx, control_rx) = tokio::sync::mpsc::channel(1);
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let control = ControlChannel::new(SharedReceiver::mpsc(control_rx), shutdown_rx);
    let effect_handler =
        otel_arrow_dfe_engine::testing::test_extension_effect_handler("test-ext".into());
    let task = tokio::spawn(Box::new(extension).start(control, effect_handler));
    let initial = stream.next().await.expect("initial credential");
    assert_eq!(initial.expose_username(), "user-1");
    std::fs::write(&username, "user-2").expect("rotate username");
    tokio::time::advance(Duration::from_secs(9)).await;
    assert!(stream.next().now_or_never().is_none());
    tokio::time::advance(Duration::from_secs(1)).await;
    let updated = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("refresh deadline")
        .expect("updated credential");
    assert_eq!(updated.expose_username(), "user-2");
    assert_eq!(updated.expose_password(), "password");
    drop(control_tx);
    let _terminal = task.await.expect("join").expect("clean shutdown");
}

fn make_extension() -> FlatFileUserPassAuthExtension {
    make_extension_with_config(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: Some("test_pass".into()),
        password_secret_file: None,
        password_secret_file_refresh: Duration::from_secs(60),
    })
}

fn make_extension_with_config(config: Config) -> FlatFileUserPassAuthExtension {
    let (tx, _rx) = watch::channel(None);
    let refresh_policy = if config.username_file.is_some() || config.password_secret_file.is_some()
    {
        BackgroundProviderRefreshPolicy::periodic(config.password_secret_file_refresh)
            .expect("valid periodic refresh policy")
    } else {
        BackgroundProviderRefreshPolicy::once()
    };
    FlatFileUserPassAuthExtension::new(
        "test-ext",
        FlatFileUserPassAuth::new(config),
        refresh_policy,
        tx,
        make_tracker(),
    )
}

fn make_tracker() -> BackgroundProviderMetricsTracker<AuthExtensionMetrics> {
    let registry = TelemetryRegistryHandle::new();
    let metrics = crate::common::background_refresh::new_test_auth_extension_metrics(
        &registry,
        FLAT_FILE_USER_PASS_AUTH_URN,
    );
    BackgroundProviderMetricsTracker::new(metrics)
}

/// Scenario: Credentials are acquired from an inline password secret.
/// Guarantees: The configured username and password are returned without expiration.
#[tokio::test]
async fn get_credential() {
    let ext = make_extension();

    let credential = ext.get_credential().await.expect("first acquisition");
    assert_eq!(credential.expose_username(), "test_user");
    assert_eq!(credential.expose_password(), "test_pass");
    assert!(credential.expires_on().is_none());
}

/// Scenario: Both inline and file password forms are configured.
/// Guarantees: The file password takes precedence over the inline password.
#[tokio::test]
async fn password_file_takes_precedence_over_inline_secret() {
    let mut named_file = NamedTempFile::new().expect("file created");
    named_file.write_all(b"file_pass").expect("content written");

    let source = FlatFileUserPassAuth::new(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: Some("inline_pass".into()),
        password_secret_file: Some(named_file.path().into()),
        password_secret_file_refresh: Duration::from_secs(300),
    });

    let credential = source.fetch().await.expect("credential acquired");
    assert_eq!(credential.expose_password(), "file_pass");
}

/// Scenario: A password file is rewritten between two credential acquisitions.
/// Guarantees: Each acquisition re-reads the file and observes the rotated password.
#[tokio::test]
async fn password_file_rotation_takes_effect() {
    let dir = tempfile::tempdir().expect("tempdir created");
    let password_path = dir.path().join("password");
    std::fs::write(&password_path, "password-1").expect("initial password written");
    let source = FlatFileUserPassAuth::new(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: None,
        password_secret_file: Some(password_path.clone()),
        password_secret_file_refresh: Duration::from_secs(300),
    });

    let first = source.fetch().await.expect("first credential acquired");
    std::fs::write(&password_path, "password-2").expect("rotated password written");
    let second = source.fetch().await.expect("second credential acquired");

    assert_eq!(first.expose_password(), "password-1");
    assert_eq!(second.expose_password(), "password-2");
}

/// Scenario: The active refresh loop reaches the scheduled refresh after a password file rotates.
/// Guarantees: The loop re-reads the file and publishes the rotated credential to subscribers.
#[tokio::test(start_paused = true)]
async fn background_refresh_publishes_rotated_password() {
    let dir = tempfile::tempdir().expect("tempdir created");
    let password_path = dir.path().join("password");
    std::fs::write(&password_path, "password-1").expect("initial password written");
    let extension = make_extension_with_config(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: None,
        password_secret_file: Some(password_path.clone()),
        password_secret_file_refresh: Duration::from_secs(300),
    });
    let mut stream = extension.credential_stream();

    let (control_tx, control_rx) = tokio::sync::mpsc::channel(1);
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let control = ControlChannel::new(SharedReceiver::mpsc(control_rx), shutdown_rx);
    let effect_handler =
        otel_arrow_dfe_engine::testing::test_extension_effect_handler("test-ext".into());
    let task = tokio::spawn(Box::new(extension).start(control, effect_handler));

    let initial = stream.next().await.expect("initial credential published");
    assert_eq!(initial.expose_password(), "password-1");

    std::fs::write(&password_path, "password-2").expect("rotated password written");
    tokio::time::advance(Duration::from_secs(299)).await;
    assert!(
        stream.next().now_or_never().is_none(),
        "the file must not be polled before the configured interval"
    );
    tokio::time::advance(Duration::from_secs(1)).await;

    let rotated = stream.next().await.expect("rotated credential published");
    assert_eq!(rotated.expose_password(), "password-2");

    drop(control_tx);
    let _terminal_state = task
        .await
        .expect("refresh task joins")
        .expect("refresh loop exits cleanly");
}

/// Scenario: A credential is acquired from a password file with periodic polling configured.
/// Guarantees: The polling interval is not represented as credential expiry.
#[tokio::test]
async fn file_credential_does_not_inherit_polling_interval_as_expiry() {
    let mut named_file = NamedTempFile::new().expect("file created");
    named_file.write_all(b"test_pass").expect("content written");
    let source = FlatFileUserPassAuth::new(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: None,
        password_secret_file: Some(named_file.path().into()),
        password_secret_file_refresh: Duration::from_secs(300),
    });

    let credential = source.fetch().await.expect("credential acquired");
    assert!(credential.expires_on().is_none());
}

/// Scenario: A password secret file contains an empty password or a control character.
/// Guarantees: Acquisition applies Basic Auth password validation to file-derived values.
#[tokio::test]
async fn get_credential_file_rejects_invalid_password_content() {
    for content in ["", "test\tpass"] {
        let mut named_file = NamedTempFile::new().expect("file created");
        named_file
            .write_all(content.as_bytes())
            .expect("content written");

        let source = FlatFileUserPassAuth::new(Config {
            username: Some("test_user".into()),
            username_file: None,
            password_secret: None,
            password_secret_file: Some(named_file.path().into()),
            password_secret_file_refresh: Duration::from_secs(10),
        });

        let err = source
            .fetch()
            .await
            .expect_err("invalid Basic Auth passwords must be rejected");
        assert!(
            err.to_string().contains("Password is invalid"),
            "unexpected error for {content:?}: {err}"
        );
    }
}

/// Scenario: An unreadable password file and a valid inline password are both configured.
/// Guarantees: Acquisition reports the file failure instead of falling back to the inline value.
#[tokio::test]
async fn password_file_failure_does_not_fallback_to_inline_secret() {
    let dir = tempfile::tempdir().expect("tempdir created");
    let missing_path = dir.path().join("missing-password");
    let source = FlatFileUserPassAuth::new(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: Some("inline_pass".into()),
        password_secret_file: Some(missing_path.clone()),
        password_secret_file_refresh: Duration::from_secs(300),
    });

    let err = source
        .fetch()
        .await
        .expect_err("an unreadable preferred file must fail acquisition");
    assert!(
        err.to_string()
            .contains(&missing_path.to_string_lossy().to_string()),
        "error must name the preferred file, got: {err}"
    );
}

/// Scenario: Credential acquisition references an unreadable password secret file.
/// Guarantees: Acquisition returns an error that names the offending path.
#[tokio::test]
async fn get_credential_file_failure() {
    let dir = tempfile::tempdir().expect("tempdir created");
    let missing_path = dir.path().join("missing-password");
    let source = FlatFileUserPassAuth::new(Config {
        username: Some("test_user".into()),
        username_file: None,
        password_secret: None,
        password_secret_file: Some(missing_path.clone()),
        password_secret_file_refresh: Duration::from_secs(300),
    });

    let err = source
        .fetch()
        .await
        .expect_err("an unreadable credential file must fail acquisition");
    assert!(
        err.to_string()
            .contains(&missing_path.to_string_lossy().to_string()),
        "error must name the offending path, got: {err}"
    );
}

/// Scenario: A credential is requested directly and then through the credential stream.
/// Guarantees: Both paths return the configured username and inline password.
#[tokio::test]
async fn credential_stream() {
    let ext = make_extension();

    let credential_first = ext.get_value().await.expect("first acquisition");
    assert_eq!(credential_first.expose_username(), "test_user");
    assert_eq!(credential_first.expose_password(), "test_pass");

    let credential_second = ext
        .credential_stream()
        .next()
        .await
        .expect("second acquisition");
    assert_eq!(credential_second.expose_username(), "test_user");
    assert_eq!(credential_second.expose_password(), "test_pass");
}

/// Scenario: A credential stream subscribes before the first credential acquisition.
/// Guarantees: A later acquisition is published to the waiting stream subscriber.
#[tokio::test]
async fn credential_stream_receives_later_acquisition() {
    let ext = make_extension();
    let mut stream = ext.credential_stream();

    let acquired = ext.get_value().await.expect("credential acquired");
    let streamed = stream.next().await.expect("credential published");

    assert_eq!(streamed.expose_username(), acquired.expose_username());
    assert_eq!(streamed.expose_password(), acquired.expose_password());
}
