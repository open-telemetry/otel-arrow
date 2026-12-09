// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Unit and integration tests for the Google Cloud (GCP) Auth extension.

use std::time::Duration;

use futures::{FutureExt, StreamExt};
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::shared::capability::auth::bearer_token_provider::BearerTokenProvider as SharedBearerTokenProvider;
use otel_arrow_dfe_engine::shared::extension::{ControlChannel, Extension as SharedExtension};
use otel_arrow_dfe_engine::shared::message::SharedReceiver;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use otel_arrow_dfe_telemetry::testing::EmptyAttributes;
use tokio::sync::watch;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::auth::Auth;
use super::config::{Config, DEFAULT_METADATA_ENDPOINT, DEFAULT_SCOPE};
use super::metrics::GcpAuthMetrics;
use super::*;
use crate::common::background_refresh::{
    BackgroundFetchOutcome, BackgroundProviderMetricsTracker, BackgroundProviderSource,
};

fn config_from_json(value: serde_json::Value) -> Result<Config, ConfigError> {
    parse_config(&value)
}

/// Re-runs the named test in a child process with `GCE_METADATA_HOST` removed
/// when that variable is inherited, because `google-cloud-auth` gives
/// `GCE_METADATA_HOST` precedence over an explicit `mds::Builder` endpoint.
async fn reexec_without_gce_metadata_host(test_name: &str) -> bool {
    if std::env::var_os("GCE_METADATA_HOST").is_none() {
        return false;
    }
    let output = tokio::process::Command::new(std::env::current_exe().expect("test binary path"))
        .args(["--exact", test_name, "--nocapture"])
        .env_remove("GCE_METADATA_HOST")
        .output()
        .await
        .expect("run isolated gcp_auth test child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated test {test_name} failed:\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    true
}

/// Compares a bearer token against an expected fixture without echoing the
/// actual token value in panic output.
fn assert_token_eq(actual: &otel_arrow_dfe_engine::capability::auth::BearerToken, expected: &str) {
    assert!(
        actual.expose_token() == expected,
        "acquired token did not match expected fixture (actual token redacted)"
    );
}

fn make_tracker() -> BackgroundProviderMetricsTracker<GcpAuthMetrics> {
    let registry = TelemetryRegistryHandle::new();
    let metric_set = registry.register_metric_set::<GcpAuthMetrics>(EmptyAttributes());
    BackgroundProviderMetricsTracker::new(metric_set)
}

fn make_extension(endpoint: &str) -> GcpAuthExtension {
    let cfg = config_from_json(serde_json::json!({
        "endpoint": endpoint,
    }))
    .expect("valid config");
    let auth = Auth::new(&cfg).expect("auth builds");
    let (tx, _rx) = watch::channel(None);
    GcpAuthExtension::new(
        "test-gcp-auth",
        auth,
        BackgroundProviderRefreshPolicy::periodic(TOKEN_CACHE_POLL_INTERVAL)
            .expect("valid refresh_policy"),
        tx,
        make_tracker(),
    )
}

async fn start_metadata_server(
    expected_scopes: Option<&str>,
    access_token: &str,
    expires_in: u64,
) -> MockServer {
    let server = MockServer::start().await;
    let mut mock = Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .and(header("Metadata-Flavor", "Google"));
    if let Some(scopes) = expected_scopes {
        mock = mock.and(query_param("scopes", scopes));
    }
    mock.respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": expires_in,
    })))
    .mount(&server)
    .await;
    server
}

/// Scenario: An empty JSON object or `null` configuration is deserialized.
/// Guarantees: Documented defaults (`cloud-platform` scope, `30s` startup timeout, and `None`
/// endpoint override) are applied.
#[test]
fn config_defaults_apply_on_empty_or_null_config() {
    for val in [serde_json::json!({}), serde_json::Value::Null] {
        let cfg = config_from_json(val).expect("empty/null config is valid");
        assert!(cfg.endpoint.is_none());
        assert_eq!(cfg.scopes, vec![DEFAULT_SCOPE.to_string()]);
        assert_eq!(cfg.timeout, Duration::from_secs(10));
        assert_eq!(cfg.startup_timeout, Duration::from_secs(30));
        assert_eq!(cfg.normalized_endpoint().unwrap(), None);
    }
}

/// Scenario: `Config::normalized_endpoint` is evaluated with valid URLs containing trailing slashes.
/// Guarantees: Trailing slashes are stripped without stripping the `http://` or `https://` scheme
/// prefix.
#[test]
fn normalized_endpoint_strips_trailing_slashes_and_preserves_scheme() {
    let cfg = config_from_json(serde_json::json!({
        "endpoint": "https://metadata.example.internal:8080///",
    }))
    .expect("valid config");
    assert_eq!(
        cfg.normalized_endpoint().unwrap().as_deref(),
        Some("https://metadata.example.internal:8080")
    );
    let upper_cfg = config_from_json(serde_json::json!({
        "endpoint": "HTTP://metadata.example.internal:8080//",
    }))
    .expect("valid uppercase scheme config");
    assert_eq!(
        upper_cfg.normalized_endpoint().unwrap().as_deref(),
        Some("HTTP://metadata.example.internal:8080")
    );
}

/// Scenario: Unknown configuration fields are supplied in the JSON config.
/// Guarantees: `#[serde(deny_unknown_fields)]` rejects the configuration at parse time.
#[test]
fn config_rejects_unknown_fields() {
    let err = config_from_json(serde_json::json!({
        "unknown_field": "nope",
    }))
    .expect_err("unknown fields must be rejected");
    assert!(err.to_string().contains("unknown_field"));
}

/// Scenario: Invalid `endpoint`, `scopes`, and `startup_timeout` values are validated via
/// `validate_config`.
/// Guarantees: Each invalid field fails fast with a descriptive `ConfigError::InvalidUserConfig`
/// message.
#[test]
fn config_validation_rejects_invalid_values() {
    let cases = [
        (serde_json::json!({ "endpoint": "   " }), "`endpoint`"),
        (
            serde_json::json!({ "endpoint": "metadata.google.internal" }),
            "must start with `http://` or `https://`",
        ),
        (
            serde_json::json!({ "endpoint": "http://" }),
            "non-empty host",
        ),
        (
            serde_json::json!({ "endpoint": "https://" }),
            "non-empty host",
        ),
        (
            serde_json::json!({ "endpoint": "http:///" }),
            "non-empty host",
        ),
        (
            serde_json::json!({ "endpoint": "http://:8080" }),
            "non-empty host",
        ),
        (
            serde_json::json!({ "endpoint": "http://[::1" }),
            "invalid `endpoint` URL",
        ),
        (
            serde_json::json!({ "endpoint": "http://user:pass@127.0.0.1:8080" }),
            "must not include userinfo credentials",
        ),
        (
            serde_json::json!({ "endpoint": "http://127.0.0.1:8080?foo=bar" }),
            "must not include query parameters or a URL fragment",
        ),
        (
            serde_json::json!({ "endpoint": "http://127.0.0.1:8080#frag" }),
            "must not include query parameters or a URL fragment",
        ),
        (serde_json::json!({ "scopes": ["  "] }), "`scopes`"),
        (serde_json::json!({ "timeout": "0s" }), "`timeout`"),
        (
            serde_json::json!({ "startup_timeout": "0s" }),
            "`startup_timeout`",
        ),
    ];

    for (raw, expected_substr) in cases {
        let err = validate_config(&raw)
            .expect_err(&format!("expected {raw} to fail"))
            .to_string();
        assert!(
            err.contains(expected_substr),
            "expected error for {raw} to mention {expected_substr}, got: {err}"
        );
    }
}

/// Scenario: A token is requested from a mock GCE metadata server using default configuration.
/// Guarantees: The request carries `Metadata-Flavor: Google` and the default `cloud-platform`
/// scope, and the acquired token is exposed both via `get_token()` and `token_stream()`.
#[tokio::test]
async fn acquires_token_with_metadata_flavor_header_and_default_scope() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::acquires_token_with_metadata_flavor_header_and_default_scope",
    )
    .await
    {
        return;
    }
    let server = start_metadata_server(Some(DEFAULT_SCOPE), "gcp-test-token", 3599).await;
    let ext = make_extension(&server.uri());

    let token = ext.get_token().await.expect("token acquisition succeeds");
    assert_token_eq(&token, "gcp-test-token");

    let mut stream = ext.token_stream();
    let streamed = tokio::time::timeout(Duration::from_secs(1), stream.next())
        .await
        .expect("token stream yields immediately")
        .expect("stream is open");
    assert_token_eq(&streamed, "gcp-test-token");
}

/// Scenario: `endpoint` is omitted (`None`) so Application Default Credentials (ADC) discovery runs
/// against `GOOGLE_APPLICATION_CREDENTIALS` in isolated child processes for both a valid
/// `authorized_user` file and a missing file path, and is compared against an explicit `endpoint`
/// override.
/// Guarantees: `Auth` exchanges the ADC refresh token with the configured scopes and caches the
/// resulting token without mutating the parent process environment, surfaces a `BuildCredentials`
/// error when `GOOGLE_APPLICATION_CREDENTIALS` points to a missing file, and bypasses ADC file
/// discovery when `endpoint` is explicitly set.
#[tokio::test]
async fn adc_credentials_acquire_and_cache_token_when_endpoint_is_omitted() {
    const CHILD_MODE_ENV: &str = "OTEL_ARROW_TEST_GCP_ADC_CHILD";

    match std::env::var(CHILD_MODE_ENV).ok().as_deref() {
        Some("valid") => {
            let cfg = config_from_json(serde_json::json!({})).expect("default ADC config");
            assert!(cfg.endpoint.is_none());
            let auth = Auth::new(&cfg).expect("ADC auth builds");

            let outcome_1 = auth
                .fetch_outcome()
                .await
                .expect("ADC token acquisition succeeds");
            assert!(matches!(outcome_1, BackgroundFetchOutcome::Updated(_)));
            assert_eq!(
                outcome_1.into_value().expose_token(),
                "adc-authorized-user-token"
            );

            let outcome_2 = auth
                .fetch_outcome()
                .await
                .expect("cached ADC fetch_outcome succeeds");
            assert!(matches!(outcome_2, BackgroundFetchOutcome::Unchanged(_)));
            assert_eq!(
                outcome_2.into_value().expose_token(),
                "adc-authorized-user-token"
            );
            return;
        }
        Some("missing") => {
            let adc_cfg = config_from_json(serde_json::json!({})).expect("default ADC config");
            let adc_auth = Auth::new(&adc_cfg).expect("Auth::new defers ADC loading");
            let err = adc_auth
                .fetch()
                .await
                .expect_err("missing GOOGLE_APPLICATION_CREDENTIALS file must fail");
            assert!(
                err.to_string().contains("GOOGLE_APPLICATION_CREDENTIALS"),
                "expected error mentioning GOOGLE_APPLICATION_CREDENTIALS, got: {err}"
            );

            let mds_server =
                start_metadata_server(Some(DEFAULT_SCOPE), "mds-override-token", 3600).await;
            let mds_cfg = config_from_json(serde_json::json!({
                "endpoint": mds_server.uri(),
            }))
            .expect("explicit endpoint config");
            let mds_auth = Auth::new(&mds_cfg).expect("explicit endpoint auth builds");
            let mds_token = mds_auth
                .fetch()
                .await
                .expect("explicit endpoint bypasses GOOGLE_APPLICATION_CREDENTIALS");
            assert_eq!(mds_token.expose_token(), "mds-override-token");
            return;
        }
        Some(other) => panic!("unexpected {CHILD_MODE_ENV} value: {other}"),
        None => {}
    }

    let oauth_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .and(header("content-type", "application/json"))
        .and(body_json(serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": "adc-test-client-id",
            "client_secret": "adc-test-client-secret",
            "refresh_token": "adc-test-refresh-token",
            "scope": DEFAULT_SCOPE,
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "adc-authorized-user-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .mount(&oauth_server)
        .await;

    let adc_file = tempfile::NamedTempFile::new().expect("temp ADC file created");
    std::fs::write(
        adc_file.path(),
        serde_json::json!({
            "type": "authorized_user",
            "client_id": "adc-test-client-id",
            "client_secret": "adc-test-client-secret",
            "refresh_token": "adc-test-refresh-token",
            "token_uri": format!("{}/token", oauth_server.uri()),
        })
        .to_string(),
    )
    .expect("ADC JSON written");

    let run_child = |mode: &str, creds_path: &std::path::Path| {
        let mut command =
            tokio::process::Command::new(std::env::current_exe().expect("test binary path"));
        let _ = command
            .args([
                "--exact",
                "gcp_auth::tests::adc_credentials_acquire_and_cache_token_when_endpoint_is_omitted",
                "--nocapture",
            ])
            .env(CHILD_MODE_ENV, mode)
            .env("GOOGLE_APPLICATION_CREDENTIALS", creds_path)
            .env_remove("GCE_METADATA_HOST")
            .env_remove("GOOGLE_CLOUD_QUOTA_PROJECT");
        command
    };

    let valid_output = run_child("valid", adc_file.path())
        .output()
        .await
        .expect("run valid ADC child test");
    assert!(
        valid_output.status.success(),
        "valid ADC child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&valid_output.stdout),
        String::from_utf8_lossy(&valid_output.stderr),
    );
    let requests = oauth_server
        .received_requests()
        .await
        .expect("requests recorded");
    assert_eq!(
        requests.len(),
        1,
        "cached ADC credentials must not re-fetch on NotModified"
    );

    let missing_path = adc_file.path().with_file_name("nonexistent-adc-creds.json");
    let missing_output = run_child("missing", &missing_path)
        .output()
        .await
        .expect("run missing ADC child test");
    assert!(
        missing_output.status.success(),
        "missing ADC child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&missing_output.stdout),
        String::from_utf8_lossy(&missing_output.stderr),
    );
}

/// Scenario: Repeated `get_token()` and `fetch_outcome()` calls are made while the cached token is
/// valid.
/// Guarantees: `get_token()` Across cloned extension handles hits the shared watch cache, and
/// `Auth::fetch_outcome()` returns `BackgroundFetchOutcome::Unchanged` on subsequent calls without
/// hitting the metadata server again.
#[tokio::test]
async fn get_token_and_fetch_outcome_reuse_cached_token_without_refetching() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::get_token_and_fetch_outcome_reuse_cached_token_without_refetching",
    )
    .await
    {
        return;
    }
    let server = start_metadata_server(Some(DEFAULT_SCOPE), "gcp-cached-token", 3599).await;
    let consumer_a = make_extension(&server.uri());
    let consumer_b = consumer_a.clone();

    let first = consumer_a.get_token().await.expect("first acquisition");
    assert_token_eq(&first, "gcp-cached-token");

    let second = consumer_b.get_token().await.expect("cached acquisition");
    assert_token_eq(&second, "gcp-cached-token");

    let requests = server.received_requests().await.expect("requests recorded");
    assert_eq!(
        requests.len(),
        1,
        "clones must share one cache and not re-fetch on the fast path"
    );

    let cfg = config_from_json(serde_json::json!({ "endpoint": server.uri() })).expect("valid");
    let auth = Auth::new(&cfg).expect("auth builds");
    let outcome_1 = auth.fetch_outcome().await.expect("first fetch_outcome");
    assert!(matches!(outcome_1, BackgroundFetchOutcome::Updated(_)));
    let outcome_2 = auth.fetch_outcome().await.expect("second fetch_outcome");
    assert!(matches!(outcome_2, BackgroundFetchOutcome::Unchanged(_)));
    assert_token_eq(&outcome_2.into_value(), "gcp-cached-token");
}

/// Scenario: The active extension runs its periodic poll loop across an unchanged tick and a
/// token rotation tick.
/// Guarantees: `NotModified` ticks do not emit duplicate tokens on `token_stream()`, and once
/// `google-cloud-auth` rotates the token ahead of expiry, the rotated token is published to
/// subscribers.
#[tokio::test]
async fn background_poll_loop_publishes_rotated_token_without_duplicate_emissions() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::background_poll_loop_publishes_rotated_token_without_duplicate_emissions",
    )
    .await
    {
        return;
    }
    #[derive(Debug, PartialEq, Eq)]
    enum PollOutcome {
        Updated,
        Unchanged,
        Err,
    }

    struct ObservingAuth {
        inner: Auth,
        polled: tokio::sync::mpsc::UnboundedSender<PollOutcome>,
    }

    #[async_trait::async_trait]
    impl BackgroundProviderSource<otel_arrow_dfe_engine::capability::auth::BearerToken>
        for ObservingAuth
    {
        type Error = error::Error;

        fn expires_on(
            value: &otel_arrow_dfe_engine::capability::auth::BearerToken,
        ) -> Option<std::time::Instant> {
            Auth::expires_on(value)
        }

        async fn fetch(
            &self,
        ) -> Result<otel_arrow_dfe_engine::capability::auth::BearerToken, Self::Error> {
            self.fetch_outcome()
                .await
                .map(BackgroundFetchOutcome::into_value)
        }

        async fn fetch_outcome(
            &self,
        ) -> Result<
            BackgroundFetchOutcome<otel_arrow_dfe_engine::capability::auth::BearerToken>,
            Self::Error,
        > {
            let result = self.inner.fetch_outcome().await;
            let signal = match &result {
                Ok(BackgroundFetchOutcome::Updated(_)) => PollOutcome::Updated,
                Ok(BackgroundFetchOutcome::Unchanged(_)) => PollOutcome::Unchanged,
                Err(_) => PollOutcome::Err,
            };
            let _ = self.polled.send(signal);
            result
        }

        fn clear_cache_on_error(&self) -> bool {
            self.inner.clear_cache_on_error()
        }

        fn log_refresh_failure(&self, error: &Self::Error) {
            self.inner.log_refresh_failure(error);
        }

        async fn shutdown_in_flight(&self) {
            self.inner.shutdown_in_flight().await;
        }
    }

    async fn sync_and_collect_metrics(
        ctrl_tx: &tokio::sync::mpsc::Sender<otel_arrow_dfe_engine::control::ExtensionControlMsg>,
    ) -> Option<otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot> {
        let (report_rx, metrics_reporter) =
            otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(4);
        ctrl_tx
            .send(
                otel_arrow_dfe_engine::control::ExtensionControlMsg::CollectTelemetry {
                    metrics_reporter,
                },
            )
            .await
            .expect("send CollectTelemetry");
        report_rx.recv_async().await.ok()
    }

    let server = MockServer::start().await;
    // First token expires in 300s (so google-cloud-auth refreshes at 300s - 240s = 60s).
    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .and(header("Metadata-Flavor", "Google"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "gcp-token-v1",
            "token_type": "Bearer",
            "expires_in": 300,
        })))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .and(header("Metadata-Flavor", "Google"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "gcp-token-v2",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .mount(&server)
        .await;

    let cfg = config_from_json(serde_json::json!({
        "endpoint": server.uri(),
    }))
    .expect("valid config");
    let (polled_tx, mut polled_rx) = tokio::sync::mpsc::unbounded_channel();
    let (tx, _rx) = watch::channel(None);
    let ext = TokenProviderExtension::new(
        "test-gcp-auth",
        ObservingAuth {
            // Share the test runtime so `tokio::time::pause()` advances
            // `google-cloud-auth`'s internal `TokenCache` timer deterministically.
            inner: Auth::new_on_current_runtime(&cfg).expect("auth builds"),
            polled: polled_tx,
        },
        BackgroundProviderRefreshPolicy::periodic(TOKEN_CACHE_POLL_INTERVAL)
            .expect("valid refresh_policy"),
        tx,
        make_tracker(),
    );
    let mut stream = ext.token_stream();

    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(1);
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let ctrl = ControlChannel::new(SharedReceiver::mpsc(ctrl_rx), shutdown_rx);
    let (effects, probe) =
        otel_arrow_dfe_engine::testing::test_extension_effect_handler_with_readiness(
            "test-gcp-auth".into(),
            Duration::from_secs(30),
        );
    let task = tokio::spawn(Box::new(ext.clone()).start(ctrl, effects));

    probe.wait_ready().await.expect("initial token ready");
    assert_eq!(polled_rx.recv().await, Some(PollOutcome::Updated));
    let initial = stream.next().await.expect("initial token emitted");
    assert_token_eq(&initial, "gcp-token-v1");
    // Barrier: proves the initial refresh finished and armed the 15s poll timer before pausing.
    let initial_snapshot = sync_and_collect_metrics(&ctrl_tx)
        .await
        .expect("initial publish records metrics");
    assert_eq!(initial_snapshot.get_metrics()[2].to_u64_lossy(), 1);

    // Pause time after the initial real loopback HTTP exchange completes so the
    // in-memory NotModified poll ticks auto-advance deterministically.
    tokio::time::pause();
    // Ticks at 15s, 30s, and 45s: google-cloud-auth has not rotated yet (rotates at 60s), so each
    // poll completes as Unchanged with no duplicate emission or metric delta.
    for _ in 0..3 {
        assert_eq!(polled_rx.recv().await, Some(PollOutcome::Unchanged));
        assert!(
            sync_and_collect_metrics(&ctrl_tx).await.is_none(),
            "Unchanged poll must not record a publish metric delta"
        );
        assert!(stream.next().now_or_never().is_none());
    }

    // Advance past the initial token's 300s expiry so google-cloud-auth's background refresh
    // wakes up and TokenCache awaits the refreshed token before returning, then resume
    // wall-clock time so the loopback HTTP response completes and publishes gcp-token-v2.
    tokio::time::advance(Duration::from_secs(260)).await;
    tokio::time::resume();
    let rotated = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("rotated token published after google-cloud-auth refresh")
        .expect("stream is open");
    assert_token_eq(&rotated, "gcp-token-v2");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), polled_rx.recv())
            .await
            .expect("poll completion recorded"),
        Some(PollOutcome::Updated)
    );

    drop(ctrl_tx);
    let _ = task.await.expect("join").expect("clean shutdown");
}

/// Scenario: `get_token()` is called twice against a metadata server that returns HTTP 500.
/// Guarantees: The error maps to a `CapabilityError` for `bearer_token_provider` with this
/// extension's name, and the negative cache throttles the immediate retry so the server is hit
/// only once.
#[tokio::test]
async fn get_token_error_maps_to_capability_error_and_throttles_retries() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::get_token_error_maps_to_capability_error_and_throttles_retries",
    )
    .await
    {
        return;
    }
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let ext = make_extension(&server.uri());

    let err = ext.get_token().await.expect_err("first attempt fails");
    assert_eq!(err.capability, "bearer_token_provider");
    assert_eq!(err.extension, "test-gcp-auth");

    let _ = ext
        .get_token()
        .await
        .expect_err("second attempt is throttled by the negative cache");

    let requests = server.received_requests().await.expect("requests recorded");
    assert_eq!(
        requests.len(),
        1,
        "recent failure must throttle the next slow-path fetch"
    );
}

/// Scenario: Multiple OAuth 2.0 scopes are configured in one case, and an empty `scopes: []` list
/// is configured in another.
/// Guarantees: Multiple scopes are passed comma-joined in the `scopes` query parameter, and an
/// empty `scopes` list omits the `scopes` query parameter entirely.
#[tokio::test]
async fn multiple_scopes_and_empty_scopes_are_handled_correctly() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::multiple_scopes_and_empty_scopes_are_handled_correctly",
    )
    .await
    {
        return;
    }
    let multi_server = start_metadata_server(
        Some("https://www.googleapis.com/auth/monitoring.write,https://www.googleapis.com/auth/logging.write"),
        "gcp-multi-scope-token",
        1800,
    )
    .await;

    let multi_cfg = config_from_json(serde_json::json!({
        "endpoint": format!("{}///", multi_server.uri()),
        "scopes": [
            "  https://www.googleapis.com/auth/monitoring.write  ",
            "https://www.googleapis.com/auth/logging.write",
        ],
    }))
    .expect("valid config");
    let multi_auth = Auth::new(&multi_cfg).expect("auth builds");
    let token = multi_auth.fetch().await.expect("acquisition succeeds");
    assert_token_eq(&token, "gcp-multi-scope-token");

    let empty_server = start_metadata_server(None, "gcp-no-scope-token", 1800).await;
    let empty_cfg = config_from_json(serde_json::json!({
        "endpoint": empty_server.uri(),
        "scopes": [],
    }))
    .expect("valid config");
    let empty_auth = Auth::new(&empty_cfg).expect("auth builds");
    let empty_token = empty_auth.fetch().await.expect("acquisition succeeds");
    assert_token_eq(&empty_token, "gcp-no-scope-token");

    let requests = empty_server
        .received_requests()
        .await
        .expect("requests recorded");
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].url.query().is_none(),
        "empty scopes must not append a query string, got {:?}",
        requests[0].url.query()
    );
}

/// Scenario: The metadata server returns HTTP 403, malformed JSON, a non-Bearer `token_type`, an
/// empty or whitespace-laden `access_token`, and a non-ASCII `access_token`, and then recovers on
/// a subsequent call.
/// Guarantees: `Auth::fetch` rejects each invalid response with `Error::TokenAcquisition`, resets
/// its cached credentials on error, and succeeds once the metadata server returns a valid token.
#[tokio::test]
async fn invalid_token_responses_and_http_errors_are_rejected_and_recover() {
    if reexec_without_gce_metadata_host(
        "gcp_auth::tests::invalid_token_responses_and_http_errors_are_rejected_and_recover",
    )
    .await
    {
        return;
    }
    let recovery_server = MockServer::start().await;
    let token_path = "/computeMetadata/v1/instance/service-accounts/default/token";
    Mock::given(method("GET"))
        .and(path(token_path))
        .respond_with(ResponseTemplate::new(403).set_body_string("permission denied"))
        .up_to_n_times(1)
        .mount(&recovery_server)
        .await;
    Mock::given(method("GET"))
        .and(path(token_path))
        .respond_with(ResponseTemplate::new(200).set_body_string("{not-json"))
        .up_to_n_times(1)
        .mount(&recovery_server)
        .await;
    for bad_body in [
        serde_json::json!({
            "access_token": "gcp-mac-token",
            "token_type": "mac",
            "expires_in": 3600,
        }),
        serde_json::json!({
            "access_token": "   ",
            "token_type": "Bearer",
            "expires_in": 3600,
        }),
        serde_json::json!({
            "access_token": "tok with space",
            "token_type": "Bearer",
            "expires_in": 3600,
        }),
        serde_json::json!({
            "access_token": "tok-\u{00e9}",
            "token_type": "Bearer",
            "expires_in": 3600,
        }),
    ] {
        Mock::given(method("GET"))
            .and(path(token_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(bad_body))
            .up_to_n_times(1)
            .mount(&recovery_server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path(token_path))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "recovered-token",
            "token_type": "Bearer",
            "expires_in": 3600,
        })))
        .mount(&recovery_server)
        .await;

    let cfg = config_from_json(serde_json::json!({
        "endpoint": recovery_server.uri(),
    }))
    .expect("valid");
    let auth = Auth::new(&cfg).expect("auth builds");
    let err_403 = auth.fetch().await.expect_err("HTTP 403 must fail");
    auth.log_refresh_failure(&err_403);
    let err_403_text = err_403.to_string();
    assert!(
        err_403_text.contains("permanent; details redacted")
            && !err_403_text.contains("permission denied"),
        "expected redacted permanent error for 403, got: {err_403_text}"
    );

    let json_err = auth.fetch().await.expect_err("malformed JSON must fail");
    assert!(
        json_err.to_string().contains("permanent; details redacted"),
        "expected redacted permanent acquisition error for malformed JSON, got: {json_err}"
    );
    for _ in 0..4 {
        let bad_err = auth
            .fetch()
            .await
            .expect_err("invalid token_type or access_token must fail and reset TokenCache");
        assert!(
            bad_err
                .to_string()
                .contains("invalid Bearer Authorization header from google-cloud-auth"),
            "expected invalid Bearer error, got: {bad_err}"
        );
    }

    let recovered = auth
        .fetch()
        .await
        .expect("Auth resets dead TokenCache after error and recovers");
    assert_token_eq(&recovered, "recovered-token");
    auth.shutdown_in_flight().await;
    let shutdown_err = auth
        .fetch()
        .await
        .expect_err("fetch after shutdown_in_flight must fail");
    assert!(
        shutdown_err.to_string().contains("shut down"),
        "expected shut down error, got: {shutdown_err}"
    );

    let timeout_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/computeMetadata/v1/instance/service-accounts/default/token",
        ))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(serde_json::json!({
                    "access_token": "slow-token",
                    "token_type": "Bearer",
                    "expires_in": 3600,
                })),
        )
        .mount(&timeout_server)
        .await;
    let timeout_cfg = config_from_json(serde_json::json!({
        "endpoint": timeout_server.uri(),
        "timeout": "50ms",
    }))
    .expect("valid");
    let timeout_auth = Auth::new(&timeout_cfg).expect("auth builds");
    let timeout_err = timeout_auth
        .fetch()
        .await
        .expect_err("slow response must time out");
    assert!(
        timeout_err.to_string().contains("timed out"),
        "expected timeout error, got {timeout_err}"
    );
}

/// Scenario: Acquisition successes, failures, and token publishes are recorded on `GcpAuthMetrics`.
/// Guarantees: Every metric counter and latency instrument updates and flushes through
/// `MetricsReporter`.
#[test]
fn metrics_tracker_records_snapshots_and_reports() {
    let mut tracker = make_tracker();

    let before = tracker.snapshot();
    assert!(
        before.get_metrics().iter().all(|m| m.is_zero()),
        "a new tracker starts at zero"
    );

    tracker.record_success(8.5);
    tracker.record_failure();
    tracker.record_publish();

    let after = tracker.snapshot();
    assert!(
        after.get_metrics().iter().all(|m| !m.is_zero()),
        "every metric is non-zero after recording"
    );

    let (rx, mut reporter) =
        otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(4);
    tracker.report(&mut reporter).expect("report succeeds");
    assert!(
        rx.try_recv().is_ok(),
        "reporter received the metric snapshot"
    );
}

/// Scenario: The static extension factory registration is inspected.
/// Guarantees: `GCP_AUTH_EXTENSION` is registered under `urn:otel:extension:gcp_auth` and
/// advertises `bearer_token_provider` as a shared capability.
#[test]
fn factory_is_registered_with_bearer_token_provider_capability() {
    assert_eq!(GCP_AUTH_EXTENSION.name, GCP_AUTH_URN);
    let caps = GCP_AUTH_EXTENSION
        .capabilities
        .as_ref()
        .expect("capabilities registered");
    assert!(
        caps.shared.contains(&"bearer_token_provider"),
        "BearerTokenProvider must be advertised as a shared capability"
    );
}

/// Scenario: The factory `create` hook and `Auth::new` are invoked with valid and invalid
/// configurations outside an async runtime.
/// Guarantees: Wiring with a valid configuration produces an active shared extension bundle with
/// no local variant without panicking outside a Tokio runtime, and invalid configurations fail fast
/// with `ConfigError::InvalidUserConfig` or `Error::BuildCredentials`.
#[test]
fn create_builds_a_shared_active_bundle() {
    let invalid_auth_cfg = Config {
        endpoint: Some("not-a-url".to_string()),
        ..Config::default()
    };
    let build_err = Auth::new(&invalid_auth_cfg)
        .err()
        .expect("invalid endpoint must fail Auth::new");
    assert!(
        build_err
            .to_string()
            .contains("failed to build the GCP metadata credential"),
        "expected BuildCredentials error, got {build_err}"
    );

    let empty_scope_cfg = Config {
        scopes: vec!["   ".to_string()],
        ..Config::default()
    };
    let scope_err = Auth::new(&empty_scope_cfg)
        .err()
        .expect("empty scope must fail Auth::new");
    assert!(scope_err.to_string().contains("`scopes`"));

    let zero_timeout_cfg = Config {
        timeout: Duration::ZERO,
        ..Config::default()
    };
    let timeout_err = Auth::new(&zero_timeout_cfg)
        .err()
        .expect("zero timeout must fail Auth::new");
    assert!(timeout_err.to_string().contains("`timeout`"));

    let (ext_ctx, _registry) = otel_arrow_dfe_engine::testing::test_extension_ctx();
    let name: otel_arrow_dfe_config::ExtensionId = "gcp-auth".into();
    let extension_config = ExtensionConfig::new(name.clone());

    let bad_user_config = Arc::new(ExtensionUserConfig::new(
        GCP_AUTH_URN.into(),
        serde_json::json!({ "startup_timeout": "0s" }),
    ));
    let create_err = create(&ext_ctx, name.clone(), bad_user_config, &extension_config)
        .err()
        .expect("invalid config must fail create()");
    assert!(matches!(create_err, ConfigError::InvalidUserConfig { .. }));

    let user_config = Arc::new(ExtensionUserConfig::new(
        GCP_AUTH_URN.into(),
        serde_json::json!({ "endpoint": DEFAULT_METADATA_ENDPOINT }),
    ));
    let bundle = create(&ext_ctx, name, user_config, &extension_config)
        .expect("a valid config wires successfully");
    assert!(bundle.local().is_none());
    let shared = bundle.shared().expect("a shared variant is produced");
    assert_eq!(shared.variant(), ExtensionVariant::Shared);
    assert!(!shared.is_passive());
}

/// Scenario: Synchronous ADC discovery / credential construction blocks on a stalled I/O read on
/// a single-threaded runtime while another task runs and the acquisition timeout elapses before
/// shutdown begins.
/// Guarantees: Blocking construction does not stall the pipeline runtime thread, is bounded by
/// `timeout`, retains single-slot admission until the blocking worker exits, drops late-built
/// credentials on cancellation without caching them, and blocks `shutdown_in_flight` until the
/// worker releases admission.
#[tokio::test(flavor = "current_thread")]
async fn blocking_credential_construction_does_not_block_runtime_and_bounds_admission() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use google_cloud_auth::credentials::{CacheableResource, Credentials, CredentialsProvider};

    #[derive(Debug)]
    struct DropTrackingCredentials {
        dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    impl Drop for DropTrackingCredentials {
        fn drop(&mut self) {
            if let Ok(mut tx) = self.dropped.lock()
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(());
            }
        }
    }

    impl CredentialsProvider for DropTrackingCredentials {
        async fn headers(
            &self,
            _extensions: http::Extensions,
        ) -> Result<CacheableResource<http::HeaderMap>, google_cloud_auth::errors::CredentialsError>
        {
            unreachable!("cancelled credential must never be called")
        }

        async fn universe_domain(&self) -> Option<String> {
            None
        }
    }

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Mutex::new(Some(entered_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let (dropped_tx, mut dropped_rx) = tokio::sync::oneshot::channel();
    let dropped_tx = Mutex::new(Some(dropped_tx));
    let constructions = Arc::new(AtomicUsize::new(0));
    let factory_constructions = Arc::clone(&constructions);

    let auth = Auth::from_credentials_factory(
        move || {
            let _ = factory_constructions.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv();
            let dropped = dropped_tx.lock().unwrap().take();
            Ok(Credentials::from(DropTrackingCredentials {
                dropped: Mutex::new(dropped),
            }))
        },
        Duration::from_millis(50),
    );
    let wait = Duration::from_secs(5);

    let fetch_auth = auth.clone();
    let fetch_task = tokio::spawn(async move { fetch_auth.fetch().await });

    // Confirm the blocking factory is executing off the current-thread runtime.
    tokio::time::timeout(wait, entered_rx)
        .await
        .expect("blocking factory must start")
        .expect("entered channel open");
    assert!(
        !auth.admission_available(),
        "blocking credential construction must hold admission"
    );

    // A concurrent task on the same current_thread runtime must still progress
    // while credential construction is blocked.
    let probe = tokio::spawn(async { 42usize });
    assert_eq!(
        tokio::time::timeout(wait, probe)
            .await
            .expect("runtime must remain responsive while factory blocks")
            .expect("join probe"),
        42
    );

    // Timeout must fire promptly even while the blocking factory is still stuck.
    let err = tokio::time::timeout(wait, fetch_task)
        .await
        .expect("fetch must time out instead of hanging")
        .expect("join fetch")
        .expect_err("stalled credential construction must time out");
    assert!(
        err.to_string().contains("timed out"),
        "expected timeout error, got: {err}"
    );
    assert!(
        !auth.admission_available(),
        "timeout must not release admission while the blocking worker is still running"
    );

    // Shutdown must wait for the in-flight blocking worker to release admission.
    let mut shutdown_fut = std::pin::pin!(auth.shutdown_in_flight());
    assert!(
        shutdown_fut.as_mut().now_or_never().is_none(),
        "shutdown must wait for the blocking worker to exit"
    );

    // Unblock the worker: the late-built Credentials must be dropped immediately
    // without being cached, releasing admission so shutdown completes.
    release_tx.send(()).expect("release blocking factory");
    tokio::time::timeout(wait, shutdown_fut)
        .await
        .expect("shutdown must finish after worker exits");
    assert!(
        dropped_rx.try_recv().is_ok(),
        "cancelled credential construction must drop late-built Credentials"
    );
    assert!(auth.admission_available());

    let post_shutdown_err = auth
        .fetch()
        .await
        .expect_err("fetch after shutdown must fail");
    assert!(post_shutdown_err.to_string().contains("shut down"));
    assert_eq!(constructions.load(Ordering::SeqCst), 1);
}

/// Scenario: Extension shutdown begins while a live consumer is still awaiting `get_token()` whose
/// underlying `google-cloud-auth` `headers()` call is parked, then the consumer requests another
/// token afterward.
/// Guarantees: `shutdown_in_flight` cancels and drops the active `headers()` future, releases the
/// `Credentials` handle and admission before returning, causes the live caller to fail without
/// publishing a token, and rejects subsequent fetches without invoking the factory or `headers()`.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_active_token_fetch_with_live_caller() {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use google_cloud_auth::credentials::{CacheableResource, Credentials, CredentialsProvider};

    struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }

    #[derive(Debug)]
    struct ParkedCredentials {
        started: tokio::sync::mpsc::UnboundedSender<()>,
        future_dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        cred_dropped: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        header_calls: Arc<AtomicUsize>,
    }

    impl Drop for ParkedCredentials {
        fn drop(&mut self) {
            if let Ok(mut tx) = self.cred_dropped.lock()
                && let Some(tx) = tx.take()
            {
                let _ = tx.send(());
            }
        }
    }

    impl CredentialsProvider for ParkedCredentials {
        async fn headers(
            &self,
            _extensions: http::Extensions,
        ) -> Result<CacheableResource<http::HeaderMap>, google_cloud_auth::errors::CredentialsError>
        {
            let _ = self.header_calls.fetch_add(1, Ordering::SeqCst);
            let drop_tx = self.future_dropped.lock().unwrap().take();
            let _guard = DropSignal(drop_tx);
            let _ = self.started.send(());
            tokio::time::sleep(Duration::from_secs(60)).await;
            unreachable!("parked headers future must be cancelled by shutdown")
        }

        async fn universe_domain(&self) -> Option<String> {
            None
        }
    }

    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let (future_dropped_tx, mut future_dropped_rx) = tokio::sync::oneshot::channel();
    let (cred_dropped_tx, mut cred_dropped_rx) = tokio::sync::oneshot::channel();
    let future_dropped_tx = Mutex::new(Some(future_dropped_tx));
    let cred_dropped_tx = Mutex::new(Some(cred_dropped_tx));
    let constructions = Arc::new(AtomicUsize::new(0));
    let header_calls = Arc::new(AtomicUsize::new(0));
    let factory_constructions = Arc::clone(&constructions);
    let factory_header_calls = Arc::clone(&header_calls);

    let auth = Auth::from_credentials_factory(
        move || {
            let _ = factory_constructions.fetch_add(1, Ordering::SeqCst);
            Ok(Credentials::from(ParkedCredentials {
                started: started_tx.clone(),
                future_dropped: Mutex::new(future_dropped_tx.lock().unwrap().take()),
                cred_dropped: Mutex::new(cred_dropped_tx.lock().unwrap().take()),
                header_calls: Arc::clone(&factory_header_calls),
            }))
        },
        Duration::from_secs(30),
    );
    let (tx, rx) = watch::channel(None);
    let ext = GcpAuthExtension::new(
        "test-gcp-auth",
        auth.clone(),
        BackgroundProviderRefreshPolicy::periodic(TOKEN_CACHE_POLL_INTERVAL)
            .expect("valid refresh_policy"),
        tx,
        make_tracker(),
    );
    let wait = Duration::from_secs(5);

    let consumer_ext = ext.clone();
    let consumer = tokio::spawn(async move { consumer_ext.get_token().await });
    tokio::time::timeout(wait, started_rx.recv())
        .await
        .expect("live consumer must reach Credentials::headers()")
        .expect("started channel open");
    assert!(
        !auth.admission_available(),
        "active headers() wait must hold admission"
    );

    tokio::time::timeout(wait, auth.shutdown_in_flight())
        .await
        .expect("shutdown must cancel the live caller without waiting for timeout");
    assert!(
        future_dropped_rx.try_recv().is_ok(),
        "shutdown must drop the pending headers() future before returning"
    );
    assert!(
        cred_dropped_rx.try_recv().is_ok(),
        "shutdown must release the Credentials handle before returning"
    );
    assert!(
        auth.admission_available(),
        "shutdown must wait for the cancelled fetch to release admission"
    );

    let err = tokio::time::timeout(wait, consumer)
        .await
        .expect("live caller must observe the cancelled acquisition")
        .expect("join consumer")
        .expect_err("live caller must fail on shutdown");
    let source = std::error::Error::source(&err).expect("capability error wraps shutdown cause");
    assert!(
        source.to_string().contains("shut down"),
        "expected shutdown source error, got: {source}"
    );
    assert!(
        rx.borrow().is_none(),
        "cancelled fetch must not publish any token after shutdown"
    );

    let later_err = auth
        .fetch()
        .await
        .expect_err("fetch after shutdown must fail");
    assert!(later_err.to_string().contains("shut down"));
    assert_eq!(constructions.load(Ordering::SeqCst), 1);
    assert_eq!(header_calls.load(Ordering::SeqCst), 1);
}

/// Scenario: `google-cloud-auth` returns permanent and transient `CredentialsError` values whose
/// messages or causal sources contain sensitive JSON payload text (matching `file_sourced` field
/// lookup failures).
/// Guarantees: Returned errors and values passed to `log_refresh_failure` retain only the
/// `transient`/`permanent` classification and drop raw SDK payloads from both `Display` and
/// `Debug` output.
#[tokio::test]
async fn credentials_errors_redact_raw_sdk_payloads() {
    use google_cloud_auth::credentials::{CacheableResource, Credentials, CredentialsProvider};
    use google_cloud_auth::errors::CredentialsError;

    #[derive(Debug)]
    struct FailingCredentials {
        error: CredentialsError,
    }

    impl CredentialsProvider for FailingCredentials {
        async fn headers(
            &self,
            _extensions: http::Extensions,
        ) -> Result<CacheableResource<http::HeaderMap>, CredentialsError> {
            Err(self.error.clone())
        }

        async fn universe_domain(&self) -> Option<String> {
            None
        }
    }

    let cases = [
        (
            "permanent",
            "secret-subject-token-123",
            CredentialsError::new(
                false,
                "failed to fetch subject token",
                CredentialsError::from_msg(
                    false,
                    r#"failed to read subject token field `access_token` as string, body=<{"other":"secret-subject-token-123"}>"#,
                ),
            ),
        ),
        (
            "transient",
            "transient-response-secret-456",
            CredentialsError::from_msg(
                true,
                "upstream error, body=<transient-response-secret-456>",
            ),
        ),
    ];

    for (expected_kind, secret, sdk_err) in cases {
        let auth = Auth::from_credentials_factory(
            move || {
                Ok(Credentials::from(FailingCredentials {
                    error: sdk_err.clone(),
                }))
            },
            Duration::from_secs(5),
        );
        let err = auth.fetch().await.expect_err("SDK failure must surface");
        auth.log_refresh_failure(&err);
        let display = err.to_string();
        let debug = format!("{err:?}");
        assert!(
            display.contains(&format!("{expected_kind}; details redacted")),
            "expected {expected_kind} redacted diagnostic, got: {display}"
        );
        assert!(
            !display.contains(secret) && !debug.contains(secret),
            "raw SDK secret leaked into error: display={display}, debug={debug}"
        );
    }
}

/// Scenario: A credential factory spawns a background refresh task via `tokio::spawn` during
/// construction (mirroring `google-cloud-auth`'s `TokenCache::new`), and that task blocks
/// synchronously on a subsequent refresh after the initial token fetch has succeeded.
/// Guarantees: The spawned SDK refresh task runs off the caller's `current_thread` runtime thread,
/// leaving concurrent pipeline tasks responsive while the refresh is blocked.
#[tokio::test(flavor = "current_thread")]
async fn sdk_refresh_task_blocking_io_does_not_stall_pipeline_runtime() {
    use std::sync::Mutex;

    use google_cloud_auth::credentials::{
        CacheableResource, Credentials, CredentialsProvider, EntityTag,
    };

    #[derive(Debug)]
    struct SpawnedRefreshCredentials {
        abort: tokio::task::AbortHandle,
    }

    impl Drop for SpawnedRefreshCredentials {
        fn drop(&mut self) {
            self.abort.abort();
        }
    }

    impl CredentialsProvider for SpawnedRefreshCredentials {
        async fn headers(
            &self,
            _extensions: http::Extensions,
        ) -> Result<CacheableResource<http::HeaderMap>, google_cloud_auth::errors::CredentialsError>
        {
            let mut headers = http::HeaderMap::new();
            let _ = headers.insert(
                http::header::AUTHORIZATION,
                http::HeaderValue::from_static("Bearer initial-token"),
            );
            Ok(CacheableResource::New {
                entity_tag: EntityTag::new(),
                data: headers,
            })
        }

        async fn universe_domain(&self) -> Option<String> {
            None
        }
    }

    let pipeline_thread = std::thread::current().id();
    let (trigger_tx, trigger_rx) = tokio::sync::oneshot::channel::<()>();
    let trigger_rx = Mutex::new(Some(trigger_rx));
    let (refresh_thread_tx, refresh_thread_rx) = tokio::sync::oneshot::channel();
    let refresh_thread_tx = Mutex::new(Some(refresh_thread_tx));
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(Some(release_rx));

    let auth = Auth::from_credentials_factory(
        move || {
            let trigger_rx = trigger_rx.lock().unwrap().take().expect("single build");
            let refresh_thread_tx = refresh_thread_tx
                .lock()
                .unwrap()
                .take()
                .expect("single build");
            let release_rx = release_rx.lock().unwrap().take().expect("single build");
            let abort = tokio::spawn(async move {
                if trigger_rx.await.is_ok() {
                    let _ = refresh_thread_tx.send(std::thread::current().id());
                    let _ = release_rx.recv();
                }
            })
            .abort_handle();
            Ok(Credentials::from(SpawnedRefreshCredentials { abort }))
        },
        Duration::from_secs(5),
    );
    let wait = Duration::from_secs(5);

    let token = tokio::time::timeout(wait, auth.fetch())
        .await
        .expect("initial fetch completes")
        .expect("initial fetch succeeds");
    assert_eq!(token.expose_token(), "initial-token");

    trigger_tx.send(()).expect("trigger post-init refresh");
    let refresh_thread = tokio::time::timeout(wait, refresh_thread_rx)
        .await
        .expect("refresh task starts")
        .expect("refresh thread id sent");
    assert_ne!(
        refresh_thread, pipeline_thread,
        "SDK refresh task must run on the dedicated SDK runtime thread"
    );

    let probe = tokio::spawn(async { 7usize });
    assert_eq!(
        tokio::time::timeout(wait, probe)
            .await
            .expect("pipeline runtime must stay responsive while SDK refresh task blocks")
            .expect("join probe"),
        7
    );

    release_tx.send(()).expect("unblock SDK refresh task");
    tokio::time::timeout(wait, auth.shutdown_in_flight())
        .await
        .expect("shutdown completes cleanly");
}
