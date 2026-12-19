// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Runtime-instance launch, shutdown, and exit reporting.
//!
//! This module owns the boundary between controller state and actual pipeline
//! threads. It registers launched instances, reconciles early exits, sends
//! shutdown control messages, waits for readiness/exit transitions, and exposes
//! global runtime shutdown/error helpers used by controller teardown. Automatic
//! recovery is scoped to one logical core: it fences one worker per core, gives
//! every replacement a pipeline-wide unique generation, and yields to explicit
//! rollout or shutdown operations.

use super::*;

const COORDINATOR_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const COORDINATOR_REDELIVERY_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct CoordinatorShutdown {
    owner: std::sync::Weak<state::DeploymentCoordinators>,
    key: DeployedPipelineKey,
    sender: Arc<dyn PipelineAdminSender>,
    deadline: Instant,
    reason: String,
}

enum RecoveryReadyError {
    Cancelled,
    Failed(String),
}

enum ShutdownDispatch {
    Complete,
    AwaitExit,
}

/// Roll back admission if coordinator setup or thread creation fails or unwinds.
struct UnspawnedLaunch<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> UnspawnedLaunch<F> {
    fn spawned(mut self) {
        _ = self.0.take();
    }
}

impl<F: FnOnce()> Drop for UnspawnedLaunch<F> {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort();
        }
    }
}

struct RuntimeRecoveryAttempt {
    attempt: usize,
    target_key: DeployedPipelineKey,
    deployment: LogicalPipelineDeployment,
    backoff: Duration,
}

enum RuntimeRecoveryAttemptDecision {
    Cancelled,
    Exhausted,
    Attempt(Box<RuntimeRecoveryAttempt>),
}

/// Formats a deployed instance compactly for aggregated operator errors.
fn deployed_instance_label(deployed_key: &DeployedPipelineKey) -> String {
    format!(
        "{}:{} core={} generation={}",
        deployed_key.pipeline_group_id.as_ref(),
        deployed_key.pipeline_id.as_ref(),
        deployed_key.core_id,
        deployed_key.deployment_generation
    )
}

/// Computes capped exponential backoff for a one-based restart attempt.
///
/// Saturating arithmetic keeps even a corrupted or extreme attempt count from
/// wrapping into a short retry delay.
fn runtime_recovery_backoff(policy: &RuntimeRecoveryPolicy, attempt: usize) -> Duration {
    let exponent = attempt.saturating_sub(1).min(u32::MAX as usize) as u32;
    let multiplier = 2_u32.checked_pow(exponent).unwrap_or(u32::MAX);
    policy
        .initial_backoff
        .checked_mul(multiplier)
        .unwrap_or(policy.max_backoff)
        .min(policy.max_backoff)
}

/// Returns whether a ready replacement ran long enough to earn a fresh budget.
///
/// The reset is evaluated lazily on the next failure, avoiding a timer whose
/// only purpose would be to mutate an otherwise idle recovery record.
fn runtime_recovery_streak_expired(
    ready_since: Option<Instant>,
    reset_after: Duration,
    now: Instant,
) -> bool {
    ready_since.is_some_and(|ready_since| now.saturating_duration_since(ready_since) >= reset_after)
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControllerRuntime<PData>
{
    fn quiesce_work_coordinators(&self, key: Option<&PipelineKey>) {
        let deployments: Vec<_> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match key {
                Some(key) => state
                    .coordinator_deployment(key)
                    .cloned()
                    .into_iter()
                    .collect(),
                // Observability keeps serving until the global shutdown's second phase.
                None => state.logical_pipelines.values().cloned().collect(),
            }
        };
        for deployment in deployments {
            if let Some(Ok(hosts)) = deployment.work_coordinators.hosts.get() {
                hosts.bindings.begin_shutdown();
            }
        }
    }

    pub(crate) fn shutdown_work_coordinators(&self) -> Result<(), Error> {
        let deployments: Vec<_> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .logical_pipelines
                .values()
                .chain(&state.observability_deployment)
                .cloned()
                .collect()
        };
        let mut first = None;
        let deadline = Instant::now() + work_coordinator::SHUTDOWN_TIMEOUT;
        for deployment in deployments {
            if let Some(Ok(hosts)) = deployment.work_coordinators.hosts.get()
                && let Err(error) = hosts.shutdown_until(deadline)
            {
                let _ = first.get_or_insert(error);
            }
        }
        first.map_or(Ok(()), Err)
    }

    /// Launches one pipeline OS thread and wires its terminal exit back into the controller.
    ///
    /// The deployment supplies all pipeline-wide configuration. Core id, runtime generation,
    /// thread id, and internal telemetry remain per-instance launch properties.
    /// The spawned thread receives only a weak reference to the controller runtime so it can
    /// report its exit without extending the runtime's lifetime during shutdown.
    pub(crate) fn launch_pipeline_thread(
        self: &Arc<Self>,
        deployment: &LogicalPipelineDeployment,
        core_id: usize,
        deployment_generation: u64,
        tracing_setup: TracingSetup,
        launch: PipelineLaunch,
    ) -> Result<LaunchedPipelineThread<PData>, Error> {
        let core_placement =
            deployment
                .core(core_id)
                .ok_or_else(|| Error::PipelineRuntimeError {
                    source: Box::new(io::Error::other(format!(
                        "core {core_id} is not present in resolved placement for {}:{}",
                        deployment.resolved.pipeline_group_id.as_ref(),
                        deployment.resolved.pipeline_id.as_ref()
                    ))),
                })?;
        let pipeline_key = DeployedPipelineKey {
            pipeline_group_id: deployment.resolved.pipeline_group_id.clone(),
            pipeline_id: deployment.resolved.pipeline_id.clone(),
            core_id,
            deployment_generation,
        };
        let thread_id = if matches!(launch, PipelineLaunch::Observability(..)) {
            OBSERVABILITY_THREAD_ID
        } else {
            self.next_thread_id()
        };
        let topic_set = Controller::<PData>::build_pipeline_topic_set(
            &self.declared_topics,
            &deployment.resolved.topic_scope,
            &pipeline_key.pipeline_group_id,
            &pipeline_key.pipeline_id,
            pipeline_key.core_id,
        )?;
        let context_bindings = Arc::clone(&deployment.context_bindings);
        let startup_ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.reserve_instance_launch(
            &pipeline_key,
            Arc::clone(&context_bindings),
            Arc::clone(&startup_ready),
        )?;
        let reservation = UnspawnedLaunch(Some(|| self.abort_instance_launch(&pipeline_key)));
        if deployment.resolved.role == ResolvedPipelineRole::ObservabilityInternal {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .observability_deployment = Some(deployment.clone());
        }
        let coordinators = deployment
            .work_coordinators
            .hosts
            .get_or_init(|| {
                let runtime = Arc::downgrade(self);
                let owner = Arc::downgrade(&deployment.work_coordinators);
                let key = PipelineKey::new(
                    deployment.resolved.pipeline_group_id.clone(),
                    deployment.resolved.pipeline_id.clone(),
                );
                let generation = deployment.baseline_generation;
                work_coordinator::PipelineCoordinators::start(
                    self.pipeline_factory,
                    &deployment.resolved.pipeline,
                    deployment.resolved.pipeline_group_id.clone(),
                    deployment.resolved.pipeline_id.clone(),
                    generation,
                    deployment
                        .placement
                        .cores
                        .iter()
                        .map(|core| core.core_id.id),
                    Arc::clone(&self.work_coordinator_budget),
                    tracing_setup.clone(),
                    Arc::new(move |error| {
                        if let (Some(runtime), Some(owner)) = (runtime.upgrade(), owner.upgrade()) {
                            runtime.fail_coordinated_deployment(&key, generation, &owner, error);
                        }
                    }),
                )
            })
            .as_ref()
            .map_err(|error| Error::PipelineRuntimeError {
                source: Box::new(io::Error::other(error.clone())),
            })?;
        if let Some(error) = deployment.work_coordinators.failure.get() {
            coordinators.bindings.stop();
            return Err(Error::PipelineRuntimeError {
                source: Box::new(io::Error::other(error.clone())),
            });
        }
        let mut pipeline_ctx = self.controller_context.pipeline_context_with_placement(
            pipeline_key.pipeline_group_id.clone(),
            pipeline_key.pipeline_id.clone(),
            pipeline_key.core_id,
            deployment.placement.core_count(),
            thread_id,
            pipeline_key.deployment_generation,
            core_placement.numa_node_id,
        );
        pipeline_ctx.set_topic_set(topic_set);
        pipeline_ctx.set_work_coordinators(Arc::clone(&coordinators.bindings));
        pipeline_ctx
            .set_listener_group_snapshot_arc(Arc::clone(&deployment.listener_group_snapshot));
        pipeline_ctx.set_compiled_context_bindings(Arc::clone(&deployment.context_bindings));

        let channel_capacity_policy = deployment.resolved.policies.channel_capacity.clone();
        let telemetry_policy = deployment.resolved.policies.telemetry.clone();
        let codecs_config = deployment.resolved.codecs.clone();
        let rate_limiter_policies = deployment.resolved.policies.rate_limiters.clone();
        let rate_limiter_scope = deployment.resolved.policies.rate_limiter_scope.clone();
        let inherited_extensions = deployment.inherited_extensions.clone();
        let pipeline_config = deployment.resolved.pipeline.clone();
        let (runtime_ctrl_msg_tx, runtime_ctrl_msg_rx) =
            runtime_ctrl_msg_channel(channel_capacity_policy.control.pipeline);
        let (pipeline_completion_msg_tx, pipeline_completion_msg_rx) =
            pipeline_completion_msg_channel(channel_capacity_policy.control.completion);
        let control_sender: Arc<dyn PipelineAdminSender> = Arc::new(runtime_ctrl_msg_tx.clone());
        let memory_pressure_rx = self.memory_pressure_tx.subscribe();
        let thread_name = format!(
            "pipeline-{}-{}-core-{}-gen-{}",
            pipeline_key.pipeline_group_id.as_ref(),
            pipeline_key.pipeline_id.as_ref(),
            pipeline_key.core_id,
            pipeline_key.deployment_generation
        );
        let run_key = pipeline_key.clone();
        let runtime_key = pipeline_key.clone();
        let thread_startup_ready = Arc::clone(&startup_ready);
        let runtime_thread_name = thread_name.clone();
        // Do not retain the controller while running user code.
        let runtime = Arc::downgrade(self);
        let pipeline_factory = self.pipeline_factory;
        let engine_event_reporter = self.engine_event_reporter.clone();
        let metrics_reporter = self.metrics_reporter.clone();
        let telemetry_reporting_interval = self.telemetry_reporting_interval;
        let local_runtime_settings = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live_config
            .engine
            .runtime
            .tokio
            .clone();
        let internal_telemetry = match launch {
            PipelineLaunch::FirstBootstrapCore => {
                // Recovery needs the committed deployment before the new thread can report an exit.
                self.register_committed_pipeline(deployment);
                None
            }
            PipelineLaunch::Regular => None,
            PipelineLaunch::Observability(settings, tx) => Some((settings, tx)),
        };
        let coordinator_owner = coordinators
            .has_hosts()
            .then(|| Arc::downgrade(&deployment.work_coordinators));
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Coordinator startup can outlast the entire producer drain. A
            // reservation accounts for that wait; it does not authorize a late
            // launch against providers the controller may already have stopped.
            if state.global_shutdown_requested {
                drop(state);
                coordinators.bindings.begin_shutdown();
                return Err(Error::PipelineLaunchCancelled);
            }
            // An early participant exit must already know which deployment owns its failure.
            state
                .launching_instances
                .get_mut(&pipeline_key)
                .expect("reserved launch")
                .coordinator_owner = coordinator_owner.clone();
        }
        let _ = thread::Builder::new()
            .name(thread_name.clone())
            .spawn(move || {
                let exit = match catch_unwind(AssertUnwindSafe(|| {
                    // The new thread may first be scheduled after provider teardown.
                    if !inherited_extensions.is_empty()
                        && runtime
                            .upgrade()
                            .is_none_or(|runtime| runtime.global_shutdown_requested())
                    {
                        return Ok(Vec::new());
                    }
                    Controller::<PData>::run_pipeline_thread(
                        run_key,
                        CoreId { id: core_id },
                        pipeline_config,
                        channel_capacity_policy,
                        telemetry_policy,
                        codecs_config,
                        rate_limiter_policies,
                        rate_limiter_scope,
                        inherited_extensions,
                        telemetry_reporting_interval,
                        pipeline_factory,
                        pipeline_ctx,
                        engine_event_reporter,
                        metrics_reporter,
                        runtime_ctrl_msg_tx,
                        runtime_ctrl_msg_rx,
                        pipeline_completion_msg_tx,
                        pipeline_completion_msg_rx,
                        memory_pressure_rx,
                        tracing_setup,
                        local_runtime_settings,
                        internal_telemetry,
                        thread_startup_ready,
                    )
                })) {
                    Ok(Ok(_)) => RuntimeInstanceExit::Success,
                    Ok(Err(err)) => {
                        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(err.to_string()))
                    }
                    Err(panic) => RuntimeInstanceExit::Error(RuntimeInstanceError::from_panic(
                        PanicReport::capture(
                            "runtime thread",
                            panic,
                            Some(runtime_thread_name),
                            Some(thread_id),
                            Some(runtime_key.core_id),
                        ),
                    )),
                };
                if let Some(runtime) = runtime.upgrade() {
                    runtime.note_instance_exit(runtime_key, exit);
                }
            })
            .map_err(|source| Error::ThreadSpawnError {
                thread_name,
                source,
            })?;
        reservation.spawned();

        Ok(LaunchedPipelineThread {
            coordinator_owner,
            pipeline_key,
            control_sender,
            context_bindings,
            startup_ready,
            _marker: std::marker::PhantomData,
        })
    }

    /// Launches one regular pipeline instance on a specific core and generation.
    pub(super) fn launch_regular_pipeline_instance(
        self: &Arc<Self>,
        deployment: &LogicalPipelineDeployment,
        core_id: usize,
        deployment_generation: u64,
    ) -> Result<DeployedPipelineKey, Error> {
        let launched = self.launch_pipeline_thread(
            deployment,
            core_id,
            deployment_generation,
            self.engine_tracing_setup.clone(),
            PipelineLaunch::Regular,
        )?;
        let deployed_key = launched.pipeline_key.clone();
        self.register_launched_instance(launched);
        Ok(deployed_key)
    }

    /// Counts one pipeline instance before its OS thread can start or report an exit.
    pub(crate) fn reserve_instance_launch(
        &self,
        pipeline_key: &DeployedPipelineKey,
        context_bindings: Arc<CompiledContextBindings>,
        startup_ready: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<(), Error> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Serialize admission with the shutdown snapshot so every admitted launch
        // is counted before shutdown can conclude that producers have drained.
        if state.global_shutdown_requested {
            return Err(Error::PipelineLaunchCancelled);
        }
        if state.launching_instances.contains_key(pipeline_key)
            || state.pending_instance_failures.contains(pipeline_key)
            || state
                .runtime_instances
                .get(pipeline_key)
                .is_some_and(|instance| {
                    matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                })
        {
            return Err(Error::PipelineRuntimeError {
                source: Box::new(io::Error::other(format!(
                    "pipeline instance is already launching or active: {}",
                    deployed_instance_label(pipeline_key)
                ))),
            });
        }
        _ = state.launching_instances.insert(
            pipeline_key.clone(),
            RuntimeInstanceRecord {
                control_sender: None,
                drain_deadline: None,
                coordinator_owner: None,
                context_bindings,
                startup_ready,
                lifecycle: RuntimeInstanceLifecycle::Active,
            },
        );
        state.active_instances += 1;
        self.state_changed.notify_all();
        Ok(())
    }

    /// Rolls back a reservation when OS-thread creation fails.
    pub(crate) fn abort_instance_launch(&self, pipeline_key: &DeployedPipelineKey) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(instance) = state.launching_instances.remove(pipeline_key) {
            if matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active) {
                state.active_instances = state.active_instances.saturating_sub(1);
            }
            self.state_changed.notify_all();
        }
    }

    /// Publishes a launched instance without recounting it or resurrecting an early exit.
    pub(crate) fn register_launched_instance(
        self: &Arc<Self>,
        launched: LaunchedPipelineThread<PData>,
    ) {
        let context_bindings = Arc::clone(&launched.context_bindings);
        let (should_compact, pending_exit, scoped_failure, global_deadline) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let (mut instance, pending_exit) = if let Some(mut instance) =
                state.launching_instances.remove(&launched.pipeline_key)
            {
                if matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active) {
                    // Spawn succeeded: a deferred failure for this reused key belongs to its predecessor.
                    _ = state
                        .deferred_runtime_recoveries
                        .remove(&launched.pipeline_key);
                    instance.control_sender = Some(launched.control_sender.clone());
                }
                (instance, None)
            } else {
                // Synthetic controller tests can register without spawning a thread.
                state.active_instances += 1;
                let pending_exit = state.pending_instance_exits.remove(&launched.pipeline_key);
                (
                    RuntimeInstanceRecord {
                        control_sender: Some(launched.control_sender.clone()),
                        drain_deadline: None,
                        coordinator_owner: launched.coordinator_owner.clone(),
                        context_bindings: launched.context_bindings,
                        startup_ready: launched.startup_ready,
                        lifecycle: RuntimeInstanceLifecycle::Active,
                    },
                    pending_exit,
                )
            };
            let already_exited = matches!(instance.lifecycle, RuntimeInstanceLifecycle::Exited(_));
            let active = !already_exited && pending_exit.is_none();
            let key = PipelineKey::new(
                launched.pipeline_key.pipeline_group_id.clone(),
                launched.pipeline_key.pipeline_id.clone(),
            );
            let scoped_failure = state
                .coordinator_deployment(&key)
                .filter(|deployment| {
                    active
                        && deployment.baseline_generation
                            == launched.pipeline_key.deployment_generation
                        && launched.coordinator_owner.as_ref().is_some_and(|owner| {
                            owner.ptr_eq(&Arc::downgrade(&deployment.work_coordinators))
                        })
                })
                .and_then(|deployment| {
                    let owner = &deployment.work_coordinators;
                    Some((Arc::downgrade(owner), owner.failure.get()?.clone()))
                });
            // Until the second phase claims its senders, leave observability available
            // for producers and the controller. Registration after that claim inherits
            // the same deadline, never the producer deadline.
            let global_deadline = if !active || !state.global_shutdown_requested {
                None
            } else if is_observability_instance(&launched.pipeline_key) {
                state.observability_shutdown_deadline
            } else {
                state.global_shutdown_deadline
            };
            // Claim the sender here or in the corresponding shutdown callback, never both.
            if scoped_failure.is_some() || global_deadline.is_some() {
                instance.control_sender = None;
            }
            _ = state
                .runtime_instances
                .insert(launched.pipeline_key.clone(), instance);
            let should_compact = if let Some(exit) = pending_exit.as_ref() {
                let should_compact =
                    Self::apply_instance_exit_locked(&mut state, &launched.pipeline_key, exit);
                if matches!(exit, RuntimeInstanceExit::Error(_)) {
                    _ = state
                        .pending_instance_failures
                        .insert(launched.pipeline_key.clone());
                }
                should_compact
            } else if already_exited {
                Self::prune_exited_runtime_instances_for_pipeline_locked(
                    &mut state,
                    &PipelineKey::new(
                        launched.pipeline_key.pipeline_group_id.clone(),
                        launched.pipeline_key.pipeline_id.clone(),
                    ),
                )
            } else {
                false
            };
            self.state_changed.notify_all();

            (
                should_compact,
                pending_exit,
                scoped_failure,
                global_deadline,
            )
        };

        if let Some((owner, reason)) = scoped_failure {
            let deadline = Instant::now() + COORDINATOR_DRAIN_TIMEOUT;
            self.dispatch_coordinator_shutdown(CoordinatorShutdown {
                owner,
                key: launched.pipeline_key.clone(),
                sender: launched.control_sender,
                deadline: global_deadline.map_or(deadline, |global| deadline.min(global)),
                reason,
            });
        } else if let Some(deadline) = global_deadline
            && let Err(err) = self.send_global_shutdown(
                &launched.pipeline_key,
                launched.control_sender,
                deadline,
                "global shutdown (late registration)",
            )
        {
            otel_warn!(
                "otelcol.pipeline.shutdown.dispatch_failed",
                pipeline_group_id = %launched.pipeline_key.pipeline_group_id,
                pipeline_id = %launched.pipeline_key.pipeline_id,
                core_id = launched.pipeline_key.core_id,
                error = ?err,
                message = "Failed to dispatch shutdown to late pipeline instance.",
            );
        }

        if should_compact {
            let logical_pipeline_key = PipelineKey::new(
                launched.pipeline_key.pipeline_group_id.clone(),
                launched.pipeline_key.pipeline_id.clone(),
            );
            self.compact_pipeline_observed_instances(&logical_pipeline_key);
        }
        if let Some(RuntimeInstanceExit::Error(error)) = pending_exit {
            self.finish_instance_failure(
                launched.pipeline_key,
                launched.coordinator_owner,
                context_bindings,
                error,
            );
        }
    }

    /// Records a pipeline instance exit and closes the registration-before/after-exit race.
    ///
    /// Reserved launches retain their terminal state until registration. Failed exits
    /// remain accounted for until their error or recovery bookkeeping is published.
    /// Synthetic test exits without a reservation are parked until registration.
    pub(crate) fn note_instance_exit(
        self: &Arc<Self>,
        pipeline_key: DeployedPipelineKey,
        exit: RuntimeInstanceExit,
    ) {
        let (should_compact, failure_context, exit) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let (should_compact, failure_context, exit) = if let Some(instance) =
                state.runtime_instance(&pipeline_key)
            {
                let active = matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active);
                let owner = instance.coordinator_owner.clone();
                let bindings = Arc::clone(&instance.context_bindings);
                let failure = owner
                    .as_ref()
                    .and_then(std::sync::Weak::upgrade)
                    .and_then(|owner| owner.failure.get().cloned());
                let exit = match (exit, failure) {
                    (RuntimeInstanceExit::Success, Some(reason)) => {
                        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(reason))
                    }
                    (exit, _) => exit,
                };
                if active && state.global_shutdown_requested {
                    let outcome = match &exit {
                        RuntimeInstanceExit::Success => Ok(()),
                        RuntimeInstanceExit::Error(error) => Err(error.message.clone()),
                    };
                    _ = state
                        .global_shutdown_exits
                        .insert(pipeline_key.clone(), outcome);
                }
                let should_compact =
                    if let Some(instance) = state.launching_instances.get_mut(&pipeline_key) {
                        if active {
                            instance.lifecycle = RuntimeInstanceLifecycle::Exited(exit.clone());
                            state.active_instances = state.active_instances.saturating_sub(1);
                            _ = state.deferred_runtime_recoveries.remove(&pipeline_key);
                        }
                        // Retain the terminal reservation until registration, even for a reused key.
                        false
                    } else {
                        Self::apply_instance_exit_locked(&mut state, &pipeline_key, &exit)
                    };
                let failure_context = if active && matches!(exit, RuntimeInstanceExit::Error(_)) {
                    _ = state.pending_instance_failures.insert(pipeline_key.clone());
                    Some((owner, bindings))
                } else {
                    None
                };
                (should_compact, failure_context, exit)
            } else {
                _ = state
                    .pending_instance_exits
                    .insert(pipeline_key.clone(), exit.clone());
                (false, None, exit)
            };
            // A rollback can reserve this key as soon as the lock is released. Queue the
            // terminal observation on the engine channel before a new launch can report StartRequested.
            self.engine_event_reporter.report(match &exit {
                RuntimeInstanceExit::Success => EngineEvent::drained(pipeline_key.clone(), None),
                RuntimeInstanceExit::Error(error) => EngineEvent::pipeline_runtime_error(
                    pipeline_key.clone(),
                    "Pipeline encountered a runtime error.",
                    error.error_summary(),
                ),
            });
            (should_compact, failure_context, exit)
        };
        #[cfg(test)]
        {
            let after_exit = self
                .after_instance_exit
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(after_exit) = after_exit {
                after_exit();
            }
        }
        if should_compact {
            let logical_pipeline_key = PipelineKey::new(
                pipeline_key.pipeline_group_id.clone(),
                pipeline_key.pipeline_id.clone(),
            );
            self.compact_pipeline_observed_instances(&logical_pipeline_key);
        }
        self.state_changed.notify_all();
        if let (Some((owner, bindings)), RuntimeInstanceExit::Error(error)) =
            (failure_context, exit)
        {
            self.finish_instance_failure(pipeline_key, owner, bindings, error);
        }
    }

    /// Publishes failure handling before releasing the exit callback's liveness.
    fn finish_instance_failure(
        self: &Arc<Self>,
        pipeline_key: DeployedPipelineKey,
        owner: Option<std::sync::Weak<state::DeploymentCoordinators>>,
        context_bindings: Arc<CompiledContextBindings>,
        error: RuntimeInstanceError,
    ) {
        if let Some(owner) = owner {
            if let Some(owner) = owner.upgrade() {
                let key = PipelineKey::new(
                    pipeline_key.pipeline_group_id.clone(),
                    pipeline_key.pipeline_id.clone(),
                );
                self.fail_coordinated_deployment(
                    &key,
                    pipeline_key.deployment_generation,
                    &owner,
                    error.message,
                );
            }
        } else {
            self.schedule_runtime_recovery(pipeline_key.clone(), Some((context_bindings, error)));
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state.pending_instance_failures.remove(&pipeline_key);
        self.state_changed.notify_all();
    }

    /// Retains a runtime failure until an explicit lifecycle owner releases it.
    fn defer_runtime_recovery_locked(
        state: &mut ControllerRuntimeState,
        failed_key: DeployedPipelineKey,
        context_bindings: Arc<CompiledContextBindings>,
        error: RuntimeInstanceError,
    ) {
        // Deployed keys are unique and operation overlap is bounded by assigned
        // cores plus rollout candidates, so this queue cannot grow independently
        // of controller-owned runtime state.
        let _ = state
            .deferred_runtime_recoveries
            .insert(failed_key, (context_bindings, error));
    }

    /// Restarts failures deferred for one pipeline after ownership handoff.
    pub(super) fn resume_deferred_runtime_recoveries_for_pipeline(
        self: &Arc<Self>,
        pipeline_key: &PipelineKey,
    ) {
        let mut deferred = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.recovery_preempted(pipeline_key) {
                return;
            }

            state
                .deferred_runtime_recoveries
                .keys()
                .filter(|deployed_key| {
                    deployed_key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                        && deployed_key.pipeline_id == *pipeline_key.pipeline_id()
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        deferred
            .sort_by_key(|deployed_key| (deployed_key.core_id, deployed_key.deployment_generation));
        for deployed_key in deferred {
            #[cfg(test)]
            {
                let hook = self
                    .before_deferred_recovery_claim
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            self.schedule_runtime_recovery(deployed_key, None);
        }
    }

    /// Restarts every failure deferred by a completed engine-wide operation.
    pub(super) fn resume_all_deferred_runtime_recoveries(self: &Arc<Self>) {
        let pipeline_keys = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.global_shutdown_requested || state.active_engine_operation.is_some() {
                return;
            }
            let mut pipeline_keys = Vec::new();
            for deployed_key in state.deferred_runtime_recoveries.keys() {
                let pipeline_key = PipelineKey::new(
                    deployed_key.pipeline_group_id.clone(),
                    deployed_key.pipeline_id.clone(),
                );
                if !pipeline_keys.contains(&pipeline_key) {
                    pipeline_keys.push(pipeline_key);
                }
            }
            pipeline_keys
        };
        for pipeline_key in pipeline_keys {
            self.resume_deferred_runtime_recoveries_for_pipeline(&pipeline_key);
        }
    }

    /// Schedules a new failure, or claims a deferred failure if no new failure is supplied.
    fn schedule_runtime_recovery(
        self: &Arc<Self>,
        failed_key: DeployedPipelineKey,
        new_failure: Option<(Arc<CompiledContextBindings>, RuntimeInstanceError)>,
    ) {
        let pipeline_key = PipelineKey::new(
            failed_key.pipeline_group_id.clone(),
            failed_key.pipeline_id.clone(),
        );
        let (worker_id, restart_count, policy, error) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Claim deferred work under the lock that publishes its worker or terminal disposition.
            let (context_bindings, error) = match new_failure {
                Some(failure) => failure,
                None => {
                    if state.recovery_preempted(&pipeline_key) {
                        return;
                    }
                    let Some(failure) = state.deferred_runtime_recoveries.remove(&failed_key)
                    else {
                        return;
                    };
                    self.state_changed.notify_all();
                    failure
                }
            };
            if state.recovery_in_shutdown_context(&pipeline_key) {
                if state.first_error.is_none() {
                    state.first_error = Some(error.message);
                }
                return;
            }
            if state.recovery_preempted(&pipeline_key) {
                // Explicit operations own the generation transition, but a core
                // can fail after its one-time readiness check. Retain the exit so
                // ownership release can recover whichever generation ultimately
                // remains serving.
                Self::defer_runtime_recovery_locked(
                    &mut state,
                    failed_key,
                    context_bindings,
                    error,
                );
                return;
            }
            let Some(current_deployment) = state.logical_pipelines.get(&pipeline_key) else {
                if state.first_error.is_none() {
                    state.first_error = Some(error.message);
                }
                return;
            };
            if current_deployment.core(failed_key.core_id).is_none() {
                return;
            }
            let policy = current_deployment
                .resolved
                .policies
                .runtime_recovery
                .clone();
            let baseline_generation = current_deployment.baseline_generation;
            let recovery_key = (pipeline_key.clone(), failed_key.core_id);
            let recovery = state
                .runtime_recoveries
                .entry(recovery_key)
                .or_insert_with(|| RuntimeRecoveryState {
                    serving_generation: baseline_generation,
                    context_bindings: Arc::clone(&context_bindings),
                    restart_count: 0,
                    ready_since: None,
                    worker_id: None,
                    candidate_generation: None,
                    cancel_requested: false,
                });
            if recovery.worker_id.is_some() {
                // Multiple exit notifications must not create concurrent workers
                // that spend the same core's restart budget independently.
                self.state_changed.notify_all();
                return;
            }
            if recovery.serving_generation != failed_key.deployment_generation {
                // This is a late exit from an instance that has already been
                // superseded. Only the selected serving generation may recover.
                return;
            }
            recovery.context_bindings = Arc::clone(&context_bindings);
            if runtime_recovery_streak_expired(
                recovery.ready_since,
                policy.reset_after,
                Instant::now(),
            ) {
                recovery.restart_count = 0;
            }
            // Clear readiness when the serving runtime fails. A failed candidate
            // must never inherit time accrued by its predecessor.
            recovery.ready_since = None;
            recovery.cancel_requested = false;

            let restart_count = recovery.restart_count;
            // worker_id is a fencing token. Cleanup from an older worker is only
            // allowed while it still owns this core's recovery record.
            let worker_id = state.next_recovery_id;
            state.next_recovery_id += 1;
            state
                .runtime_recoveries
                .get_mut(&(pipeline_key.clone(), failed_key.core_id))
                .expect("runtime recovery was inserted above")
                .worker_id = Some(worker_id);
            (worker_id, restart_count, policy, error)
        };

        if !policy.enabled {
            self.fail_runtime_recovery(
                &pipeline_key,
                failed_key.core_id,
                failed_key.deployment_generation,
                worker_id,
                policy.max_restarts,
                format!("runtime recovery is disabled: {}", error.message),
            );
            return;
        }
        if restart_count >= policy.max_restarts {
            self.fail_runtime_recovery(
                &pipeline_key,
                failed_key.core_id,
                failed_key.deployment_generation,
                worker_id,
                policy.max_restarts,
                error.message,
            );
            return;
        }

        let runtime = Arc::clone(self);
        let worker_pipeline_key = pipeline_key.clone();
        let worker_policy = policy.clone();
        let initial_error = error.message;
        let worker_name = format!(
            "pipeline-recovery-{}-{}-core-{}",
            pipeline_key.pipeline_group_id().as_ref(),
            pipeline_key.pipeline_id().as_ref(),
            failed_key.core_id
        );
        let spawn_result = thread::Builder::new()
            .name(worker_name.clone())
            .spawn(move || {
                let run_result = catch_unwind(AssertUnwindSafe(|| {
                    runtime.run_runtime_recovery(
                        worker_pipeline_key.clone(),
                        failed_key.core_id,
                        failed_key.deployment_generation,
                        worker_id,
                        worker_policy.clone(),
                        initial_error,
                    );
                }));
                if let Err(panic) = run_result {
                    let report = PanicReport::capture(
                        "runtime recovery worker",
                        panic,
                        Some(worker_name),
                        None,
                        Some(failed_key.core_id),
                    );
                    runtime.fail_runtime_recovery(
                        &worker_pipeline_key,
                        failed_key.core_id,
                        failed_key.deployment_generation,
                        worker_id,
                        worker_policy.max_restarts,
                        report.detail_message(),
                    );
                }
            });
        #[cfg(test)]
        let spawn_result = spawn_result.map(|worker| {
            self.recovery_workers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(worker);
        });
        if let Err(spawn_error) = spawn_result {
            self.fail_runtime_recovery(
                &pipeline_key,
                failed_key.core_id,
                failed_key.deployment_generation,
                worker_id,
                policy.max_restarts,
                format!("failed to spawn runtime recovery worker: {spawn_error}"),
            );
        }
    }

    /// Runs bounded recovery attempts for one failed logical core.
    fn run_runtime_recovery(
        self: &Arc<Self>,
        pipeline_key: PipelineKey,
        core_id: usize,
        failed_generation: u64,
        worker_id: u64,
        policy: RuntimeRecoveryPolicy,
        mut last_error: String,
    ) {
        loop {
            // Reserve a unique generation and compute the tentative attempt
            // before backoff, but do not charge the restart budget until this
            // worker is still eligible immediately before launch.
            let attempt =
                self.prepare_runtime_recovery_attempt(&pipeline_key, core_id, worker_id, &policy);
            let attempt = match attempt {
                RuntimeRecoveryAttemptDecision::Cancelled => {
                    self.release_cancelled_runtime_recovery_worker(
                        &pipeline_key,
                        core_id,
                        failed_generation,
                        worker_id,
                        last_error,
                    );
                    return;
                }
                RuntimeRecoveryAttemptDecision::Exhausted => {
                    self.fail_runtime_recovery(
                        &pipeline_key,
                        core_id,
                        failed_generation,
                        worker_id,
                        policy.max_restarts,
                        last_error,
                    );
                    return;
                }
                RuntimeRecoveryAttemptDecision::Attempt(attempt) => attempt,
            };

            otel_warn!(
                "otelcol.pipeline.recovery.retry",
                pipeline_group_id = %pipeline_key.pipeline_group_id(),
                pipeline_id = %pipeline_key.pipeline_id(),
                core_id = core_id,
                from_generation = failed_generation,
                target_generation = attempt.target_key.deployment_generation,
                attempt = attempt.attempt,
                max_restarts = policy.max_restarts,
                backoff_ms = attempt.backoff.as_millis() as u64,
                error = last_error.as_str(),
            );

            if !self.wait_for_runtime_recovery_delay(
                &pipeline_key,
                core_id,
                worker_id,
                attempt.backoff,
            ) {
                self.release_cancelled_runtime_recovery_worker(
                    &pipeline_key,
                    core_id,
                    failed_generation,
                    worker_id,
                    last_error,
                );
                return;
            }

            if !self.commit_runtime_recovery_launch(
                &pipeline_key,
                core_id,
                worker_id,
                attempt.attempt,
                attempt.target_key.deployment_generation,
            ) {
                self.release_cancelled_runtime_recovery_worker(
                    &pipeline_key,
                    core_id,
                    failed_generation,
                    worker_id,
                    last_error,
                );
                return;
            }

            let target_key = match self.launch_regular_pipeline_instance(
                &attempt.deployment,
                core_id,
                attempt.target_key.deployment_generation,
            ) {
                Ok(target_key) => target_key,
                Err(error) => {
                    last_error = error.to_string();
                    self.clear_runtime_recovery_candidate(&pipeline_key, core_id, worker_id);
                    continue;
                }
            };

            let ready_deadline = Instant::now() + policy.startup_timeout;
            match self.wait_for_runtime_recovery_ready(
                &pipeline_key,
                core_id,
                worker_id,
                &target_key,
                ready_deadline,
            ) {
                Ok(()) => {
                    // Readiness is observed outside the controller mutex and can
                    // race an exit or cancellation. Promotion therefore rechecks
                    // worker ownership and runtime liveness atomically.
                    let promoted = {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        let target_active =
                            state
                                .runtime_instances
                                .get(&target_key)
                                .is_some_and(|instance| {
                                    matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                                });
                        let preempted = state.recovery_preempted(&pipeline_key);
                        let Some(recovery) = state
                            .runtime_recoveries
                            .get_mut(&(pipeline_key.clone(), core_id))
                        else {
                            return;
                        };
                        if recovery.worker_id != Some(worker_id)
                            || recovery.cancel_requested
                            || preempted
                            || !target_active
                        {
                            false
                        } else {
                            recovery.serving_generation = target_key.deployment_generation;
                            recovery.ready_since = Some(Instant::now());
                            recovery.worker_id = None;
                            recovery.candidate_generation = None;
                            true
                        }
                    };
                    self.state_changed.notify_all();
                    if !promoted {
                        last_error = self.instance_exit(&target_key).map_or_else(
                            || "replacement stopped before promotion".to_owned(),
                            |exit| match exit {
                                RuntimeInstanceExit::Success => {
                                    "replacement exited before promotion".to_owned()
                                }
                                RuntimeInstanceExit::Error(error) => error.message,
                            },
                        );
                        let cancelled = {
                            let state = self
                                .state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            state
                                .runtime_recoveries
                                .get(&(pipeline_key.clone(), core_id))
                                .is_none_or(|recovery| {
                                    recovery.worker_id != Some(worker_id)
                                        || recovery.cancel_requested
                                })
                                || state.recovery_preempted(&pipeline_key)
                        };
                        let _ = self.shutdown_instance(
                            &target_key,
                            policy.startup_timeout.as_secs().max(1),
                            "runtime recovery replacement was not promoted",
                        );
                        if cancelled {
                            self.release_cancelled_runtime_recovery_worker(
                                &pipeline_key,
                                core_id,
                                failed_generation,
                                worker_id,
                                last_error,
                            );
                            return;
                        }
                        self.clear_runtime_recovery_candidate(&pipeline_key, core_id, worker_id);
                        continue;
                    }

                    // Publish the serving overlay only after controller state has
                    // accepted the candidate. Until then, status continues to
                    // select the failed generation rather than an unready runtime.
                    self.observed_state_store.set_pipeline_serving_generation(
                        pipeline_key.clone(),
                        core_id,
                        target_key.deployment_generation,
                    );
                    self.prune_pipeline_runtime_and_history(&pipeline_key);
                    otel_info!(
                        "otelcol.pipeline.recovery.complete",
                        pipeline_group_id = %pipeline_key.pipeline_group_id(),
                        pipeline_id = %pipeline_key.pipeline_id(),
                        core_id = core_id,
                        from_generation = failed_generation,
                        target_generation = target_key.deployment_generation,
                        attempt = attempt.attempt,
                    );
                    return;
                }
                Err(RecoveryReadyError::Cancelled) => {
                    let _ = self.shutdown_instance(
                        &target_key,
                        policy.startup_timeout.as_secs().max(1),
                        "runtime recovery cancelled",
                    );
                    self.release_cancelled_runtime_recovery_worker(
                        &pipeline_key,
                        core_id,
                        failed_generation,
                        worker_id,
                        last_error,
                    );
                    return;
                }
                Err(RecoveryReadyError::Failed(error)) => {
                    last_error = error;
                    let _ = self.shutdown_instance(
                        &target_key,
                        policy.startup_timeout.as_secs().max(1),
                        "runtime recovery attempt failed",
                    );
                    self.clear_runtime_recovery_candidate(&pipeline_key, core_id, worker_id);
                }
            }
        }
    }

    /// Reserves the next generation and tentative restart ordinal.
    fn prepare_runtime_recovery_attempt(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
        policy: &RuntimeRecoveryPolicy,
    ) -> RuntimeRecoveryAttemptDecision {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let recovery_key = (pipeline_key.clone(), core_id);
        let Some(recovery) = state.runtime_recoveries.get(&recovery_key) else {
            return RuntimeRecoveryAttemptDecision::Cancelled;
        };
        // Explicit operations always outrank automatic recovery. The worker
        // releases its token in run_runtime_recovery so it can preserve the
        // failed serving generation for post-operation handoff first.
        if recovery.worker_id != Some(worker_id)
            || recovery.cancel_requested
            || state.recovery_preempted(pipeline_key)
        {
            return RuntimeRecoveryAttemptDecision::Cancelled;
        }
        if recovery.restart_count >= policy.max_restarts {
            return RuntimeRecoveryAttemptDecision::Exhausted;
        }

        let Some(mut deployment) = state.logical_pipelines.get(pipeline_key).cloned() else {
            return RuntimeRecoveryAttemptDecision::Exhausted;
        };
        deployment.context_bindings = Arc::clone(&recovery.context_bindings);
        let attempt = recovery.restart_count + 1;
        let target_generation = {
            // Recovery and rollouts share this counter. Generations must remain
            // unique across core-local replacements and full-pipeline changes
            // because both are keyed by DeployedPipelineKey.
            let counter = state
                .generation_counters
                .entry(pipeline_key.clone())
                .or_insert(0);
            let generation = *counter;
            *counter += 1;
            generation
        };
        state
            .runtime_recoveries
            .get_mut(&recovery_key)
            .expect("runtime recovery exists above")
            .candidate_generation = Some(target_generation);

        RuntimeRecoveryAttemptDecision::Attempt(Box::new(RuntimeRecoveryAttempt {
            attempt,
            target_key: DeployedPipelineKey {
                pipeline_group_id: pipeline_key.pipeline_group_id().clone(),
                pipeline_id: pipeline_key.pipeline_id().clone(),
                core_id,
                deployment_generation: target_generation,
            },
            deployment,
            backoff: runtime_recovery_backoff(policy, attempt),
        }))
    }

    /// Charges one restart immediately before its replacement launch.
    fn commit_runtime_recovery_launch(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
        attempt: usize,
        target_generation: u64,
    ) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.recovery_preempted(pipeline_key) {
            return false;
        }
        let Some(recovery) = state
            .runtime_recoveries
            .get_mut(&(pipeline_key.clone(), core_id))
        else {
            return false;
        };
        if recovery.worker_id != Some(worker_id)
            || recovery.cancel_requested
            || recovery.candidate_generation != Some(target_generation)
            || recovery.restart_count.checked_add(1) != Some(attempt)
        {
            return false;
        }
        recovery.restart_count = attempt;
        true
    }

    /// Waits for a recovery backoff while remaining cancellable.
    fn wait_for_runtime_recovery_delay(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
        delay: Duration,
    ) -> bool {
        #[cfg(test)]
        {
            let hook = self
                .before_recovery_backoff
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let deadline = Instant::now() + delay;
        let recovery_key = (pipeline_key.clone(), core_id);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            // Use the condition variable instead of sleeping so rollout, shutdown,
            // or engine reconciliation can interrupt a long recovery backoff.
            let worker_active =
                state
                    .runtime_recoveries
                    .get(&recovery_key)
                    .is_some_and(|recovery| {
                        recovery.worker_id == Some(worker_id) && !recovery.cancel_requested
                    });
            if !worker_active || state.recovery_preempted(pipeline_key) {
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            #[cfg(test)]
            if let Some(started) = state.backoff_wait_started.take() {
                let _ = started.send(());
            }
            let (next_state, timeout) = self
                .state_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if timeout.timed_out() {
                return true;
            }
        }
    }

    /// Waits for a replacement generation to become ready or be cancelled.
    fn wait_for_runtime_recovery_ready(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
        target_key: &DeployedPipelineKey,
        deadline: Instant,
    ) -> Result<(), RecoveryReadyError> {
        loop {
            let cancelled = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state
                    .runtime_recoveries
                    .get(&(pipeline_key.clone(), core_id))
                    .is_none_or(|recovery| {
                        recovery.worker_id != Some(worker_id) || recovery.cancel_requested
                    })
                    || state.recovery_preempted(pipeline_key)
            };
            if cancelled {
                return Err(RecoveryReadyError::Cancelled);
            }

            if let Some(status) = self.observed_state_handle.pipeline_status(pipeline_key)
                && let Some(instance) =
                    status.instance_status(target_key.core_id, target_key.deployment_generation)
            {
                // Ready and accepted are necessary but not sufficient for
                // promotion. run_runtime_recovery rechecks controller liveness
                // under the state lock after this observation succeeds.
                let accepted = instance.accepted_condition().status == ConditionStatus::True;
                let ready = instance.ready_condition().status == ConditionStatus::True;
                if accepted && ready {
                    return Ok(());
                }
                if matches!(
                    instance.phase(),
                    PipelinePhase::Failed(_)
                        | PipelinePhase::Rejected(_)
                        | PipelinePhase::Deleted
                        | PipelinePhase::Stopped
                ) {
                    return Err(RecoveryReadyError::Failed(format!(
                        "replacement failed to become ready on core {} (generation {})",
                        target_key.core_id, target_key.deployment_generation
                    )));
                }
            }

            if let Some(exit) = self.instance_exit(target_key) {
                return Err(RecoveryReadyError::Failed(match exit {
                    RuntimeInstanceExit::Success => format!(
                        "replacement exited before reporting ready on core {} (generation {})",
                        target_key.core_id, target_key.deployment_generation
                    ),
                    RuntimeInstanceExit::Error(error) => error.message,
                }));
            }
            if Instant::now() >= deadline {
                return Err(RecoveryReadyError::Failed(format!(
                    "timed out waiting for replacement on core {} (generation {})",
                    target_key.core_id, target_key.deployment_generation
                )));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Cancels and joins active recovery workers for one logical pipeline.
    ///
    /// Waiting for each worker to release its fencing token prevents an explicit
    /// rollout or shutdown from overlapping a recovery candidate.
    pub(super) fn cancel_runtime_recoveries_for_pipeline(&self, pipeline_key: &PipelineKey) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for ((key, _), recovery) in &mut state.runtime_recoveries {
            if key == pipeline_key && recovery.worker_id.is_some() {
                recovery.cancel_requested = true;
            }
        }
        self.state_changed.notify_all();
        while state
            .runtime_recoveries
            .iter()
            .any(|((key, _), recovery)| key == pipeline_key && recovery.worker_id.is_some())
        {
            state = self
                .state_changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Waits for fenced recovery workers without delaying shutdown dispatch to healthy producers.
    fn wait_for_cancelled_recoveries(&self, deadline: Instant) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next_retry = Instant::now();
        while state
            .runtime_recoveries
            .values()
            .any(|r| r.worker_id.is_some())
        {
            if Instant::now() >= deadline {
                let _ = state.first_error.get_or_insert_with(|| {
                    "timed out waiting for cancelled runtime recovery".to_owned()
                });
                state.instance_wait_released = true;
                self.state_changed.notify_all();
                break;
            }
            #[cfg(test)]
            if let Some(started) = state.recovery_shutdown_wait_started.take() {
                let _ = started.send(deadline);
            }
            state = self.wait_for_shutdown_progress(state, deadline, &mut next_retry);
        }
    }

    /// Clears one worker's candidate generation while preserving its streak.
    fn clear_runtime_recovery_candidate(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(recovery) = state
            .runtime_recoveries
            .get_mut(&(pipeline_key.clone(), core_id))
            && recovery.worker_id == Some(worker_id)
        {
            recovery.candidate_generation = None;
        }
        self.state_changed.notify_all();
    }

    /// Releases a cancelled worker and defers its failed serving generation.
    fn release_cancelled_runtime_recovery_worker(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        failed_generation: u64,
        worker_id: u64,
        error: String,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let recovery_key = (pipeline_key.clone(), core_id);
        let owns_worker = state
            .runtime_recoveries
            .get(&recovery_key)
            .is_some_and(|recovery| recovery.worker_id == Some(worker_id));
        if !owns_worker {
            return;
        }

        let should_defer = state.recovery_preempted(pipeline_key)
            && !state.recovery_in_shutdown_context(pipeline_key);
        if should_defer {
            let context_bindings = state
                .runtime_recoveries
                .get(&recovery_key)
                .map(|recovery| Arc::clone(&recovery.context_bindings))
                .expect("recovery worker ownership requires recovery state");
            Self::defer_runtime_recovery_locked(
                &mut state,
                DeployedPipelineKey {
                    pipeline_group_id: pipeline_key.pipeline_group_id().clone(),
                    pipeline_id: pipeline_key.pipeline_id().clone(),
                    core_id,
                    deployment_generation: failed_generation,
                },
                context_bindings,
                RuntimeInstanceError::runtime(error),
            );
        }

        if let Some(recovery) = state.runtime_recoveries.get_mut(&recovery_key)
            && recovery.worker_id == Some(worker_id)
        {
            recovery.worker_id = None;
            recovery.candidate_generation = None;
        }
        self.state_changed.notify_all();
    }

    /// Releases ownership of one per-core recovery worker.
    fn clear_runtime_recovery_worker(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
        worker_id: u64,
    ) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(recovery) = state
            .runtime_recoveries
            .get_mut(&(pipeline_key.clone(), core_id))
            && recovery.worker_id == Some(worker_id)
        {
            recovery.worker_id = None;
            recovery.candidate_generation = None;
        }
        self.state_changed.notify_all();
    }

    /// Returns the current replacement count for one logical core.
    fn runtime_recovery_restart_count(
        &self,
        pipeline_key: &PipelineKey,
        core_id: usize,
    ) -> Option<usize> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .runtime_recoveries
            .get(&(pipeline_key.clone(), core_id))
            .map(|recovery| recovery.restart_count)
    }

    /// Serialize failure with candidate commit. A candidate rolls back, while
    /// an already committed deployment stops only its own generation.
    pub(super) fn fail_coordinated_deployment(
        self: &Arc<Self>,
        key: &PipelineKey,
        generation: u64,
        owner: &Arc<state::DeploymentCoordinators>,
        error: String,
    ) {
        let instances = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if owner.failure.set(error.clone()).is_err() {
                return;
            }
            if state
                .coordinator_deployment(key)
                .is_some_and(|deployment| Arc::ptr_eq(&deployment.work_coordinators, owner))
            {
                let failed_owner = Arc::downgrade(owner);
                state
                    .runtime_instances
                    .iter_mut()
                    .filter(|(id, instance)| {
                        id.pipeline_group_id == *key.pipeline_group_id()
                            && id.pipeline_id == *key.pipeline_id()
                            && id.deployment_generation == generation
                            && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                            && instance
                                .coordinator_owner
                                .as_ref()
                                .is_some_and(|current| current.ptr_eq(&failed_owner))
                    })
                    .filter_map(|(id, instance)| {
                        Some((id.clone(), instance.control_sender.take()?))
                    })
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            }
        };
        if let Some(Ok(hosts)) = owner.hosts.get() {
            hosts.bindings.stop();
        }
        otel_error!("work_coordinator.pipeline.failed", pipeline_group_id = %key.pipeline_group_id(), pipeline_id = %key.pipeline_id(), error = error.as_str());
        let deadline = Instant::now() + COORDINATOR_DRAIN_TIMEOUT;
        for (id, sender) in instances {
            self.dispatch_coordinator_shutdown(CoordinatorShutdown {
                owner: Arc::downgrade(owner),
                key: id,
                sender,
                deadline,
                reason: error.clone(),
            });
        }
        self.state_changed.notify_all();
    }

    /// The failure callback can run on a pipeline or provider thread. Only a
    /// full queue takes the background path, which shares one worker per engine.
    fn dispatch_coordinator_shutdown(self: &Arc<Self>, request: CoordinatorShutdown) {
        if !self.try_coordinator_shutdown(&request) {
            return;
        }
        let mut retries = self
            .coordinator_shutdown_retries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(queue) = &mut *retries {
            queue.push(request);
            return;
        }
        let weak = Arc::downgrade(self);
        let tracing = self.engine_tracing_setup.clone();
        match thread::Builder::new()
            .name("coordinator-shutdown".into())
            .spawn(move || {
                tracing.with_subscriber(|| Self::retry_coordinator_shutdowns(weak));
            }) {
            Ok(_) => *retries = Some(vec![request]),
            Err(error) => {
                drop(retries);
                self.coordinator_shutdown_failed(&request, error);
            }
        }
    }

    fn retry_coordinator_shutdowns(weak: std::sync::Weak<Self>) {
        let mut pending = Vec::new();
        loop {
            thread::sleep(COORDINATOR_REDELIVERY_INTERVAL);
            let Some(runtime) = weak.upgrade() else {
                return;
            };
            let mut retries = runtime
                .coordinator_shutdown_retries
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.append(retries.as_mut().expect("redelivery worker owns queue"));
            if pending.is_empty() {
                *retries = None;
                return;
            }
            drop(retries);
            pending.retain(|request| {
                if Instant::now() >= request.deadline {
                    runtime.coordinator_shutdown_failed(
                        request,
                        "control queue delivery deadline expired",
                    );
                    return false;
                }
                runtime.try_coordinator_shutdown(request)
            });
        }
    }

    /// Return true only while this instance is backpressuring the request.
    fn try_coordinator_shutdown(&self, request: &CoordinatorShutdown) -> bool {
        match request
            .sender
            .try_send_shutdown(request.deadline, request.reason.clone())
        {
            Ok(()) => false,
            Err(EngineError::ChannelSendError { closed: false, .. }) => true,
            Err(error) => {
                self.coordinator_shutdown_failed(request, error);
                false
            }
        }
    }

    fn coordinator_shutdown_failed(
        &self,
        request: &CoordinatorShutdown,
        error: impl std::fmt::Display,
    ) {
        // An active instance remains eligible for an explicit shutdown after
        // expiry. Never restore a sender on a terminal or removed instance.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(instance) = state.runtime_instances.get_mut(&request.key)
            && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
            && instance
                .coordinator_owner
                .as_ref()
                .is_some_and(|owner| owner.ptr_eq(&request.owner))
            && instance.control_sender.is_none()
        {
            instance.control_sender = Some(Arc::clone(&request.sender));
            drop(state);
            self.state_changed.notify_all();
            otel_error!("work_coordinator.shutdown.dispatch_failed", instance = deployed_instance_label(&request.key), error = %error);
        }
    }

    /// Converts an unrecoverable core failure into coordinated engine failure.
    fn fail_runtime_recovery(
        self: &Arc<Self>,
        pipeline_key: &PipelineKey,
        core_id: usize,
        failed_generation: u64,
        worker_id: u64,
        max_restarts: usize,
        error: String,
    ) {
        #[cfg(test)]
        {
            let hook = self
                .before_recovery_failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let restart_count = self
            .runtime_recovery_restart_count(pipeline_key, core_id)
            .unwrap_or(max_restarts);
        let fatal_message = format!(
            "runtime recovery failed for {}:{} core={} generation={} after {} restart attempt(s): {}",
            pipeline_key.pipeline_group_id(),
            pipeline_key.pipeline_id(),
            core_id,
            failed_generation,
            restart_count,
            error
        );
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Preserve the first fatal cause before requesting asynchronous
            // shutdown; controller teardown uses it as the process-level error.
            if state.first_error.is_none() {
                state.first_error = Some(fatal_message.clone());
            }
        }
        otel_error!(
            "otelcol.pipeline.recovery.abort",
            pipeline_group_id = %pipeline_key.pipeline_group_id(),
            pipeline_id = %pipeline_key.pipeline_id(),
            core_id = core_id,
            failed_generation = failed_generation,
            restart_count = restart_count,
            max_restarts = max_restarts,
            error = error.as_str(),
            message = fatal_message.as_str(),
        );
        // Publish the fatal cause before releasing producer liveness, but release
        // this worker before coordinated shutdown waits for recovery cancellation.
        self.clear_runtime_recovery_worker(pipeline_key, core_id, worker_id);
        if let Err(shutdown_error) = self.request_shutdown_all(10) {
            otel_error!(
                "otelcol.pipeline.recovery.abort",
                pipeline_group_id = %pipeline_key.pipeline_group_id(),
                pipeline_id = %pipeline_key.pipeline_id(),
                core_id = core_id,
                failed_generation = failed_generation,
                restart_count = restart_count,
                max_restarts = max_restarts,
                error = ?shutdown_error,
                message = "Runtime recovery was fatal and coordinated shutdown dispatch failed.",
            );
        }
        self.release_instance_wait();
    }

    /// Waits for a specific deployed instance to report admitted plus ready.
    pub(super) fn wait_for_pipeline_ready(
        &self,
        deployed_key: &DeployedPipelineKey,
        deadline: Instant,
    ) -> Result<(), String> {
        let pipeline_key = PipelineKey::new(
            deployed_key.pipeline_group_id.clone(),
            deployed_key.pipeline_id.clone(),
        );
        loop {
            let tracked = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let instance = state.runtime_instance(deployed_key);
                if instance.is_some_and(|instance| {
                    instance
                        .startup_ready
                        .load(std::sync::atomic::Ordering::Acquire)
                }) {
                    return Ok(());
                }
                if state.global_shutdown_requested {
                    return Err(format!(
                        "engine shutdown requested before pipeline reported ready on core {} (generation {})",
                        deployed_key.core_id, deployed_key.deployment_generation
                    ));
                }
                if let Some(RuntimeInstanceLifecycle::Exited(exit)) = instance.map(|i| &i.lifecycle)
                {
                    return match exit {
                        RuntimeInstanceExit::Success => Err(format!(
                            "pipeline exited before reporting ready on core {} (generation {})",
                            deployed_key.core_id, deployed_key.deployment_generation
                        )),
                        RuntimeInstanceExit::Error(error) => Err(error.message.clone()),
                    };
                }
                instance.is_some()
            };
            // Observations are keyed by core and generation, which rollback can reuse.
            // Only consult them after the authoritative launch record has been pruned.
            if !tracked
                && let Some(status) = self.observed_state_handle.pipeline_status(&pipeline_key)
                && let Some(instance) =
                    status.instance_status(deployed_key.core_id, deployed_key.deployment_generation)
                && matches!(
                    instance.phase(),
                    PipelinePhase::Failed(_)
                        | PipelinePhase::Rejected(_)
                        | PipelinePhase::Deleted
                        | PipelinePhase::Stopped
                )
            {
                return Err(format!(
                    "pipeline failed to become ready on core {} (generation {})",
                    deployed_key.core_id, deployed_key.deployment_generation
                ));
            }

            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for admitted+ready on core {} (generation {})",
                    deployed_key.core_id, deployed_key.deployment_generation
                ));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Returns whether engine-wide shutdown has started.
    pub(crate) fn global_shutdown_requested(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .global_shutdown_requested
    }

    /// Returns the terminal exit result for one deployed instance, if any.
    pub(super) fn instance_exit(
        &self,
        deployed_key: &DeployedPipelineKey,
    ) -> Option<RuntimeInstanceExit> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .runtime_instance(deployed_key)
            .and_then(|instance| match &instance.lifecycle {
                RuntimeInstanceLifecycle::Active => None,
                RuntimeInstanceLifecycle::Exited(exit) => Some(exit.clone()),
            })
    }

    /// Sends shutdown to one instance and releases the retained control sender.
    pub(super) fn request_instance_shutdown(
        self: &Arc<Self>,
        deployed_key: &DeployedPipelineKey,
        timeout_secs: u64,
        reason: &str,
    ) -> Result<(), String> {
        let drain_deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        self.request_instance_shutdown_until(deployed_key, drain_deadline, reason)
    }

    /// Sends shutdown with an absolute drain deadline.
    pub(super) fn request_instance_shutdown_until(
        self: &Arc<Self>,
        deployed_key: &DeployedPipelineKey,
        drain_deadline: Instant,
        reason: &str,
    ) -> Result<(), String> {
        let key = PipelineKey::new(
            deployed_key.pipeline_group_id.clone(),
            deployed_key.pipeline_id.clone(),
        );
        let (sender, drain_deadline, coordinator) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(instance) = state.runtime_instance(deployed_key) else {
                return Err(format!(
                    "pipeline instance {}:{} core={} generation={} is not registered",
                    deployed_key.pipeline_group_id.as_ref(),
                    deployed_key.pipeline_id.as_ref(),
                    deployed_key.core_id,
                    deployed_key.deployment_generation
                ));
            };

            match &instance.lifecycle {
                RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Success) => return Ok(()),
                RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(error)) => {
                    return Err(error.message.clone());
                }
                RuntimeInstanceLifecycle::Active => {}
            }

            // Only a new failure of this committed deployment can miss the
            // claim below. Do not restart a previously expired retry budget.
            let coordinator = instance.coordinator_owner.as_ref().and_then(|owner| {
                let deployment = state.coordinator_deployment(&key)?;
                let current = &deployment.work_coordinators;
                (deployment.baseline_generation == deployed_key.deployment_generation
                    && owner.ptr_eq(&Arc::downgrade(current))
                    && current.failure.get().is_none())
                .then(|| Arc::clone(current))
            });

            // Claim the sender and publish the deadline together so a global
            // snapshot cannot dispatch a second stop or shorten this drain.
            let deadline = state
                .global_shutdown_deadline
                .map_or(drain_deadline, |global| global.min(drain_deadline));
            let Some(instance) = state.runtime_instances.get_mut(deployed_key) else {
                return Err(format!(
                    "pipeline instance {} is not registered",
                    deployed_instance_label(deployed_key)
                ));
            };
            let Some(sender) = instance.control_sender.take() else {
                // Shutdown is pending, possibly in the global retry queue.
                // Leave the existing request and its deadline with its owner.
                return Ok(());
            };
            instance.drain_deadline = Some(deadline);
            (sender, deadline, coordinator)
        };

        self.quiesce_work_coordinators(Some(&key));
        if let Err(err) = sender.try_send_shutdown(drain_deadline, reason.to_owned()) {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let global = state.global_shutdown_deadline;
            if let Some(instance) = state.runtime_instances.get_mut(deployed_key)
                && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
            {
                instance.drain_deadline = None;
                self.state_changed.notify_all();
                if let Some(deadline) = global {
                    // Global dispatch skipped the claimed sender. Hand it the
                    // rejected stop now, including its normal full-queue retry.
                    drop(state);
                    let _ = self.send_global_shutdown(
                        deployed_key,
                        sender,
                        deadline,
                        "global shutdown",
                    );
                } else if let Some(owner) = coordinator
                    && let Some(reason) = owner.failure.get()
                    && instance
                        .coordinator_owner
                        .as_ref()
                        .is_some_and(|current| current.ptr_eq(&Arc::downgrade(&owner)))
                {
                    drop(state);
                    self.dispatch_coordinator_shutdown(CoordinatorShutdown {
                        owner: Arc::downgrade(&owner),
                        key: deployed_key.clone(),
                        sender,
                        deadline: Instant::now() + COORDINATOR_DRAIN_TIMEOUT,
                        reason: reason.clone(),
                    });
                } else {
                    instance.control_sender = Some(sender);
                }
                return Err(err.to_string());
            }
            drop(state);
            return match self.instance_exit(deployed_key) {
                Some(RuntimeInstanceExit::Success) => Ok(()),
                Some(RuntimeInstanceExit::Error(error)) => Err(error.message),
                None => Err(err.to_string()),
            };
        }
        Ok(())
    }

    /// Waits until a specific deployed instance exits or the deadline expires.
    pub(super) fn wait_for_instance_exit(
        &self,
        deployed_key: &DeployedPipelineKey,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(instance) = state.runtime_instance(deployed_key) {
                match &instance.lifecycle {
                    RuntimeInstanceLifecycle::Active => {}
                    RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Success) => {
                        return Ok(());
                    }
                    RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(error)) => {
                        return Err(error.message.clone());
                    }
                }
            }

            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(format!(
                    "timed out waiting for pipeline {}:{} core={} generation={} to shut down",
                    deployed_key.pipeline_group_id.as_ref(),
                    deployed_key.pipeline_id.as_ref(),
                    deployed_key.core_id,
                    deployed_key.deployment_generation
                ));
            };

            // Runtime registration and exit reporting both publish through this
            // mutex/condvar pair, so exit waits can sleep until real controller
            // state changes instead of polling every 50ms.
            let (next_state, _) = self
                .state_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
        }
    }

    /// Waits for a global-shutdown instance to exit, including instances whose
    /// terminal record was immediately compacted because no tracked per-pipeline
    /// operation retained it.
    fn wait_for_global_shutdown_exit(
        &self,
        deployed_key: &DeployedPipelineKey,
        deadline: Instant,
    ) -> Result<(), String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next_retry = Instant::now();
        loop {
            if !state.pending_instance_failures.contains(deployed_key) {
                if let Some(outcome) = state.global_shutdown_exits.get(deployed_key) {
                    return outcome.clone();
                }
                match state.runtime_instance(deployed_key) {
                    None
                    | Some(RuntimeInstanceRecord {
                        lifecycle: RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Success),
                        ..
                    }) => return Ok(()),
                    Some(RuntimeInstanceRecord {
                        lifecycle:
                            RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(error)),
                        ..
                    }) => return Err(error.message.clone()),
                    Some(RuntimeInstanceRecord {
                        lifecycle: RuntimeInstanceLifecycle::Active,
                        ..
                    }) => {}
                }
            }

            let deadline = state
                .runtime_instance(deployed_key)
                .and_then(|instance| instance.drain_deadline)
                .map_or(deadline, |drain| {
                    deadline.max(pipeline_shutdown_completion_deadline(drain))
                });
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for pipeline {} to shut down",
                    deployed_instance_label(deployed_key)
                ));
            }
            #[cfg(test)]
            if let Some(started) = state.shutdown_exit_wait_started.take() {
                let _ = started.send((deployed_key.clone(), deadline));
            }
            state = self.wait_for_shutdown_progress(state, deadline, &mut next_retry);
        }
    }

    /// Requests shutdown for one instance and waits until it exits.
    pub(super) fn shutdown_instance(
        self: &Arc<Self>,
        deployed_key: &DeployedPipelineKey,
        timeout_secs: u64,
        reason: &str,
    ) -> Result<(), String> {
        let drain_deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        let drain_deadline = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .global_shutdown_deadline
            .map_or(drain_deadline, |global| global.min(drain_deadline));
        self.request_instance_shutdown_until(deployed_key, drain_deadline, reason)?;
        self.wait_for_instance_exit(
            deployed_key,
            pipeline_shutdown_completion_deadline(drain_deadline),
        )
    }

    /// Dispatch outside the state lock with exclusive ownership of the sender.
    /// Only backpressure is retried automatically; a closed queue cannot recover.
    fn send_global_shutdown(
        &self,
        key: &DeployedPipelineKey,
        sender: Arc<dyn PipelineAdminSender>,
        deadline: Instant,
        reason: &str,
    ) -> Result<ShutdownDispatch, String> {
        let Err(error) = sender.try_send_shutdown(deadline, reason.to_owned()) else {
            return Ok(ShutdownDispatch::Complete);
        };
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(outcome) = state.global_shutdown_exits.get(key) {
            return outcome.clone().map(|()| ShutdownDispatch::Complete);
        }
        if let Some(instance) = state.runtime_instances.get_mut(key) {
            match &instance.lifecycle {
                RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Success) => {
                    return Ok(ShutdownDispatch::Complete);
                }
                RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(exit)) => {
                    return Err(exit.message.clone());
                }
                RuntimeInstanceLifecycle::Active => {}
            }
            // The receiver can drop before the pipeline thread publishes its exit.
            // Never retry a closed channel or delay dispatch to the other producers.
            if matches!(error, EngineError::ChannelSendError { closed: true, .. }) {
                return Ok(ShutdownDispatch::AwaitExit);
            }
            if matches!(error, EngineError::ChannelSendError { closed: false, .. }) {
                _ = state.shutdown_retries.insert(key.clone(), sender);
                self.state_changed.notify_all();
            } else {
                instance.control_sender = Some(sender);
            }
        }
        Err(error.to_string())
    }

    /// Capacity changes do not wake the controller condvar. While any queue is full,
    /// retry all such instances, not just the instance or recovery worker being awaited.
    fn wait_for_shutdown_progress<'a>(
        &'a self,
        mut state: MutexGuard<'a, ControllerRuntimeState>,
        completion_deadline: Instant,
        next_retry: &mut Instant,
    ) -> MutexGuard<'a, ControllerRuntimeState> {
        let now = Instant::now();
        let mut wake = completion_deadline;
        // A timed-out producer must not borrow the observability drain budget.
        let observability = state.observability_shutdown_deadline.is_some();
        if state
            .shutdown_retries
            .keys()
            .any(|key| is_observability_instance(key) == observability)
            && let Some(drain) = state
                .observability_shutdown_deadline
                .or(state.global_shutdown_deadline)
            && now < drain
        {
            if now >= *next_retry {
                let retries: Vec<_> = state
                    .shutdown_retries
                    .extract_if(|key, _| is_observability_instance(key) == observability)
                    .collect();
                drop(state);
                for (key, sender) in retries {
                    let _ = self.send_global_shutdown(&key, sender, drain, "global shutdown");
                }
                *next_retry = Instant::now() + Duration::from_millis(10);
                return self.state.lock().unwrap_or_else(|p| p.into_inner());
            }
            wake = wake.min(*next_retry);
        }
        self.state_changed
            .wait_timeout(state, wake.saturating_duration_since(now))
            .unwrap_or_else(|p| p.into_inner())
            .0
    }

    /// Requests shutdown for every currently active runtime instance.
    ///
    /// This is best-effort across the snapshot: one failed send must not prevent
    /// later instances from receiving shutdown. It is also idempotent at the
    /// dispatch boundary: instances that already accepted shutdown have released
    /// their retained control sender and are skipped by later calls. When the
    /// system observability pipeline is active, producer pipelines are signaled
    /// and awaited through their completion grace. On timeout the controller
    /// reports failure but still flushes telemetry already received.
    pub(super) fn request_shutdown_all(
        self: &Arc<Self>,
        timeout_secs: u64,
    ) -> Result<(), ControlPlaneError> {
        let shutdown_timeout = Duration::from_secs(timeout_secs.max(1));
        let requested_deadline = Instant::now() + shutdown_timeout;

        // Snapshot under the state lock, then send outside the lock so runtime
        // callbacks can report exits while shutdown dispatch is in progress.
        // Producer keys include active instances whose sender was already
        // released by an earlier request because they still need to exit before
        // observability can be stopped.
        let (
            mut producer_keys,
            mut producer_senders,
            mut observability_keys,
            coordinator_reserved,
            deadline,
        ) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let coordinator_active = state.global_shutdown_coordinators > 0;
            let (observability_keys, producer_keys): (Vec<_>, Vec<_>) = state
                .active_instance_keys()
                .cloned()
                .partition(is_observability_instance);
            let producer_senders: Vec<_> = producer_keys
                .iter()
                .filter_map(|key| {
                    state
                        .take_shutdown_sender(key)
                        .map(|sender| (key.clone(), sender))
                })
                .collect();

            let coordinator_reserved = !coordinator_active
                && (!producer_keys.is_empty() || !observability_keys.is_empty());
            state.global_shutdown_requested = true;
            state.deferred_runtime_recoveries.clear();
            let deadline = *state
                .global_shutdown_deadline
                .get_or_insert(requested_deadline);
            // Close admission and cancel the existing workers in one critical section.
            for recovery in state.runtime_recoveries.values_mut() {
                if recovery.worker_id.is_some() {
                    recovery.cancel_requested = true;
                }
            }
            if coordinator_reserved {
                state.global_shutdown_coordinators += 1;
            }
            self.state_changed.notify_all();

            (
                producer_keys,
                producer_senders,
                observability_keys,
                coordinator_reserved,
                deadline,
            )
        };

        self.quiesce_work_coordinators(None);
        let sort_key = |deployed_key: &DeployedPipelineKey| {
            (
                deployed_key.pipeline_group_id.as_ref().to_owned(),
                deployed_key.pipeline_id.as_ref().to_owned(),
                deployed_key.core_id,
                deployed_key.deployment_generation,
            )
        };
        producer_keys.sort_by_key(&sort_key);
        producer_senders.sort_by_key(|(deployed_key, _)| sort_key(deployed_key));
        observability_keys.sort_by_key(&sort_key);

        let mut failures: HashMap<DeployedPipelineKey, String> = HashMap::new();
        let mut closed = Vec::new();
        for (key, sender) in producer_senders {
            match self.send_global_shutdown(&key, sender, deadline, "global shutdown") {
                Ok(ShutdownDispatch::Complete) => {}
                Ok(ShutdownDispatch::AwaitExit) => closed.push(key),
                Err(error) => {
                    _ = failures.insert(key, error);
                }
            }
        }
        let completion_deadline = pipeline_shutdown_completion_deadline(deadline);
        for key in closed {
            if let Err(error) = self.wait_for_global_shutdown_exit(&key, completion_deadline) {
                _ = failures.insert(key, error);
            }
        }
        self.wait_for_cancelled_recoveries(completion_deadline);

        if coordinator_reserved {
            let runtime = Arc::clone(self);
            if let Err(error) = thread::Builder::new()
                .name("global-observability-shutdown".to_owned())
                .spawn(move || {
                    let completion = catch_unwind(AssertUnwindSafe(|| {
                        runtime.complete_global_observability_shutdown(
                            producer_keys,
                            observability_keys,
                            deadline,
                            shutdown_timeout,
                        );
                    }));
                    if completion.is_err() {
                        runtime.record_async_global_shutdown_failure(
                            "global shutdown coordinator panicked".to_owned(),
                        );
                    }
                    runtime.finish_global_shutdown_coordinator();
                    if let Err(payload) = completion {
                        std::panic::resume_unwind(payload);
                    }
                })
            {
                let message =
                    format!("failed to start global observability shutdown coordinator: {error}");
                self.record_async_global_shutdown_failure(message.clone());
                self.finish_global_shutdown_coordinator();
                return Err(ControlPlaneError::Internal { message });
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            // Report all failures together after every eligible instance has
            // been attempted, preserving best-effort shutdown semantics.
            let mut failures: Vec<_> = failures.into_iter().collect();
            failures.sort_by_key(|(deployed_key, _)| sort_key(deployed_key));
            Err(ControlPlaneError::Internal {
                message: format!(
                    "global shutdown failed for {} runtime instance(s): {}",
                    failures.len(),
                    failures
                        .into_iter()
                        .map(|(deployed_key, error)| format!(
                            "{}: {error}",
                            deployed_instance_label(&deployed_key)
                        ))
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            })
        }
    }

    /// Completes the asynchronous second phase of global shutdown.
    fn complete_global_observability_shutdown(
        &self,
        producer_keys: Vec<DeployedPipelineKey>,
        observability_keys: Vec<DeployedPipelineKey>,
        producer_deadline: Instant,
        shutdown_timeout: Duration,
    ) {
        let mut wait_failures = Vec::new();
        let producer_completion_deadline = pipeline_shutdown_completion_deadline(producer_deadline);
        let mut waited_keys = HashSet::new();
        for deployed_key in &producer_keys {
            _ = waited_keys.insert(deployed_key.clone());
            if let Err(error) =
                self.wait_for_global_shutdown_exit(deployed_key, producer_completion_deadline)
            {
                wait_failures.push(error);
            }
        }

        loop {
            let late_keys = {
                let state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state
                    .active_producer_keys()
                    .filter(|key| !waited_keys.contains(*key))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if late_keys.is_empty() {
                break;
            }
            for deployed_key in late_keys {
                _ = waited_keys.insert(deployed_key.clone());
                if let Err(error) =
                    self.wait_for_global_shutdown_exit(&deployed_key, producer_completion_deadline)
                {
                    wait_failures.push(error);
                }
            }
        }

        if !wait_failures.is_empty() {
            self.record_async_global_shutdown_failure(format!(
                "producer shutdown failed before system observability shutdown: {}",
                wait_failures.join("; ")
            ));
        }

        // A stalled producer has exhausted its grace. Still give observability
        // a bounded final flush before its supporting services are stopped.
        if observability_keys.is_empty() {
            return;
        }
        let controller_deadline =
            pipeline_shutdown_completion_deadline(Instant::now() + shutdown_timeout);
        if !self.wait_for_controller_telemetry(controller_deadline) {
            // Not a run error: the controller retries this phase after it releases the guard.
            otel_warn!(
                "controller.global_shutdown.controller_telemetry_timeout",
                message = "Controller telemetry handoff missed the shutdown deadline; system observability shutdown is retried after the handoff"
            );
            return;
        }

        // Observability is a distinct shutdown phase. Give it the same budget
        // selected by the caller instead of collapsing that phase to one second
        // after producers have consumed their own drain budget.
        self.quiesce_work_coordinators(Some(&PipelineKey::new(
            SYSTEM_PIPELINE_GROUP_ID.into(),
            SYSTEM_OBSERVABILITY_PIPELINE_ID.into(),
        )));
        // Publish the deadline and claim registered senders under the same lock
        // as registration. A reserved launch is awaited even without a sender.
        let (observability_deadline, senders) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let deadline = *state
                .observability_shutdown_deadline
                .get_or_insert_with(|| Instant::now() + shutdown_timeout);
            let senders: Vec<_> = observability_keys
                .iter()
                .filter_map(|key| Some((key, state.take_shutdown_sender(key)?)))
                .collect();
            (deadline, senders)
        };
        for (key, sender) in senders {
            // As with late registrations, a full queue is retried by the exit wait.
            // A closed channel may race a clean exit; the terminal result wins.
            let _ =
                self.send_global_shutdown(key, sender, observability_deadline, "global shutdown");
        }

        let observability_completion_deadline =
            pipeline_shutdown_completion_deadline(observability_deadline);
        for deployed_key in observability_keys {
            if let Err(error) =
                self.wait_for_global_shutdown_exit(&deployed_key, observability_completion_deadline)
            {
                self.record_async_global_shutdown_failure(format!(
                    "system observability shutdown did not complete: {error}"
                ));
            }
        }
    }

    /// Marks one finite phased-shutdown coordinator complete and wakes teardown.
    fn finish_global_shutdown_coordinator(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.global_shutdown_coordinators = state.global_shutdown_coordinators.saturating_sub(1);
        self.state_changed.notify_all();
    }

    /// Waits for all phased global-shutdown coordinators to exhaust their finite budgets.
    ///
    /// Returns `true` when an engine-wide shutdown request was observed. A `false`
    /// result lets controller teardown retain its fallback for unrelated wakeups.
    pub(crate) fn wait_for_global_shutdown_completion(&self) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.global_shutdown_coordinators > 0 {
            state = self
                .state_changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        state.global_shutdown_requested
    }

    /// Returns whether every runtime instance and its failure processing have finished.
    pub(crate) fn all_instances_exited(&self) -> bool {
        !self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .has_unfinished_instances()
    }

    /// The controller can retry after handoff once producers exit or exhaust their grace.
    pub(crate) fn can_retry_observability_shutdown(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (state.instance_wait_released || state.active_producer_keys().next().is_none())
            && state.active_instance_keys().any(is_observability_instance)
    }

    /// Records a delayed global-shutdown failure for final controller teardown.
    fn record_async_global_shutdown_failure(&self, message: String) {
        otel_warn!(
            "controller.global_shutdown.async_phase_failed",
            error = message.as_str()
        );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.first_error.is_none() {
            state.first_error = Some(message);
        }
        // If the coordinator could not start, producers still own their
        // remaining grace. The main thread bounds that wait itself.
        if !state.has_pending_producer_work()
            || state
                .producer_completion_deadline()
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            state.instance_wait_released = true;
        }
        self.state_changed.notify_all();
    }

    /// Starts a tracked shutdown operation for one logical pipeline.
    #[cfg(test)]
    pub(super) fn request_shutdown_pipeline(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        self.request_shutdown_pipeline_for_initiator(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            None,
        )
    }

    /// Starts a tracked shutdown with its external initiator.
    pub(super) fn request_shutdown_pipeline_with_initiator(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        initiator: PipelineShutdownInitiator,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        self.request_shutdown_pipeline_for_initiator(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            Some(initiator),
        )
    }

    fn request_shutdown_pipeline_for_initiator(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        initiator: Option<PipelineShutdownInitiator>,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        // Keep the reservation alive until active_shutdowns contains the
        // accepted operation. A failure in the cancel-to-insert window is then
        // treated as part of shutdown instead of starting a replacement.
        let _reservation = self.begin_pipeline_operation_reservation(
            PipelineKey::new(
                pipeline_group_id.to_owned().into(),
                pipeline_id.to_owned().into(),
            ),
            PipelineOperationKind::Shutdown,
        )?;
        self.request_shutdown_pipeline_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            None,
            initiator,
        )
    }

    pub(super) fn request_shutdown_pipeline_for_engine_operation(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        engine_operation_id: Option<&str>,
        initiator: Option<PipelineShutdownInitiator>,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        self.cancel_runtime_recoveries_for_pipeline(&PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        ));
        let plan = self.prepare_shutdown_plan_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            engine_operation_id,
            initiator,
        )?;
        self.quiesce_work_coordinators(Some(&PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        )));
        self.spawn_shutdown_for_engine_operation(plan, engine_operation_id)
    }

    /// Blocks until all active runtime instances have exited, or until the wait
    /// is released via [`release_instance_wait`](Self::release_instance_wait).
    pub(crate) fn wait_until_all_instances_exit(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.has_unfinished_instances() && !state.instance_wait_released {
            state = self
                .state_changed
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// Holds the observability shutdown phase until controller reporting completes.
    pub(crate) fn hold_controller_telemetry(&self) -> ControllerTelemetryGuard<'_, PData> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(!state.controller_telemetry_pending);
        state.controller_telemetry_pending = true;
        ControllerTelemetryGuard { runtime: self }
    }

    /// Waits at most until `deadline` for the controller's terminal metrics handoff.
    pub(super) fn wait_for_controller_telemetry(&self, deadline: Instant) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.controller_telemetry_pending {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next_state, _) = self
                .state_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
        }
        true
    }

    /// Blocks until an explicit global shutdown has been requested and every
    /// producer instance has exited, or until the wait is released after a fatal
    /// controller failure.
    ///
    /// Unlike [`wait_until_all_instances_exit`](Self::wait_until_all_instances_exit),
    /// this does not return merely because there are currently no active
    /// instances. Standard engine mode must remain alive for live-control
    /// operations even when it starts empty or the last pipeline stops.
    pub(crate) fn wait_until_global_shutdown_drains_or_released(&self) {
        let _ = self.wait_for_producer_drain(true);
    }

    /// Returns whether a fatal release interrupted the drain with producers still pending.
    fn wait_for_producer_drain(&self, require_shutdown: bool) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut next_retry = Instant::now();
        while !state.instance_wait_released
            && ((require_shutdown && !state.global_shutdown_requested)
                || state.has_pending_producer_work())
        {
            #[cfg(test)]
            if let Some(started) = state.producer_drain_wait_started.take() {
                let _ = started.send(());
            }
            // If the coordinator failed to start or panicked, no worker remains
            // to retry full queues or wake us at the original completion deadline.
            if state.global_shutdown_requested
                && state.global_shutdown_coordinators == 0
                && let Some(deadline) = state.producer_completion_deadline()
            {
                if Instant::now() >= deadline {
                    state.instance_wait_released = true;
                    self.state_changed.notify_all();
                    break;
                }
                state = self.wait_for_shutdown_progress(state, deadline, &mut next_retry);
            } else {
                state = self
                    .state_changed
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        state.has_pending_producer_work()
    }

    /// Releases [`wait_until_all_instances_exit`](Self::wait_until_all_instances_exit)
    /// unconditionally, even if runtime instances are still active.
    ///
    /// This is a fatal-shutdown escape hatch: when a controller extension fails
    /// or runtime recovery is exhausted, the engine tears down regardless of
    /// whether the graceful drain of pipeline instances completes. The main
    /// controller thread must not block forever if that drain stalls. The latch
    /// is one-way for the current run, after which the controller proceeds to
    /// teardown.
    pub(crate) fn release_instance_wait(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.instance_wait_released = true;
        self.state_changed.notify_all();
    }

    /// Blocks until non-observability instances and recovery workers finish. After a fatal
    /// release, retries shutdown and bounds the remaining wait by the original completion deadline.
    ///
    /// The system observability pipeline is deliberately excluded because it
    /// must remain alive to consume terminal telemetry from those producers.
    pub(crate) fn wait_until_all_producer_instances_exit(self: &Arc<Self>) {
        if self.wait_for_producer_drain(false) {
            // A full control queue may have rejected the initial fatal shutdown.
            let _ = self.request_shutdown_all(10);
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut next_retry = Instant::now();
            while state.has_pending_producer_work() {
                let deadline = state
                    .producer_completion_deadline()
                    .expect("shutdown established the producer deadline");
                if Instant::now() >= deadline {
                    break;
                }
                state = self.wait_for_shutdown_progress(state, deadline, &mut next_retry);
            }
        }
    }

    /// Blocks until every runtime instance exits or the timeout elapses.
    pub(crate) fn wait_until_all_instances_exit_for(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while state.has_unfinished_instances() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next_state, wait_result) = self
                .state_changed
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next_state;
            if wait_result.timed_out() && state.has_unfinished_instances() {
                return false;
            }
        }
        true
    }

    /// Returns the first runtime error observed by any watched pipeline thread.
    pub(crate) fn take_runtime_error(&self) -> Option<Error> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .first_error
            .as_ref()
            .map(|message| Error::PipelineRuntimeError {
                source: Box::new(io::Error::other(message.clone())),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recovery_policy() -> RuntimeRecoveryPolicy {
        RuntimeRecoveryPolicy {
            enabled: true,
            max_restarts: 10,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(30),
            startup_timeout: Duration::from_secs(30),
            reset_after: Duration::from_secs(60),
        }
    }

    /// Scenario: repeated failures consume increasingly delayed recovery attempts.
    /// Guarantees: exponential backoff starts at 250 ms and saturates at 30 seconds.
    #[test]
    fn runtime_recovery_backoff_grows_and_caps() {
        let policy = recovery_policy();

        assert_eq!(
            runtime_recovery_backoff(&policy, 1),
            Duration::from_millis(250)
        );
        assert_eq!(
            runtime_recovery_backoff(&policy, 2),
            Duration::from_millis(500)
        );
        assert_eq!(
            runtime_recovery_backoff(&policy, 8),
            Duration::from_secs(30)
        );
        assert_eq!(
            runtime_recovery_backoff(&policy, usize::MAX),
            Duration::from_secs(30)
        );
    }

    /// Scenario: a recovered runtime fails before and after its reset window.
    /// Guarantees: only a failure at least 60 seconds after readiness resets the streak.
    #[test]
    fn runtime_recovery_streak_resets_after_ready_window() {
        let now = Instant::now();

        assert!(!runtime_recovery_streak_expired(
            Some(now - Duration::from_secs(59)),
            Duration::from_secs(60),
            now,
        ));
        assert!(runtime_recovery_streak_expired(
            Some(now - Duration::from_secs(60)),
            Duration::from_secs(60),
            now,
        ));
        assert!(!runtime_recovery_streak_expired(
            None,
            Duration::from_secs(60),
            now,
        ));
    }
}
