// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine and group providers outlive their consumers, but not the telemetry handoff.

use super::*;
use futures_util::FutureExt;
use otel_arrow_dfe_engine::extension::scope::RunningExtensionScopeSupervisor;
use std::future::Future;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const STARTUP_WATCHDOG_SLACK: Duration = Duration::from_secs(30);

// Admission covers both the supervisor and its join worker until native join,
// including runtime and thread-local destruction, across controller restarts.
static SUPERVISOR_BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();

enum SupervisorCommand {
    DispatchFailure,
    Stop,
}

struct Supervisor {
    commands: std_mpsc::SyncSender<SupervisorCommand>,
    completion: std_mpsc::Receiver<Result<(), Error>>,
    cancel: CancellationToken,
}

impl Supervisor {
    fn spawn<F, Fut, D>(
        budget: &Arc<Semaphore>,
        tracing: TracingSetup,
        factory: F,
        dispatch: D,
    ) -> Result<Self, Error>
    where
        F: Send
            + 'static
            + FnOnce(CancellationToken, std_mpsc::SyncSender<SupervisorCommand>) -> Fut,
        Fut: Future<Output = Result<(), Error>> + 'static,
        D: FnOnce() + Send + 'static,
    {
        let permit =
            Arc::clone(budget)
                .try_acquire_owned()
                .map_err(|_| Error::ThreadSpawnError {
                    thread_name: "extension-scope-supervisor".into(),
                    source: io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "extension supervisor limit reached",
                    ),
                })?;
        // At most one failure followed by a stop. Neither notification may
        // wait on a worker that is already dispatching shutdown.
        let (commands, requests) = std_mpsc::sync_channel(2);
        let task_commands = commands.clone();
        let (started_tx, started_rx) = std_mpsc::sync_channel(0);
        let (completion_tx, completion) = std_mpsc::sync_channel(1);
        let _ = thread::Builder::new()
            .name("extension-scope-join".into())
            .spawn(move || {
                let task = match spawn_thread_local_task(
                    "extension-scope-supervisor",
                    tracing,
                    move |cancel| factory(cancel, task_commands),
                ) {
                    Ok(task) => task,
                    Err(error) => {
                        let _ = started_tx.send(Err(error));
                        return;
                    }
                };
                // If startup timed out, dropping the task cancels and joins it
                // on this worker, still under the reservation.
                if started_tx.send(Ok(task.cancellation_token())).is_err() {
                    return;
                }
                let mut dispatch = Some(dispatch);
                let mut dispatch_panic = None;
                while let Ok(command) = requests.recv() {
                    match command {
                        SupervisorCommand::DispatchFailure => {
                            if let Some(dispatch) = dispatch.take()
                                && let Err(panic) = catch_unwind(AssertUnwindSafe(dispatch))
                            {
                                dispatch_panic = Some(panic);
                            }
                        }
                        SupervisorCommand::Stop => break,
                    }
                }
                let result = match (task.shutdown_and_join(), dispatch_panic) {
                    (Ok(()), Some(panic)) => Err(Error::ThreadJoinPanic {
                        thread_name: "extension-scope-join".into(),
                        panic_message: state::panic_payload_message(&*panic),
                    }),
                    (result, _) => result,
                };
                drop(permit);
                let _ = completion_tx.send(result);
            })
            .map_err(|source| Error::ThreadSpawnError {
                thread_name: "extension-scope-join".into(),
                source,
            })?;
        let cancel = started_rx
            .recv_timeout(STARTUP_WATCHDOG_SLACK)
            .map_err(|error| {
                scope_error(format!(
                    "shared extension supervisor startup failed: {error}"
                ))
            })??;
        Ok(Self {
            commands,
            completion,
            cancel,
        })
    }

    fn request_stop(&self) {
        self.cancel.cancel();
        let _ = self.commands.try_send(SupervisorCommand::Stop);
    }

    fn stop(&self, timeout: Duration) -> Result<(), Error> {
        self.request_stop();
        match self.completion.recv_timeout(timeout) {
            Ok(result) => result,
            Err(std_mpsc::RecvTimeoutError::Timeout) => Err(scope_error(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out stopping extension-scope-supervisor",
            ))),
            Err(std_mpsc::RecvTimeoutError::Disconnected) => Err(scope_error(
                "extension scope join worker exited without reporting a result",
            )),
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.request_stop();
    }
}

pub(crate) struct ExtensionScopes<'a, PData>
where
    PData: 'static
        + Clone
        + Send
        + Sync
        + std::fmt::Debug
        + ReceivedAtNode
        + Unwindable
        + FlowMetricHook,
{
    runtime: &'a Arc<ControllerRuntime<PData>>,
    supervisor: Option<Supervisor>,
    telemetry: Option<ControllerTelemetryGuard<'a, PData>>,
}

fn scope_error(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::PipelineRuntimeError {
        source: source.into(),
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControllerRuntime<PData>
{
    pub(crate) fn extension_scopes<'a>(
        self: &'a Arc<Self>,
        telemetry: ControllerTelemetryGuard<'a, PData>,
    ) -> ExtensionScopes<'a, PData> {
        ExtensionScopes {
            runtime: self,
            supervisor: None,
            telemetry: Some(telemetry),
        }
    }

    fn fail_extension_scope(
        self: &Arc<Self>,
        message: String,
        commands: &std_mpsc::SyncSender<SupervisorCommand>,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let _ = state.first_error.get_or_insert(message);
        let dispatch = !state.global_shutdown_requested;
        state.global_shutdown_requested = true;
        let _ = state
            .global_shutdown_deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
        state.instance_wait_released = true;
        self.state_changed.notify_all();
        drop(state);

        // The reserved join worker dispatches independently of this local
        // runtime's blocking pool and can wait for cancelled recoveries.
        if dispatch {
            let _ = commands.try_send(SupervisorCommand::DispatchFailure);
        }
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ExtensionScopes<'_, PData>
{
    pub(crate) fn start(&mut self, config: &OtelDataflowSpec) -> Result<(), Error> {
        if config.extensions.is_empty()
            && config
                .groups
                .values()
                .all(|group| group.extensions.is_empty())
        {
            return Ok(());
        }

        // The factories and provider futures stay on one local runtime. Only the
        // immutable shared capability catalog crosses into pipeline threads.
        let config = config.clone();
        let runtime = Arc::clone(self.runtime);
        let dispatch_runtime = Arc::clone(self.runtime);
        let (budget_tx, budget_rx) = std_mpsc::sync_channel(1);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        self.supervisor = Some(Supervisor::spawn(
            SUPERVISOR_BUDGET.get_or_init(|| Arc::new(Semaphore::new(32))),
            runtime.engine_tracing_setup.clone(),
            move |cancel, commands| async move {
                let prepared = runtime
                    .pipeline_factory
                    .prepare_extension_scope_hosts(
                        &config,
                        &runtime.controller_context,
                        runtime.metrics_reporter.clone(),
                        runtime.extension_scope_registry.clone(),
                    )
                    .map_err(scope_error)?;
                drop(config);
                if budget_tx.send(prepared.readiness_budget()).is_err() {
                    return Ok(());
                }
                let Some(running) = prepared
                    .start_with_shutdown(cancel.cancelled())
                    .await
                    .map_err(scope_error)?
                else {
                    return Ok(());
                };
                if ready_tx.send(()).is_err() {
                    return running.shutdown().await.map_err(scope_error);
                }
                let run = running.run(cancel.cancelled_owned(), |error| {
                    runtime.fail_extension_scope(error, &commands);
                });
                match AssertUnwindSafe(run).catch_unwind().await {
                    Ok(result) => result.map_err(scope_error),
                    Err(payload) => {
                        runtime.fail_extension_scope(
                            "extension scope supervisor panicked".into(),
                            &commands,
                        );
                        std::panic::resume_unwind(payload);
                    }
                }
            },
            move || {
                let _ = dispatch_runtime.request_shutdown_all(10);
            },
        )?);
        // Bound a blocked factory or executor without shortening provider timeouts.
        let startup = budget_rx
            .recv_timeout(STARTUP_WATCHDOG_SLACK)
            .and_then(|budget| {
                ready_rx.recv_timeout(budget.saturating_add(STARTUP_WATCHDOG_SLACK))
            });
        if let Err(error) = startup {
            self.stop_providers()?;
            return Err(scope_error(format!(
                "shared extension startup failed: {error}"
            )));
        }
        Ok(())
    }

    pub(crate) fn drain_consumers(&self) {
        if self.supervisor.is_some() {
            // Fence live launches even in automatic mode and on partial bootstrap.
            // A full control queue is retried by the shutdown coordinator.
            let _ = self.runtime.request_shutdown_all(10);
            self.runtime.wait_until_all_producer_instances_exit();
        }
    }

    fn stop_providers(&mut self) -> Result<(), Error> {
        let Some(supervisor) = self.supervisor.take() else {
            return Ok(());
        };
        supervisor.stop(RunningExtensionScopeSupervisor::SHUTDOWN_TIMEOUT + Duration::from_secs(1))
    }

    pub(crate) fn shutdown(mut self) -> Result<(), Error> {
        let result = self.stop_providers();
        drop(self.telemetry.take());
        result
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> Drop for ExtensionScopes<'_, PData>
{
    fn drop(&mut self) {
        if self.telemetry.is_none() {
            return;
        }
        // An early startup return skips normal teardown. Keep the original error
        // and drain any already-launched consumers before dropping the providers.
        self.drain_consumers();
        let _ = self.stop_providers();
        drop(self.telemetry.take());
        let _ = self.runtime.wait_for_global_shutdown_completion();
        let _ = self.runtime.request_shutdown_all(10);
        let _ = self.runtime.wait_for_global_shutdown_completion();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
    use otel_arrow_dfe_telemetry::tracing_init::ProviderSetup;

    const GUARD: Duration = Duration::from_secs(30);

    fn tracing() -> TracingSetup {
        TracingSetup::new(ProviderSetup::Noop, LogLevel::default(), engine_context)
    }

    struct Release(Vec<std_mpsc::Sender<()>>);

    impl Drop for Release {
        fn drop(&mut self) {
            for sender in self.0.drain(..) {
                let _ = sender.send(());
            }
        }
    }

    /// Scenario: a startup and a teardown remain blocked after shutdown is requested.
    /// Guarantees: repeated starts are rejected until both supervisors have actually joined.
    #[test]
    fn supervisor_budget_bounds_abandoned_teardowns() {
        let budget = Arc::new(Semaphore::new(2));
        let mut release = Release(Vec::new());
        let mut supervisors = Vec::new();
        for startup in [true, false] {
            let (entered, waiting) = std_mpsc::channel();
            let (unblock, gate) = std_mpsc::channel();
            release.0.push(unblock);
            let supervisor = Supervisor::spawn(
                &budget,
                tracing(),
                move |cancel, _| async move {
                    if !startup {
                        cancel.cancelled().await;
                    }
                    let _ = entered.send(());
                    gate.recv_timeout(GUARD)
                        .expect("release blocked supervisor");
                    if startup {
                        Err(Error::PipelineLaunchCancelled)
                    } else {
                        Ok(())
                    }
                },
                || {},
            )
            .expect("reserve supervisor");
            assert!(supervisor.stop(Duration::ZERO).is_err());
            waiting.recv_timeout(GUARD).expect("supervisor blocked");
            assert!(supervisor.stop(Duration::ZERO).is_err());
            supervisors.push(supervisor);
        }
        for _ in 0..3 {
            assert!(matches!(
                Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {}),
                Err(Error::ThreadSpawnError { source, .. })
                    if source.kind() == io::ErrorKind::WouldBlock
            ));
        }
        for (index, (supervisor, unblock)) in
            supervisors.iter().zip(release.0.drain(..)).enumerate()
        {
            unblock.send(()).expect("release supervisor");
            let result = supervisor.stop(GUARD);
            if index == 0 {
                assert!(matches!(result, Err(Error::PipelineLaunchCancelled)));
            } else {
                result.expect("join released supervisor");
            }
        }
        let supervisor = Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {})
            .expect("completed supervisors release their reservations");
        supervisor.stop(GUARD).expect("join replacement");
    }

    // Blocking in a TLS destructor is not permitted on Windows.
    /// Scenario: a supervisor returns but its native thread-local destructor remains blocked.
    /// Guarantees: admission stays closed until the destructor and native join finish.
    #[cfg(not(windows))]
    #[test]
    fn supervisor_budget_covers_native_thread_destruction() {
        struct Finalizer {
            entered: std_mpsc::Sender<()>,
            release: std_mpsc::Receiver<()>,
        }
        impl Drop for Finalizer {
            fn drop(&mut self) {
                let _ = self.entered.send(());
                let _ = self.release.recv_timeout(GUARD);
            }
        }
        thread_local! {
            static FINALIZER: std::cell::OnceCell<Finalizer> = const { std::cell::OnceCell::new() };
        }

        let budget = Arc::new(Semaphore::new(1));
        let (entered, waiting) = std_mpsc::channel();
        let (unblock, gate) = std_mpsc::channel();
        let mut release = Release(vec![unblock]);
        let supervisor = Supervisor::spawn(
            &budget,
            tracing(),
            move |_, _| async move {
                FINALIZER.with(|slot| {
                    let _ = slot.set(Finalizer {
                        entered,
                        release: gate,
                    });
                });
                Ok(())
            },
            || {},
        )
        .expect("spawn supervisor");
        waiting.recv_timeout(GUARD).expect("TLS destructor entered");
        assert!(supervisor.stop(Duration::ZERO).is_err());
        assert!(Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {}).is_err());
        release.0.pop().expect("release sender").send(()).unwrap();
        supervisor.stop(GUARD).expect("native join completed");
        let next = Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {})
            .expect("native join released reservation");
        next.stop(GUARD).expect("join replacement");
    }

    /// Scenario: failure dispatch is requested while the provider executor is blocked.
    /// Guarantees: the reserved worker dispatches shutdown without that executor or its blocking pool.
    #[test]
    fn failure_dispatch_is_independent_of_provider_executor() {
        let budget = Arc::new(Semaphore::new(1));
        let (entered, waiting) = std_mpsc::channel();
        let (unblock, gate) = std_mpsc::channel();
        let mut release = Release(vec![unblock]);
        let (dispatched, dispatch_received) = std_mpsc::channel();
        let supervisor = Supervisor::spawn(
            &budget,
            tracing(),
            move |_, commands| async move {
                commands.send(SupervisorCommand::DispatchFailure).unwrap();
                entered.send(()).unwrap();
                gate.recv_timeout(GUARD).expect("release provider executor");
                Ok(())
            },
            move || {
                dispatched.send(()).unwrap();
            },
        )
        .expect("spawn supervisor");
        waiting
            .recv_timeout(GUARD)
            .expect("provider executor blocked");
        dispatch_received
            .recv_timeout(GUARD)
            .expect("failure dispatch independent of executor");
        release.0.pop().unwrap().send(()).unwrap();
        supervisor.stop(GUARD).expect("join supervisor");
    }

    /// Scenario: shutdown is requested while failure dispatch is still waiting on controller work.
    /// Guarantees: provider cancellation does not wait for the dispatch worker to become available.
    #[test]
    fn shutdown_cancels_provider_while_dispatch_is_blocked() {
        let budget = Arc::new(Semaphore::new(1));
        let (entered, waiting) = std_mpsc::channel();
        let (unblock, gate) = std_mpsc::channel();
        let mut release = Release(vec![unblock]);
        let (cancelled, cancellation_received) = std_mpsc::channel();
        let supervisor = Supervisor::spawn(
            &budget,
            tracing(),
            move |cancel, commands| async move {
                commands.send(SupervisorCommand::DispatchFailure).unwrap();
                cancel.cancelled().await;
                cancelled.send(()).unwrap();
                Ok(())
            },
            move || {
                entered.send(()).unwrap();
                gate.recv_timeout(GUARD).expect("release failure dispatch");
            },
        )
        .expect("spawn supervisor");
        waiting.recv_timeout(GUARD).expect("dispatch blocked");
        assert!(supervisor.stop(Duration::ZERO).is_err());
        cancellation_received
            .recv_timeout(GUARD)
            .expect("provider observed cancellation during dispatch");
        release.0.pop().unwrap().send(()).unwrap();
        supervisor.stop(GUARD).expect("join supervisor");
    }

    /// Scenario: a shared extension supervisor panics on its dedicated thread.
    /// Guarantees: shutdown reports the original panic and releases its admission reservation.
    #[test]
    fn supervisor_panic_is_reported_and_releases_budget() {
        let budget = Arc::new(Semaphore::new(1));
        let (entered, waiting) = std_mpsc::channel();
        let supervisor = Supervisor::spawn(
            &budget,
            tracing(),
            move |_, _| async move {
                entered.send(()).unwrap();
                panic!("injected supervisor panic");
            },
            || {},
        )
        .expect("spawn supervisor");
        waiting.recv_timeout(GUARD).expect("supervisor started");
        assert!(matches!(
            supervisor.stop(GUARD),
            Err(Error::ThreadJoinPanic { panic_message, .. })
                if panic_message.contains("injected supervisor panic")
        ));
        let next = Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {})
            .expect("panic joined and released reservation");
        next.stop(GUARD).expect("join replacement");
    }

    /// Scenario: the controller's provider-failure dispatch panics.
    /// Guarantees: the worker waits for consumer drain before joining providers and reporting the panic.
    #[test]
    fn failure_dispatch_panic_preserves_ordered_shutdown() {
        let budget = Arc::new(Semaphore::new(1));
        let (dispatching, waiting) = std_mpsc::channel();
        let supervisor = Supervisor::spawn(
            &budget,
            tracing(),
            move |cancel, commands| async move {
                commands.send(SupervisorCommand::DispatchFailure).unwrap();
                cancel.cancelled().await;
                Ok(())
            },
            move || {
                dispatching.send(()).unwrap();
                panic!("injected dispatch panic")
            },
        )
        .expect("spawn supervisor");
        waiting.recv_timeout(GUARD).expect("dispatch started");
        assert!(matches!(
            supervisor.stop(GUARD),
            Err(Error::ThreadJoinPanic { panic_message, .. })
                if panic_message.contains("injected dispatch panic")
        ));
        let next = Supervisor::spawn(&budget, tracing(), |_, _| async { Ok(()) }, || {})
            .expect("panic joined and released reservation");
        next.stop(GUARD).expect("join replacement");
    }
}
