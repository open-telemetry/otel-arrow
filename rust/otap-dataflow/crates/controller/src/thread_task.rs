// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Utilities to run a non-Send async task on a dedicated OS thread with a
//! Tokio local runtime, plus a shutdown signal.

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;
use tokio::runtime::{Builder as RtBuilder, LocalOptions};
use tokio_util::sync::CancellationToken;

use otel_arrow_dfe_telemetry::TracingSetup;

/// Tracks actual completion of detached controller workers, not lifecycle notifications.
///
/// The mutex and condition variable coordinate OS threads with controller teardown.
/// Only spawn/completion touches this state; pipeline data paths do not.
#[derive(Clone, Default)]
pub(crate) struct ThreadTracker {
    shared: Arc<(Mutex<TrackedThreads>, Condvar)>,
}

#[derive(Default)]
struct TrackedThreads {
    active: usize,
    closed: bool,
}

struct ThreadCompletion(ThreadTracker);

impl Drop for ThreadCompletion {
    fn drop(&mut self) {
        let (state, changed) = &*self.0.shared;
        let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
        state.active -= 1;
        changed.notify_all();
    }
}

impl ThreadTracker {
    /// Registers before spawning, including workers spawned by another tracked worker.
    pub(crate) fn spawn(
        &self,
        builder: thread::Builder,
        task: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<thread::JoinHandle<()>> {
        let mut state = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        if state.closed {
            return Err(std::io::Error::other("controller workers have stopped"));
        }
        state.active += 1;
        drop(state);
        let completion = ThreadCompletion(self.clone());
        builder.spawn(move || {
            task();
            drop(completion);
        })
    }

    /// Waits for worker closures (including captured-value drops) within the console budget.
    /// Closes admission atomically with observing completion or exhausting the budget.
    pub(crate) fn wait_until(&self, deadline: Instant) -> bool {
        let (state, changed) = &*self.shared;
        let mut state = state.lock().unwrap_or_else(|p| p.into_inner());
        while state.active != 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                state.closed = true;
                return false;
            }
            (state, _) = changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|p| p.into_inner());
        }
        state.closed = true;
        true
    }
}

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
                panic_message: format!("{panic:?}"),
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
    use otel_arrow_dfe_telemetry::output_service::{
        Frame, OutputSink, OutputStream, StreamHandle, StreamId,
    };
    use std::sync::mpsc;
    use std::time::Duration;

    struct CaptureSink(Arc<Mutex<Vec<u8>>>);

    impl OutputSink for CaptureSink {
        fn write_frame(&mut self, frame: &[u8]) -> std::io::Result<()> {
            self.0.lock().unwrap().extend_from_slice(frame);
            Ok(())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct LogOnDrop {
        handle: StreamHandle,
        release: mpsc::Receiver<()>,
    }

    impl Drop for LogOnDrop {
        fn drop(&mut self) {
            self.release
                .recv_timeout(Duration::from_secs(10))
                .expect("release late worker cleanup");
            self.handle
                .try_submit(Frame::line("late worker cleanup"))
                .expect("writers must still accept cleanup diagnostics");
        }
    }

    /// Scenario: a worker reports its lifecycle exit while a child still has cleanup to log.
    /// Guarantees: teardown retains the writer through both closures' final drops,
    /// drains their output, and fences new worker admission after completion.
    #[test]
    fn tracked_workers_finish_logging_before_console_shutdown() {
        let output = Arc::new(Mutex::new(Vec::new()));
        let stream = OutputStream::start(
            StreamId::Stderr,
            4,
            1024,
            true,
            Box::new(CaptureSink(Arc::clone(&output))),
        )
        .unwrap();
        let workers = ThreadTracker::default();
        let children = workers.clone();
        let (exited_tx, exited_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cleanup = LogOnDrop {
            handle: stream.handle(),
            release: release_rx,
        };
        let parent = workers
            .spawn(thread::Builder::new(), move || {
                let child = children
                    .spawn(thread::Builder::new(), move || drop(cleanup))
                    .unwrap();
                exited_tx.send(child).unwrap();
            })
            .unwrap();
        let child = exited_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        parent.join().unwrap();
        // The lifecycle notification and parent exit cannot stand in for the
        // child closure finishing its cleanup.
        assert_eq!(workers.shared.0.lock().unwrap().active, 1);
        release_tx.send(()).unwrap();
        assert!(workers.wait_until(Instant::now() + Duration::from_secs(10)));
        assert!(stream.shutdown(Duration::from_secs(10)).drained);
        child.join().unwrap();
        assert_eq!(*output.lock().unwrap(), b"late worker cleanup\n");
        assert!(workers.spawn(thread::Builder::new(), || {}).is_err());
    }

    /// Scenario: a worker is still blocked when the existing console deadline is exhausted.
    /// Guarantees: waiting reports failure without joining indefinitely, fences new work,
    /// and still permits the outstanding worker to finish and release its registration.
    #[test]
    fn tracked_worker_timeout_does_not_wait_indefinitely() {
        let workers = ThreadTracker::default();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = workers
            .spawn(thread::Builder::new(), move || {
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            })
            .unwrap();
        let completed = workers.wait_until(Instant::now());
        let refused = workers.spawn(thread::Builder::new(), || {}).is_err();
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert!(!completed);
        assert!(refused);
        assert!(workers.wait_until(Instant::now()));
    }
}
