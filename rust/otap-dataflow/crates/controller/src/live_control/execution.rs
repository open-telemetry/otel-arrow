// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Background rollout and shutdown execution.
//!
//! The planning module records accepted operations and spawns workers; this
//! module contains the worker bodies. Each worker updates per-core progress,
//! drives runtime instance launch/shutdown, commits successful generations, and
//! performs best-effort rollback when a multi-step rollout fails.

use super::*;

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControllerRuntime<PData>
{
    /// Emits the internal telemetry event for a rollout/shutdown worker panic.
    pub(super) fn report_controller_worker_panic(
        &self,
        pipeline_key: &PipelineKey,
        operation_kind: &'static str,
        operation_id: &str,
        report: &PanicReport,
    ) {
        let ErrorSummary::Pipeline {
            error_kind,
            message,
            source,
        } = report.error_summary()
        else {
            unreachable!("panic reports are always pipeline-level summaries");
        };

        otel_error!(
            "controller.worker_panic",
            pipeline_group_id = %pipeline_key.pipeline_group_id(),
            pipeline_id = %pipeline_key.pipeline_id(),
            operation_kind = operation_kind,
            operation_id = operation_id,
            error_kind = error_kind.as_str(),
            message = message.as_str(),
            source = source.as_deref().unwrap_or(""),
        );
    }

    /// Forces rollout terminal cleanup when the detached rollout worker panics.
    pub(super) fn handle_rollout_worker_panic(
        self: &Arc<Self>,
        pipeline_key: &PipelineKey,
        rollout_id: &str,
        thread_name: String,
        panic: Box<dyn Any + Send>,
    ) {
        let report = PanicReport::capture("rollout worker", panic, Some(thread_name), None, None);
        let failure_reason = report.summary_message();
        self.request_rollout_panic_candidate_cleanup(pipeline_key, rollout_id);
        self.update_rollout(pipeline_key, rollout_id, |rollout| {
            rollout.state = RolloutLifecycleState::Failed;
            rollout.failure_reason = Some(failure_reason.clone());
        });
        self.report_controller_worker_panic(pipeline_key, "rollout", rollout_id, &report);
        self.finish_rollout(pipeline_key, rollout_id);
    }

    /// Sends shutdown to candidate instances left behind by a panicking rollout worker.
    fn request_rollout_panic_candidate_cleanup(
        &self,
        pipeline_key: &PipelineKey,
        rollout_id: &str,
    ) {
        let (mut candidates, timeout_secs) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(rollout) = state.rollouts.get(rollout_id) else {
                return;
            };
            let target_generation = rollout.target_generation;
            let timeout_secs = rollout.drain_timeout_secs;

            // Only an uncommitted target generation is safe to clean up here.
            // Resize rollouts use the committed generation, and a post-commit
            // panic means the target generation is already the serving one.
            if state
                .logical_pipelines
                .get(pipeline_key)
                .is_some_and(|record| record.baseline_generation == target_generation)
            {
                return;
            }

            let candidates = state
                .runtime_instances
                .iter()
                .filter_map(|(deployed_key, instance)| {
                    if deployed_key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                        && deployed_key.pipeline_id == *pipeline_key.pipeline_id()
                        && deployed_key.deployment_generation == target_generation
                        && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                        && instance.control_sender.is_some()
                    {
                        Some(deployed_key.clone())
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            (candidates, timeout_secs)
        };
        candidates.sort_by_key(|deployed_key| deployed_key.core_id);

        for deployed_key in candidates {
            if let Err(message) =
                self.request_instance_shutdown(&deployed_key, timeout_secs, "rollout panic cleanup")
            {
                otel_error!(
                    "controller.rollout_panic_cleanup_failed",
                    pipeline_group_id = %deployed_key.pipeline_group_id.as_ref(),
                    pipeline_id = %deployed_key.pipeline_id.as_ref(),
                    core_id = deployed_key.core_id,
                    deployment_generation = deployed_key.deployment_generation,
                    rollout_id = rollout_id,
                    error = message.as_str(),
                );
            }
        }
    }

    /// Forces shutdown terminal cleanup when the detached shutdown worker panics.
    pub(super) fn handle_shutdown_worker_panic(
        &self,
        pipeline_key: &PipelineKey,
        shutdown_id: &str,
        thread_name: String,
        panic: Box<dyn Any + Send>,
    ) {
        let report = PanicReport::capture("shutdown worker", panic, Some(thread_name), None, None);
        let failure_reason = report.summary_message();
        self.update_shutdown(pipeline_key, shutdown_id, |shutdown| {
            shutdown.state = ShutdownLifecycleState::Failed;
            shutdown.failure_reason = Some(failure_reason.clone());
        });
        self.report_controller_worker_panic(pipeline_key, "shutdown", shutdown_id, &report);
    }

    /// Runs one accepted rollout plan and records its terminal state.
    pub(super) fn run_rollout(self: Arc<Self>, plan: CandidateRolloutPlan) {
        self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
            rollout.state = RolloutLifecycleState::Running;
        });

        let result = self
            .drain_residual_instances(&plan)
            .and_then(|()| match plan.action {
                RolloutAction::Create => self.run_create_rollout(&plan),
                RolloutAction::NoOp => Ok(()),
                RolloutAction::Replace => self.run_replace_rollout(&plan),
                RolloutAction::Resize => self.run_resize_rollout(&plan),
            });

        match result {
            Ok(()) => {
                self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
                    rollout.state = RolloutLifecycleState::Succeeded;
                    rollout.failure_reason = None;
                });
            }
            Err(RolloutExecutionError::Failed(reason)) => {
                self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
                    rollout.state = RolloutLifecycleState::Failed;
                    rollout.failure_reason = Some(reason);
                });
            }
            Err(RolloutExecutionError::RollbackFailed(reason)) => {
                self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
                    rollout.state = RolloutLifecycleState::RollbackFailed;
                    rollout.failure_reason = Some(reason);
                });
            }
        }

        self.finish_rollout(&plan.pipeline_key, &plan.rollout.rollout_id);
    }

    fn drain_residual_instances(
        &self,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), RolloutExecutionError> {
        if plan.residual_instances.is_empty() {
            return Ok(());
        }
        let mut by_core = BTreeMap::<_, Vec<_>>::new();
        let to_drain = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            // These exact keys were live at planning. Exit may prune their
            // records before admission; the active rollout now prevents pruning.
            let mut to_drain = Vec::new();
            for key in &plan.residual_instances {
                _ = by_core.entry(key.core_id).or_default();
                if state.runtime_instances.contains_key(key) {
                    to_drain.push(key.clone());
                }
            }
            to_drain
        };
        let results = self.cleanup_instances(
            &to_drain,
            plan.drain_timeout_secs,
            "uncommitted worker cleanup",
        );
        for (key, result) in to_drain.iter().zip(results) {
            if let Err(error) = result {
                by_core.entry(key.core_id).or_default().push(format!(
                    "could not retire core {} generation {}: {error}",
                    key.core_id, key.deployment_generation
                ));
            }
        }
        let mut errors = Vec::new();
        for (core, failures) in by_core {
            let (state, detail) = if failures.is_empty() {
                if !plan.current_serving_generations.contains_key(&core) {
                    self.observed_state_store
                        .clear_pipeline_serving_generation(plan.pipeline_key.clone(), core);
                }
                ("retired", None)
            } else {
                let detail = failures.join("; ");
                errors.push(detail.clone());
                ("failed", Some(detail))
            };
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                core,
                state,
                detail,
            );
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(RolloutExecutionError::Failed(errors.join("; ")))
        }
    }

    /// Drives one pipeline shutdown operation to completion or failure.
    pub(super) fn run_shutdown(self: Arc<Self>, plan: CandidateShutdownPlan) {
        self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
            shutdown.state = ShutdownLifecycleState::Running;
        });

        let drain_deadline = Instant::now() + Duration::from_secs(plan.timeout_secs.max(1));
        for deployed_key in &plan.target_instances {
            if let Err(message) = self.request_instance_shutdown_until(
                deployed_key,
                drain_deadline,
                "pipeline shutdown",
            ) {
                self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
                    shutdown.state = ShutdownLifecycleState::Failed;
                    shutdown.failure_reason = Some(message.clone());
                    if let Some(core) = shutdown.cores.iter_mut().find(|core| {
                        core.core_id == deployed_key.core_id
                            && core.deployment_generation == deployed_key.deployment_generation
                    }) {
                        core.state = "failed".to_owned();
                        core.updated_at = timestamp_now();
                        core.detail = Some(message.clone());
                    }
                });
                return;
            }

            self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
                if let Some(core) = shutdown.cores.iter_mut().find(|core| {
                    core.core_id == deployed_key.core_id
                        && core.deployment_generation == deployed_key.deployment_generation
                }) {
                    core.state = "shutdown_requested".to_owned();
                    core.updated_at = timestamp_now();
                }
            });
        }

        // All targets accepted the operator's stop. A late exit can still fail
        // the completion deadline, but it must not undo the operator's intent.
        if let Some(deployment) = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .logical_pipelines
            .get_mut(&plan.pipeline_key)
        {
            deployment.operator_stopped = true;
        }
        let deadline = pipeline_shutdown_completion_deadline(drain_deadline);
        let mut remaining: HashSet<_> = plan.target_instances.iter().cloned().collect();
        while !remaining.is_empty() {
            let mut completed = Vec::new();
            for deployed_key in &remaining {
                match self.instance_exit(deployed_key) {
                    Some(RuntimeInstanceExit::Success) => {
                        completed.push(deployed_key.clone());
                    }
                    Some(RuntimeInstanceExit::Error(error)) => {
                        self.update_shutdown(
                            &plan.pipeline_key,
                            &plan.shutdown.shutdown_id,
                            |shutdown| {
                                shutdown.state = ShutdownLifecycleState::Failed;
                                shutdown.failure_reason = Some(error.message.clone());
                                if let Some(core) = shutdown.cores.iter_mut().find(|core| {
                                    core.core_id == deployed_key.core_id
                                        && core.deployment_generation
                                            == deployed_key.deployment_generation
                                }) {
                                    core.state = "failed".to_owned();
                                    core.updated_at = timestamp_now();
                                    core.detail = Some(error.message.clone());
                                }
                            },
                        );
                        return;
                    }
                    None => {}
                }
            }

            for deployed_key in completed {
                let _ = remaining.remove(&deployed_key);
                self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
                    if let Some(core) = shutdown.cores.iter_mut().find(|core| {
                        core.core_id == deployed_key.core_id
                            && core.deployment_generation == deployed_key.deployment_generation
                    }) {
                        core.state = "exited".to_owned();
                        core.updated_at = timestamp_now();
                    }
                });
            }

            if remaining.is_empty() {
                break;
            }

            if Instant::now() >= deadline {
                let failure_reason = remaining
                    .iter()
                    .next()
                    .map(|deployed_key| {
                        format!(
                            "timed out waiting for pipeline {}:{} core={} generation={} to shut down",
                            deployed_key.pipeline_group_id.as_ref(),
                            deployed_key.pipeline_id.as_ref(),
                            deployed_key.core_id,
                            deployed_key.deployment_generation
                        )
                    })
                    .unwrap_or_else(|| "shutdown timed out".to_owned());
                self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
                    shutdown.state = ShutdownLifecycleState::Failed;
                    shutdown.failure_reason = Some(failure_reason.clone());
                    for deployed_key in &remaining {
                        if let Some(core) = shutdown.cores.iter_mut().find(|core| {
                            core.core_id == deployed_key.core_id
                                && core.deployment_generation == deployed_key.deployment_generation
                        }) {
                            core.state = "failed".to_owned();
                            core.updated_at = timestamp_now();
                            core.detail = Some(failure_reason.clone());
                        }
                    }
                });
                return;
            }

            thread::sleep(Duration::from_millis(50));
        }

        self.update_shutdown(&plan.pipeline_key, &plan.shutdown.shutdown_id, |shutdown| {
            shutdown.state = ShutdownLifecycleState::Succeeded;
        });
    }

    /// Creates a brand-new logical pipeline by launching all target instances.
    pub(super) fn run_create_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), RolloutExecutionError> {
        let mut launched = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(plan.step_timeout_secs);
        for core_id in &plan.target_assigned_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "starting",
                None,
            );
            let deployed_key = match self.launch_regular_pipeline_instance(
                &plan.target_deployment,
                *core_id,
                plan.target_deployment.baseline_generation,
            ) {
                Ok(deployed_key) => deployed_key,
                Err(err) => {
                    let reason = err.to_string();
                    self.update_rollout_core_state(
                        &plan.pipeline_key,
                        &plan.rollout.rollout_id,
                        *core_id,
                        "failed",
                        Some(reason.clone()),
                    );
                    // Create rollouts have no previous generation to restore, so a launch
                    // failure must tear down any candidate instances that were already started.
                    return self.rollback_create_rollout(plan, &launched, reason);
                }
            };
            launched.push(deployed_key);
        }

        for deployed_key in &launched {
            if let Err(reason) = self.wait_for_pipeline_ready(deployed_key, deadline) {
                return self.rollback_create_rollout(plan, &launched, reason);
            }
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                deployed_key.core_id,
                "ready",
                None,
            );
        }

        match self.commit_pipeline_deployment(plan) {
            Ok(()) => Ok(()),
            Err(reason) => self.rollback_create_rollout(plan, &launched, reason),
        }
    }

    /// Removes every launched candidate after a create rollout fails.
    pub(super) fn rollback_create_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
        launched: &[DeployedPipelineKey],
        failure_reason: String,
    ) -> Result<(), RolloutExecutionError> {
        self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
            rollout.state = RolloutLifecycleState::RollingBack;
            rollout.failure_reason = Some(failure_reason.clone());
        });
        let hosts = plan
            .target_deployment
            .work_coordinators
            .hosts
            .get()
            .and_then(|hosts| hosts.as_ref().ok())
            .filter(|hosts| hosts.has_hosts());
        if let Some(hosts) = hosts {
            hosts.bindings.begin_shutdown();
        }
        let mut rollback_errors = Vec::new();
        for key in launched {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                key.core_id,
                "rollback_starting",
                None,
            );
        }
        let cleanup_results =
            self.cleanup_instances(launched, plan.drain_timeout_secs, "candidate cleanup");
        for (key, cleanup_result) in launched.iter().zip(cleanup_results) {
            if let Err(cleanup_error) = cleanup_result {
                self.record_rollback_core_failure(
                    plan,
                    key.core_id,
                    format!(
                        "candidate cleanup failed for {}:{} core={} generation={}: \
                         {cleanup_error}",
                        key.pipeline_group_id.as_ref(),
                        key.pipeline_id.as_ref(),
                        key.core_id,
                        key.deployment_generation,
                    ),
                    &mut rollback_errors,
                );
                continue;
            }
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                key.core_id,
                "rolled_back",
                None,
            );
        }
        if let Some(hosts) = hosts
            && let Err(error) = hosts.shutdown()
        {
            rollback_errors.push(error.to_string());
        }
        Self::rollback_outcome(failure_reason, rollback_errors)
    }

    /// Marks one core as failed during rollback and remembers the error so the
    /// rollback can keep processing the remaining cores.
    fn record_rollback_core_failure(
        &self,
        plan: &CandidateRolloutPlan,
        core_id: usize,
        detail: String,
        rollback_errors: &mut Vec<String>,
    ) {
        self.update_rollout_core_state(
            &plan.pipeline_key,
            &plan.rollout.rollout_id,
            core_id,
            "rollback_failed",
            Some(detail.clone()),
        );
        rollback_errors.push(detail);
    }

    /// Returns the terminal rollback result: the original failure when every
    /// rollback step succeeded, otherwise `RollbackFailed` listing every step
    /// that did not.
    fn rollback_outcome(
        failure_reason: String,
        rollback_errors: Vec<String>,
    ) -> Result<(), RolloutExecutionError> {
        if rollback_errors.is_empty() {
            Err(RolloutExecutionError::Failed(failure_reason))
        } else {
            Err(RolloutExecutionError::RollbackFailed(format!(
                "{failure_reason}; {}",
                rollback_errors.join("; ")
            )))
        }
    }

    /// Resizes a listener-free pipeline when only core allocation changed and common cores stay
    /// untouched.
    pub(super) fn run_resize_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), RolloutExecutionError> {
        let Some(current_deployment) = plan.current_deployment.as_ref() else {
            return Err(RolloutExecutionError::Failed(
                "internal error: resize rollout missing current deployment".to_owned(),
            ));
        };
        let active_generation = current_deployment.baseline_generation;
        let mut started_cores = Vec::new();
        let mut retired_cores = Vec::new();

        for core_id in &plan.resize_start_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "starting",
                None,
            );

            let new_key = match self.launch_regular_pipeline_instance(
                &plan.target_deployment,
                *core_id,
                active_generation,
            ) {
                Ok(new_key) => new_key,
                Err(err) => {
                    let reason = err.to_string();
                    self.update_rollout_core_state(
                        &plan.pipeline_key,
                        &plan.rollout.rollout_id,
                        *core_id,
                        "failed",
                        Some(reason.clone()),
                    );
                    return self.rollback_resize_rollout(
                        plan,
                        &started_cores,
                        &retired_cores,
                        reason,
                    );
                }
            };
            let ready_deadline = Instant::now() + Duration::from_secs(plan.step_timeout_secs);
            if let Err(reason) = self.wait_for_pipeline_ready(&new_key, ready_deadline) {
                let mut cleanup_cores = started_cores.clone();
                cleanup_cores.push(*core_id);
                return self.rollback_resize_rollout(plan, &cleanup_cores, &retired_cores, reason);
            }

            started_cores.push(*core_id);
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "started",
                None,
            );
        }

        for core_id in &plan.resize_stop_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "draining_old",
                None,
            );

            let old_key = DeployedPipelineKey {
                pipeline_group_id: plan.pipeline_group_id.clone(),
                pipeline_id: plan.pipeline_id.clone(),
                core_id: *core_id,
                deployment_generation: active_generation,
            };
            if let Err(reason) =
                self.shutdown_instance(&old_key, plan.drain_timeout_secs, "resize rollout drain")
            {
                return self.rollback_resize_rollout(plan, &started_cores, &retired_cores, reason);
            }

            retired_cores.push(*core_id);
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "retired",
                None,
            );
        }

        self.commit_pipeline_deployment(plan)
            .map_err(RolloutExecutionError::Failed)?;
        self.clear_pipeline_serving_generations(
            &plan.pipeline_key,
            plan.current_assigned_cores
                .iter()
                .chain(plan.target_assigned_cores.iter())
                .copied(),
        );
        Ok(())
    }

    /// Performs the serial rolling cutover used for topology or config changes.
    pub(super) fn run_replace_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), RolloutExecutionError> {
        let Some(_previous) = plan.current_deployment.as_ref() else {
            return Err(RolloutExecutionError::Failed(
                "internal error: replace rollout missing current deployment".to_owned(),
            ));
        };

        // The committed active generation is pipeline-wide, but automatic recovery
        // may have moved individual cores to newer generations. Seed status with
        // the plan's per-core snapshot so cutover and rollback address the runtime
        // that was actually serving when this rollout began.
        for (core_id, generation) in &plan.current_serving_generations {
            self.observed_state_store.set_pipeline_serving_generation(
                plan.pipeline_key.clone(),
                *core_id,
                *generation,
            );
        }

        let mut activated_added_cores = Vec::new();
        let mut switched_common_cores = Vec::new();
        let mut retired_removed_cores = Vec::new();

        for core_id in &plan.added_assigned_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "starting",
                None,
            );

            let new_key = match self.launch_regular_pipeline_instance(
                &plan.target_deployment,
                *core_id,
                plan.target_deployment.baseline_generation,
            ) {
                Ok(new_key) => new_key,
                Err(err) => {
                    let reason = err.to_string();
                    self.update_rollout_core_state(
                        &plan.pipeline_key,
                        &plan.rollout.rollout_id,
                        *core_id,
                        "failed",
                        Some(reason.clone()),
                    );
                    return self.rollback_replace_rollout(
                        plan,
                        &switched_common_cores,
                        &activated_added_cores,
                        &retired_removed_cores,
                        reason,
                    );
                }
            };
            let ready_deadline = Instant::now() + Duration::from_secs(plan.step_timeout_secs);
            if let Err(reason) = self.wait_for_pipeline_ready(&new_key, ready_deadline) {
                let mut cleanup_cores = activated_added_cores.clone();
                cleanup_cores.push(*core_id);
                return self.rollback_replace_rollout(
                    plan,
                    &switched_common_cores,
                    &cleanup_cores,
                    &retired_removed_cores,
                    reason,
                );
            }

            self.observed_state_store.set_pipeline_serving_generation(
                plan.pipeline_key.clone(),
                *core_id,
                plan.target_deployment.baseline_generation,
            );
            activated_added_cores.push(*core_id);
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "switched",
                None,
            );
        }

        for core_id in &plan.common_assigned_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "starting",
                None,
            );

            let new_key = match self.launch_regular_pipeline_instance(
                &plan.target_deployment,
                *core_id,
                plan.target_deployment.baseline_generation,
            ) {
                Ok(new_key) => new_key,
                Err(err) => {
                    let reason = err.to_string();
                    self.update_rollout_core_state(
                        &plan.pipeline_key,
                        &plan.rollout.rollout_id,
                        *core_id,
                        "failed",
                        Some(reason.clone()),
                    );
                    return self.rollback_replace_rollout(
                        plan,
                        &switched_common_cores,
                        &activated_added_cores,
                        &retired_removed_cores,
                        reason,
                    );
                }
            };
            let ready_deadline = Instant::now() + Duration::from_secs(plan.step_timeout_secs);
            if let Err(reason) = self.wait_for_pipeline_ready(&new_key, ready_deadline) {
                let mut cleanup_cores = activated_added_cores.clone();
                cleanup_cores.push(*core_id);
                return self.rollback_replace_rollout(
                    plan,
                    &switched_common_cores,
                    &cleanup_cores,
                    &retired_removed_cores,
                    reason,
                );
            }

            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "draining_old",
                None,
            );

            if let Some(previous_generation) =
                plan.current_serving_generations.get(core_id).copied()
            {
                // Never derive this key from the pipeline-wide active generation:
                // this core may be serving a generation created by recovery.
                let old_key = DeployedPipelineKey {
                    pipeline_group_id: plan.pipeline_group_id.clone(),
                    pipeline_id: plan.pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: previous_generation,
                };
                if let Err(reason) = self.shutdown_instance(
                    &old_key,
                    plan.drain_timeout_secs,
                    "rolling cutover drain",
                ) {
                    let mut cleanup_cores = activated_added_cores.clone();
                    cleanup_cores.push(*core_id);
                    return self.rollback_replace_rollout(
                        plan,
                        &switched_common_cores,
                        &cleanup_cores,
                        &retired_removed_cores,
                        reason,
                    );
                }
                switched_common_cores.push(*core_id);
            } else {
                // "Common" describes the requested core allocation, not runtime
                // liveness. With no serving predecessor, rollback must remove this
                // candidate just like a newly added core.
                activated_added_cores.push(*core_id);
            }

            self.observed_state_store.set_pipeline_serving_generation(
                plan.pipeline_key.clone(),
                *core_id,
                plan.target_deployment.baseline_generation,
            );
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "switched",
                None,
            );
        }

        for core_id in &plan.removed_assigned_cores {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "draining_old",
                None,
            );

            if let Some(previous_generation) =
                plan.current_serving_generations.get(core_id).copied()
            {
                // A removed core can also be on a recovered generation, so drain
                // the snapshotted serving instance rather than the committed one.
                let old_key = DeployedPipelineKey {
                    pipeline_group_id: plan.pipeline_group_id.clone(),
                    pipeline_id: plan.pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: previous_generation,
                };
                if let Err(reason) = self.shutdown_instance(
                    &old_key,
                    plan.drain_timeout_secs,
                    "resource policy rollout drain",
                ) {
                    return self.rollback_replace_rollout(
                        plan,
                        &switched_common_cores,
                        &activated_added_cores,
                        &retired_removed_cores,
                        reason,
                    );
                }
                retired_removed_cores.push(*core_id);
            }

            self.observed_state_store
                .clear_pipeline_serving_generation(plan.pipeline_key.clone(), *core_id);
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "retired",
                None,
            );
        }

        self.commit_pipeline_deployment(plan)
            .map_err(RolloutExecutionError::Failed)?;
        self.clear_pipeline_serving_generations(
            &plan.pipeline_key,
            plan.current_assigned_cores
                .iter()
                .chain(plan.target_assigned_cores.iter())
                .copied(),
        );
        Ok(())
    }

    /// Restores the prior core footprint after a resize rollout fails.
    pub(super) fn rollback_resize_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
        started_cores: &[usize],
        retired_cores: &[usize],
        failure_reason: String,
    ) -> Result<(), RolloutExecutionError> {
        self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
            rollout.state = RolloutLifecycleState::RollingBack;
            rollout.failure_reason = Some(failure_reason.clone());
        });
        let Some(previous) = plan.current_deployment.as_ref() else {
            return Err(RolloutExecutionError::RollbackFailed(
                "internal error: resize rollback missing current deployment".to_owned(),
            ));
        };
        let previous_generation = previous.baseline_generation;
        let mut rollback_errors = Vec::new();

        for core_id in retired_cores.iter().rev() {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rollback_starting",
                None,
            );

            if let Err(error) =
                self.relaunch_previous_instance(plan, previous, *core_id, previous_generation)
            {
                self.record_rollback_core_failure(plan, *core_id, error, &mut rollback_errors);
                continue;
            }
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rolled_back",
                None,
            );
        }

        // Retire temporary workers under one deadline, then return interrupted
        // incumbent failures to recovery under the original deployment.
        let started_keys = started_cores
            .iter()
            .rev()
            .map(|core_id| {
                self.update_rollout_core_state(
                    &plan.pipeline_key,
                    &plan.rollout.rollout_id,
                    *core_id,
                    "rollback_starting",
                    None,
                );
                DeployedPipelineKey {
                    pipeline_group_id: plan.pipeline_group_id.clone(),
                    pipeline_id: plan.pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: previous_generation,
                }
            })
            .collect::<Vec<_>>();
        let cleanup_results =
            self.cleanup_instances(&started_keys, plan.drain_timeout_secs, "rollback cleanup");
        for (new_key, cleanup_result) in started_keys.iter().zip(cleanup_results) {
            if let Err(error) = cleanup_result {
                self.record_rollback_core_failure(
                    plan,
                    new_key.core_id,
                    error,
                    &mut rollback_errors,
                );
                continue;
            }
            if let Some(failure) = plan.interrupted_repairs.get(new_key) {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                _ = state
                    .deferred_runtime_recoveries
                    .insert(new_key.clone(), failure.clone());
            }
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                new_key.core_id,
                "rolled_back",
                None,
            );
        }

        self.clear_pipeline_serving_generations(
            &plan.pipeline_key,
            plan.current_assigned_cores
                .iter()
                .chain(plan.target_assigned_cores.iter())
                .copied(),
        );
        Self::rollback_outcome(failure_reason, rollback_errors)
    }

    /// Relaunches the pre-rollout instance for one core and waits for it to be ready.
    fn relaunch_previous_instance(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
        previous: &LogicalPipelineDeployment,
        core_id: usize,
        previous_generation: u64,
    ) -> Result<(), String> {
        // A relaunched instance would be stopped immediately by global shutdown.
        if self.global_shutdown_requested() {
            return Err(format!(
                "previous instance on core {core_id} not restored: engine shutdown in progress"
            ));
        }
        let old_key = self
            .launch_regular_pipeline_instance(previous, core_id, previous_generation)
            .map_err(|err| err.to_string())?;
        let ready_deadline = Instant::now() + Duration::from_secs(plan.step_timeout_secs);
        self.wait_for_pipeline_ready(&old_key, ready_deadline)?;
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state
            .runtime_instances
            .get(&old_key)
            .is_some_and(|instance| matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active))
            && let Some(recovery) = state
                .runtime_recoveries
                .get_mut(&(plan.pipeline_key.clone(), core_id))
            && recovery.serving_generation == previous_generation
        {
            recovery.ready_since = Some(Instant::now());
            recovery.rollback_candidate = false;
        }
        Ok(())
    }

    /// Restores the per-core serving view captured before a replace rollout.
    fn restore_replace_rollback_serving_generations(
        &self,
        plan: &CandidateRolloutPlan,
        committed_generation: u64,
    ) {
        let core_ids = plan
            .current_assigned_cores
            .iter()
            .chain(plan.target_assigned_cores.iter())
            .copied()
            .collect::<HashSet<_>>();
        for core_id in core_ids {
            match plan.current_serving_generations.get(&core_id).copied() {
                Some(generation) if generation != committed_generation => {
                    // Recovery can place one core on a generation newer than the
                    // pipeline-wide committed config. Keep that override after
                    // rollback or status aggregation will silently omit the core.
                    self.observed_state_store.set_pipeline_serving_generation(
                        plan.pipeline_key.clone(),
                        core_id,
                        generation,
                    );
                }
                Some(_) | None => {
                    // The committed generation is selected without an overlay,
                    // and target-only cores have no pre-rollout serving runtime.
                    self.observed_state_store
                        .clear_pipeline_serving_generation(plan.pipeline_key.clone(), core_id);
                }
            }
        }
    }

    /// Restores the previous serving generation after a replace rollout fails.
    pub(super) fn rollback_replace_rollout(
        self: &Arc<Self>,
        plan: &CandidateRolloutPlan,
        switched_common_cores: &[usize],
        activated_added_cores: &[usize],
        retired_removed_cores: &[usize],
        failure_reason: String,
    ) -> Result<(), RolloutExecutionError> {
        self.update_rollout(&plan.pipeline_key, &plan.rollout.rollout_id, |rollout| {
            rollout.state = RolloutLifecycleState::RollingBack;
            rollout.failure_reason = Some(failure_reason.clone());
        });
        let Some(previous) = plan.current_deployment.as_ref() else {
            return Err(RolloutExecutionError::RollbackFailed(
                "internal error: replace rollback missing current deployment".to_owned(),
            ));
        };
        let target_generation = plan.target_deployment.baseline_generation;
        let mut rollback_errors = Vec::new();
        // Switched cores whose previous instance could not be restored keep
        // serving the candidate instead of being left with no instance at all.
        let mut kept_candidate_cores = Vec::new();
        // Set once a switched core may run both its candidate and a restored
        // predecessor. Further restores would widen that overlap beyond one core.
        let mut overlap_unresolved = false;

        // Rollback must restore the exact pre-rollout generation for each core.
        // previous.baseline_generation only identifies the committed deployment and can
        // be older than a core-local generation installed by runtime recovery.
        for core_id in retired_removed_cores.iter().rev() {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rollback_starting",
                None,
            );

            let Some(previous_generation) = plan.current_serving_generations.get(core_id).copied()
            else {
                self.record_rollback_core_failure(
                    plan,
                    *core_id,
                    format!("missing previous serving generation for retired core {core_id}"),
                    &mut rollback_errors,
                );
                continue;
            };
            if let Err(error) =
                self.relaunch_previous_instance(plan, previous, *core_id, previous_generation)
            {
                self.record_rollback_core_failure(plan, *core_id, error, &mut rollback_errors);
                continue;
            }
            self.observed_state_store.set_pipeline_serving_generation(
                plan.pipeline_key.clone(),
                *core_id,
                previous_generation,
            );
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rolled_back",
                None,
            );
        }

        for core_id in switched_common_cores.iter().rev() {
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rollback_starting",
                None,
            );

            let Some(previous_generation) = plan.current_serving_generations.get(core_id).copied()
            else {
                self.record_rollback_core_failure(
                    plan,
                    *core_id,
                    format!("missing previous serving generation for switched core {core_id}"),
                    &mut rollback_errors,
                );
                kept_candidate_cores.push(*core_id);
                continue;
            };
            if overlap_unresolved {
                self.record_rollback_core_failure(
                    plan,
                    *core_id,
                    format!(
                        "previous instance on core {core_id} not restored: an earlier core still overlaps"
                    ),
                    &mut rollback_errors,
                );
                kept_candidate_cores.push(*core_id);
                continue;
            }
            if let Err(mut error) =
                self.relaunch_previous_instance(plan, previous, *core_id, previous_generation)
            {
                let predecessor = DeployedPipelineKey {
                    pipeline_group_id: plan.pipeline_group_id.clone(),
                    pipeline_id: plan.pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: previous_generation,
                };
                let still_active = self
                    .state
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .runtime_instances
                    .get(&predecessor)
                    .is_some_and(|instance| {
                        matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                    });
                if still_active
                    && let Err(drain_error) = self.cleanup_instance(
                        &predecessor,
                        plan.drain_timeout_secs,
                        "unready predecessor cleanup",
                    )
                {
                    overlap_unresolved = true;
                    error = format!("{error}; unready predecessor cleanup failed: {drain_error}");
                }
                self.record_rollback_core_failure(plan, *core_id, error, &mut rollback_errors);
                kept_candidate_cores.push(*core_id);
                continue;
            }

            let new_key = DeployedPipelineKey {
                pipeline_group_id: plan.pipeline_group_id.clone(),
                pipeline_id: plan.pipeline_id.clone(),
                core_id: *core_id,
                deployment_generation: target_generation,
            };
            if let Err(error) =
                self.cleanup_instance(&new_key, plan.drain_timeout_secs, "rollback drain")
            {
                overlap_unresolved = true;
                self.record_rollback_core_failure(plan, *core_id, error, &mut rollback_errors);
                continue;
            }
            self.observed_state_store.set_pipeline_serving_generation(
                plan.pipeline_key.clone(),
                *core_id,
                previous_generation,
            );
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                *core_id,
                "rolled_back",
                None,
            );
        }

        // This set also includes common-core candidates that failed readiness
        // before cutover. Their incumbent remains selected even if cleanup fails.
        // All these candidates can be stopped together under one drain deadline.
        let added_keys = activated_added_cores
            .iter()
            .rev()
            .map(|core_id| {
                self.update_rollout_core_state(
                    &plan.pipeline_key,
                    &plan.rollout.rollout_id,
                    *core_id,
                    "rollback_starting",
                    None,
                );
                DeployedPipelineKey {
                    pipeline_group_id: plan.pipeline_group_id.clone(),
                    pipeline_id: plan.pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: target_generation,
                }
            })
            .collect::<Vec<_>>();
        let cleanup_results =
            self.cleanup_instances(&added_keys, plan.drain_timeout_secs, "rollback cleanup");
        for (new_key, cleanup_result) in added_keys.iter().zip(cleanup_results) {
            if let Err(error) = cleanup_result {
                self.record_rollback_core_failure(
                    plan,
                    new_key.core_id,
                    error,
                    &mut rollback_errors,
                );
                continue;
            }
            self.observed_state_store
                .clear_pipeline_serving_generation(plan.pipeline_key.clone(), new_key.core_id);
            self.update_rollout_core_state(
                &plan.pipeline_key,
                &plan.rollout.rollout_id,
                new_key.core_id,
                "rolled_back",
                None,
            );
        }
        self.restore_replace_rollback_serving_generations(plan, previous.baseline_generation);
        for core_id in kept_candidate_cores {
            self.keep_rollback_candidate(
                &plan.pipeline_key,
                core_id,
                target_generation,
                Instant::now(),
            );
        }
        Self::rollback_outcome(failure_reason, rollback_errors)
    }

    /// Keep serving the candidate without committing its config. If it fails,
    /// restart the committed deployment with that deployment's context bindings.
    pub(super) fn keep_rollback_candidate(
        &self,
        key: &PipelineKey,
        core: usize,
        generation: u64,
        now: Instant,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let deployment = &state.logical_pipelines[key];
        let bindings = Arc::clone(&deployment.context_bindings);
        let active = state
            .runtime_instances
            .get(&DeployedPipelineKey {
                pipeline_group_id: key.pipeline_group_id().clone(),
                pipeline_id: key.pipeline_id().clone(),
                core_id: core,
                deployment_generation: generation,
            })
            .is_some_and(|instance| matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active));
        let recovery = state
            .runtime_recoveries
            .entry((key.clone(), core))
            .or_insert_with(|| RuntimeRecoveryState::serving(generation, Arc::clone(&bindings)));
        recovery.context_bindings = bindings;
        recovery.serving_generation = generation;
        recovery.ready_since = active.then_some(now);
        recovery.rollback_candidate = true;
        self.observed_state_store
            .set_pipeline_serving_generation(key.clone(), core, generation);
    }

    /// Stops one undesired instance and succeeds once its runtime is confirmed terminal.
    pub(super) fn cleanup_instance(
        &self,
        key: &DeployedPipelineKey,
        timeout_secs: u64,
        reason: &str,
    ) -> Result<(), String> {
        if self.instance_exit(key).is_some() {
            return Ok(());
        }

        match self.shutdown_instance(key, timeout_secs, reason) {
            Ok(()) => Ok(()),
            Err(_) if self.instance_exit(key).is_some() => Ok(()),
            Err(error) => Err(error),
        }
    }

    /// Stops several undesired instances under one shared drain deadline.
    ///
    /// Shutdown is requested for every instance before waiting on any of them,
    /// like pipeline shutdown, so the worst case is one drain timeout no matter
    /// how many instances are stuck. Results are returned in input order with
    /// the same success rule as [`Self::cleanup_instance`].
    fn cleanup_instances(
        &self,
        keys: &[DeployedPipelineKey],
        timeout_secs: u64,
        reason: &str,
    ) -> Vec<Result<(), String>> {
        let drain_deadline = Instant::now() + Duration::from_secs(timeout_secs.max(1));
        // Ok(true): shutdown was requested and the exit must still be awaited.
        let requested = keys
            .iter()
            .map(|key| {
                if self.instance_exit(key).is_some() {
                    return Ok(false);
                }
                match self.dispatch_instance_shutdown(key, drain_deadline, reason) {
                    Ok(_) => Ok(true),
                    Err(_) if self.instance_exit(key).is_some() => Ok(false),
                    Err(error) => Err(error),
                }
            })
            .collect::<Vec<_>>();

        let completion_deadline = pipeline_shutdown_completion_deadline(drain_deadline);
        keys.iter()
            .zip(requested)
            .map(|(key, requested)| match requested {
                Ok(true) => match self.wait_for_instance_exit(key, completion_deadline) {
                    Ok(()) => Ok(()),
                    Err(_) if self.instance_exit(key).is_some() => Ok(()),
                    Err(error) => Err(error),
                },
                Ok(false) => Ok(()),
                Err(_) if self.instance_exit(key).is_some() => Ok(()),
                Err(error) => Err(error),
            })
            .collect()
    }
}
