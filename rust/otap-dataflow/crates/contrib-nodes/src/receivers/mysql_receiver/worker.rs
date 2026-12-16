// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! MySQL-specific containment for driver-spawned cleanup, not a connection factory.

use futures::future::LocalBoxFuture;
use mysql_async::Conn;
use std::{future::Future, thread::JoinHandle, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::Instant,
};

// No idle expiry: the pinned Windows/Linux condvar implementations interpret
// MAX as an infinite wait, still woken by runtime shutdown. Requalify on upgrades.
const BLOCKING_THREAD_KEEP_ALIVE: Duration = Duration::MAX;

/// Redacted worker failures. None is evidence that resource cleanup completed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlWorkerError {
    /// The operation was cancelled; retain the worker until shutdown succeeds.
    #[error("mysql: operation cancelled")]
    Cancelled,
    /// The operation exhausted its total budget.
    #[error("mysql: operation deadline exceeded")]
    Deadline,
    /// A budget was outside the validated connection/query timeout range.
    #[error("mysql: operation timeout must be between 1ms and 5min")]
    Budget,
    /// A retiring worker cannot accept more work.
    #[error("mysql: worker retired; resource completion must precede replacement")]
    Retired,
    /// The bounded request channel could not accept work.
    #[error("mysql: worker request unavailable")]
    Submission,
    /// The operating system could not start the worker.
    #[error("mysql: failed to start session worker")]
    Startup,
    /// The worker did not positively confirm disposal of all owned resources.
    #[error("mysql: worker resource completion unconfirmed")]
    Completion,
}

// Watch channels cross only the pipeline/owned-worker boundary. They provide a
// latched request plus wakeup without a missed-notification window.
#[derive(Clone)]
struct Stop(watch::Sender<bool>);

impl Stop {
    fn new() -> Self {
        Self(watch::channel(false).0)
    }

    fn request(&self) {
        let _ = self.0.send_replace(true);
    }

    fn requested(&self) -> bool {
        *self.0.borrow()
    }

    async fn wait(&self) {
        let mut receiver = self.0.subscribe();
        // This borrowed Stop retains a sender for the entire wait.
        let _ = receiver.wait_for(|requested| *requested).await;
    }
}

/// One non-resettable cancellation scope and absolute deadline, including connect.
///
/// Create a fresh scope before local credential retrieval. `wait` deliberately
/// accepts !Send futures; only an acquired credential snapshot crosses to work.
#[derive(Clone)]
pub struct MySqlOperation {
    stop: Stop,
    deadline: Instant,
}

impl MySqlOperation {
    /// Starts the total budget now, not when a worker eventually receives a job.
    pub fn new(timeout: Duration) -> Result<Self, MySqlWorkerError> {
        if !(Duration::from_millis(1)..=Duration::from_secs(300)).contains(&timeout) {
            return Err(MySqlWorkerError::Budget);
        }
        Ok(Self {
            stop: Stop::new(),
            deadline: Instant::now() + timeout,
        })
    }

    /// Requests cancellation, including before the operation's first poll.
    pub fn cancel(&self) {
        self.stop.request();
    }

    pub(super) const fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) fn with_deadline(&self, deadline: Instant) -> Self {
        Self {
            stop: self.stop.clone(),
            deadline: self.deadline.min(deadline),
        }
    }

    fn check(&self) -> Result<(), MySqlWorkerError> {
        if self.stop.requested() {
            Err(MySqlWorkerError::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(MySqlWorkerError::Deadline)
        } else {
            Ok(())
        }
    }

    pub(super) fn remaining(&self) -> Result<Duration, MySqlWorkerError> {
        self.check()?;
        Ok(self.deadline.saturating_duration_since(Instant::now()))
    }

    /// Waits locally within this scope; errors do not imply worker completion.
    pub async fn wait<T, E: From<MySqlWorkerError>>(
        &self,
        future: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        self.check()?;
        let result = tokio::select! {
            biased;
            _ = self.stop.wait() => Err(MySqlWorkerError::Cancelled.into()),
            _ = tokio::time::sleep_until(self.deadline) => Err(MySqlWorkerError::Deadline.into()),
            result = future => result,
        };
        self.check()?;
        result
    }
}

type Job = Box<dyn for<'a> FnOnce(&'a mut Option<Conn>) -> LocalBoxFuture<'a, ()> + Send + 'static>;

struct RetireOnDrop(Option<Stop>);

impl Drop for RetireOnDrop {
    fn drop(&mut self) {
        if let Some(stop) = &self.0 {
            stop.request();
        }
    }
}

/// One session thread/runtime, one join supervisor, and a capacity-one queue.
///
/// Unlike Oracle's synchronous NativeWorker, MySQL must also contain tasks
/// spawned by Conn::drop. No driver object or future may leave this boundary.
/// Callers must retain this owner after cancellation or a timed-out shutdown;
/// only successful `shutdown` permits replacement or source-lease release.
#[must_use = "retain the MySQL worker until shutdown positively confirms cleanup"]
pub(super) struct MySqlWorker {
    jobs: Option<mpsc::Sender<Job>>,
    stop: Stop,
    exited: Option<oneshot::Receiver<Result<(), MySqlWorkerError>>>,
    thread: Option<JoinHandle<()>>,
    completed: bool,
}

impl MySqlWorker {
    /// Creates an empty worker. This does not connect or validate a MySQL server.
    pub(super) fn new() -> Result<Self, MySqlWorkerError> {
        Self::spawn_with(session_thread)
    }

    fn spawn_with(
        session: impl FnOnce(mpsc::Receiver<Job>, Stop) -> Result<(), MySqlWorkerError> + Send + 'static,
    ) -> Result<Self, MySqlWorkerError> {
        let (jobs, requests) = mpsc::channel::<Job>(1);
        let (exit, exited) = oneshot::channel();
        let stop = Stop::new();
        let stopping = stop.clone();
        let thread = std::thread::Builder::new()
            .name("mysql-join".into())
            .spawn(move || {
                // Native thread-local destructors may outlive Runtime Drop AND
                // JoinHandle::is_finished(). Only this supervisor joins driver
                // work. It never enters the runtime or executes callbacks.
                let result = std::thread::Builder::new()
                    .name("mysql-session".into())
                    .spawn(move || session(requests, stopping))
                    .map_err(|_| MySqlWorkerError::Startup)
                    .and_then(|thread| thread.join().map_err(|_| MySqlWorkerError::Completion)?);
                let _ = exit.send(result);
            })
            .map_err(|_| MySqlWorkerError::Startup)?;
        Ok(Self {
            jobs: Some(jobs),
            stop,
            exited: Some(exited),
            thread: Some(thread),
            completed: false,
        })
    }

    /// Runs one setup/prepared-query callback with worker-owned connection state.
    ///
    /// The closure and bounded, normalized reply cross the thread boundary and
    /// therefore require Send; the future constructed ON the worker stays local.
    /// Do not capture/return a Conn, statement, stream, provider, or raw error.
    /// Drain all results before reporting success. After submission, every error,
    /// cancellation, or dropped in-flight wait permanently retires this worker.
    pub(super) async fn run<T: Send + 'static, E: From<MySqlWorkerError> + Send + 'static>(
        &mut self,
        operation: &MySqlOperation,
        callback: impl for<'a> FnOnce(&'a mut Option<Conn>) -> LocalBoxFuture<'a, Result<T, E>>
        + Send
        + 'static,
    ) -> Result<T, E> {
        if self.stop.requested() {
            return Err(MySqlWorkerError::Retired.into());
        }
        operation.check()?;
        let (mut response, result) = oneshot::channel();
        let scope = operation.clone();
        let stopping = self.stop.clone();
        let job: Job = Box::new(move |connection| {
            Box::pin(async move {
                let outcome = tokio::select! {
                    biased;
                    _ = stopping.wait() => Err(MySqlWorkerError::Retired.into()),
                    _ = response.closed() => Err(MySqlWorkerError::Cancelled.into()),
                    outcome = scope.wait(async { callback(connection).await }) => outcome,
                };
                if outcome.is_err() {
                    stopping.request();
                }
                let _ = response.send(outcome);
            })
        });
        let mut guard = RetireOnDrop(Some(self.stop.clone()));
        self.jobs
            .as_ref()
            .ok_or(MySqlWorkerError::Retired)?
            .try_send(job)
            .map_err(|_| MySqlWorkerError::Submission)?;
        let outcome = operation
            .wait(async { result.await.map_err(|_| MySqlWorkerError::Completion)? })
            .await;
        if outcome.is_ok() {
            guard.0 = None;
        }
        outcome
    }

    /// Closes admission and requests retirement without claiming any completion.
    pub(super) fn retire(&mut self) {
        self.stop.request();
        drop(self.jobs.take());
    }

    /// Confirms runtime disposal and the off-pipeline join of the session thread.
    ///
    /// Cancellation-safe: timing out this borrowed wait retains the receiver
    /// and thread handle. A disconnected completion channel or session panic
    /// remains an error on every subsequent call, whereas a pre-runtime
    /// startup failure confirms that no session resources remain. Native
    /// DNS/blocking work may withhold completion indefinitely; the source must
    /// remain retained and cannot reconnect.
    pub(super) async fn shutdown(&mut self) -> Result<(), MySqlWorkerError> {
        self.retire();
        if self.completed {
            return Ok(());
        }
        let result = self
            .exited
            .as_mut()
            .ok_or(MySqlWorkerError::Completion)?
            .await;
        self.exited = None;
        match result {
            Ok(Ok(())) | Ok(Err(MySqlWorkerError::Startup)) => {}
            Ok(Err(_)) | Err(_) => return Err(MySqlWorkerError::Completion),
        }
        if self.thread.take().is_none() {
            return Err(MySqlWorkerError::Completion);
        }
        // The supervisor sends completion as its final action after joining
        // the session thread and never installs runtime/driver destructors of
        // its own. Detach its handle rather than blocking the async pipeline.
        self.completed = true;
        Ok(())
    }
}

fn session_thread(requests: mpsc::Receiver<Job>, stop: Stop) -> Result<(), MySqlWorkerError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        // Tokio stops counting an idle-expired thread before thread-local
        // destruction ends. Pin its lifetime, not just the active-pool count.
        .thread_keep_alive(BLOCKING_THREAD_KEEP_ALIVE)
        .build()
        .map_err(|_| MySqlWorkerError::Startup)?;
    {
        // Keep destruction (also during unwinding) entered into this runtime so
        // Conn::drop cannot spawn onto the pipeline or the join supervisor.
        let _entered = runtime.enter();
        let mut requests = requests;
        let mut connection = None;
        runtime.block_on(async {
            loop {
                let job = tokio::select! {
                    biased;
                    _ = stop.wait() => break,
                    job = requests.recv() => match job {
                        Some(job) => job,
                        None => break,
                    },
                };
                job(&mut connection).await;
            }
        });
        drop(connection);
        drop(requests);
    }
    // Normal Drop waits for blocking work too, OFF the pipeline.
    // Never replace this with shutdown_timeout/shutdown_background.
    drop(runtime);
    Ok(())
}

impl Drop for MySqlWorker {
    fn drop(&mut self) {
        self.retire();
        if !self.completed {
            otel_arrow_dfe_telemetry::otel_error!(
                "mysql.worker.owner_dropped",
                message = "MySQL worker owner dropped without confirmed resource completion"
            );
        }
        // Never block a pipeline destructor. Dropping this owner is NOT a
        // supported shutdown path; the shared source must retain it instead.
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
pub(super) mod tests;
