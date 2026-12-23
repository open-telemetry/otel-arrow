// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! The generic background provider extension: `Arc<Inner>` state, and the
//! background refresh loop driven by the active `Extension::start()` task.

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use otel_arrow_dfe_engine::capability::auth::BasicAuthCredential;
use otel_arrow_dfe_engine::capability::auth::SaslCredential;
use otel_arrow_dfe_engine::capability::auth::basic_auth_provider::{
    BasicAuthCredentialStream, BasicAuthProvider,
};
use otel_arrow_dfe_engine::capability::auth::sasl_credential_provider::{
    SaslCredentialProvider, SaslCredentialStream,
};
use otel_arrow_dfe_engine::capability::{
    CapabilityError, CapabilityErrorSource, ExtensionCapability,
};
use otel_arrow_dfe_engine::control::ExtensionControlMsg;
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::extension::EffectHandler;
use otel_arrow_dfe_engine::shared::capability::auth::basic_auth_provider::BasicAuthProvider as SharedBasicAuthProvider;
use otel_arrow_dfe_engine::shared::capability::auth::sasl_credential_provider::SaslCredentialProvider as SharedSaslCredentialProvider;
use otel_arrow_dfe_engine::shared::extension::{ControlChannel, Extension as SharedExtension};
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use rand::RngExt;
use tokio::sync::watch::Receiver;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_stream::wrappers::WatchStream;

use super::metrics::{BackgroundProviderMetrics, BackgroundProviderMetricsTracker};

/// Floor between successful refreshes; avoids busy-looping on near-expired
/// values.
const MIN_REFRESH_INTERVAL_SECS: u64 = 10;
/// Practical upper bound for fixed-interval refreshes. Keeping this well below
/// the platform `Instant` limit makes constructing future deadlines infallible.
const MAX_PERIODIC_REFRESH_INTERVAL_SECS: u64 = 365 * 24 * 60 * 60;
/// Base reschedule delay after a failed acquisition. Consecutive failures grow
/// this exponentially (with jitter) up to `MAX_REFRESH_RETRY_SECS`.
const REFRESH_RETRY_SECS: u64 = 10;
/// Upper bound on the retry backoff after repeated failures.
const MAX_REFRESH_RETRY_SECS: u64 = 300;
/// Maximum random jitter subtracted from a scheduled (successful) refresh
/// instant. Spreads the otherwise-aligned refresh ticks of many per-core
/// extensions so they do not hit the source on the same second. Only
/// ever moves the refresh earlier, never past the expiry safety buffer.
const REFRESH_JITTER_SECS: u64 = 60;

/// The provider-specific half of a background extension: how one value is
/// acquired, and how an acquisition failure is logged.
///
/// Note: `T` clones should be cheap (typically a refcount bump).
#[async_trait]
pub trait BackgroundProviderSource<T>: Send + Sync + 'static {
    /// Error returned by a failed acquisition.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The monotonic instant at which the value expires, if known.
    fn expires_on(value: &T) -> Option<Instant>;

    /// Acquires a single value (no retries). Retry and scheduling policy belong
    /// to the refresh loop, not to the source.
    async fn fetch(&self) -> Result<T, Self::Error>;

    /// Emits the source's "refresh failed" internal log event. Owned by the
    /// source because `otel_warn!` requires a literal event name.
    fn log_refresh_failure(&self, error: &Self::Error);

    /// Cancels source-owned work that can outlive a cancelled `fetch` and waits
    /// for it to exit.
    ///
    /// Called during graceful shutdown after the in-flight refresh is dropped
    /// and bounded by the shutdown deadline, so such work stops while the
    /// pipeline runtime that drives it is still alive.
    async fn shutdown_in_flight(&self) {}
}

/// Shared, clonable background provider extension.
///
/// Every clone (consumers + the background refresh task) observes the same
/// `Inner` state via `Arc`, so they share one value cache and refresh loop.
pub struct BackgroundProviderExtension<
    S: BackgroundProviderSource<T>,
    M: BackgroundProviderMetrics,
    T,
    C: ExtensionCapability,
> {
    inner: Arc<Inner<S, M, T, C>>,
}

// Manual `Clone`: deriving would add `S: Clone, M: Clone` bounds, but the state
// is shared through the `Arc` and is never cloned itself.
impl<S: BackgroundProviderSource<T>, M: BackgroundProviderMetrics, T, C: ExtensionCapability> Clone
    for BackgroundProviderExtension<S, M, T, C>
{
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Failure bookkeeping shared by the background refresh loop and the slow-path
/// `get_value`.
///
/// Keeping the streak counter here (rather than local to the refresh loop) is
/// what lets the negative cache widen in step with the loop's retry backoff:
/// otherwise a sustained outage would leave the loop retrying every 5 minutes
/// while cache-miss callers kept probing the source every 10 seconds.
#[derive(Default)]
struct FailureState {
    /// Instant of the most recent failed acquisition.
    last_failure: Option<Instant>,
    /// Number of consecutive failed acquisitions. Reset on any success.
    consecutive_failures: u32,
}

/// Shared state behind [`BackgroundProviderExtension`].
struct Inner<
    S: BackgroundProviderSource<T>,
    M: BackgroundProviderMetrics,
    T,
    C: ExtensionCapability,
> {
    /// Provider-specific value source.
    source: S,
    refresh_policy: BackgroundProviderRefreshPolicy,
    /// Value cache + pub/sub for `value_stream()`.
    tx: watch::Sender<Option<T>>,
    /// Pre-tagged capability error builder.
    cap_err: CapabilityErrorSource<C>,
    /// Only direct, pre-start callers can contend with the first host fetch.
    fetch_lock: tokio::sync::Mutex<()>,
    /// After start, even a cache miss must run on the extension host: the
    /// requesting pipeline can disappear while the source is using its runtime.
    /// Retain the closed sender on exit so callers cannot restart acquisition.
    requests: OnceLock<mpsc::Sender<RefreshReply<T>>>,
    /// Negative cache + retry-backoff state. Used to throttle slow-path retries
    /// so a failing source is not stampeded.
    failures: Mutex<FailureState>,
    /// Metric tracker. Its critical sections are short and never span an
    /// `.await`, so a `std` `Mutex` is appropriate.
    metrics: Mutex<BackgroundProviderMetricsTracker<M>>,
}

type RefreshReply<T> = oneshot::Sender<Result<T, CapabilityError>>;

/// Refresh policy for [`BackgroundProviderExtension`].
pub struct BackgroundProviderRefreshPolicy {
    strategy: BackgroundProviderRefreshStrategy,
}

enum BackgroundProviderRefreshStrategy {
    ExpiryDriven {
        /// How close to expiration a value stops being usable.
        usable_margin: Duration,
        /// How often a non-expiring value should be refreshed.
        non_expiring_refresh_interval: Duration,
        /// Refresh this far ahead of a value's expiry.
        expiry_buffer: Duration,
    },
    Periodic {
        refresh_interval: Duration,
    },
    Once,
}

impl BackgroundProviderRefreshPolicy {
    /// Builds an expiry-driven refresh policy.
    pub fn expiry_driven(
        usable_margin: Duration,
        mut non_expiring_refresh_interval: Duration,
        expiry_buffer: Duration,
    ) -> Result<BackgroundProviderRefreshPolicy, &'static str> {
        // Note: We don't allow zero duration for non_expiring_refresh_interval
        // because that would cause a busy loop in refresh.
        non_expiring_refresh_interval =
            non_expiring_refresh_interval.max(Duration::from_secs(MIN_REFRESH_INTERVAL_SECS));

        if expiry_buffer <= usable_margin {
            return Err("expiry_buffer should be greater than usable_margin");
        }

        Ok(Self {
            strategy: BackgroundProviderRefreshStrategy::ExpiryDriven {
                usable_margin,
                non_expiring_refresh_interval,
                expiry_buffer,
            },
        })
    }

    /// Builds a fixed-interval refresh policy for values without an expiry.
    pub fn periodic(refresh_interval: Duration) -> Result<Self, &'static str> {
        if refresh_interval < Duration::from_secs(MIN_REFRESH_INTERVAL_SECS) {
            return Err("refresh_interval should be at least 10 seconds");
        }
        if refresh_interval > Duration::from_secs(MAX_PERIODIC_REFRESH_INTERVAL_SECS) {
            return Err("refresh_interval should be no more than 365 days");
        }

        Ok(Self {
            strategy: BackgroundProviderRefreshStrategy::Periodic { refresh_interval },
        })
    }

    /// Builds a policy that stops scheduling after the first successful fetch.
    #[must_use]
    pub const fn once() -> Self {
        Self {
            strategy: BackgroundProviderRefreshStrategy::Once,
        }
    }

    fn is_value_usable(&self, expires_on: Option<Instant>) -> bool {
        match (&self.strategy, expires_on) {
            (
                BackgroundProviderRefreshStrategy::ExpiryDriven { usable_margin, .. },
                Some(expires_on),
            ) => Instant::now() + *usable_margin < expires_on,
            _ => true,
        }
    }

    fn next_refresh(&self, expires_on: Option<Instant>) -> Option<tokio::time::Instant> {
        match &self.strategy {
            BackgroundProviderRefreshStrategy::ExpiryDriven {
                non_expiring_refresh_interval,
                expiry_buffer,
                ..
            } => Some(jitter_refresh(schedule_next(
                expires_on,
                *expiry_buffer,
                *non_expiring_refresh_interval,
            ))),
            BackgroundProviderRefreshStrategy::Periodic { refresh_interval } => {
                Some(tokio::time::Instant::now() + *refresh_interval)
            }
            BackgroundProviderRefreshStrategy::Once => None,
        }
    }
}

impl<S: BackgroundProviderSource<T>, M: BackgroundProviderMetrics, T: Clone, C: ExtensionCapability>
    BackgroundProviderExtension<S, M, T, C>
{
    /// Builds a new extension instance.
    #[must_use]
    pub fn new(
        name: &str,
        source: S,
        refresh_policy: BackgroundProviderRefreshPolicy,
        tx: watch::Sender<Option<T>>,
        metrics: BackgroundProviderMetricsTracker<M>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                source,
                refresh_policy,
                tx,
                cap_err: CapabilityErrorSource::new(name.to_owned().into()),
                fetch_lock: tokio::sync::Mutex::new(()),
                requests: OnceLock::new(),
                failures: Mutex::new(FailureState::default()),
                metrics: Mutex::new(metrics),
            }),
        }
    }

    /// Returns the current valid value for the provider's configured scope(s).
    ///
    /// Cache hits avoid the request queue. Once started, the provider loop
    /// coalesces misses across clones and owns the acquisition even if the
    /// requesting pipeline exits.
    pub async fn get_value(&self) -> Result<T, CapabilityError> {
        if let Some(token) = self.current_fresh_value() {
            return Ok(token);
        }

        // Standalone callers can populate the cache before start. Recheck
        // ownership under the lock in case startup raced this call.
        if self.inner.requests.get().is_none() {
            let _guard = self.inner.fetch_lock.lock().await;
            if let Some(result) = self.cached_result() {
                return result;
            }
            if self.inner.requests.get().is_none() {
                return self
                    .refresh_once()
                    .await
                    .map_err(|err| self.inner.cap_err.error(err));
            }
        }

        // Only one request can queue behind the host's current acquisition.
        // Reserve before allocating a reply; waiting callers recheck the cache
        // as capacity becomes available rather than forwarding every miss.
        let stopped = || self.inner.cap_err.error("credential provider stopped");
        let requests = self.inner.requests.get().ok_or_else(stopped)?;
        let permit = requests.reserve().await.map_err(|_| stopped())?;
        if let Some(result) = self.cached_result() {
            return result;
        }
        let (reply, result) = oneshot::channel();
        permit.send(reply);
        result.await.map_err(|_| stopped())?
    }

    fn cached_result(&self) -> Option<Result<T, CapabilityError>> {
        if let Some(token) = self.current_fresh_value() {
            return Some(Ok(token));
        }
        // Negative cache: if the most recent acquisition failed within the
        // cooldown window, surface the throttle instead of hitting the token
        // endpoint again. The background loop keeps retrying on its own cadence.
        if self.recently_failed() {
            return Some(Err(self
                .inner
                .cap_err
                .error("value acquisition throttled after recent failure")));
        }
        None
    }

    /// Returns the cached value if it is present and still comfortably before
    /// its expiry (outside the usability safety margin).
    #[must_use]
    fn current_fresh_value(&self) -> Option<T> {
        // The value lives inside the watch channel behind a temporary read
        // guard; clone it out so we can return an owned value (and release the
        // guard, which would otherwise block the writer). Assumes `T` clones
        // are a cheap refcount bump.
        let value = self.inner.tx.borrow().clone()?;
        if self
            .inner
            .refresh_policy
            .is_value_usable(S::expires_on(&value))
        {
            Some(value)
        } else {
            None
        }
    }

    /// Returns true if the most recent acquisition failed and the backoff for
    /// the current failure streak has not yet elapsed. Used as a negative cache
    /// to throttle slow-path retries.
    #[must_use]
    fn recently_failed(&self) -> bool {
        // Open the shared box holding the failure state. If the lock is somehow
        // poisoned, treat it as "no recent failure" and allow a retry rather
        // than failing here.
        let guard = match self.inner.failures.lock() {
            Ok(guard) => guard,
            Err(_) => return false,
        };

        // If a failure timestamp is recorded, we are throttling only while it
        // is still within the cooldown window; otherwise (no failure recorded)
        // we are not throttling.
        match guard.last_failure {
            Some(failed_at) => {
                let window = negative_cache_window_secs(guard.consecutive_failures);
                failed_at.elapsed() < Duration::from_secs(window)
            }
            None => false,
        }
    }

    /// Number of consecutive failed acquisitions recorded so far.
    #[must_use]
    fn consecutive_failures(&self) -> u32 {
        // A poisoned lock degrades to "no failures", which only costs us a
        // shorter backoff; it must not take the refresh loop down.
        self.inner
            .failures
            .lock()
            .map(|f| f.consecutive_failures)
            .unwrap_or(0)
    }

    /// Subscribe to value publishing.
    #[must_use]
    pub fn subscribe(&self) -> Receiver<Option<T>> {
        self.inner.tx.subscribe()
    }

    /// Acquires a value and publishes it to consumers.
    async fn refresh_once(&self) -> Result<T, S::Error> {
        let start = Instant::now();
        match self.inner.source.fetch().await {
            Ok(value) => {
                let duration_secs = start.elapsed().as_secs_f64();
                // Publish the value to consumers and update the cache. Using
                // `send_replace` (rather than `send`) ensures the cache is
                // updated even when no receivers are currently subscribed.
                let _ = self.inner.tx.send_replace(Some(value.clone()));
                // Record acquisition outcome under the metrics lock.
                if let Ok(mut metrics) = self.inner.metrics.lock() {
                    metrics.record_success(duration_secs);
                }
                // Clear the negative cache: acquisitions are healthy again.
                if let Ok(mut failures) = self.inner.failures.lock() {
                    *failures = FailureState::default();
                }
                Ok(value)
            }
            Err(err) => {
                let duration_secs = start.elapsed().as_secs_f64();
                if let Ok(mut metrics) = self.inner.metrics.lock() {
                    metrics.record_failure(duration_secs);
                }
                // Record the failure so the refresh loop and the slow path back
                // off together: the instant starts the cooldown, the streak
                // count widens it on each further failure.
                if let Ok(mut failures) = self.inner.failures.lock() {
                    failures.last_failure = Some(Instant::now());
                    failures.consecutive_failures = failures.consecutive_failures.saturating_add(1);
                }
                Err(err)
            }
        }
    }
}

#[async_trait]
impl<S: BackgroundProviderSource<SaslCredential>, M: BackgroundProviderMetrics>
    SharedSaslCredentialProvider
    for BackgroundProviderExtension<S, M, SaslCredential, SaslCredentialProvider>
{
    async fn get_credential(&self) -> Result<SaslCredential, CapabilityError> {
        self.get_value().await
    }

    fn credential_stream(&self) -> SaslCredentialStream {
        let stream = WatchStream::new(self.subscribe()).filter_map(|value| async move { value });
        Box::pin(stream)
    }
}

#[async_trait]
impl<S: BackgroundProviderSource<BasicAuthCredential>, M: BackgroundProviderMetrics>
    SharedBasicAuthProvider
    for BackgroundProviderExtension<S, M, BasicAuthCredential, BasicAuthProvider>
{
    async fn get_credential(&self) -> Result<BasicAuthCredential, CapabilityError> {
        self.get_value().await
    }

    fn credential_stream(&self) -> BasicAuthCredentialStream {
        let stream = WatchStream::new(self.subscribe()).filter_map(|value| async move { value });
        Box::pin(stream)
    }
}

/// Computes the next refresh instant from a freshly acquired value.
///
/// Refreshes `expiry_buffer` before expiry, but never sooner than
/// `MIN_REFRESH_INTERVAL_SECS` from now; a non-expiring value pushes the
/// next refresh far into the future (the loop is still woken by control
/// messages in the meantime).
pub(crate) fn schedule_next(
    value_expires_on: Option<Instant>,
    expiry_buffer: Duration,
    non_expiring_refresh_interval: Duration,
) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    let min_next = now + Duration::from_secs(MIN_REFRESH_INTERVAL_SECS);
    match value_expires_on {
        Some(expires_on) => {
            let target = tokio::time::Instant::from_std(expires_on)
                .checked_sub(expiry_buffer)
                .unwrap_or(now);
            target.max(min_next)
        }
        None => now + non_expiring_refresh_interval,
    }
}

/// Base (un-jittered) backoff before retrying after a failed acquisition.
///
/// Grows exponentially with the number of consecutive prior failures, from
/// `REFRESH_RETRY_SECS` up to `MAX_REFRESH_RETRY_SECS`, so a
/// sustained source outage settles into infrequent retries instead of a
/// tight loop.
pub(crate) fn retry_backoff_secs(consecutive_failures: u32) -> u64 {
    // Cap the shift so `1 << shift` cannot overflow; the value is clamped to the
    // max below long before the shift approaches that bound.
    let shift = consecutive_failures.min(16);
    REFRESH_RETRY_SECS
        .saturating_mul(1u64 << shift)
        .min(MAX_REFRESH_RETRY_SECS)
}

/// Cooldown window during which the slow path refuses to retry, given the
/// number of consecutive failures recorded so far.
///
/// This is the same (un-jittered) delay the refresh loop is waiting out for the
/// same streak, so a sustained outage throttles both paths identically instead
/// of leaving cache-miss callers probing a source the loop has already
/// backed off from. `consecutive_failures` counts the failure that *started*
/// the current cooldown, so it is stepped back by one to line the first failure
/// up with the base delay.
///
/// The loop's own sleep is jittered down to as little as half this window, so
/// the loop always gets to retry before the slow path reopens.
pub(crate) fn negative_cache_window_secs(consecutive_failures: u32) -> u64 {
    retry_backoff_secs(consecutive_failures.saturating_sub(1))
}

/// Applies "equal jitter" to a backoff: half the delay is a fixed floor and the
/// other half is randomized, yielding a delay in `[base/2, base]`. This keeps
/// per-core extensions from retrying in lockstep during an outage.
fn jittered_backoff(base_secs: u64) -> Duration {
    let half = base_secs / 2;
    let jitter = if half == 0 {
        0
    } else {
        rand::rng().random_range(0..=half)
    };
    Duration::from_secs(half + jitter)
}

/// Subtracts random jitter (up to `REFRESH_JITTER_SECS`) from a scheduled
/// refresh instant so many per-core extensions do not refresh on the same tick.
///
/// Jitter only ever moves the refresh earlier (never later, which would risk
/// serving a value past its safety buffer) and never earlier than the
/// `MIN_REFRESH_INTERVAL_SECS` floor that `schedule_next` enforces -
/// otherwise a near-floor target could be pulled all the way to `now` and
/// busy-loop the refresh task while the value is still fresh.
pub(crate) fn jitter_refresh(target: tokio::time::Instant) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    // Only jitter the slack *above* the minimum refresh interval, so the
    // earliest possible result is `now + MIN_REFRESH_INTERVAL_SECS`.
    let slack = target
        .saturating_duration_since(now)
        .as_secs()
        .saturating_sub(MIN_REFRESH_INTERVAL_SECS);
    let max_jitter = REFRESH_JITTER_SECS.min(slack);
    if max_jitter == 0 {
        return target;
    }
    let jitter = rand::rng().random_range(0..=max_jitter);
    target - Duration::from_secs(jitter)
}

async fn wait_for_refresh<T>(
    next_refresh: Option<tokio::time::Instant>,
    requests: &mut mpsc::Receiver<RefreshReply<T>>,
) -> Option<RefreshReply<T>> {
    let Some(deadline) = next_refresh else {
        return requests.recv().await;
    };
    tokio::select! {
        _ = tokio::time::sleep_until(deadline) => None,
        reply = requests.recv() => reply,
    }
}

/// How an in-flight refresh ended.
enum RefreshStep<T, E> {
    Completed(Result<T, E>),
    Shutdown(Instant),
    Closed,
}

impl<S: BackgroundProviderSource<T>, M: BackgroundProviderMetrics, T, C: ExtensionCapability>
    BackgroundProviderExtension<S, M, T, C>
{
    /// Stops source-owned work within the shutdown deadline, then returns the
    /// final metric snapshot in the terminal state (the same contract nodes
    /// follow).
    async fn shutdown_terminal_state(&self, deadline: Instant) -> TerminalState {
        // Expiry leaves the remaining work to finish on its own; shutdown must
        // still complete by the deadline.
        let _ = tokio::time::timeout_at(
            tokio::time::Instant::from_std(deadline),
            self.inner.source.shutdown_in_flight(),
        )
        .await;
        let snapshots = self
            .inner
            .metrics
            .lock()
            .ok()
            .map(|mut m| m.terminal_snapshots());
        match snapshots {
            Some(snapshots) => TerminalState::new(deadline, snapshots),
            None => TerminalState::default(),
        }
    }
}

#[async_trait]
impl<
    S: BackgroundProviderSource<T>,
    M: BackgroundProviderMetrics,
    T: Clone + Send + Sync,
    C: ExtensionCapability,
> SharedExtension for BackgroundProviderExtension<S, M, T, C>
{
    async fn start(
        self: Box<Self>,
        mut ctrl: ControlChannel,
        effect_handler: EffectHandler,
    ) -> Result<TerminalState, EngineError> {
        let inner = Arc::clone(&self.inner);
        let (tx, mut requests) = mpsc::channel(1);
        inner
            .requests
            .set(tx)
            .map_err(|_| EngineError::ExtensionAlreadyExists {
                extension: effect_handler.extension_id(),
            })?;
        // Refresh immediately on startup.
        let mut next_refresh = Some(tokio::time::Instant::now());
        // The engine holds data-path node startup until we signal readiness
        // (see `with_readiness_probe`). Fire once, after the first value is
        // published, so consumers never observe an empty cache.
        let mut ready_signaled = false;

        loop {
            tokio::select! {
                ctrl_msg = ctrl.recv() => {
                    match ctrl_msg {
                        // Graceful shutdown: return the final metric snapshot in
                        // the terminal state (the same contract nodes follow).
                        Ok(ExtensionControlMsg::Shutdown { deadline, .. }) => {
                            return Ok(self.shutdown_terminal_state(deadline).await);
                        }
                        // Control channel closed: exit without a snapshot.
                        Err(_) => break,
                        // Refresh cadence is governed by value lifetime; live
                        // reconfiguration is a no-op in v1.
                        Ok(ExtensionControlMsg::Config { .. }) => {}
                        Ok(ExtensionControlMsg::CollectTelemetry { mut metrics_reporter }) => {
                            if let Ok(mut metrics) = inner.metrics.lock() {
                                let _ = metrics.report(&mut metrics_reporter);
                            }
                        }
                    }
                }
                reply = wait_for_refresh(next_refresh, &mut requests) => {
                    // A request queued during an acquisition shares its outcome.
                    // A scheduled refresh, however, must not skip a usable value:
                    // it refreshes ahead of the expiry safety margin.
                    if let Some(result) = self.cached_result() && let Some(reply) = reply {
                        let _ = reply.send(result);
                        continue;
                    }
                    // The refresh is scoped to this block so shutdown drops it
                    // before stopping source work it may have left running.
                    let step = {
                        let refresh = async {
                            // Note the current cache version before contending for
                            // the lock so we can tell whether another caller
                            // publishes a new value while we wait.
                            let mut rx = inner.tx.subscribe();
                            let _ = rx.borrow_and_update();
                            let _guard = inner.fetch_lock.lock().await;
                            // Coalesce with a pre-start fetch. Once acquisition
                            // also reuses values published before start().
                            if (matches!(
                                inner.refresh_policy.strategy,
                                BackgroundProviderRefreshStrategy::Once
                            ) || rx.has_changed().unwrap_or(false))
                                && let Some(value) = self.current_fresh_value() {
                                return Ok(value);
                            }
                            self.refresh_once().await
                        };
                        tokio::pin!(refresh);

                        // Keep the refresh cancellable: race it against the control
                        // channel so a slow value call cannot delay shutdown past its
                        // deadline. Config/telemetry messages are still serviced while
                        // the refresh is in flight; only shutdown or channel closure
                        // ends the loop (dropping the in-flight refresh future).
                        loop {
                            tokio::select! {
                                outcome = &mut refresh => break RefreshStep::Completed(outcome),
                                ctrl_msg = ctrl.recv() => {
                                    match ctrl_msg {
                                        Ok(ExtensionControlMsg::Shutdown { deadline, .. }) => {
                                            break RefreshStep::Shutdown(deadline);
                                        }
                                        Err(_) => break RefreshStep::Closed,
                                        Ok(ExtensionControlMsg::Config { .. }) => {}
                                        Ok(ExtensionControlMsg::CollectTelemetry {
                                            mut metrics_reporter,
                                        }) => {
                                            if let Ok(mut metrics) = inner.metrics.lock() {
                                                let _ = metrics.report(&mut metrics_reporter);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    };
                    let outcome = match step {
                        RefreshStep::Completed(outcome) => outcome,
                        RefreshStep::Shutdown(deadline) => {
                            return Ok(self.shutdown_terminal_state(deadline).await);
                        }
                        RefreshStep::Closed => return Ok(TerminalState::default()),
                    };

                    match &outcome {
                        Ok(value) => {
                            next_refresh = inner
                                .refresh_policy
                                .next_refresh(S::expires_on(value));
                            if !ready_signaled {
                                effect_handler.signal_ready();
                                ready_signaled = true;
                            }
                        }
                        Err(error) => {
                            inner.source.log_refresh_failure(error);
                            // Bounded exponential backoff with jitter so many
                            // per-core extensions do not stampede the source
                            // on the same cadence during an outage.
                            // The streak counter lives in `Inner` (already
                            // incremented by `refresh_once`) so the slow-path
                            // negative cache widens on the same schedule.
                            let backoff = jittered_backoff(negative_cache_window_secs(
                                self.consecutive_failures(),
                            ));
                            next_refresh = Some(tokio::time::Instant::now() + backoff);
                        }
                    }
                    if let Some(reply) = reply {
                        let _ = reply.send(outcome.map_err(|err| inner.cap_err.error(err)));
                    }
                }
            }
        }

        Ok(TerminalState::default())
    }
}
