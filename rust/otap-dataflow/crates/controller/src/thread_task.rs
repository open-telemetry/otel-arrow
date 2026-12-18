// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Utilities to run a non-Send async task on a dedicated OS thread with a
//! Tokio local runtime, plus a shutdown signal.

use std::future::Future;
use std::thread;
use tokio::runtime::{Builder as RtBuilder, LocalOptions};
use tokio_util::sync::CancellationToken;

use otel_arrow_dfe_telemetry::TracingSetup;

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
    pub fn shutdown_and_join(self) -> Result<T, crate::error::Error>
    where
        E: Into<crate::error::Error>,
    {
        self.shutdown_and_join_internal()
    }

    /// Bound the controller's wait even if a provider blocks its local executor.
    pub(crate) fn shutdown_and_join_for(
        mut self,
        timeout: std::time::Duration,
    ) -> Result<T, crate::error::Error>
    where
        E: Into<crate::error::Error>,
    {
        self.shutdown();
        let deadline = std::time::Instant::now() + timeout;
        while !self
            .join_handle
            .as_ref()
            .expect("join handle missing")
            .is_finished()
        {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                // Detach instead of joining again from Drop.
                drop(self.join_handle.take());
                return Err(crate::error::Error::PipelineRuntimeError {
                    source: std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("timed out stopping {}", self.name),
                    )
                    .into(),
                });
            };
            thread::park_timeout(remaining.min(std::time::Duration::from_millis(10)));
        }
        self.shutdown_and_join_internal()
    }

    fn shutdown_and_join_internal(mut self) -> Result<T, crate::error::Error>
    where
        E: Into<crate::error::Error>,
    {
        self.shutdown();
        match self.join_handle.take().expect("join handle missing").join() {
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
