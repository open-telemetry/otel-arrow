// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Engine and group providers outlive their consumers, but not the telemetry handoff.

use super::*;
use futures_util::FutureExt;
use otel_arrow_dfe_engine::extension::scope::RunningExtensionScopeSupervisor;

const STARTUP_WATCHDOG_SLACK: Duration = Duration::from_secs(30);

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
    supervisor: Option<ThreadLocalTaskHandle<(), Error>>,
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

    fn fail_extension_scope(self: &Arc<Self>, message: String) {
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

        // Bootstrap can still be waiting for coordinator readiness. Dispatch on
        // the first failure without making healthy providers on this executor
        // wait for cancelled recovery workers. The runtime owns the blocking task.
        if dispatch {
            let runtime = Arc::clone(self);
            drop(tokio::task::spawn_blocking(move || {
                let _ = runtime.request_shutdown_all(10);
            }));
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
        let (budget_tx, budget_rx) = std_mpsc::sync_channel(1);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        self.supervisor = Some(spawn_thread_local_task(
            "extension-scope-supervisor",
            runtime.engine_tracing_setup.clone(),
            move |cancel| async move {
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
                    runtime.fail_extension_scope(error);
                });
                match AssertUnwindSafe(run).catch_unwind().await {
                    Ok(result) => result.map_err(scope_error),
                    Err(payload) => {
                        runtime.fail_extension_scope("extension scope supervisor panicked".into());
                        std::panic::resume_unwind(payload);
                    }
                }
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
        supervisor.shutdown_and_join_for(
            RunningExtensionScopeSupervisor::SHUTDOWN_TIMEOUT + Duration::from_secs(1),
        )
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
