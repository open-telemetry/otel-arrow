// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Utilities to run a non-Send async task on a dedicated OS thread with a
//! Tokio local runtime, plus a shutdown signal.

use std::future::Future;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::runtime::{Builder as RtBuilder, LocalOptions};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use otel_arrow_dfe_telemetry::TracingSetup;

// One timed join per extension supervisor. Limit outstanding joins across
// controller restarts, even if a provider never finishes native teardown.
static JOIN_SLOTS: Semaphore = Semaphore::const_new(32);

/// Handle to a task running on a dedicated thread.  This represents
/// OS thread and single-threaded async runtime, without thread
/// pinning, dedicated to things like internal metrics aggregation or
/// internal event processing.
pub struct ThreadLocalTaskHandle<T, E> {
    cancel_token: CancellationToken,
    join_handle: Option<thread::JoinHandle<Result<T, E>>>,
    name: String,
}

impl<T, E> ThreadLocalTaskHandle<T, E> {
    /// Request a graceful shutdown by cancelling the token.
    fn shutdown(&mut self) {
        self.cancel_token.cancel();
    }

    /// Request shutdown and then join, mapping errors into controller::Error.
    pub fn shutdown_and_join(mut self) -> Result<T, crate::error::Error>
    where
        E: Into<crate::error::Error>,
    {
        self.shutdown();
        let result = self.join_handle.take().expect("join handle missing").join();
        self.join_result(result)
    }

    /// Bound the controller's wait even if a provider blocks its local executor.
    pub(crate) fn shutdown_and_join_for(
        mut self,
        timeout: Duration,
    ) -> Result<T, crate::error::Error>
    where
        T: Send + 'static,
        E: Into<crate::error::Error> + Send + 'static,
    {
        let start = Instant::now();
        self.shutdown();
        // Take the raw handle before any fallible operation so even worker
        // exhaustion detaches the task instead of joining it in Drop.
        let handle = self.join_handle.take().expect("join handle missing");
        let worker_name = format!("{}-join", self.name);
        let spawn_error = |source| crate::error::Error::ThreadSpawnError {
            thread_name: worker_name.clone(),
            source,
        };
        let permit = JOIN_SLOTS.try_acquire().map_err(|_| {
            spawn_error(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "timed join worker limit reached",
            ))
        })?;
        // is_finished() can be true while native TLS destructors still block.
        // Only the worker joins; its permit survives a controller timeout.
        let (tx, rx) = mpsc::sync_channel(1);
        let _ = thread::Builder::new()
            .name(worker_name.clone())
            .spawn(move || {
                let _permit = permit;
                let _ = tx.send(handle.join());
            })
            .map_err(spawn_error)?;
        match rx.recv_timeout(timeout.saturating_sub(start.elapsed())) {
            Ok(result) => self.join_result(result),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(crate::error::Error::PipelineRuntimeError {
                    source: std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out stopping {}", self.name),
                    )
                    .into(),
                })
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(crate::error::Error::ThreadJoinPanic {
                    thread_name: worker_name,
                    panic_message: "join worker exited without reporting a result".into(),
                })
            }
        }
    }

    fn join_result(&self, result: thread::Result<Result<T, E>>) -> Result<T, crate::error::Error>
    where
        E: Into<crate::error::Error>,
    {
        match result {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => Err(e.into()),
            Err(panic) => Err(crate::error::Error::ThreadJoinPanic {
                thread_name: self.name.clone(),
                panic_message: panic
                    .downcast_ref::<&str>()
                    .map(|message| (*message).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string panic payload".into()),
            }),
        }
    }
}

impl<T, E> Drop for ThreadLocalTaskHandle<T, E> {
    #[allow(clippy::print_stderr)]
    fn drop(&mut self) {
        // Best-effort, idempotent shutdown on drop.
        self.cancel_token.cancel();

        // If we still own the join handle, attempt to join the thread.
        if let Some(handle) = self.join_handle.take() {
            match handle.join() {
                Ok(Ok(_)) => {
                    // Task completed successfully; nothing to report.
                }
                Ok(Err(_)) => {
                    // Task returned an error; can't propagate it from Drop, so just log.
                    // ToDo Replace this eprintln once we have selected a logging solution
                    eprintln!(
                        "Thread '{}' finished with an error during drop; error suppressed",
                        self.name
                    );
                }
                Err(panic) => {
                    // Don't panic in Drop; report and suppress.
                    // ToDo Replace this eprintln once we have selected a logging solution
                    eprintln!(
                        "Thread '{}' panicked during drop: {panic:?}; panic suppressed",
                        self.name
                    );
                }
            }
        }
    }
}

/// Spawn a non-Send async task on a dedicated OS thread running a Tokio local
/// runtime. Returns a handle to signal shutdown and join.
///
/// Note creates an OS thread and a single-threaded async runtime,
/// without thread pinning, dedicated to things like internal metrics
/// aggregation or internal event processing.
///
/// The `task_factory` receives a CancellationToken that is cancelled when shutdown is requested
/// and must return the async task to run. The task's `Output` is surfaced by `shutdown_and_join()`.
///
/// The tracing subscriber is set as the thread-local default before the task
/// runs, and remains active for the duration of the thread.
///
/// Contract:
/// - The task should observe the cancellation token and exit promptly when it is cancelled.
/// - `T` and `E` must be `Send + 'static` to cross the thread boundary.
pub fn spawn_thread_local_task<T, E, Fut, F>(
    thread_name: impl Into<String>,
    tracing_setup: TracingSetup,
    task_factory: F,
) -> Result<ThreadLocalTaskHandle<T, E>, crate::error::Error>
where
    T: Send + 'static,
    E: Send + 'static,
    Fut: 'static + Future<Output = Result<T, E>>,
    F: 'static + Send + FnOnce(CancellationToken) -> Fut,
{
    let name = thread_name.into();
    let name_for_thread = name.clone();
    let name_for_runtime = name.clone();
    let token = CancellationToken::new();
    let token_for_task = token.clone();

    let join_handle = thread::Builder::new()
        .name(name_for_thread)
        .spawn(move || {
            tracing_setup.with_subscriber(|| {
                let rt = RtBuilder::new_current_thread()
                    .enable_all()
                    .name(name_for_runtime)
                    .build_local(LocalOptions::default())
                    .expect("Failed to create local runtime");

                // Build the task future using the provided factory, passing the cancellation token.
                let fut = task_factory(token_for_task);
                // Run the future to completion on the local runtime and return its result to the caller.
                rt.block_on(fut)
            })
        })
        .map_err(|e| crate::error::Error::ThreadSpawnError {
            thread_name: name.clone(),
            source: e,
        })?;

    Ok(ThreadLocalTaskHandle {
        cancel_token: token,
        join_handle: Some(join_handle),
        name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::Error;
    use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
    use otel_arrow_dfe_telemetry::tracing_init::ProviderSetup;

    const GUARD: Duration = Duration::from_secs(30);

    /// Scenario: a task reports an error after observing shutdown.
    /// Guarantees: the bounded join returns the task's error, not just a completion signal.
    #[test]
    fn bounded_join_preserves_task_error() {
        let task = spawn_thread_local_task(
            "cooperative",
            TracingSetup::new(
                ProviderSetup::Noop,
                LogLevel::default(),
                crate::engine_context,
            ),
            |token| async move {
                token.cancelled().await;
                Err::<(), _>(Error::PipelineLaunchCancelled)
            },
        )
        .expect("spawn cooperative task");
        assert!(matches!(
            task.shutdown_and_join_for(GUARD),
            Err(Error::PipelineLaunchCancelled)
        ));
    }

    // Windows runs TLS destructors under the loader lock and forbids blocking there.
    /// Scenario: the task returned but its native thread-local destructor is blocked.
    /// Guarantees: the deadline expires before the destructor is released and the late result is reclaimed.
    #[cfg(not(windows))]
    #[test]
    fn bounded_join_times_out_during_native_thread_teardown() {
        struct Finalizer {
            entered: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl Drop for Finalizer {
            fn drop(&mut self) {
                let _ = self.entered.send(());
                // Tokio time cannot control native TLS. Guard against a blocking
                // join regression without panicking inside the destructor.
                let _ = self.release.recv_timeout(GUARD);
            }
        }

        thread_local! {
            static FINALIZER: std::cell::OnceCell<Finalizer> = const { std::cell::OnceCell::new() };
        }

        let (entered, blocked) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let (result, reclaimed) = mpsc::channel::<()>();
        let task = ThreadLocalTaskHandle {
            name: "blocked-tls".into(),
            cancel_token: CancellationToken::new(),
            join_handle: Some(thread::spawn(move || {
                FINALIZER.with(|slot| {
                    let _ = slot.set(Finalizer {
                        entered,
                        release: gate,
                    });
                });
                Ok::<_, Error>(result)
            })),
        };
        blocked.recv_timeout(GUARD).expect("entered TLS destructor");
        let outcome = task.shutdown_and_join_for(Duration::ZERO);
        release
            .send(())
            .expect("shutdown returned before TLS teardown");
        assert!(matches!(
            outcome,
            Err(Error::PipelineRuntimeError { source })
                if source.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::TimedOut)
        ));
        assert_eq!(
            reclaimed.recv_timeout(GUARD),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}
