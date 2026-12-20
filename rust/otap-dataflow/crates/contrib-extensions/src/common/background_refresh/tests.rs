// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Unit tests for the shared refresh loop and scheduling helpers.

use std::time::{Duration, Instant};

use otel_arrow_dfe_engine::capability::auth::BearerToken;

use crate::common::background_refresh::BackgroundProviderRefreshPolicy;

use super::provider::{
    jitter_refresh, negative_cache_window_secs, retry_backoff_secs, schedule_next,
};

// -- schedule_next timing tests --------------------------------

/// Next-refresh delay used for non-expiring values (~1 year). The loop is still
/// woken by control messages in the meantime.
const NON_EXPIRING_REFRESH_SECS: u64 = 365 * 24 * 60 * 60;

/// Scenario: Build expiry-driven policies with buffers below, at, and above the usability margin.
/// Guarantees: Only a buffer strictly greater than the usability margin is accepted.
#[tokio::test]
async fn ctor_validates_expiry_buffer() {
    let usable_margin = Duration::from_secs(1);
    let non_expiring_refresh_interval = Duration::from_secs(10);

    assert!(
        BackgroundProviderRefreshPolicy::expiry_driven(
            usable_margin,
            non_expiring_refresh_interval,
            Duration::from_secs(0)
        )
        .is_err()
    );
    assert!(
        BackgroundProviderRefreshPolicy::expiry_driven(
            usable_margin,
            non_expiring_refresh_interval,
            Duration::from_secs(1)
        )
        .is_err()
    );
    assert!(
        BackgroundProviderRefreshPolicy::expiry_driven(
            usable_margin,
            non_expiring_refresh_interval,
            Duration::from_secs(2)
        )
        .is_ok()
    );
}

/// Scenario: Build periodic policies around the scheduler's supported interval boundaries.
/// Guarantees: Only intervals from ten seconds through 365 days inclusive are accepted.
#[test]
fn periodic_validates_interval_bounds() {
    assert!(BackgroundProviderRefreshPolicy::periodic(Duration::from_secs(9)).is_err());
    assert!(BackgroundProviderRefreshPolicy::periodic(Duration::from_secs(10)).is_ok());
    assert!(
        BackgroundProviderRefreshPolicy::periodic(Duration::from_secs(365 * 24 * 60 * 60)).is_ok()
    );
    assert!(
        BackgroundProviderRefreshPolicy::periodic(Duration::from_secs(365 * 24 * 60 * 60 + 1))
            .is_err()
    );
}

/// Scenario: Schedule the next refresh for a token expiring in ~1 hour with a 5m buffer.
/// Guarantees: The refresh is scheduled `expiry_buffer` before expiry (~3300s out), ahead of expiry.
#[tokio::test]
async fn schedule_next_refreshes_before_expiry() {
    let token = BearerToken::with_expiry(
        "t".to_owned(),
        Some(Instant::now() + Duration::from_secs(3600)),
    );
    let refresh_at = schedule_next(
        token.expires_on(),
        Duration::from_secs(300),
        Duration::from_secs(NON_EXPIRING_REFRESH_SECS),
    );
    let secs = refresh_at
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs_f64();
    assert!((secs - 3300.0).abs() < 5.0, "expected ~3300s, got {secs}");
}

/// Scenario: Schedule the next refresh for a token expiring in 5s, where subtracting the buffer
/// would land in the past.
/// Guarantees: The schedule floors at MIN_TOKEN_REFRESH_INTERVAL_SECS (~10s) rather than the past.
#[tokio::test]
async fn schedule_next_floors_near_expiry() {
    let token = BearerToken::with_expiry(
        "t".to_owned(),
        Some(Instant::now() + Duration::from_secs(5)),
    );
    let refresh_at = schedule_next(
        token.expires_on(),
        Duration::from_secs(300),
        Duration::from_secs(NON_EXPIRING_REFRESH_SECS),
    );
    let secs = refresh_at
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs_f64();
    assert!((secs - 10.0).abs() < 2.0, "expected ~10s floor, got {secs}");
}

/// Scenario: Schedule the next refresh for a token with no known expiry.
/// Guarantees: The refresh is pushed far into the future (~1 year), so it is not needlessly refreshed.
#[tokio::test]
async fn schedule_next_pushes_non_expiring_far_out() {
    let token = BearerToken::without_expiry("t".to_owned());
    let refresh_at = schedule_next(
        token.expires_on(),
        Duration::from_secs(300),
        Duration::from_secs(NON_EXPIRING_REFRESH_SECS),
    );
    let secs = refresh_at
        .saturating_duration_since(tokio::time::Instant::now())
        .as_secs();
    assert!(
        secs > 300 * 24 * 60 * 60,
        "expected far-future refresh, got {secs}s"
    );
}

// -- retry backoff tests ---------------------------------------

/// Scenario: Compute the retry backoff for increasing consecutive-failure counts.
/// Guarantees: It doubles from the base delay and is clamped at the max without overflowing the shift.
#[test]
fn retry_backoff_grows_exponentially_and_caps() {
    // Zero prior failures starts at the base retry interval (10s).
    assert_eq!(retry_backoff_secs(0), 10);
    // Each consecutive failure doubles the base delay.
    assert_eq!(retry_backoff_secs(1), 20);
    assert_eq!(retry_backoff_secs(2), 40);
    assert_eq!(retry_backoff_secs(3), 80);
    assert_eq!(retry_backoff_secs(4), 160);
    // Growth is clamped at the max (300s) and stays there.
    assert_eq!(retry_backoff_secs(5), 300);
    assert_eq!(retry_backoff_secs(6), 300);
    // A very large failure count must not overflow the shift.
    assert_eq!(retry_backoff_secs(u32::MAX), 300);
}

/// Scenario: Compute the slow-path negative-cache window for a growing failure streak, where the
/// count includes the failure that opened the current cooldown.
/// Guarantees: The window matches the backoff the refresh loop is waiting out for the same streak,
/// so cache-miss callers cannot keep probing a token endpoint the loop has already backed off from.
#[test]
fn negative_cache_window_tracks_retry_backoff() {
    // No failure recorded yet: the window degenerates to the base delay, and
    // `recently_failed` gates on `last_failure` being set anyway.
    assert_eq!(negative_cache_window_secs(0), 10);
    // The first failure holds the slow path off for the base delay, matching
    // `retry_backoff_secs(0)` that the loop uses for its first retry.
    assert_eq!(negative_cache_window_secs(1), retry_backoff_secs(0));
    // Each further failure widens both in lockstep.
    assert_eq!(negative_cache_window_secs(2), retry_backoff_secs(1));
    assert_eq!(negative_cache_window_secs(3), retry_backoff_secs(2));
    // A sustained outage settles at the 300s cap rather than the old fixed 10s
    // window, which is the regression this guards.
    assert_eq!(negative_cache_window_secs(6), 300);
    assert_eq!(negative_cache_window_secs(u32::MAX), 300);
}

// -- jitter_refresh tests --------------------------------------

/// Scenario: Jitter a refresh target that sits exactly at the minimum-refresh floor.
/// Guarantees: With no slack above the floor, the target is returned unchanged (no busy-loop pull to now).
#[tokio::test]
async fn jitter_refresh_preserves_min_interval_floor() {
    let target = tokio::time::Instant::now() + Duration::from_secs(10);
    for _ in 0..1000 {
        assert_eq!(
            jitter_refresh(target),
            target,
            "near-floor target must not be jittered earlier"
        );
    }
}

// Scenario: Jitter a far-out refresh target repeatedly.
/// Guarantees: Jitter only moves the target earlier, never by more than REFRESH_JITTER_SECS, and
/// never before the min-interval floor.
#[tokio::test]
async fn jitter_refresh_stays_within_bounds() {
    let now = tokio::time::Instant::now();
    let target = now + Duration::from_secs(3600);
    let floor = now + Duration::from_secs(10);
    for _ in 0..1000 {
        let jittered = jitter_refresh(target);
        assert!(
            jittered <= target,
            "jitter must only move the refresh earlier"
        );
        assert!(
            jittered >= target - Duration::from_secs(60),
            "jitter must not exceed REFRESH_JITTER_SECS"
        );
        assert!(
            jittered >= floor,
            "jitter must not precede the min-interval floor"
        );
    }
}

/// Scenario: A once-policy cache is populated on demand before the active task starts.
/// Guarantees: Startup and arbitrarily late consumers reuse that first value without another fetch.
#[tokio::test(start_paused = true)]
async fn once_reuses_value_acquired_before_start() {
    use super::{
        BackgroundProviderExtension, BackgroundProviderMetrics, BackgroundProviderMetricsTracker,
        BackgroundProviderSource,
    };
    use async_trait::async_trait;
    use otel_arrow_dfe_engine::capability::auth::bearer_token_provider::BearerTokenProvider;
    use otel_arrow_dfe_engine::shared::extension::{ControlChannel, Extension};
    use otel_arrow_dfe_engine::shared::message::SharedReceiver;
    use otel_arrow_dfe_telemetry::common_attributes::Outcome;
    use otel_arrow_dfe_telemetry::instrument::{Counter, Mmsc};
    use otel_arrow_dfe_telemetry::metrics::MetricSet;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::testing::EmptyAttributes;
    use otel_arrow_dfe_telemetry_macros::metric_set;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Source(Arc<AtomicUsize>);

    #[async_trait]
    impl BackgroundProviderSource<BearerToken> for Source {
        type Error = std::io::Error;

        fn expires_on(_value: &BearerToken) -> Option<Instant> {
            None
        }

        async fn fetch(&self) -> Result<BearerToken, Self::Error> {
            let _ = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(BearerToken::without_expiry("initial"))
        }

        fn log_refresh_failure(&self, error: &Self::Error) {
            panic!("unexpected acquisition failure: {error}");
        }
    }

    #[metric_set(name = "test.background_once")]
    #[derive(Debug, Default, Clone)]
    struct Metrics {
        /// Successful acquisitions.
        #[metric(unit = "{acquisition}")]
        successes: Counter<u64>,
        /// Failed acquisitions.
        #[metric(unit = "{acquisition}")]
        failures: Counter<u64>,
        /// Acquisition duration.
        #[metric(unit = "ms")]
        latency: Mmsc,
    }

    impl BackgroundProviderMetrics for MetricSet<Metrics> {
        fn record_acquisition(&mut self, outcome: Outcome, duration_secs: f64) {
            match outcome {
                Outcome::Success => self.successes.inc(),
                Outcome::Failure | Outcome::Refused => self.failures.inc(),
            }
            self.latency.record(duration_secs);
        }
        fn report(
            &mut self,
            reporter: &mut otel_arrow_dfe_telemetry::reporter::MetricsReporter,
        ) -> Result<(), otel_arrow_dfe_telemetry::error::Error> {
            reporter.report(self)
        }
        fn terminal_snapshots(
            &mut self,
        ) -> Vec<otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot> {
            MetricSet::terminal_snapshots(self)
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let (tx, _rx) = tokio::sync::watch::channel(None);
    let registry = TelemetryRegistryHandle::new();
    let metrics = registry.register_metric_set::<Metrics>(EmptyAttributes());
    let extension = BackgroundProviderExtension::<_, _, _, BearerTokenProvider>::new(
        "once-test",
        Source(Arc::clone(&calls)),
        BackgroundProviderRefreshPolicy::once(),
        tx,
        BackgroundProviderMetricsTracker::new(metrics),
    );
    assert_eq!(
        extension.get_value().await.unwrap().expose_token(),
        "initial"
    );
    let (ctrl_tx, ctrl_rx) = tokio::sync::mpsc::channel(1);
    let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let ctrl = ControlChannel::new(SharedReceiver::mpsc(ctrl_rx), shutdown_rx);
    let (effects, probe) =
        otel_arrow_dfe_engine::testing::test_extension_effect_handler_with_readiness(
            "once-test".into(),
            Duration::from_secs(30),
        );
    let task = tokio::spawn(Box::new(extension.clone()).start(ctrl, effects));
    probe
        .wait_ready()
        .await
        .expect("cached startup signals readiness");
    tokio::time::advance(Duration::from_secs(10 * 365 * 24 * 60 * 60)).await;
    assert_eq!(
        extension.get_value().await.unwrap().expose_token(),
        "initial"
    );
    assert_eq!(
        extension
            .subscribe()
            .borrow()
            .as_ref()
            .unwrap()
            .expose_token(),
        "initial"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(ctrl_tx);
    let _ = task.await.expect("join").expect("clean shutdown");
}

/// Scenario: A pipeline requesting a replacement for an expired token exits during acquisition.
/// Guarantees: The host completes that same request for another consumer without a retry.
#[test]
fn refresh_survives_consumer_exit() {
    exercise_hosted_miss(false);
}

/// Scenario: The extension shuts down while consumers are waiting for a replacement token.
/// Guarantees: Shutdown drops the pending fetch, wakes waiters and prevents new acquisitions.
#[test]
fn shutdown_cancels_hosted_miss() {
    exercise_hosted_miss(true);
}

fn exercise_hosted_miss(shutdown: bool) {
    use super::{
        BackgroundProviderExtension, BackgroundProviderMetricsTracker, BackgroundProviderSource,
        new_test_auth_extension_metrics,
    };
    use async_trait::async_trait;
    use futures::FutureExt;
    use otel_arrow_dfe_engine::capability::auth::bearer_token_provider::BearerTokenProvider;
    use otel_arrow_dfe_engine::control::ExtensionControlMsg;
    use otel_arrow_dfe_engine::shared::extension::{ControlChannel, Extension};
    use otel_arrow_dfe_engine::shared::message::SharedReceiver;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::runtime::{Builder, Handle};
    use tokio::sync::{mpsc, oneshot, watch};
    use tokio::time::timeout;

    struct Source {
        calls: AtomicUsize,
        started: mpsc::Sender<(tokio::runtime::Id, oneshot::Sender<()>)>,
    }

    #[async_trait]
    impl BackgroundProviderSource<BearerToken> for Source {
        type Error = std::io::Error;

        fn expires_on(value: &BearerToken) -> Option<Instant> {
            value.expires_on()
        }

        async fn fetch(&self) -> Result<BearerToken, Self::Error> {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => Ok(BearerToken::with_expiry("expired", Some(Instant::now()))),
                1 => {
                    let (release, gate) = oneshot::channel();
                    self.started
                        .send((Handle::current().id(), release))
                        .await
                        .unwrap();
                    gate.await.unwrap();
                    Ok(BearerToken::without_expiry("replacement"))
                }
                _ => panic!("duplicate acquisition"),
            }
        }

        fn log_refresh_failure(&self, error: &Self::Error) {
            panic!("unexpected acquisition failure: {error}");
        }
    }

    let (started, mut requests) = mpsc::channel(1);
    let registry = TelemetryRegistryHandle::new();
    let extension = BackgroundProviderExtension::<_, _, _, BearerTokenProvider>::new(
        "host-test",
        Source {
            calls: AtomicUsize::new(0),
            started,
        },
        BackgroundProviderRefreshPolicy::expiry_driven(
            Duration::ZERO,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap(),
        watch::channel(None).0,
        BackgroundProviderMetricsTracker::new(new_test_auth_extension_metrics(
            &registry,
            "host-test",
        )),
    );
    // Drive each runtime separately: virtual host time cannot reach the next
    // scheduled tick while a consumer is being polled or torn down.
    let host = Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap();
    let consumer = Builder::new_current_thread().enable_all().build().unwrap();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
    let (_shutdown_tx, shutdown_rx) = oneshot::channel();
    let ctrl = ControlChannel::new(SharedReceiver::mpsc(ctrl_rx), shutdown_rx);
    let wait = Duration::from_secs(5);
    let (effects, probe) =
        otel_arrow_dfe_engine::testing::test_extension_effect_handler_with_readiness(
            "host-test".into(),
            wait,
        );
    let task = host.spawn(Box::new(extension.clone()).start(ctrl, effects));
    host.block_on(async { timeout(wait, probe.wait_ready()).await })
        .expect("host became ready")
        .expect("initial publication");

    let mut first = Box::pin(extension.get_value());
    consumer.block_on(async { assert!(first.as_mut().now_or_never().is_none()) });
    let (owner, release) = host.block_on(async {
        timeout(wait, requests.recv())
            .await
            .expect("on-demand fetch started")
            .unwrap()
    });
    drop(first);
    drop(consumer);
    assert_eq!(owner, host.handle().id());
    host.block_on(async {
        let stop = async {
            ctrl_tx
                .send(ExtensionControlMsg::Shutdown {
                    deadline: Instant::now() + wait,
                    reason: "test shutdown".into(),
                })
                .await
                .unwrap();
            let _ = timeout(wait, task)
                .await
                .expect("host stopped")
                .unwrap()
                .unwrap();
        };
        let second = extension.get_value();
        tokio::pin!(second);
        assert!(second.as_mut().now_or_never().is_none());
        if shutdown {
            stop.await;
            assert!(release.is_closed(), "host dropped pending acquisition");
            assert!(
                timeout(wait, second)
                    .await
                    .expect("waiter resolved")
                    .is_err()
            );
            assert!(extension.get_value().now_or_never().unwrap().is_err());
        } else {
            release.send(()).expect("host retained request");
            let value = timeout(wait, second)
                .await
                .expect("replacement delivered")
                .unwrap();
            assert_eq!(value.expose_token(), "replacement");
            stop.await;
        }
    });
}
