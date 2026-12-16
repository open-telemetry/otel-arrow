// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Request planning, operation recording, and worker spawning.
//!
//! Planning converts admin requests into explicit candidate plans while holding
//! no long-running runtime resources. It also owns operation-record insertion
//! and status snapshot materialization because those steps are tightly coupled
//! to conflict detection and bounded history retention.

use super::*;

// Each non-noop rollout owns an OS thread, even when pipelines share cores.
const MAX_RECONCILE_WORKERS: usize = 4;

pub(super) struct ReconcilePlacement<'a> {
    reserved: &'a BTreeSet<usize>,
    pools: &'a CpuPoolPlacements,
    changing_pool: bool,
    omitted: bool,
}

enum WorkerFootprint {
    Assigned,
    KeepStopped,
    Restore(BTreeSet<usize>),
}

struct ResolvedRolloutTarget {
    pipeline: ResolvedPipelineConfig,
    bindings: Arc<CompiledContextBindings>,
    placement: PipelinePlacement,
    footprint: WorkerFootprint,
    defer_pool_declaration: bool,
}

struct ReconcileSchedule {
    ready: VecDeque<usize>,
    waiting: Vec<usize>,
    successors: Vec<Vec<usize>>,
    active: usize,
}

impl ReconcileSchedule {
    fn new(topics: impl ExactSizeIterator<Item = Vec<TopicName>>) -> Self {
        let mut schedule = Self {
            ready: VecDeque::new(),
            waiting: vec![0; topics.len()],
            successors: vec![Vec::new(); topics.len()],
            active: 0,
        };
        // Chain uses of each broker topic in existing plan order, not
        // publisher/consumer order: two pipelines can have disconnected paths.
        let mut last_on_topic = HashMap::<TopicName, usize>::new();
        for (index, topics) in topics.enumerate() {
            for topic in topics {
                if let Some(previous) = last_on_topic.insert(topic, index)
                    && previous != index
                {
                    schedule.successors[previous].push(index);
                    schedule.waiting[index] += 1;
                }
            }
            if schedule.waiting[index] == 0 {
                schedule.ready.push_back(index);
            }
        }
        schedule
    }

    fn admit(&mut self) -> Option<usize> {
        if self.active == MAX_RECONCILE_WORKERS {
            return None;
        }
        let index = self.ready.pop_front()?;
        self.active += 1;
        Some(index)
    }

    fn finish(&mut self, index: usize, succeeded: bool) {
        self.active -= 1;
        // A failed predecessor leaves its successors waiting. They are reported
        // as skipped once all independently runnable plans have finished.
        if !succeeded {
            return;
        }
        for &next in &self.successors[index] {
            self.waiting[next] -= 1;
            if self.waiting[next] == 0 {
                self.ready.push_back(next);
            }
        }
    }
}

pub(super) struct EngineOperationGuard<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> {
    runtime: Arc<ControllerRuntime<PData>>,
    operation_id: String,
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> EngineOperationGuard<PData>
{
    fn operation_id(&self) -> &str {
        &self.operation_id
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> Drop for EngineOperationGuard<PData>
{
    fn drop(&mut self) {
        let released = {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .active_engine_operation
                .as_deref()
                .is_some_and(|operation_id| operation_id == self.operation_id)
            {
                state.active_engine_operation = None;
                true
            } else {
                false
            }
        };
        if released {
            self.runtime.state_changed.notify_all();
            self.runtime.resume_all_deferred_runtime_recoveries();
        }
    }
}

pub(super) struct PipelineOperationReservationGuard<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> {
    runtime: Arc<ControllerRuntime<PData>>,
    pipeline_key: PipelineKey,
    reservation_id: u64,
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> Drop for PipelineOperationReservationGuard<PData>
{
    fn drop(&mut self) {
        let released = {
            let mut state = self
                .runtime
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .pipeline_operation_reservations
                .get(&self.pipeline_key)
                .is_some_and(|reservation| reservation.reservation_id == self.reservation_id)
            {
                let _ = state
                    .pipeline_operation_reservations
                    .remove(&self.pipeline_key);
                true
            } else {
                false
            }
        };
        if released {
            self.runtime.state_changed.notify_all();
            self.runtime
                .resume_deferred_runtime_recoveries_for_pipeline(&self.pipeline_key);
            self.runtime
                .prune_pipeline_runtime_and_history(&self.pipeline_key);
        }
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControllerRuntime<PData>
{
    fn engine_operation_allows(state: &ControllerRuntimeState, operation_id: Option<&str>) -> bool {
        match (state.active_engine_operation.as_deref(), operation_id) {
            (None, None) => true,
            (Some(active), Some(operation_id)) if active == operation_id => true,
            _ => false,
        }
    }

    pub(super) fn begin_named_engine_operation(
        self: &Arc<Self>,
        operation_id: String,
    ) -> Result<EngineOperationGuard<PData>, ControlPlaneError> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active_engine_operation.is_some()
                || !state.pipeline_operation_reservations.is_empty()
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            state.active_engine_operation = Some(operation_id.clone());
        }
        Ok(EngineOperationGuard {
            runtime: Arc::clone(self),
            operation_id,
        })
    }

    fn begin_reconcile_operation(
        self: &Arc<Self>,
    ) -> Result<(String, EngineOperationGuard<PData>), ControlPlaneError> {
        let reconcile_id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active_engine_operation.is_some()
                || !state.pipeline_operation_reservations.is_empty()
                || !state.active_rollouts.is_empty()
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let reconcile_id = format!("reconcile-{}", state.next_reconcile_id);
            state.next_reconcile_id += 1;
            state.active_engine_operation = Some(reconcile_id.clone());
            reconcile_id
        };
        Ok((
            reconcile_id.clone(),
            EngineOperationGuard {
                runtime: Arc::clone(self),
                operation_id: reconcile_id,
            },
        ))
    }

    /// Reserves one pipeline lifecycle before cancellation releases the mutex.
    pub(super) fn begin_pipeline_operation_reservation(
        self: &Arc<Self>,
        pipeline_key: PipelineKey,
        kind: PipelineOperationKind,
    ) -> Result<PipelineOperationReservationGuard<PData>, ControlPlaneError> {
        let reservation_id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active_engine_operation.is_some()
                || state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
                || state
                    .pipeline_operation_reservations
                    .contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let reservation_id = state.next_pipeline_operation_reservation_id;
            state.next_pipeline_operation_reservation_id += 1;
            let _ = state.pipeline_operation_reservations.insert(
                pipeline_key.clone(),
                PipelineOperationReservationState {
                    reservation_id,
                    kind,
                },
            );
            reservation_id
        };
        self.state_changed.notify_all();
        Ok(PipelineOperationReservationGuard {
            runtime: Arc::clone(self),
            pipeline_key,
            reservation_id,
        })
    }

    /// Resolves controller-owned placement metadata for one pipeline.
    #[cfg(test)]
    pub(super) fn pipeline_placement_for_resolved(
        &self,
        resolved_pipeline: &ResolvedPipelineConfig,
    ) -> Result<PipelinePlacement, ControlPlaneError> {
        self.pipeline_placement_for_resolved_with_reserved(
            resolved_pipeline,
            BTreeSet::new(),
            &self.cpu_pools(),
        )
    }

    fn cpu_pools(&self) -> Arc<CpuPoolPlacements> {
        Arc::clone(
            &self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .cpu_pools,
        )
    }

    fn occupied_pool_cpus<'a>(&self, pools: &'a CpuPoolPlacements) -> BTreeMap<usize, &'a str> {
        let mut occupied: BTreeMap<_, _> = pools
            .cores
            .iter()
            .flat_map(|(name, cores)| cores.iter().map(move |c| (c.id, name.as_str())))
            .collect();
        if pools.members.is_empty() {
            return occupied;
        }
        // A failed rollback can leave a member on a CPU outside its committed
        // pool. Do not assign it to an outsider until the worker actually exits
        // and the logical deployment no longer claims it.
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        for (key, deployment) in &state.logical_pipelines {
            if let Some(name) = pools.members.get(key) {
                occupied.extend(
                    deployment
                        .placement
                        .cores
                        .iter()
                        .map(|c| (c.core_id.id, name.as_str())),
                );
            }
        }
        for (key, instance) in &state.runtime_instances {
            if matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                && let Some(name) = pools.members.get(&PipelineKey::new(
                    key.pipeline_group_id.clone(),
                    key.pipeline_id.clone(),
                ))
            {
                _ = occupied.insert(key.core_id, name.as_str());
            }
        }
        occupied
    }

    /// Reuses a member's pool placement or selects cores respecting pool reservations.
    pub(super) fn pipeline_placement_for_resolved_with_reserved(
        &self,
        resolved_pipeline: &ResolvedPipelineConfig,
        mut reserved_core_ids: BTreeSet<usize>,
        pools: &CpuPoolPlacements,
    ) -> Result<PipelinePlacement, ControlPlaneError> {
        let key = PipelineKey::new(
            resolved_pipeline.pipeline_group_id.clone(),
            resolved_pipeline.pipeline_id.clone(),
        );
        let allocation = &resolved_pipeline.policies.resources.core_allocation;
        Self::validate_cpu_pool_member(pools, &key, allocation.pool.as_ref())?;
        let cores = if let Some(name) = &allocation.pool {
            pools.cores[name].clone()
        } else {
            if allocation.strategy == CoreAllocationStrategy::CoreCount
                && allocation.count.unwrap_or(0) == 0
                && pools.cores.contains_key(AUTO_CPU_POOL)
            {
                return Err(ControlPlaneError::InvalidRequest {
                    message:
                        "core_count requesting all unreserved cores conflicts with CPU pool `auto`"
                            .to_owned(),
                });
            }
            let occupied = if allocation.strategy == CoreAllocationStrategy::AllCores {
                BTreeMap::new()
            } else {
                self.occupied_pool_cpus(pools)
            };
            reserved_core_ids.extend(occupied.keys().copied());
            let cores = Controller::<PData>::select_cores_for_allocation_with_placement(
                self.available_core_ids.clone(),
                allocation,
                &self.topology,
                &reserved_core_ids,
            )
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
            if allocation.strategy == CoreAllocationStrategy::CoreSet
                && let Some((id, pool)) = cores
                    .iter()
                    .find_map(|c| occupied.get(&c.id).map(|pool| (c.id, pool)))
            {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!("CPU {id} is reserved by CPU pool `{pool}`"),
                });
            }
            cores
        };
        Ok(PipelinePlacement {
            pipeline_group_id: resolved_pipeline.pipeline_group_id.clone(),
            pipeline_id: resolved_pipeline.pipeline_id.clone(),
            cores: cores
                .into_iter()
                .map(|core_id| CorePlacement::from_core_id(core_id, &self.topology))
                .collect(),
        })
    }

    fn validate_cpu_pool_member(
        pools: &CpuPoolPlacements,
        key: &PipelineKey,
        pool: Option<&String>,
    ) -> Result<(), ControlPlaneError> {
        if pools.members.get(key) != pool {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: format!(
                    "changing CPU pool membership for `{}:{}` requires a restart",
                    key.pipeline_group_id(),
                    key.pipeline_id()
                ),
            });
        }
        Ok(())
    }

    fn core_allocation_reserves_exclusive_cores(strategy: &CoreAllocationStrategy) -> bool {
        // core_count avoids both explicit and pooled core_set placements.
        // all_cores remains shared.
        matches!(
            strategy,
            CoreAllocationStrategy::CoreCount | CoreAllocationStrategy::CoreSet
        )
    }

    fn core_allocation_claims_controller_chosen_cores(strategy: &CoreAllocationStrategy) -> bool {
        matches!(strategy, CoreAllocationStrategy::CoreCount)
    }

    fn reserved_core_ids_except_locked(
        state: &ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        reserves_core: impl Fn(&CoreAllocationStrategy) -> bool,
    ) -> BTreeSet<usize> {
        let mut reserved_core_ids: BTreeSet<usize> = state
            .logical_pipelines
            .iter()
            .filter(|(key, _)| *key != pipeline_key)
            .filter(|(_, record)| {
                reserves_core(&record.resolved.policies.resources.core_allocation.strategy)
            })
            .flat_map(|(_, record)| record.placement.cores.iter().map(|core| core.core_id.id))
            .collect();

        reserved_core_ids.extend(
            state
                .runtime_instances
                .iter()
                .filter_map(|(key, instance)| {
                    ((key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                        || key.pipeline_id != *pipeline_key.pipeline_id())
                        && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                        && reserves_core(&instance.core_allocation_strategy))
                    .then_some(key.core_id)
                }),
        );
        for (key, rollout_id) in &state.active_rollouts {
            if key == pipeline_key {
                continue;
            }
            let Some(rollout) = state.rollouts.get(rollout_id) else {
                continue;
            };
            if reserves_core(&rollout.target_core_allocation_strategy) {
                reserved_core_ids.extend(
                    rollout
                        .target_placement
                        .cores
                        .iter()
                        .map(|core| core.core_id.id),
                );
            }
        }

        reserved_core_ids
    }

    fn reserved_core_ids_except(&self, pipeline_key: &PipelineKey) -> BTreeSet<usize> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::reserved_core_ids_except_locked(
            &state,
            pipeline_key,
            Self::core_allocation_reserves_exclusive_cores,
        )
    }

    fn conflicting_reserved_core_ids_locked(
        state: &ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        rollout: &RolloutRecord,
    ) -> Vec<usize> {
        // Pool reservations were checked during placement. For individual rollouts:
        // - core_count candidates conflict with committed/in-flight core_count and core_set.
        // - core_set candidates conflict only with committed/in-flight core_count, preserving
        //   explicit core_set-to-core_set overlap as operator intent.
        // - all_cores candidates remain shared and never conflict.
        let reserves_core = match rollout.target_core_allocation_strategy {
            CoreAllocationStrategy::CoreCount => Self::core_allocation_reserves_exclusive_cores,
            CoreAllocationStrategy::CoreSet => Self::core_allocation_claims_controller_chosen_cores,
            CoreAllocationStrategy::AllCores => return Vec::new(),
        };

        let target_core_ids: BTreeSet<_> = rollout
            .target_placement
            .cores
            .iter()
            .map(|core| core.core_id.id)
            .collect();
        if target_core_ids.is_empty() {
            return Vec::new();
        }

        target_core_ids
            .intersection(&Self::reserved_core_ids_except_locked(
                state,
                pipeline_key,
                reserves_core,
            ))
            .copied()
            .collect()
    }

    fn conflicts_with_reserved_placement_locked(
        state: &ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        rollout: &RolloutRecord,
    ) -> bool {
        !Self::conflicting_reserved_core_ids_locked(state, pipeline_key, rollout).is_empty()
    }

    fn conflicting_projected_core_ids(
        rollout: &RolloutRecord,
        projected_exclusive_core_ids: &BTreeSet<usize>,
        projected_controller_chosen_core_ids: &BTreeSet<usize>,
    ) -> Vec<usize> {
        // Reconcile preflights the same overlap matrix that insert-time checks
        // enforce later:
        //
        // candidate  | conflicts with earlier desired placements from
        // -----------+-----------------------------------------------
        // core_count | core_count and core_set
        // core_set   | core_count only
        // all_cores  | nothing
        //
        // This catches order-dependent failures before any rollout mutates
        // live state, while still preserving explicit core_set-to-core_set
        // overlap as operator intent.
        let reserved_core_ids = match rollout.target_core_allocation_strategy {
            CoreAllocationStrategy::CoreCount => projected_exclusive_core_ids,
            CoreAllocationStrategy::CoreSet => projected_controller_chosen_core_ids,
            CoreAllocationStrategy::AllCores => return Vec::new(),
        };
        rollout
            .target_placement
            .cores
            .iter()
            .map(|core| core.core_id.id)
            .filter(|core_id| reserved_core_ids.contains(core_id))
            .collect()
    }

    fn project_rollout_reservation(
        rollout: &RolloutRecord,
        projected_exclusive_core_ids: &mut BTreeSet<usize>,
        projected_controller_chosen_core_ids: &mut BTreeSet<usize>,
    ) {
        let target_core_ids = rollout
            .target_placement
            .cores
            .iter()
            .map(|core| core.core_id.id);
        match rollout.target_core_allocation_strategy {
            CoreAllocationStrategy::CoreCount => {
                let target_core_ids: Vec<_> = target_core_ids.collect();
                projected_exclusive_core_ids.extend(target_core_ids.iter().copied());
                projected_controller_chosen_core_ids.extend(target_core_ids);
            }
            CoreAllocationStrategy::CoreSet => {
                projected_exclusive_core_ids.extend(target_core_ids);
            }
            CoreAllocationStrategy::AllCores => {}
        }
    }

    fn current_reserved_conflicting_core_ids(
        &self,
        pipeline_key: &PipelineKey,
        rollout: &RolloutRecord,
    ) -> Vec<usize> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::conflicting_reserved_core_ids_locked(&state, pipeline_key, rollout)
    }

    fn reconcile_placement_phase_for_strategy(strategy: &CoreAllocationStrategy) -> u8 {
        match strategy {
            CoreAllocationStrategy::CoreSet => 0,
            CoreAllocationStrategy::CoreCount => 1,
            CoreAllocationStrategy::AllCores => 2,
        }
    }

    /// Reports which active cores still belong to the current committed generation.
    pub(super) fn active_runtime_core_state(
        &self,
        pipeline_key: &PipelineKey,
        active_generation: u64,
    ) -> ActiveRuntimeCoreState {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut current_generation_cores = Vec::new();
        let mut unready_cores = HashSet::new();
        let mut has_foreign_active_generations = false;
        let mut active_generations: HashMap<usize, Vec<u64>> = HashMap::new();
        let mut residual_instances = Vec::new();

        for (deployed_key, instance) in &state.runtime_instances {
            if deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
                || !matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
            {
                continue;
            }

            // Rollback can leave a never-ready predecessor beside its serving
            // candidate. That predecessor is cleanup work even if the candidate exits.
            let ready = instance.control_sender.is_some()
                && instance
                    .startup_ready
                    .load(std::sync::atomic::Ordering::Acquire);
            if !ready {
                let recovery = state
                    .runtime_recoveries
                    .get(&(pipeline_key.clone(), deployed_key.core_id));
                if recovery
                    .is_some_and(|r| r.serving_generation != deployed_key.deployment_generation)
                {
                    residual_instances.push(deployed_key.clone());
                    continue;
                }
                if recovery.is_some() || deployed_key.deployment_generation == active_generation {
                    _ = unready_cores.insert(deployed_key.core_id);
                }
            }
            if deployed_key.deployment_generation == active_generation {
                current_generation_cores.push(deployed_key.core_id);
            } else {
                has_foreign_active_generations = true;
            }
            active_generations
                .entry(deployed_key.core_id)
                .or_default()
                .push(deployed_key.deployment_generation);
        }

        current_generation_cores.sort_unstable();
        current_generation_cores.dedup();
        let mut has_missing_serving_generation = false;
        let mut has_unpromoted_generation = false;
        let serving_generations = active_generations
            .into_iter()
            .map(|(core_id, generations)| {
                let recovery = state
                    .runtime_recoveries
                    .get(&(pipeline_key.clone(), core_id));
                let recovered_generation = recovery
                    .map(|recovery| recovery.serving_generation)
                    .filter(|generation| generations.contains(generation));
                has_missing_serving_generation |=
                    recovery.is_some() && recovered_generation.is_none();
                has_unpromoted_generation |= generations.iter().any(|&generation| {
                    generation != active_generation
                        && !recovery.is_some_and(|r| {
                            r.serving_generation == generation
                                && !r.rollback_candidate
                                && r.ready_since.is_some()
                                && r.candidate_generation.is_none()
                        })
                });
                // Rollback can explicitly keep a candidate serving beside a
                // stuck predecessor. Protect that choice during cleanup; it is
                // not a recovery promotion or a change to the committed config.
                let generation = recovered_generation
                    .or_else(|| {
                        generations
                            .contains(&active_generation)
                            .then_some(active_generation)
                    })
                    .unwrap_or_else(|| *generations.iter().max().expect("active core"));
                residual_instances.extend(
                    generations
                        .into_iter()
                        .filter(|other| *other != generation)
                        .map(|other| DeployedPipelineKey {
                            pipeline_group_id: pipeline_key.pipeline_group_id().clone(),
                            pipeline_id: pipeline_key.pipeline_id().clone(),
                            core_id,
                            deployment_generation: other,
                        }),
                );
                (core_id, generation)
            })
            .collect();
        ActiveRuntimeCoreState {
            unready_cores,
            current_generation_cores,
            has_foreign_active_generations,
            has_unpromoted_generation,
            has_missing_serving_generation,
            residual_instances,
            serving_generations,
        }
    }

    /// Builds the effective runtime topic profile map used to reject broker mutations.
    pub(super) fn pipeline_topic_profiles(
        config: &OtelDataflowSpec,
    ) -> Result<HashMap<TopicName, TopicRuntimeProfile>, ControlPlaneError> {
        let (global_names, group_names) =
            Controller::<PData>::build_declared_topic_name_maps(config).map_err(|err| {
                ControlPlaneError::InvalidRequest {
                    message: err.to_string(),
                }
            })?;
        Controller::<PData>::validate_topic_wiring_acyclic(config, &global_names, &group_names)
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
        let (inferred_modes, _) =
            Controller::<PData>::infer_topic_modes(config, &global_names, &group_names).map_err(
                |err| ControlPlaneError::InvalidRequest {
                    message: err.to_string(),
                },
            )?;
        let default_selection_policy = config.engine.topics.impl_selection;

        let mut profiles = HashMap::new();
        for (topic_name, spec) in &config.topics {
            let TopicSpec {
                description: _,
                backend,
                impl_selection,
                policies,
            } = spec;
            let declared_name = global_names
                .get(topic_name)
                .ok_or_else(|| ControlPlaneError::Internal {
                    message: format!(
                        "missing declared topic name for global topic `{}` while building runtime profiles",
                        topic_name.as_ref()
                    ),
                })?
                .clone();
            let topology_mode = inferred_modes
                .get(&declared_name)
                .copied()
                .unwrap_or(InferredTopicMode::Mixed);
            let selection_policy = impl_selection.unwrap_or(default_selection_policy);
            let selected_mode = Controller::<PData>::apply_topic_impl_selection_policy(
                topology_mode,
                selection_policy,
            );
            _ = profiles.insert(
                declared_name,
                TopicRuntimeProfile {
                    backend: *backend,
                    policies: policies.clone(),
                    selected_mode,
                },
            );
        }

        for (group_id, group_cfg) in &config.groups {
            for (topic_name, spec) in &group_cfg.topics {
                let TopicSpec {
                    description: _,
                    backend,
                    impl_selection,
                    policies,
                } = spec;
                let declared_name = group_names
                    .get(&(group_id.clone(), topic_name.clone()))
                    .ok_or_else(|| ControlPlaneError::Internal {
                        message: format!(
                            "missing declared topic name for group `{}` topic `{}` while building runtime profiles",
                            group_id.as_ref(),
                            topic_name.as_ref()
                        ),
                    })?
                    .clone();
                let topology_mode = inferred_modes
                    .get(&declared_name)
                    .copied()
                    .unwrap_or(InferredTopicMode::Mixed);
                let selection_policy = impl_selection.unwrap_or(default_selection_policy);
                let selected_mode = Controller::<PData>::apply_topic_impl_selection_policy(
                    topology_mode,
                    selection_policy,
                );
                _ = profiles.insert(
                    declared_name,
                    TopicRuntimeProfile {
                        backend: *backend,
                        policies: policies.clone(),
                        selected_mode,
                    },
                );
            }
        }

        Ok(profiles)
    }

    fn validate_live_state_dir_unchanged(
        current_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
    ) -> Result<(), ControlPlaneError> {
        if current_config.engine.state_dir != desired_config.engine.state_dir {
            return Err(ControlPlaneError::InvalidRequest {
                message: "engine.state_dir cannot be added, removed, or changed at runtime; restart the engine to select a different state location".to_owned(),
            });
        }
        Ok(())
    }

    // The process-wide memory limiter owns a runtime pressure-monitoring task
    // that is created during controller startup. Live reconciliation can replace
    // pipelines, but it does not currently restart or reconfigure that task, so
    // keep the pressure source immutable for live updates.
    fn validate_live_memory_limiter_unchanged(
        current_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
    ) -> Result<(), ControlPlaneError> {
        let current = current_config
            .policies
            .resources()
            .and_then(|resources| resources.memory_limiter.as_ref());
        let desired = desired_config
            .policies
            .resources()
            .and_then(|resources| resources.memory_limiter.as_ref());
        if current != desired {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: "live reconciliation does not support changing the process memory limiter; restart required"
                    .to_owned(),
            });
        }
        Ok(())
    }

    fn validate_topic_profiles_unchanged(
        current_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
    ) -> Result<(), ControlPlaneError> {
        let current_profiles = Self::pipeline_topic_profiles(current_config)?;
        let desired_profiles = Self::pipeline_topic_profiles(desired_config)?;
        if current_profiles != desired_profiles {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: "live reconciliation does not support changing the topic broker configuration; restart required"
                    .to_owned(),
            });
        }
        Ok(())
    }

    // Runtime log filtering is live-reconfigurable and custom values are metadata.
    // Every other engine field remains startup-owned until it has an explicit apply path.
    fn validate_live_engine_config_supported(
        current_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
    ) -> Result<(), ControlPlaneError> {
        let mut desired_engine = desired_config.engine.clone();
        desired_engine.telemetry.logs.level = current_config.engine.telemetry.logs.level.clone();
        desired_engine.custom = current_config.engine.custom.clone();
        // Compare codec declarations separately after inheritance and registered
        // defaults are resolved, allowing equivalent inline/named declarations.
        desired_engine.observability.pipeline.codecs =
            current_config.engine.observability.pipeline.codecs.clone();
        if desired_engine != current_config.engine {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: "live reconciliation does not support changing this engine configuration; restart required"
                    .to_owned(),
            });
        }
        Ok(())
    }

    fn validate_live_shared_policies_unchanged(
        current_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
        rename: Option<(&str, &str)>,
    ) -> Result<(), ControlPlaneError> {
        // Context declarations are excluded here: pipelines whose context declarations
        // or selected composite definitions change are replaced, and engine-wide
        // original-name retention is checked when bindings compile. An absent group-level policy block is treated like
        // one that only declares context entries, so moving context declarations
        // between scopes is not mistaken for a shared-policy change.
        fn normalized_policies(
            policies: Option<&otel_arrow_dfe_config::policy::Policies>,
            rename: Option<(&str, &str)>,
        ) -> otel_arrow_dfe_config::policy::Policies {
            let mut normalized = policies
                .map(otel_arrow_dfe_config::policy::Policies::without_context)
                .unwrap_or_default();
            if let Some(mut resources) = normalized.resources().cloned() {
                resources.cpu_pools = None;
                if let Some((old, new)) = rename
                    && let Some(pool) = resources
                        .core_allocation
                        .as_mut()
                        .and_then(|a| a.pool.as_mut())
                    && pool == old
                {
                    *pool = new.to_owned();
                }
                normalized.set_resources(resources);
            }
            normalized
        }

        let root_policies = |spec: &OtelDataflowSpec, rename| {
            let mut policies = normalized_policies(Some(&spec.policies), rename);
            // A catalog can be the only reason the root resources block exists.
            if policies.resources().is_none() {
                policies.set_resources(Default::default());
            }
            policies
        };
        let top_level_changed =
            root_policies(current_config, rename) != root_policies(desired_config, None);
        let group_policy_changed = desired_config
            .groups
            .iter()
            .any(|(group_id, desired_group)| {
                let desired_normalized = normalized_policies(desired_group.policies.as_ref(), None);
                match current_config.groups.get(group_id) {
                    Some(current_group) => {
                        let current_normalized =
                            normalized_policies(current_group.policies.as_ref(), rename);
                        current_normalized != desired_normalized
                            && (!current_group.pipelines.is_empty()
                                || !desired_group.pipelines.is_empty())
                    }
                    None => {
                        desired_normalized != otel_arrow_dfe_config::policy::Policies::default()
                            && !desired_group.pipelines.is_empty()
                    }
                }
            });
        if top_level_changed || group_policy_changed {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: "live reconciliation does not support changing top-level or group policy declarations; move the changes to pipeline-level policies and retry"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// Rejects target changes that do not have a complete live-apply path.
    fn validate_reconcile_capabilities(
        current_config: &OtelDataflowSpec,
        target_config: &OtelDataflowSpec,
        rename: Option<(&str, &str)>,
    ) -> Result<(), ControlPlaneError> {
        Self::validate_live_engine_config_supported(current_config, target_config)?;
        Self::validate_topic_profiles_unchanged(current_config, target_config)?;
        Self::validate_live_memory_limiter_unchanged(current_config, target_config)?;
        Self::validate_live_shared_policies_unchanged(current_config, target_config, rename)
    }

    fn validate_live_observability_codecs_unchanged(
        current_config: &OtelDataflowSpec,
        target_resolved: &ResolvedOtelDataflowSpec,
    ) -> Result<(), ControlPlaneError> {
        let (_, _, current) = current_config.resolve().into_parts();
        let current = current.ok_or_else(|| ControlPlaneError::Internal {
            message: "current configuration is missing the observability pipeline".to_owned(),
        })?;
        let current_codecs =
            startup::canonical_codec_configuration(&current.codecs).map_err(|error| {
                ControlPlaneError::InvalidRequest {
                    message: error.to_string(),
                }
            })?;
        let target = target_resolved
            .pipelines
            .iter()
            .find(|pipeline| pipeline.role == ResolvedPipelineRole::ObservabilityInternal)
            .ok_or_else(|| ControlPlaneError::Internal {
                message: "target configuration is missing the observability pipeline".to_owned(),
            })?;
        if current_codecs != target.codecs {
            return Err(ControlPlaneError::UnsupportedMutation {
                message: "changing effective observability codec settings requires an engine restart; use group or pipeline bindings, or preserve an explicit observability override"
                    .to_owned(),
            });
        }
        Ok(())
    }

    /// Reserves, plans, and starts one explicit per-pipeline rollout.
    pub(super) fn request_reconfigure_pipeline(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        request: &ReconfigureRequest,
    ) -> Result<RolloutStatus, ControlPlaneError> {
        let pipeline_key = PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        );
        // The reservation is installed before recovery cancellation and remains
        // until active_rollouts contains the accepted rollout. Runtime failures
        // during planning therefore have an owner and cannot launch a candidate.
        let _reservation = self
            .begin_pipeline_operation_reservation(pipeline_key, PipelineOperationKind::Rollout)?;
        let plan = self.prepare_rollout_plan_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            request,
            None,
            None,
            None,
            None,
        )?;
        self.spawn_rollout(plan)
    }

    /// Classifies a reconfigure request and prepares the rollout state machine inputs.
    #[cfg(test)]
    pub(super) fn prepare_rollout_plan(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        request: &ReconfigureRequest,
    ) -> Result<CandidateRolloutPlan, ControlPlaneError> {
        self.prepare_rollout_plan_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            request,
            None,
            None,
            None,
            None,
        )
    }

    pub(super) fn compile_context_bindings(
        &self,
        resolved: &ResolvedOtelDataflowSpec,
    ) -> Result<Arc<CompiledContextBindings>, ControlPlaneError> {
        let context = self
            .pipeline_factory
            .compile_candidate_context(resolved, &self.context_runtime_requirements)
            .map_err(|error| ControlPlaneError::InvalidRequest {
                message: error.to_string(),
            })?;
        if !self
            .context_runtime_requirements
            .can_satisfy(&context.runtime_requirements)
        {
            return Err(ControlPlaneError::InvalidRequest {
                message: "request requires original transport-header names that the running engine does not preserve; restart the engine to apply this configuration".to_owned(),
            });
        }
        {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .latest_context_bindings
                .declarations_eq(&context.bindings)
            {
                return Ok(Arc::clone(&state.latest_context_bindings));
            }
        };
        Ok(context.bindings)
    }

    pub(super) fn prepare_rollout_plan_for_engine_operation(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        request: &ReconfigureRequest,
        planning_config: Option<&OtelDataflowSpec>,
        prepared_context_bindings: Option<Arc<CompiledContextBindings>>,
        engine_operation_id: Option<&str>,
        projected: Option<ReconcilePlacement<'_>>,
    ) -> Result<CandidateRolloutPlan, ControlPlaneError> {
        let pipeline_group_id: PipelineGroupId = pipeline_group_id.to_owned().into();
        let pipeline_id: PipelineId = pipeline_id.to_owned().into();
        let pipeline_key = PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone());

        let (live_config, base_config_revision, current_deployment) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let plan_config = planning_config.unwrap_or(&state.live_config);
            if !plan_config.groups.contains_key(&pipeline_group_id) {
                return Err(ControlPlaneError::GroupNotFound);
            }
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            (
                state.live_config.clone(),
                state.config_revision,
                state.logical_pipelines.get(&pipeline_key).cloned(),
            )
        };

        let candidate_pipeline = request.pipeline.clone();
        candidate_pipeline
            .validate(&pipeline_group_id, &pipeline_id)
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;

        let mut candidate_config = planning_config
            .cloned()
            .unwrap_or_else(|| live_config.clone());
        Self::validate_live_state_dir_unchanged(&live_config, &candidate_config)?;
        let group_cfg = candidate_config
            .groups
            .get_mut(&pipeline_group_id)
            .ok_or_else(|| ControlPlaneError::Internal {
                message: format!(
                    "group `{}` disappeared while preparing rollout plan",
                    pipeline_group_id.as_ref()
                ),
            })?;
        _ = group_cfg
            .pipelines
            .insert(pipeline_id.clone(), candidate_pipeline.clone());

        candidate_config
            .validate()
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
        let resolved_candidate_config = startup::resolve_and_validate_engine_components(
            &candidate_config,
            self.pipeline_factory,
        )
        .map_err(|error| ControlPlaneError::InvalidRequest {
            message: error.to_string(),
        })?;

        Self::validate_topic_profiles_unchanged(&live_config, &candidate_config)?;
        Self::validate_live_memory_limiter_unchanged(&live_config, &candidate_config)?;

        let context_bindings = match prepared_context_bindings {
            Some(policy) => policy,
            None => self.compile_context_bindings(&resolved_candidate_config)?,
        };
        let resolved_pipeline = resolved_candidate_config
            .pipelines
            .into_iter()
            .find(|pipeline| {
                pipeline.role == ResolvedPipelineRole::Regular
                    && pipeline.pipeline_group_id == pipeline_group_id
                    && pipeline.pipeline_id == pipeline_id
            })
            .ok_or_else(|| ControlPlaneError::Internal {
                message: "candidate pipeline disappeared during resolution".to_owned(),
            })?;
        let mut reserved_core_ids = self.reserved_core_ids_except(&pipeline_key);
        let committed_pools = self.cpu_pools();
        let pools = projected
            .as_ref()
            .map_or(committed_pools.as_ref(), |p| p.pools);
        if let Some(p) = &projected {
            reserved_core_ids.extend(p.reserved);
        }
        let target_pipeline_placement = self.pipeline_placement_for_resolved_with_reserved(
            &resolved_pipeline,
            reserved_core_ids,
            pools,
        )?;
        let keep_stopped = projected.as_ref().is_some_and(|p| p.omitted)
            && resolved_pipeline
                .policies
                .resources
                .core_allocation
                .pool
                .is_some()
            && current_deployment
                .as_ref()
                .is_some_and(|deployment| deployment.operator_stopped);
        self.plan_resolved_rollout(
            current_deployment,
            base_config_revision,
            ResolvedRolloutTarget {
                pipeline: resolved_pipeline,
                bindings: context_bindings,
                placement: target_pipeline_placement,
                footprint: if keep_stopped {
                    WorkerFootprint::KeepStopped
                } else {
                    WorkerFootprint::Assigned
                },
                defer_pool_declaration: projected.is_some_and(|p| p.changing_pool),
            },
            request.step_timeout_secs,
            request.drain_timeout_secs,
        )
    }

    fn plan_resolved_rollout(
        &self,
        mut current_deployment: Option<LogicalPipelineDeployment>,
        base_config_revision: u64,
        target: ResolvedRolloutTarget,
        step_timeout_secs: u64,
        drain_timeout_secs: u64,
    ) -> Result<CandidateRolloutPlan, ControlPlaneError> {
        let ResolvedRolloutTarget {
            pipeline: resolved_pipeline,
            bindings: context_bindings,
            placement: target_pipeline_placement,
            footprint,
            defer_pool_declaration,
        } = target;
        let pipeline_group_id = resolved_pipeline.pipeline_group_id.clone();
        let pipeline_id = resolved_pipeline.pipeline_id.clone();
        let pipeline_key = PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone());
        // Initial deployments may still contain declarations instead of canonical codecs.
        if let Some(record) = current_deployment.as_mut() {
            record.resolved.codecs = startup::canonical_codec_configuration(
                &record.resolved.codecs,
            )
            .map_err(|error| ControlPlaneError::InvalidRequest {
                message: error.to_string(),
            })?;
        }
        let mut target_listener_group_snapshot = listener_group::snapshot_for_pipeline(
            &resolved_pipeline,
            &target_pipeline_placement,
            0,
        );
        let target_has_listener_groups = !target_listener_group_snapshot.plans.is_empty();
        let current_assigned_cores: Vec<usize> = current_deployment
            .as_ref()
            .map(|record| {
                record
                    .placement
                    .cores
                    .iter()
                    .map(|core| core.core_id.id)
                    .collect()
            })
            .unwrap_or_default();
        let mut target_assigned_cores = target_pipeline_placement
            .cores
            .iter()
            .map(|core| core.core_id.id)
            .collect::<Vec<_>>();
        let current_core_set: HashSet<_> = current_assigned_cores.iter().copied().collect();
        let has_coordinators = |pipeline: &PipelineConfig| {
            self.pipeline_factory
                .work_coordinator_declarations(pipeline)
                .map(|roles| !roles.is_empty())
                .map_err(|e| ControlPlaneError::InvalidRequest {
                    message: e.to_string(),
                })
        };
        let coordinated_update = if let Some(current) = &current_deployment {
            has_coordinators(&current.resolved.pipeline)?
                || has_coordinators(&resolved_pipeline.pipeline)?
        } else {
            false
        };
        // Ordinary pipelines cancel recovery before classifying the serving fleet.
        // A Basic fleet cannot recover individual cores or mutate during planning.
        if !coordinated_update {
            self.cancel_runtime_recoveries_for_pipeline(&pipeline_key);
        }
        let mut active_runtime_state = self.active_runtime_core_state(
            &pipeline_key,
            current_deployment
                .as_ref()
                .map_or(0, |record| record.baseline_generation),
        );
        // A stopped member still reserves the pool's entire placement. Worker
        // actions, unlike reservations and listener snapshots, follow the footprint.
        let operator_stopped = matches!(footprint, WorkerFootprint::KeepStopped);
        match footprint {
            WorkerFootprint::KeepStopped => target_assigned_cores.clear(),
            WorkerFootprint::Restore(cores) => {
                target_assigned_cores.retain(|id| cores.contains(id))
            }
            _ => {}
        }
        let target_core_set: HashSet<_> = target_assigned_cores.iter().copied().collect();
        let mut residual_instances = active_runtime_state.residual_instances;
        // These instances have no committed predecessor to restore on rollback.
        // Remove them by exact generation, even on a core the new target will reuse.
        active_runtime_state
            .serving_generations
            .retain(|core_id, generation| {
                if current_core_set.contains(core_id) {
                    return true;
                }
                residual_instances.push(DeployedPipelineKey {
                    pipeline_group_id: pipeline_group_id.clone(),
                    pipeline_id: pipeline_id.clone(),
                    core_id: *core_id,
                    deployment_generation: *generation,
                });
                false
            });
        residual_instances.sort_by_key(|key| (key.core_id, key.deployment_generation));
        let active_core_set: HashSet<_> = active_runtime_state
            .current_generation_cores
            .iter()
            .copied()
            .filter(|id| current_core_set.contains(id))
            .collect();
        let common_assigned_cores: Vec<_> = target_assigned_cores
            .iter()
            .copied()
            .filter(|core_id| current_core_set.contains(core_id))
            .collect();
        let added_assigned_cores: Vec<_> = target_assigned_cores
            .iter()
            .copied()
            .filter(|core_id| !current_core_set.contains(core_id))
            .collect();
        let removed_assigned_cores: Vec<_> = current_assigned_cores
            .iter()
            .copied()
            .filter(|core_id| !target_core_set.contains(core_id))
            .collect();
        let resize_start_cores: Vec<_> = target_assigned_cores
            .iter()
            .copied()
            .filter(|core_id| !active_core_set.contains(core_id))
            .collect();
        let resize_stop_cores: Vec<_> = active_runtime_state
            .current_generation_cores
            .iter()
            .copied()
            .filter(|id| current_core_set.contains(id) && !target_core_set.contains(id))
            .collect();
        let action = if let Some(record) = current_deployment.as_ref() {
            // Resolved-policy equality excludes context definitions. The declaration
            // comparison covers the composite definitions that nodes select, so only
            // changes to selected definitions require replacement.
            let context_declarations_eq = record
                .context_bindings
                .pipeline_declarations_eq(&context_bindings, &pipeline_key);
            let runtime_matches = || {
                let previous = &record.resolved.policies.resources;
                let target = &resolved_pipeline.policies.resources;
                if !coordinated_update
                    && let (Some(old), Some(new)) =
                        (&previous.core_allocation.pool, &target.core_allocation.pool)
                    && old != new
                {
                    // A selector rename is metadata when the worker footprint is unchanged.
                    let mut renamed = previous.clone();
                    renamed
                        .core_allocation
                        .pool
                        .clone_from(&target.core_allocation.pool);
                    renamed == *target
                        && record
                            .resolved
                            .runtime_shape_matches_ignoring_resources(&resolved_pipeline)
                } else {
                    record.resolved.runtime_matches(&resolved_pipeline)
                }
            };
            // A pool selector does not change a worker's runtime. Count only
            // explicitly promoted recoveries, never a fallback live candidate.
            let pooled = resolved_pipeline
                .policies
                .resources
                .core_allocation
                .pool
                .is_some();
            let retained_ready = !pooled
                || common_assigned_cores
                    .iter()
                    .all(|id| !active_runtime_state.unready_cores.contains(id));
            let healthy_footprint = if pooled {
                !active_runtime_state.has_unpromoted_generation
                    && active_runtime_state.serving_generations.len() == target_core_set.len()
                    && target_core_set
                        .iter()
                        .all(|id| active_runtime_state.serving_generations.contains_key(id))
            } else {
                active_core_set == target_core_set
                    && !active_runtime_state.has_foreign_active_generations
            };
            let identical_update = record.placement == target_pipeline_placement
                && retained_ready
                && !active_runtime_state.has_missing_serving_generation
                && healthy_footprint
                && residual_instances.is_empty()
                && context_declarations_eq
                && runtime_matches();
            let cleanup_only = !residual_instances.is_empty()
                && active_core_set == target_core_set
                && runtime_matches();
            let resize_only = (current_core_set != target_core_set || cleanup_only)
                && retained_ready
                && !active_runtime_state.has_missing_serving_generation
                && active_runtime_state.serving_generations.values().all(|generation| *generation == record.baseline_generation)
                // Pool repair uses a new generation for a missing incumbent.
                && (!pooled || resize_start_cores.iter().all(|id| !current_core_set.contains(id)))
                && context_declarations_eq
                // Listener snapshots are immutable per worker. Retained cores cannot
                // participate in an in-place resize without keeping stale membership.
                && !target_has_listener_groups
                && record
                    .resolved
                    .runtime_shape_matches_ignoring_resources(&resolved_pipeline);
            if identical_update {
                RolloutAction::NoOp
            } else if resize_only {
                RolloutAction::Resize
            } else {
                RolloutAction::Replace
            }
        } else {
            RolloutAction::Create
        };
        if coordinated_update && action != RolloutAction::NoOp {
            return Err(ControlPlaneError::InvalidRequest {
                message: "Basic work coordination requires stop/delete and create for configuration or fleet changes".into(),
            });
        }
        let (resize_start_cores, resize_stop_cores) = match action {
            RolloutAction::Resize => (resize_start_cores, resize_stop_cores),
            RolloutAction::Create | RolloutAction::NoOp | RolloutAction::Replace => {
                (Vec::new(), Vec::new())
            }
        };
        let previous_generation = current_deployment
            .as_ref()
            .map(|record| record.baseline_generation);

        let (rollout_id, target_generation, placement_generation) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let rollout_id = format!("rollout-{}", state.next_rollout_id);
            state.next_rollout_id += 1;
            let target_generation = match action {
                RolloutAction::NoOp | RolloutAction::Resize => {
                    previous_generation.ok_or_else(|| ControlPlaneError::Internal {
                        message: format!(
                            "rollout planner produced {:?} for {}:{} without a current generation",
                            action,
                            pipeline_key.pipeline_group_id().as_ref(),
                            pipeline_key.pipeline_id().as_ref()
                        ),
                    })?
                }
                RolloutAction::Create | RolloutAction::Replace => {
                    let generation_counter = state
                        .generation_counters
                        .entry(pipeline_key.clone())
                        .or_insert(0);
                    let target_generation = *generation_counter;
                    *generation_counter += 1;
                    target_generation
                }
            };
            let placement_generation = match action {
                RolloutAction::NoOp => current_deployment
                    .as_ref()
                    .map(|record| record.placement_generation)
                    .ok_or_else(|| ControlPlaneError::Internal {
                        message: format!(
                            "rollout planner produced {:?} for {}:{} without a current placement generation",
                            action,
                            pipeline_key.pipeline_group_id().as_ref(),
                            pipeline_key.pipeline_id().as_ref()
                        ),
                    })?,
                RolloutAction::Create | RolloutAction::Resize | RolloutAction::Replace => {
                    let generation = state.next_placement_generation;
                    state.next_placement_generation += 1;
                    generation
                }
            };
            (rollout_id, target_generation, placement_generation)
        };
        target_listener_group_snapshot.generation = placement_generation;
        let target_listener_group_snapshot = if matches!(action, RolloutAction::NoOp) {
            current_deployment
                .as_ref()
                .map(|deployment| Arc::clone(&deployment.listener_group_snapshot))
                .ok_or_else(|| ControlPlaneError::Internal {
                    message: "no-op rollout has no committed listener snapshot".to_owned(),
                })?
        } else {
            Arc::new(target_listener_group_snapshot)
        };
        let target_context_bindings = if matches!(action, RolloutAction::NoOp) {
            current_deployment
                .as_ref()
                .map(|deployment| Arc::clone(&deployment.context_bindings))
                .ok_or_else(|| ControlPlaneError::Internal {
                    message: "no-op rollout has no committed context bindings".to_owned(),
                })?
        } else {
            context_bindings
        };
        let mut target_deployment = LogicalPipelineDeployment::new(
            resolved_pipeline,
            target_context_bindings,
            target_generation,
            target_pipeline_placement,
            target_listener_group_snapshot,
        );
        target_deployment.committed_rollout_id = Some(rollout_id.clone());
        target_deployment.operator_stopped = operator_stopped;

        if matches!(action, RolloutAction::NoOp) {
            target_deployment.work_coordinators = Arc::clone(
                &current_deployment
                    .as_ref()
                    .expect("no-op deployment")
                    .work_coordinators,
            );
        }

        let rollout_core_ids = match action {
            RolloutAction::NoOp => Vec::new(),
            RolloutAction::Resize => {
                let mut ids = resize_start_cores.clone();
                let additional_stop_cores: Vec<_> = resize_stop_cores
                    .iter()
                    .copied()
                    .filter(|core_id| !ids.contains(core_id))
                    .collect();
                ids.extend(additional_stop_cores);
                ids
            }
            RolloutAction::Create | RolloutAction::Replace => {
                let mut ids = target_assigned_cores.clone();
                ids.extend(removed_assigned_cores.iter().copied());
                ids
            }
        };
        let mut rollout_core_ids = rollout_core_ids;
        let mut listed: HashSet<_> = rollout_core_ids.iter().copied().collect();
        rollout_core_ids.extend(
            residual_instances
                .iter()
                .map(|key| key.core_id)
                .filter(|id| listed.insert(*id)),
        );
        let cores = rollout_core_ids
            .into_iter()
            .map(|core_id| RolloutCoreProgress {
                core_id,
                previous_generation: match action {
                    RolloutAction::Create => None,
                    RolloutAction::NoOp | RolloutAction::Replace | RolloutAction::Resize => {
                        active_runtime_state
                            .serving_generations
                            .get(&core_id)
                            .copied()
                    }
                },
                target_generation,
                state: "pending".to_owned(),
                updated_at: timestamp_now(),
                detail: None,
            })
            .collect();
        let step_timeout_secs = step_timeout_secs.max(1);
        let drain_timeout_secs = drain_timeout_secs.max(1);
        let rollout = RolloutRecord::new(
            rollout_id,
            pipeline_group_id.clone(),
            pipeline_id.clone(),
            action,
            target_generation,
            current_deployment
                .as_ref()
                .map(|record| record.baseline_generation),
            drain_timeout_secs,
            target_deployment
                .resolved
                .policies
                .resources
                .core_allocation
                .strategy
                .clone(),
            target_deployment.placement.clone(),
            cores,
        );

        let mut interrupted_repairs = HashMap::new();
        if matches!(action, RolloutAction::Resize) && !resize_start_cores.is_empty() {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            for &core_id in &resize_start_cores {
                if current_core_set.contains(&core_id) {
                    let key = DeployedPipelineKey {
                        pipeline_group_id: pipeline_group_id.clone(),
                        pipeline_id: pipeline_id.clone(),
                        core_id,
                        deployment_generation: target_generation,
                    };
                    if let Some(failure) = state.deferred_runtime_recoveries.get(&key) {
                        _ = interrupted_repairs.insert(key, failure.clone());
                    }
                }
            }
        }
        Ok(CandidateRolloutPlan {
            interrupted_repairs,
            defer_pool_declaration,
            pipeline_key,
            pipeline_group_id,
            pipeline_id,
            action,
            base_config_revision,
            current_deployment,
            target_deployment,
            current_assigned_cores,
            target_assigned_cores,
            current_serving_generations: active_runtime_state.serving_generations,
            residual_instances,
            common_assigned_cores,
            added_assigned_cores,
            removed_assigned_cores,
            resize_start_cores,
            resize_stop_cores,
            rollout,
            step_timeout_secs,
            drain_timeout_secs,
        })
    }

    /// Registers a newly accepted rollout and publishes its initial summary.
    #[cfg(test)]
    pub(super) fn insert_rollout(
        &self,
        pipeline_key: &PipelineKey,
        rollout: RolloutRecord,
    ) -> Result<(), ControlPlaneError> {
        self.insert_rollout_for_engine_operation(pipeline_key, rollout, None, None)
    }

    #[cfg(test)]
    pub(super) fn insert_rollout_plan(
        &self,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), ControlPlaneError> {
        self.insert_rollout_for_engine_operation(
            &plan.pipeline_key,
            plan.rollout.clone(),
            None,
            Some(plan.base_config_revision),
        )
    }

    fn insert_rollout_for_engine_operation(
        &self,
        pipeline_key: &PipelineKey,
        rollout: RolloutRecord,
        engine_operation_id: Option<&str>,
        expected_config_revision: Option<u64>,
    ) -> Result<(), ControlPlaneError> {
        self.prune_retained_operation_history();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if expected_config_revision.is_some_and(|revision| revision != state.config_revision) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if state.active_rollouts.contains_key(pipeline_key)
                || state.active_shutdowns.contains_key(pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            // A failed create has no committed record. Its workers can outlive
            // rollback and the provider join, so also check their actual exits.
            if matches!(rollout.action, RolloutAction::Create)
                && state.runtime_instances.iter().any(|(key, instance)| {
                    key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                        && key.pipeline_id == *pipeline_key.pipeline_id()
                        && instance.coordinator_owner.is_some()
                        && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                })
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if Self::conflicts_with_reserved_placement_locked(&state, pipeline_key, &rollout) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            _ = state
                .active_rollouts
                .insert(pipeline_key.clone(), rollout.rollout_id.clone());
            _ = state
                .rollouts
                .insert(rollout.rollout_id.clone(), rollout.clone());
        }
        self.observed_state_store
            .set_pipeline_rollout_summary(pipeline_key.clone(), rollout.summary());
        Ok(())
    }

    /// Applies an in-place update to a rollout record and refreshes observed state.
    pub(super) fn update_rollout<F>(&self, pipeline_key: &PipelineKey, rollout_id: &str, update: F)
    where
        F: FnOnce(&mut RolloutRecord),
    {
        let summary = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(rollout) = state.rollouts.get_mut(rollout_id) else {
                return;
            };
            update(rollout);
            rollout.updated_at = timestamp_now();
            let is_terminal = rollout.state.is_terminal();
            let summary = rollout.summary();
            if is_terminal {
                Self::record_terminal_rollout_locked(
                    &mut state,
                    pipeline_key,
                    rollout_id,
                    Instant::now(),
                );
            }
            summary
        };
        self.observed_state_store
            .set_pipeline_rollout_summary(pipeline_key.clone(), summary);
    }

    /// Updates the per-core progress entry for a rollout.
    pub(super) fn update_rollout_core_state(
        &self,
        pipeline_key: &PipelineKey,
        rollout_id: &str,
        core_id: usize,
        state: &str,
        detail: Option<String>,
    ) {
        self.update_rollout(pipeline_key, rollout_id, |rollout| {
            if let Some(core) = rollout
                .cores
                .iter_mut()
                .find(|core| core.core_id == core_id)
            {
                core.state = state.to_owned();
                core.updated_at = timestamp_now();
                core.detail = detail;
            }
        });
    }

    /// Marks a rollout inactive and prunes any no-longer-needed retained state.
    pub(super) fn finish_rollout(self: &Arc<Self>, pipeline_key: &PipelineKey, rollout_id: &str) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state
                .active_rollouts
                .get(pipeline_key)
                .is_some_and(|id| id == rollout_id)
            {
                let _ = state.active_rollouts.remove(pipeline_key);
            }
        }
        // Removing active_rollouts transfers lifecycle ownership back to
        // recovery. Deferred exits are revalidated against the generation that
        // the rollout committed or restored before any exited records are pruned.
        self.resume_deferred_runtime_recoveries_for_pipeline(pipeline_key);
        self.prune_pipeline_runtime_and_history(pipeline_key);
    }

    /// Returns the latest rollout snapshot, evicting expired history first.
    pub(super) fn rollout_status_snapshot(&self, rollout_id: &str) -> Option<RolloutStatus> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_terminal_operation_history_locked(&mut state, Instant::now());
        state.rollouts.get(rollout_id).map(RolloutRecord::status)
    }

    /// Clears temporary serving-generation overrides after a rollout settles.
    pub(super) fn clear_pipeline_serving_generations<I>(
        &self,
        pipeline_key: &PipelineKey,
        core_ids: I,
    ) where
        I: IntoIterator<Item = usize>,
    {
        for core_id in core_ids {
            self.observed_state_store
                .clear_pipeline_serving_generation(pipeline_key.clone(), core_id);
        }
    }

    /// Commits the winning logical pipeline deployment into runtime state.
    pub(super) fn commit_pipeline_deployment(
        &self,
        plan: &CandidateRolloutPlan,
    ) -> Result<(), String> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(error) = plan.target_deployment.work_coordinators.failure.get() {
                return Err(error.clone());
            }
            // A worker can record its terminal exit under this mutex just
            // before its failure callback runs. Do not commit in that gap.
            if matches!(plan.action, RolloutAction::Create) {
                let owner = Arc::downgrade(&plan.target_deployment.work_coordinators);
                for instance in state.runtime_instances.values() {
                    if let Some(candidate) = &instance.coordinator_owner
                        && candidate.ptr_eq(&owner)
                        && let RuntimeInstanceLifecycle::Exited(exit) = &instance.lifecycle
                    {
                        return Err(match exit {
                            RuntimeInstanceExit::Error(error) => error.message.clone(),
                            RuntimeInstanceExit::Success => {
                                "coordinated candidate exited before commit".to_owned()
                            }
                        });
                    }
                }
            }
            if !plan.defer_pool_declaration {
                _ = state
                    .live_config
                    .groups
                    .entry(plan.pipeline_group_id.clone())
                    .or_default()
                    .pipelines
                    .insert(
                        plan.pipeline_id.clone(),
                        plan.target_deployment.resolved.pipeline.clone(),
                    );
            }
            _ = state
                .logical_pipelines
                .insert(plan.pipeline_key.clone(), plan.target_deployment.clone());
            if !matches!(plan.action, RolloutAction::NoOp) {
                state.latest_context_bindings =
                    Arc::clone(&plan.target_deployment.context_bindings);
            }
            if matches!(plan.action, RolloutAction::Resize)
                && plan.current_deployment.as_ref().is_some_and(|previous| {
                    previous
                        .resolved
                        .policies
                        .resources
                        .core_allocation
                        .strategy
                        != plan.rollout.target_core_allocation_strategy
                })
            {
                for &core_id in &plan.common_assigned_cores {
                    if let Some(instance) = state.runtime_instances.get_mut(&DeployedPipelineKey {
                        pipeline_group_id: plan.pipeline_group_id.clone(),
                        pipeline_id: plan.pipeline_id.clone(),
                        core_id,
                        deployment_generation: plan.target_deployment.baseline_generation,
                    }) {
                        instance
                            .core_allocation_strategy
                            .clone_from(&plan.rollout.target_core_allocation_strategy);
                    }
                }
            }
            state.config_revision += 1;
            if !matches!(plan.action, RolloutAction::NoOp) {
                state
                    .runtime_recoveries
                    .retain(|(pipeline_key, _), _| pipeline_key != &plan.pipeline_key);
            }
        }
        self.observed_state_store.register_pipeline_health_policy(
            plan.pipeline_key.clone(),
            plan.target_deployment.resolved.policies.health.clone(),
        );
        self.observed_state_store.set_pipeline_active_cores(
            plan.pipeline_key.clone(),
            plan.target_deployment
                .placement
                .cores
                .iter()
                .map(|core| core.core_id.id),
        );
        self.observed_state_store.set_pipeline_active_generation(
            plan.pipeline_key.clone(),
            plan.target_deployment.baseline_generation,
        );
        Ok(())
    }

    /// Selects the active instances targeted by a per-pipeline shutdown request.
    #[cfg(test)]
    pub(super) fn prepare_shutdown_plan(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
    ) -> Result<CandidateShutdownPlan, ControlPlaneError> {
        self.prepare_shutdown_plan_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            None,
            None,
        )
    }

    pub(super) fn prepare_shutdown_plan_for_engine_operation(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        engine_operation_id: Option<&str>,
        initiator: Option<PipelineShutdownInitiator>,
    ) -> Result<CandidateShutdownPlan, ControlPlaneError> {
        let pipeline_group_id: PipelineGroupId = pipeline_group_id.to_owned().into();
        let pipeline_id: PipelineId = pipeline_id.to_owned().into();
        let pipeline_key = PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone());

        let target_instances = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if !state.live_config.groups.contains_key(&pipeline_group_id) {
                return Err(ControlPlaneError::GroupNotFound);
            }
            if !state.logical_pipelines.contains_key(&pipeline_key) {
                return Err(ControlPlaneError::PipelineNotFound);
            }
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }

            let targets: Vec<_> = state
                .runtime_instances
                .iter()
                .filter_map(|(deployed_key, instance)| {
                    if deployed_key.pipeline_group_id == pipeline_group_id
                        && deployed_key.pipeline_id == pipeline_id
                        && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                    {
                        Some(deployed_key.clone())
                    } else {
                        None
                    }
                })
                .collect();
            // Stopping a pool member also sets its intent for omitted pool
            // updates. That change is meaningful even with every worker in backoff.
            let member = &state.logical_pipelines[&pipeline_key];
            if targets.is_empty()
                && (member.operator_stopped
                    || member
                        .resolved
                        .policies
                        .resources
                        .core_allocation
                        .pool
                        .is_none())
            {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!(
                        "pipeline {}:{} is already stopped",
                        pipeline_group_id.as_ref(),
                        pipeline_id.as_ref()
                    ),
                });
            }
            targets
        };

        let shutdown_id = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let shutdown_id = format!("shutdown-{}", state.next_shutdown_id);
            state.next_shutdown_id += 1;
            shutdown_id
        };

        let shutdown = ShutdownRecord::new(
            shutdown_id,
            pipeline_group_id,
            pipeline_id,
            initiator,
            target_instances
                .iter()
                .map(|instance| ShutdownCoreProgress {
                    core_id: instance.core_id,
                    deployment_generation: instance.deployment_generation,
                    state: "pending".to_owned(),
                    updated_at: timestamp_now(),
                    detail: None,
                })
                .collect(),
        );

        Ok(CandidateShutdownPlan {
            pipeline_key,
            shutdown,
            target_instances,
            timeout_secs: timeout_secs.max(1),
        })
    }

    /// Registers a newly accepted shutdown operation.
    #[cfg(test)]
    pub(super) fn insert_shutdown(
        &self,
        pipeline_key: &PipelineKey,
        shutdown: ShutdownRecord,
    ) -> Result<(), ControlPlaneError> {
        self.insert_shutdown_for_engine_operation(pipeline_key, shutdown, None)
    }

    fn insert_shutdown_for_engine_operation(
        &self,
        pipeline_key: &PipelineKey,
        shutdown: ShutdownRecord,
        engine_operation_id: Option<&str>,
    ) -> Result<(), ControlPlaneError> {
        self.prune_retained_operation_history();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !Self::engine_operation_allows(&state, engine_operation_id) {
            return Err(ControlPlaneError::RolloutConflict);
        }
        if state.active_rollouts.contains_key(pipeline_key)
            || state.active_shutdowns.contains_key(pipeline_key)
        {
            return Err(ControlPlaneError::RolloutConflict);
        }
        _ = state
            .active_shutdowns
            .insert(pipeline_key.clone(), shutdown.shutdown_id.clone());
        _ = state
            .shutdowns
            .insert(shutdown.shutdown_id.clone(), shutdown);
        Ok(())
    }

    /// Applies an in-place update to a shutdown record and prunes on completion.
    pub(super) fn update_shutdown<F>(
        &self,
        pipeline_key: &PipelineKey,
        shutdown_id: &str,
        update: F,
    ) where
        F: FnOnce(&mut ShutdownRecord),
    {
        let should_prune = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(shutdown) = state.shutdowns.get_mut(shutdown_id) else {
                return;
            };
            update(shutdown);
            shutdown.updated_at = timestamp_now();
            let is_terminal = shutdown.state.is_terminal();
            if is_terminal {
                Self::record_terminal_shutdown_locked(
                    &mut state,
                    pipeline_key,
                    shutdown_id,
                    Instant::now(),
                );
                let _ = state.active_shutdowns.remove(pipeline_key);
                state.deferred_runtime_recoveries.retain(|deployed_key, _| {
                    deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                        || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
                });
                true
            } else {
                false
            }
        };

        if should_prune {
            self.prune_pipeline_runtime_and_history(pipeline_key);
        }
    }

    /// Returns the latest shutdown snapshot, evicting expired history first.
    pub(super) fn shutdown_status_snapshot(&self, shutdown_id: &str) -> Option<ShutdownStatus> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_terminal_operation_history_locked(&mut state, Instant::now());
        state.shutdowns.get(shutdown_id).map(ShutdownRecord::status)
    }

    /// Returns committed pipeline details plus any active rollout summary.
    pub(super) fn pipeline_details_snapshot(
        &self,
        pipeline_key: &PipelineKey,
    ) -> Result<Option<PipelineDetails>, ControlPlaneError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(record) = state.logical_pipelines.get(pipeline_key) else {
            if !state
                .live_config
                .groups
                .contains_key(pipeline_key.pipeline_group_id())
            {
                return Err(ControlPlaneError::GroupNotFound);
            }
            return Ok(None);
        };
        let rollout = state
            .active_rollouts
            .get(pipeline_key)
            .and_then(|rollout_id| state.rollouts.get(rollout_id))
            .map(RolloutRecord::api_summary);
        Ok(Some(PipelineDetails {
            pipeline_group_id: pipeline_key.pipeline_group_id().clone(),
            pipeline_id: pipeline_key.pipeline_id().clone(),
            active_generation: Some(record.baseline_generation),
            pipeline: record.resolved.pipeline.clone(),
            effective_core_allocation: Some(
                record.resolved.policies.resources.core_allocation.clone(),
            ),
            rollout,
        }))
    }

    /// Returns the committed configuration for one pipeline group.
    pub(super) fn group_details_snapshot(
        &self,
        pipeline_group_id: &PipelineGroupId,
    ) -> Option<PipelineGroupConfig> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.live_config.groups.get(pipeline_group_id).cloned()
    }

    /// Creates an empty pipeline group in the controller-owned live config.
    pub(super) fn create_group(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        group: PipelineGroupConfig,
    ) -> Result<PipelineGroupConfig, ControlPlaneError> {
        let guard =
            self.begin_named_engine_operation(format!("create-group:{pipeline_group_id}"))?;
        let pipeline_group_id: PipelineGroupId = pipeline_group_id.to_owned().into();

        if !group.pipelines.is_empty() {
            return Err(ControlPlaneError::InvalidRequest {
                message: "pipeline group creation only supports empty groups".to_owned(),
            });
        }
        if !group.topics.is_empty() {
            return Err(ControlPlaneError::InvalidRequest {
                message: "pipeline group creation with topic declarations is not supported yet"
                    .to_owned(),
            });
        }
        group
            .validate(&pipeline_group_id)
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;

        let inherited_codecs = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.live_config.codecs.clone()
        };
        startup::validate_empty_group_codecs(&pipeline_group_id, &group, inherited_codecs.as_ref())
            .map_err(|error| ControlPlaneError::InvalidRequest {
                message: error.to_string(),
            })?;

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !Self::engine_operation_allows(&state, Some(guard.operation_id())) {
            return Err(ControlPlaneError::RolloutConflict);
        }
        if state.live_config.groups.contains_key(&pipeline_group_id) {
            return Err(ControlPlaneError::GroupAlreadyExists);
        }

        let mut candidate_config = state.live_config.clone();
        _ = candidate_config
            .groups
            .insert(pipeline_group_id.clone(), group.clone());
        candidate_config
            .validate()
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
        state.live_config = candidate_config;
        state.config_revision += 1;
        Ok(group)
    }

    /// Returns a clone of the current controller-owned engine configuration.
    pub(super) fn engine_config_snapshot(&self) -> OtelDataflowSpec {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.live_config.clone()
    }

    fn apply_reconcile_success(
        &self,
        desired_config: &OtelDataflowSpec,
        pools: Arc<CpuPoolPlacements>,
    ) {
        self.log_filter_handle
            .apply(desired_config.engine.telemetry.logs.level.as_ref());
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.live_config = desired_config.clone();
        state.cpu_pools = pools;
        state.config_revision += 1;
    }

    fn reconcile_target_config(
        live_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
        delete_missing: bool,
    ) -> OtelDataflowSpec {
        if delete_missing {
            return desired_config.clone();
        }

        let OtelDataflowSpec {
            version,
            policies,
            codecs,
            topics,
            engine,
            groups,
        } = desired_config.clone();
        let mut target = live_config.clone();
        target.version = version;
        target.policies = policies;
        target.codecs = codecs;
        target.topics = topics;
        target.engine = engine;
        for (pipeline_group_id, desired_group) in groups {
            let PipelineGroupConfig {
                policies,
                codecs,
                topics,
                pipelines,
            } = desired_group;
            let group = target.groups.entry(pipeline_group_id.clone()).or_default();
            group.policies = policies;
            group.codecs = codecs;
            group.topics = topics;
            for (pipeline_id, pipeline) in pipelines {
                _ = group.pipelines.insert(pipeline_id, pipeline);
            }
        }
        target
    }

    /// Includes retained pipelines whose effective codecs differ from their deployment.
    /// Undeployed pipelines use live declarations; unchanged omitted pipelines stay absent.
    pub(super) fn reconcile_pipeline_requests(
        &self,
        live_config: &OtelDataflowSpec,
        desired_config: &OtelDataflowSpec,
        target_resolved: &ResolvedOtelDataflowSpec,
        target_context_bindings: &CompiledContextBindings,
    ) -> Result<Vec<(PipelineKey, PipelineConfig)>, ControlPlaneError> {
        let mut requests: HashMap<_, _> = desired_config
            .groups
            .iter()
            .flat_map(|(group_id, group)| {
                group.pipelines.iter().map(|(pipeline_id, pipeline)| {
                    (
                        PipelineKey::new(group_id.clone(), pipeline_id.clone()),
                        pipeline.clone(),
                    )
                })
            })
            .collect();
        let mut previous: HashMap<_, _> = live_config
            .resolve()
            .pipelines
            .into_iter()
            .filter(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
            .map(|pipeline| {
                (
                    PipelineKey::new(pipeline.pipeline_group_id, pipeline.pipeline_id),
                    pipeline.codecs,
                )
            })
            .collect();
        // A successful pipeline rollout is committed before the whole reconcile
        // finishes. If a later rollout fails, inherited declarations can still
        // describe the old settings. Prefer each deployment's actual snapshot.
        // Clone under the lock, but run codec preparation only after releasing it.
        // Omitted pipelines whose context declarations or selected composite
        // definitions change (for example, through an inherited composite
        // definition) must also be replaced.
        //
        // Stale context is the set of pipelines whose context declarations differ
        // from the prior deployment's.
        let (committed_codecs, stale_context): (Vec<_>, HashSet<_>) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let committed_codecs = state
                .logical_pipelines
                .iter()
                .map(|(key, deployment)| (key.clone(), deployment.resolved.codecs.clone()))
                .collect();
            let stale_context = state
                .logical_pipelines
                .iter()
                .filter(|(key, deployment)| {
                    !deployment
                        .context_bindings
                        .pipeline_declarations_eq(target_context_bindings, key)
                })
                .map(|(key, _)| key.clone())
                .collect();
            (committed_codecs, stale_context)
        };
        previous.extend(committed_codecs);
        for target in &target_resolved.pipelines {
            if target.role != ResolvedPipelineRole::Regular {
                continue;
            }
            let key =
                PipelineKey::new(target.pipeline_group_id.clone(), target.pipeline_id.clone());
            if requests.contains_key(&key) {
                continue;
            }
            if stale_context.contains(&key) {
                _ = requests.insert(key, target.pipeline.clone());
                continue;
            }
            if let Some(previous) = previous.get(&key) {
                let current =
                    startup::canonical_codec_configuration(previous).map_err(|error| {
                        ControlPlaneError::InvalidRequest {
                            message: error.to_string(),
                        }
                    })?;
                if current != target.codecs {
                    _ = requests.insert(key, target.pipeline.clone());
                }
            }
        }
        Ok(requests.into_iter().collect())
    }

    fn live_pipeline_keys(&self) -> Vec<PipelineKey> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut keys: Vec<_> = state
            .live_config
            .groups
            .iter()
            .flat_map(|(pipeline_group_id, group)| {
                group.pipelines.keys().map(|pipeline_id| {
                    PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone())
                })
            })
            .collect();
        for pipeline_key in state.logical_pipelines.keys() {
            if !keys.contains(pipeline_key) {
                keys.push(pipeline_key.clone());
            }
        }
        keys.sort_by(|left, right| {
            left.pipeline_group_id()
                .as_ref()
                .cmp(right.pipeline_group_id().as_ref())
                .then_with(|| {
                    left.pipeline_id()
                        .as_ref()
                        .cmp(right.pipeline_id().as_ref())
                })
        });
        keys
    }

    fn live_group_ids(&self) -> Vec<PipelineGroupId> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut ids: Vec<_> = state.live_config.groups.keys().cloned().collect();
        ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
        ids
    }

    fn remove_pipeline_record_for_engine_operation(
        &self,
        pipeline_key: &PipelineKey,
        engine_operation_id: Option<&str>,
        expected_config_revision: u64,
        candidate_context_bindings: Arc<CompiledContextBindings>,
    ) -> Result<(), ControlPlaneError> {
        // Join support hosts outside the controller state lock. Failed provider
        // cleanup retains the stopped deployment rather than permitting reuse.
        let hosts = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let active = state.runtime_instances.iter().any(|(key, instance)| {
                key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                    && key.pipeline_id == *pipeline_key.pipeline_id()
                    && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
            });
            if active {
                None
            } else {
                state
                    .logical_pipelines
                    .get(pipeline_key)
                    .and_then(|deployment| deployment.work_coordinators.hosts.get())
                    .and_then(|result| result.as_ref().ok())
                    .cloned()
            }
        };
        if let Some(hosts) = hosts {
            hosts
                .shutdown_for_delete()
                .map_err(|error| ControlPlaneError::Internal {
                    message: error.to_string(),
                })?;
        }
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if state.config_revision != expected_config_revision {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if state.active_rollouts.contains_key(pipeline_key)
                || state.active_shutdowns.contains_key(pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }

            for (deployed_key, instance) in &state.runtime_instances {
                if deployed_key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                    && deployed_key.pipeline_id == *pipeline_key.pipeline_id()
                    && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                {
                    return Err(ControlPlaneError::InvalidRequest {
                        message: format!(
                            "pipeline {}:{} still has active runtime instances",
                            pipeline_key.pipeline_group_id().as_ref(),
                            pipeline_key.pipeline_id().as_ref()
                        ),
                    });
                }
            }

            if let Some(group) = state
                .live_config
                .groups
                .get_mut(pipeline_key.pipeline_group_id())
            {
                let _ = group.pipelines.remove(pipeline_key.pipeline_id());
            }
            let context_bindings = if state
                .latest_context_bindings
                .declarations_eq(&candidate_context_bindings)
            {
                Arc::clone(&state.latest_context_bindings)
            } else {
                candidate_context_bindings
            };
            let _ = state.logical_pipelines.remove(pipeline_key);
            let _ = state.generation_counters.remove(pipeline_key);
            state.latest_context_bindings = context_bindings;
            state.config_revision += 1;
            state
                .runtime_recoveries
                .retain(|(key, _), _| key != pipeline_key);
            state.deferred_runtime_recoveries.retain(|deployed_key, _| {
                deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                    || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
            });
            let _ = state.pipeline_operation_reservations.remove(pipeline_key);
            state.runtime_instances.retain(|deployed_key, _| {
                deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                    || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
            });
            state.pending_instance_exits.retain(|deployed_key, _| {
                deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                    || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
            });
            if let Some(ids) = state.terminal_rollouts.remove(pipeline_key) {
                for rollout_id in ids {
                    let _ = state.rollouts.remove(&rollout_id);
                }
            }
            if let Some(ids) = state.terminal_shutdowns.remove(pipeline_key) {
                for shutdown_id in ids {
                    let _ = state.shutdowns.remove(&shutdown_id);
                }
            }
        }

        self.observed_state_store.remove_pipeline(pipeline_key);
        Ok(())
    }

    fn rollout_change_action(action: RolloutAction) -> ConfigChangeAction {
        match action {
            RolloutAction::Create => ConfigChangeAction::Create,
            RolloutAction::NoOp => ConfigChangeAction::Noop,
            RolloutAction::Replace => ConfigChangeAction::Replace,
            RolloutAction::Resize => ConfigChangeAction::Resize,
        }
    }

    fn rollout_succeeded(status: &RolloutStatus) -> bool {
        status.state == ApiPipelineRolloutState::Succeeded
    }

    /// Rejects transfers between planned rollouts, not existing shared listeners.
    fn validate_listener_handoffs(plans: &[CandidateRolloutPlan]) -> Result<(), ControlPlaneError> {
        let endpoints = |deployment: &LogicalPipelineDeployment| {
            deployment
                .listener_group_snapshot
                .plans
                .iter()
                .map(|listener| (listener.key.protocol, listener.key.bind_address))
                .filter(|(_, address)| address.port() != 0)
                .collect::<BTreeSet<_>>()
        };
        let mut released = HashMap::new();
        let mut acquired = Vec::new();
        for plan in plans {
            if matches!(plan.action, RolloutAction::NoOp) {
                continue;
            }
            let current = plan
                .current_deployment
                .as_ref()
                .map(&endpoints)
                .unwrap_or_default();
            let target = endpoints(&plan.target_deployment);
            for endpoint in current.difference(&target) {
                let _ = released.entry(*endpoint).or_insert(&plan.pipeline_key);
            }
            acquired.extend(
                target
                    .difference(&current)
                    .map(|endpoint| (*endpoint, &plan.pipeline_key)),
            );
        }
        for ((protocol, address), to) in acquired {
            if let Some(from) = released.get(&(protocol, address)) {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!(
                        "cannot transfer {} listener {address} from {}:{} to {}:{} in one reconcile; move the original listener first, then reconcile the receiving pipeline",
                        protocol.as_str(),
                        from.pipeline_group_id(),
                        from.pipeline_id(),
                        to.pipeline_group_id(),
                        to.pipeline_id(),
                    ),
                });
            }
        }
        Ok(())
    }

    fn rollout_topics(&self, plan: &CandidateRolloutPlan) -> Vec<TopicName> {
        let mut topics = Vec::new();
        for deployment in plan
            .current_deployment
            .iter()
            .chain([&plan.target_deployment])
        {
            let resolved = &deployment.resolved;
            let bindings = &self.declared_topics.bindings_by_scope;
            for (_, node) in resolved.pipeline.node_iter() {
                if node.r#type.id() != "topic"
                    || !matches!(node.kind(), NodeKind::Receiver | NodeKind::Exporter)
                {
                    continue;
                }
                let Some(name) = Controller::<PData>::parse_topic_name_from_node_config(node)
                else {
                    continue;
                };
                let binding = bindings
                    .get(&resolved.topic_scope)
                    .and_then(|b| b.get(&name))
                    .or_else(|| bindings.get(&TopicScope::GLOBAL).and_then(|b| b.get(&name)));
                if let Some(binding) = binding {
                    topics.push(binding.name().clone());
                }
            }
        }
        topics
    }

    fn run_reconcile_rollouts(
        self: &Arc<Self>,
        plans: Vec<CandidateRolloutPlan>,
        operation_id: &str,
    ) -> Result<Vec<ConfigChangeStatus>, ControlPlaneError> {
        let mut schedule =
            ReconcileSchedule::new(plans.iter().map(|plan| self.rollout_topics(plan)));
        let requested: Vec<_> = plans
            .iter()
            .map(|plan| {
                (
                    plan.pipeline_group_id.clone(),
                    plan.pipeline_id.clone(),
                    Self::rollout_change_action(plan.action),
                )
            })
            .collect();
        let mut plans: Vec<_> = plans.into_iter().map(Some).collect();
        let mut outcomes = vec![None; plans.len()];
        let (completed, completions) = std::sync::mpsc::sync_channel(MAX_RECONCILE_WORKERS);
        let mut error = None;
        loop {
            while error.is_none()
                && let Some(index) = schedule.admit()
            {
                let plan = plans[index].take().expect("each plan becomes ready once");
                let completed = completed.clone();
                if let Err(err) = self.spawn_rollout_for_engine_operation(
                    plan,
                    Some(operation_id),
                    move |result| {
                        let _ = completed.send((index, result));
                    },
                ) {
                    schedule.finish(index, false);
                    error = Some(err);
                }
            }
            if schedule.active == 0 {
                break;
            }
            // Drain accepted workers before releasing the engine operation guard,
            // including after a later worker fails to spawn.
            let (index, result) = completions.recv().expect("scheduler retains sender");
            schedule.finish(index, result.as_ref().is_ok_and(Self::rollout_succeeded));
            match result {
                Ok(status) => outcomes[index] = Some(status),
                Err(err) => {
                    let _ = error.get_or_insert(err);
                }
            }
        }
        if let Some(error) = error {
            // Follow-up: expose completed, spawn-failed, and unattempted plans separately.
            return Err(error);
        }
        Ok(requested
            .into_iter()
            .zip(outcomes)
            .map(|((group, pipeline, action), rollout)| {
                let (state, detail) = match &rollout {
                    Some(status) if Self::rollout_succeeded(status) => ("succeeded", None),
                    Some(status) => ("failed", status.failure_reason.clone()),
                    None => (
                        "skipped",
                        Some("an earlier rollout in the shared-topic chain failed".to_owned()),
                    ),
                };
                ConfigChangeStatus {
                    pipeline_group_id: Some(group),
                    pipeline_id: Some(pipeline),
                    action,
                    state: state.to_owned(),
                    detail,
                    rollout,
                    shutdown: None,
                }
            })
            .collect())
    }

    fn wait_for_shutdown_terminal(&self, initial_status: ShutdownStatus) -> ShutdownStatus {
        let mut status = initial_status;
        while status.state != "succeeded" && status.state != "failed" {
            thread::sleep(Duration::from_millis(50));
            let Some(next_status) = self.shutdown_status_snapshot(&status.shutdown_id) else {
                return status;
            };
            status = next_status;
        }
        status
    }

    /// Gracefully drains and removes one pipeline from live controller state.
    pub(super) fn request_delete_pipeline(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
    ) -> Result<PipelineDeleteStatus, ControlPlaneError> {
        let operation_id = format!("delete-pipeline:{pipeline_group_id}:{pipeline_id}");
        let guard = self.begin_named_engine_operation(operation_id)?;
        self.request_delete_pipeline_for_engine_operation(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            Some(guard.operation_id()),
        )
    }

    fn request_delete_pipeline_for_engine_operation(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        engine_operation_id: Option<&str>,
    ) -> Result<PipelineDeleteStatus, ControlPlaneError> {
        let started_at = timestamp_now();
        let pipeline_group_id: PipelineGroupId = pipeline_group_id.to_owned().into();
        let pipeline_id: PipelineId = pipeline_id.to_owned().into();
        let pipeline_key = PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone());
        Self::validate_cpu_pool_member(&self.cpu_pools(), &pipeline_key, None)?;
        let (candidate_config, base_config_revision) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let Some(group) = state.live_config.groups.get(&pipeline_group_id) else {
                return Err(ControlPlaneError::GroupNotFound);
            };
            if !group.pipelines.contains_key(&pipeline_id)
                && !state.logical_pipelines.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::PipelineNotFound);
            }
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }

            let mut candidate_config = state.live_config.clone();
            if let Some(group) = candidate_config.groups.get_mut(&pipeline_group_id) {
                let _ = group.pipelines.remove(&pipeline_id);
            }
            (candidate_config, state.config_revision)
        };
        let candidate_context_bindings =
            self.compile_context_bindings(&candidate_config.resolve())?;
        let (has_active_runtime, candidate_context_bindings) = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id)
                || state.config_revision != base_config_revision
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            if state.active_rollouts.contains_key(&pipeline_key)
                || state.active_shutdowns.contains_key(&pipeline_key)
            {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let candidate_context_bindings = if state
                .latest_context_bindings
                .declarations_eq(&candidate_context_bindings)
            {
                Arc::clone(&state.latest_context_bindings)
            } else {
                candidate_context_bindings
            };
            let has_active_runtime =
                state
                    .runtime_instances
                    .iter()
                    .any(|(deployed_key, instance)| {
                        deployed_key.pipeline_group_id == pipeline_group_id
                            && deployed_key.pipeline_id == pipeline_id
                            && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                    });
            (has_active_runtime, candidate_context_bindings)
        };
        let shutdown = if has_active_runtime {
            match self.request_shutdown_pipeline_for_engine_operation(
                &pipeline_group_id,
                &pipeline_id,
                timeout_secs,
                engine_operation_id,
                None,
            ) {
                Ok(initial_shutdown) => {
                    let terminal_shutdown = self.wait_for_shutdown_terminal(initial_shutdown);
                    if terminal_shutdown.state != "succeeded" {
                        return Ok(PipelineDeleteStatus {
                            pipeline_group_id,
                            pipeline_id,
                            state: "failed".to_owned(),
                            started_at,
                            updated_at: timestamp_now(),
                            shutdown: Some(terminal_shutdown.clone()),
                            failure_reason: terminal_shutdown.failure_reason.clone().or_else(
                                || {
                                    Some(
                                        "pipeline shutdown did not complete successfully"
                                            .to_owned(),
                                    )
                                },
                            ),
                        });
                    }
                    Some(terminal_shutdown)
                }
                // The pipeline may have stopped between the has_active_runtime
                // check and the shutdown request. Treat this as already-stopped
                // and proceed directly to record removal.
                Err(ControlPlaneError::InvalidRequest { ref message })
                    if message.contains("already stopped") =>
                {
                    None
                }
                Err(err) => return Err(err),
            }
        } else {
            None
        };

        self.remove_pipeline_record_for_engine_operation(
            &pipeline_key,
            engine_operation_id,
            base_config_revision,
            candidate_context_bindings,
        )?;
        Ok(PipelineDeleteStatus {
            pipeline_group_id,
            pipeline_id,
            state: "succeeded".to_owned(),
            started_at,
            updated_at: timestamp_now(),
            shutdown,
            failure_reason: None,
        })
    }

    /// Gracefully drains and removes one group from live controller state.
    pub(super) fn request_delete_group(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        timeout_secs: u64,
    ) -> Result<GroupDeleteStatus, ControlPlaneError> {
        let operation_id = format!("delete-group:{pipeline_group_id}");
        let guard = self.begin_named_engine_operation(operation_id)?;
        self.request_delete_group_for_engine_operation(
            pipeline_group_id,
            timeout_secs,
            Some(guard.operation_id()),
        )
    }

    fn request_delete_group_for_engine_operation(
        self: &Arc<Self>,
        pipeline_group_id: &str,
        timeout_secs: u64,
        engine_operation_id: Option<&str>,
    ) -> Result<GroupDeleteStatus, ControlPlaneError> {
        let started_at = timestamp_now();
        let pipeline_group_id: PipelineGroupId = pipeline_group_id.to_owned().into();
        let pools = self.cpu_pools();
        if let Some(member) = pools
            .members
            .keys()
            .find(|key| key.pipeline_group_id() == &pipeline_group_id)
        {
            Self::validate_cpu_pool_member(&pools, member, None)?;
        }
        let pipeline_ids = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let Some(group) = state.live_config.groups.get(&pipeline_group_id) else {
                return Err(ControlPlaneError::GroupNotFound);
            };
            let mut ids: Vec<_> = group.pipelines.keys().cloned().collect();
            for pipeline_key in state.logical_pipelines.keys() {
                if pipeline_key.pipeline_group_id() == &pipeline_group_id
                    && !ids.contains(pipeline_key.pipeline_id())
                {
                    ids.push(pipeline_key.pipeline_id().clone());
                }
            }
            ids.sort_by(|left, right| left.as_ref().cmp(right.as_ref()));
            ids
        };

        let mut pipelines = Vec::new();
        for pipeline_id in pipeline_ids {
            let delete = self.request_delete_pipeline_for_engine_operation(
                &pipeline_group_id,
                pipeline_id.as_ref(),
                timeout_secs,
                engine_operation_id,
            )?;
            let failed = delete.state != "succeeded";
            pipelines.push(delete);
            if failed {
                let failure_reason = pipelines
                    .last()
                    .and_then(|status| status.failure_reason.clone())
                    .or_else(|| Some("pipeline deletion failed".to_owned()));
                return Ok(GroupDeleteStatus {
                    pipeline_group_id,
                    state: "failed".to_owned(),
                    started_at,
                    updated_at: timestamp_now(),
                    pipelines,
                    failure_reason,
                });
            }
        }

        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !Self::engine_operation_allows(&state, engine_operation_id) {
                return Err(ControlPlaneError::RolloutConflict);
            }
            let Some(group) = state.live_config.groups.get(&pipeline_group_id) else {
                return Err(ControlPlaneError::GroupNotFound);
            };
            if !group.pipelines.is_empty() {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!(
                        "group `{}` still contains pipelines after delete",
                        pipeline_group_id.as_ref()
                    ),
                });
            }
            let _ = state.live_config.groups.remove(&pipeline_group_id);
            state.config_revision += 1;
        }

        Ok(GroupDeleteStatus {
            pipeline_group_id,
            state: "succeeded".to_owned(),
            started_at,
            updated_at: timestamp_now(),
            pipelines,
            failure_reason: None,
        })
    }

    /// Retain each member's current CPUs and reserve only the growth delta. A pool
    /// can change names, but cannot take a CPU from an unrelated live deployment.
    fn plan_cpu_pool_update(
        &self,
        live: &OtelDataflowSpec,
        target: &OtelDataflowSpec,
        pipelines: &[ResolvedPipelineConfig],
        current: &Arc<CpuPoolPlacements>,
    ) -> Result<Arc<CpuPoolPlacements>, ControlPlaneError> {
        let old_defs = live.policies.cpu_pools().filter(|defs| !defs.is_empty());
        let new_defs = target.policies.cpu_pools().filter(|defs| !defs.is_empty());
        let members = CpuPoolPlacements::memberships(pipelines);
        let unsupported = || {
            ControlPlaneError::UnsupportedMutation {
            message: "live reconciliation can rename or grow one fixed CPU pool with unchanged members; other pool changes require a restart".to_owned(),
        }
        };
        if old_defs == new_defs {
            return if members == current.members {
                Ok(Arc::clone(current))
            } else {
                Err(unsupported())
            };
        }
        let changed = |a: Option<&BTreeMap<String, CpuPool>>,
                       b: Option<&BTreeMap<String, CpuPool>>| {
            a.into_iter()
                .flatten()
                .filter(|(name, def)| b.and_then(|b| b.get(*name)) != Some(*def))
                .take(2)
                .map(|(name, def)| (name.clone(), def.size.get()))
                .collect::<Vec<_>>()
        };
        let removed = changed(old_defs, new_defs);
        let added = changed(new_defs, old_defs);
        let ([(old, _)], [(new, size)]) = (&removed[..], &added[..]) else {
            return Err(unsupported());
        };
        let old_cores = current.cores.get(old).ok_or_else(unsupported)?;
        if *size < old_cores.len()
            || members.len() != current.members.len()
            || current
                .members
                .iter()
                .any(|(key, pool)| members.get(key) != Some(if pool == old { new } else { pool }))
        {
            return Err(unsupported());
        }
        // Keep every declared reservation, including the pool's existing CPUs.
        // Its own members' extra workers can be reconciled on the added CPUs;
        // an outsider's live claim must survive even a failed, uncommitted rollout.
        let mut reserved: BTreeSet<_> = current.cores.values().flatten().map(|c| c.id).collect();
        {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            for (key, deployment) in &state.logical_pipelines {
                if current.members.get(key) != Some(old)
                    && Self::core_allocation_reserves_exclusive_cores(
                        &deployment
                            .resolved
                            .policies
                            .resources
                            .core_allocation
                            .strategy,
                    )
                {
                    reserved.extend(deployment.placement.cores.iter().map(|c| c.core_id.id));
                }
            }
            for (key, instance) in &state.runtime_instances {
                if matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                    && Self::core_allocation_reserves_exclusive_cores(
                        &instance.core_allocation_strategy,
                    )
                    && current.members.get(&PipelineKey::new(
                        key.pipeline_group_id.clone(),
                        key.pipeline_id.clone(),
                    )) != Some(old)
                {
                    _ = reserved.insert(key.core_id);
                }
            }
        }
        let visible =
            Controller::<PData>::process_visible_core_ids(&self.available_core_ids, &self.topology);
        for pipeline in pipelines
            .iter()
            .filter(|p| p.role == ResolvedPipelineRole::Regular)
        {
            let alloc = &pipeline.policies.resources.core_allocation;
            if alloc.set.is_some() {
                let explicit = Controller::<PData>::select_cores_for_allocation_with_placement(
                    visible.clone(),
                    alloc,
                    &self.topology,
                    &BTreeSet::new(),
                )
                .map_err(|e| ControlPlaneError::InvalidRequest {
                    message: e.to_string(),
                })?;
                reserved.extend(explicit.iter().map(|c| c.id));
            }
        }
        let delta = size - old_cores.len();
        let extra = PlacementPlanner::new(&self.topology)
            .select_core_count(&visible, &reserved, delta)
            .map_err(|e| ControlPlaneError::InvalidRequest {
                message: format!("CPU pool `{new}` needs {delta} additional unreserved CPUs: {e}"),
            })?;
        let mut cores = current.cores.clone();
        let mut selected = cores.remove(old).expect("active pool checked above");
        selected.extend(extra);
        selected.sort_by_key(|c| c.id);
        _ = cores.insert(new.clone(), selected);
        Ok(Arc::new(CpuPoolPlacements { members, cores }))
    }

    /// Reconciles live controller state to a complete desired engine config.
    pub(super) fn reconcile_engine_config(
        self: &Arc<Self>,
        request: EngineConfigReconcileRequest,
    ) -> Result<EngineConfigReconcileStatus, ControlPlaneError> {
        let (reconcile_id, guard) = self.begin_reconcile_operation()?;
        let started_at = timestamp_now();
        let status = EngineConfigReconcileStatus::new(
            reconcile_id,
            EngineConfigReconcileState::Running,
            None,
            started_at,
        );

        let live_config = self.engine_config_snapshot();
        let desired_config = &request.config;
        desired_config
            .validate()
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
        // Validate codec scopes on the merged target below: omitted pipelines
        // can supply nearer overrides, so an omitted pipeline is not an empty group.
        let target_config =
            Self::reconcile_target_config(&live_config, desired_config, request.delete_missing);
        Self::validate_live_state_dir_unchanged(&live_config, &target_config)?;
        target_config
            .validate()
            .map_err(|err| ControlPlaneError::InvalidRequest {
                message: err.to_string(),
            })?;
        let target_resolved_config =
            startup::resolve_and_validate_engine_components(&target_config, self.pipeline_factory)
                .map_err(|error| ControlPlaneError::InvalidRequest {
                    message: error.to_string(),
                })?;

        let current_pools = self.cpu_pools();
        let target_pools = self.plan_cpu_pool_update(
            &live_config,
            &target_config,
            &target_resolved_config.pipelines,
            &current_pools,
        )?;

        let rename = target_pools.members.iter().find_map(|(key, new)| {
            let old = &current_pools.members[key];
            (old != new).then_some((old.as_str(), new.as_str()))
        });
        Self::validate_reconcile_capabilities(&live_config, &target_config, rename)?;
        Self::validate_live_observability_codecs_unchanged(&live_config, &target_resolved_config)?;

        let target_context_bindings = self.compile_context_bindings(&target_resolved_config)?;
        let mut desired_keys = self.reconcile_pipeline_requests(
            &live_config,
            desired_config,
            &target_resolved_config,
            &target_context_bindings,
        )?;
        let changed_pool_members: HashSet<_> = target_pools
            .members
            .iter()
            .filter_map(|(key, name)| {
                let old = &current_pools.members[key];
                (old != name || current_pools.cores[old].len() != target_pools.cores[name].len())
                    .then_some(key.clone())
            })
            .collect();
        if !changed_pool_members.is_empty() {
            let requested: HashSet<_> = desired_keys.iter().map(|(key, _)| key.clone()).collect();
            for key in changed_pool_members.difference(&requested) {
                desired_keys.push((
                    key.clone(),
                    target_config.groups[key.pipeline_group_id()].pipelines[key.pipeline_id()]
                        .clone(),
                ));
            }
        }
        let target_resolved: HashMap<_, _> = target_resolved_config
            .pipelines
            .into_iter()
            .filter(|pipeline| pipeline.role == ResolvedPipelineRole::Regular)
            .map(|pipeline| {
                (
                    PipelineKey::new(
                        pipeline.pipeline_group_id.clone(),
                        pipeline.pipeline_id.clone(),
                    ),
                    pipeline,
                )
            })
            .collect();
        let desired_phase_by_key: HashMap<_, _> = target_resolved
            .iter()
            .map(|(pipeline_key, pipeline)| {
                (
                    pipeline_key.clone(),
                    Self::reconcile_placement_phase_for_strategy(
                        &pipeline.policies.resources.core_allocation.strategy,
                    ),
                )
            })
            .collect();
        desired_keys.sort_by(|(left_key, _), (right_key, _)| {
            desired_phase_by_key
                .get(left_key)
                .copied()
                .unwrap_or(2)
                .cmp(&desired_phase_by_key.get(right_key).copied().unwrap_or(2))
                .then_with(|| {
                    left_key
                        .pipeline_group_id()
                        .as_ref()
                        .cmp(right_key.pipeline_group_id().as_ref())
                })
                .then_with(|| {
                    left_key
                        .pipeline_id()
                        .as_ref()
                        .cmp(right_key.pipeline_id().as_ref())
                })
        });
        let desired_key_set: HashSet<_> = target_config
            .groups
            .iter()
            .flat_map(|(pipeline_group_id, group)| {
                group.pipelines.keys().map(|pipeline_id| {
                    PipelineKey::new(pipeline_group_id.clone(), pipeline_id.clone())
                })
            })
            .collect();

        let mut projected_exclusive_core_ids = BTreeSet::new();
        let mut projected_controller_chosen_core_ids = BTreeSet::new();
        let mut rollout_plans = Vec::new();
        for (pipeline_key, pipeline) in desired_keys {
            let reconfigure_request = ReconfigureRequest {
                pipeline,
                step_timeout_secs: request.step_timeout_secs,
                drain_timeout_secs: request.drain_timeout_secs,
            };
            let plan = self.prepare_rollout_plan_for_engine_operation(
                pipeline_key.pipeline_group_id(),
                pipeline_key.pipeline_id(),
                &reconfigure_request,
                Some(&target_config),
                Some(Arc::clone(&target_context_bindings)),
                Some(guard.operation_id()),
                Some(ReconcilePlacement {
                    reserved: &projected_exclusive_core_ids,
                    pools: &target_pools,
                    changing_pool: changed_pool_members.contains(&pipeline_key),
                    omitted: !desired_config
                        .groups
                        .get(pipeline_key.pipeline_group_id())
                        .is_some_and(|group| {
                            group.pipelines.contains_key(pipeline_key.pipeline_id())
                        }),
                }),
            )?;
            let current_conflicting_core_ids =
                self.current_reserved_conflicting_core_ids(&pipeline_key, &plan.rollout);
            if !current_conflicting_core_ids.is_empty() {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!(
                        "desired placement for pipeline `{}`:`{}` conflicts with committed or in-flight core reservations on cores {:?}; stage the conflicting delete or resize before reconcile",
                        pipeline_key.pipeline_group_id().as_ref(),
                        pipeline_key.pipeline_id().as_ref(),
                        current_conflicting_core_ids
                    ),
                });
            }
            let projected_conflicting_core_ids = Self::conflicting_projected_core_ids(
                &plan.rollout,
                &projected_exclusive_core_ids,
                &projected_controller_chosen_core_ids,
            );
            if !projected_conflicting_core_ids.is_empty() {
                return Err(ControlPlaneError::InvalidRequest {
                    message: format!(
                        "desired placement for pipeline `{}`:`{}` conflicts with earlier desired placements on cores {:?}",
                        pipeline_key.pipeline_group_id().as_ref(),
                        pipeline_key.pipeline_id().as_ref(),
                        projected_conflicting_core_ids
                    ),
                });
            }
            Self::project_rollout_reservation(
                &plan.rollout,
                &mut projected_exclusive_core_ids,
                &mut projected_controller_chosen_core_ids,
            );
            rollout_plans.push(plan);
        }

        Self::validate_listener_handoffs(&rollout_plans)?;
        let pool_rollouts = rollout_plans
            .iter()
            .filter(|plan| changed_pool_members.contains(&plan.pipeline_key))
            .map(|plan| {
                let previous =
                    plan.current_deployment
                        .clone()
                        .ok_or_else(|| ControlPlaneError::Internal {
                            message: format!(
                                "no committed deployment for CPU pool member {}",
                                plan.pipeline_key.as_string()
                            ),
                        })?;
                let footprint = if previous.operator_stopped {
                    WorkerFootprint::KeepStopped
                } else {
                    // A missing worker still belongs in the restore when this
                    // operation preempted its recovery rather than a shutdown.
                    let mut cores: BTreeSet<_> =
                        plan.current_serving_generations.keys().copied().collect();
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    cores.extend(
                        state.pending_serving_recovery_cores(&plan.pipeline_key, &previous),
                    );
                    WorkerFootprint::Restore(cores)
                };
                Ok((
                    plan.pipeline_key.clone(),
                    plan.rollout.rollout_id.clone(),
                    previous,
                    footprint,
                ))
            })
            .collect::<Result<Vec<_>, ControlPlaneError>>()?;
        let mut result = self.execute_reconcile_changes(
            status,
            rollout_plans,
            &guard,
            &request,
            &desired_key_set,
            &target_config,
        );
        if result
            .as_ref()
            .is_ok_and(|s| s.state == EngineConfigReconcileState::Succeeded)
        {
            self.apply_reconcile_success(&target_config, target_pools);
        } else if !pool_rollouts.is_empty() {
            // Individual rollouts commit independently. Restore members that already
            // committed before a sibling failed, under the same engine operation.
            let mut rollback_errors = Vec::new();
            for (key, rollout_id, previous, footprint) in pool_rollouts {
                let (current, revision) = {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    let Some(current) = state.logical_pipelines.get(&key) else {
                        continue;
                    };
                    if current.committed_rollout_id.as_ref() != Some(&rollout_id) {
                        if let Some(rollout) = state.rollouts.get(&rollout_id)
                            && matches!(rollout.state, RolloutLifecycleState::RollbackFailed)
                        {
                            rollback_errors.push(format!(
                                "{}: {}",
                                key.as_string(),
                                rollout
                                    .failure_reason
                                    .as_deref()
                                    .unwrap_or("member rollback failed")
                            ));
                        }
                        continue;
                    }
                    (current.clone(), state.config_revision)
                };
                // Inherited declarations can lag successful member deployments
                // after a partial reconcile. Restore what was actually installed.
                let restore = self
                    .plan_resolved_rollout(
                        Some(current),
                        revision,
                        ResolvedRolloutTarget {
                            pipeline: previous.resolved,
                            bindings: previous.context_bindings,
                            placement: previous.placement,
                            footprint,
                            defer_pool_declaration: true,
                        },
                        request.step_timeout_secs,
                        request.drain_timeout_secs,
                    )
                    .and_then(|plan| self.run_reconcile_rollouts(vec![plan], guard.operation_id()));
                match restore {
                    Ok(changes) => {
                        for change in changes {
                            if change.state != "succeeded" {
                                rollback_errors.push(format!(
                                    "{}: {}",
                                    key.as_string(),
                                    change.detail.unwrap_or(change.state)
                                ));
                            } else if let Ok(status) = &mut result
                                && let Some(original) = status.changes.iter_mut().find(|c| {
                                    c.pipeline_group_id.as_ref() == Some(key.pipeline_group_id())
                                        && c.pipeline_id.as_ref() == Some(key.pipeline_id())
                                })
                            {
                                original.detail = Some(
                                    "Previous placement restored after CPU pool update failed"
                                        .to_owned(),
                                );
                            }
                        }
                    }
                    Err(err) => rollback_errors.push(format!("{}: {err:?}", key.as_string())),
                }
            }
            if !rollback_errors.is_empty() {
                return Err(ControlPlaneError::Internal {
                    message: format!(
                        "CPU pool update failed and rollback did not complete: {}",
                        rollback_errors.join("; ")
                    ),
                });
            }
        }
        result
    }

    fn execute_reconcile_changes(
        self: &Arc<Self>,
        mut status: EngineConfigReconcileStatus,
        rollout_plans: Vec<CandidateRolloutPlan>,
        guard: &EngineOperationGuard<PData>,
        request: &EngineConfigReconcileRequest,
        desired_key_set: &HashSet<PipelineKey>,
        target_config: &OtelDataflowSpec,
    ) -> Result<EngineConfigReconcileStatus, ControlPlaneError> {
        status.changes = self.run_reconcile_rollouts(rollout_plans, guard.operation_id())?;
        if let Some(failed) = status
            .changes
            .iter()
            .find(|change| change.state == "failed")
        {
            status.state = EngineConfigReconcileState::Failed;
            status.failure_reason =
                Some(failed.detail.clone().unwrap_or_else(|| {
                    "pipeline rollout did not complete successfully".to_owned()
                }));
            status.updated_at = timestamp_now();
            return Ok(status);
        }

        if request.delete_missing {
            for pipeline_key in self.live_pipeline_keys() {
                if desired_key_set.contains(&pipeline_key) {
                    continue;
                }
                let delete = self.request_delete_pipeline_for_engine_operation(
                    pipeline_key.pipeline_group_id(),
                    pipeline_key.pipeline_id(),
                    request.delete_timeout_secs,
                    Some(guard.operation_id()),
                )?;
                let succeeded = delete.state == "succeeded";
                let failure_reason = delete.failure_reason.clone();
                status.changes.push(ConfigChangeStatus {
                    pipeline_group_id: Some(pipeline_key.pipeline_group_id().clone()),
                    pipeline_id: Some(pipeline_key.pipeline_id().clone()),
                    action: ConfigChangeAction::Delete,
                    state: delete.state.clone(),
                    rollout: None,
                    shutdown: delete.shutdown.clone(),
                    detail: failure_reason.clone(),
                });
                status.updated_at = timestamp_now();
                if !succeeded {
                    status.state = EngineConfigReconcileState::Failed;
                    status.failure_reason =
                        failure_reason.or_else(|| Some("pipeline deletion failed".to_owned()));
                    return Ok(status);
                }
            }

            let desired_group_ids: HashSet<_> = target_config.groups.keys().cloned().collect();
            for pipeline_group_id in self.live_group_ids() {
                if desired_group_ids.contains(&pipeline_group_id) {
                    continue;
                }
                let delete = self.request_delete_group_for_engine_operation(
                    &pipeline_group_id,
                    request.delete_timeout_secs,
                    Some(guard.operation_id()),
                )?;
                let succeeded = delete.state == "succeeded";
                let failure_reason = delete.failure_reason.clone();
                status.changes.push(ConfigChangeStatus {
                    pipeline_group_id: Some(pipeline_group_id.clone()),
                    pipeline_id: None,
                    action: ConfigChangeAction::Delete,
                    state: delete.state,
                    rollout: None,
                    shutdown: None,
                    detail: failure_reason.clone(),
                });
                status.updated_at = timestamp_now();
                if !succeeded {
                    status.state = EngineConfigReconcileState::Failed;
                    status.failure_reason =
                        failure_reason.or_else(|| Some("group deletion failed".to_owned()));
                    return Ok(status);
                }
            }
        }

        status.state = EngineConfigReconcileState::Succeeded;
        status.updated_at = timestamp_now();
        Ok(status)
    }

    /// Records a rollout and launches its background execution worker.
    pub(super) fn spawn_rollout(
        self: &Arc<Self>,
        plan: CandidateRolloutPlan,
    ) -> Result<RolloutStatus, ControlPlaneError> {
        self.spawn_rollout_for_engine_operation(plan, None, |_| {})
    }

    fn spawn_rollout_for_engine_operation(
        self: &Arc<Self>,
        plan: CandidateRolloutPlan,
        engine_operation_id: Option<&str>,
        on_complete: impl FnOnce(Result<RolloutStatus, ControlPlaneError>) + Send + 'static,
    ) -> Result<RolloutStatus, ControlPlaneError> {
        let reconcile = engine_operation_id.is_some();
        let rollout_id = plan.rollout.rollout_id.clone();
        let pipeline_key = plan.pipeline_key.clone();
        self.insert_rollout_for_engine_operation(
            &pipeline_key,
            plan.rollout.clone(),
            engine_operation_id,
            engine_operation_id
                .is_none()
                .then_some(plan.base_config_revision),
        )?;
        if matches!(plan.action, RolloutAction::NoOp) {
            let result = self.commit_pipeline_deployment(&plan);
            self.update_rollout(&pipeline_key, &rollout_id, |rollout| {
                rollout.state = if result.is_ok() {
                    RolloutLifecycleState::Succeeded
                } else {
                    RolloutLifecycleState::Failed
                };
                rollout.failure_reason = result.err();
            });
            self.finish_rollout(&pipeline_key, &rollout_id);
            let status = self.rollout_status_snapshot(&rollout_id).ok_or_else(|| {
                ControlPlaneError::Internal {
                    message: format!("rollout {rollout_id} disappeared before response"),
                }
            })?;
            if reconcile {
                on_complete(Ok(status.clone()));
            }
            return Ok(status);
        }

        let initial_status = plan.rollout.status();
        let runtime = Arc::clone(self);
        let rollout_runtime = Arc::clone(&runtime);
        let rollout_cleanup_runtime = Arc::clone(&runtime);
        let worker_pipeline_key = pipeline_key.clone();
        let worker_rollout_id = rollout_id.clone();
        let worker_thread_name = format!(
            "rollout-{}-{}",
            pipeline_key.pipeline_group_id().as_ref(),
            pipeline_key.pipeline_id().as_ref()
        );
        let _rollout_handle = thread::Builder::new()
            .name(worker_thread_name.clone())
            .spawn(move || {
                if let Err(panic) =
                    catch_unwind(AssertUnwindSafe(|| rollout_runtime.run_rollout(plan)))
                {
                    rollout_cleanup_runtime.handle_rollout_worker_panic(
                        &worker_pipeline_key,
                        &worker_rollout_id,
                        worker_thread_name,
                        panic,
                    );
                }
                if reconcile {
                    let state = rollout_cleanup_runtime
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    let result = state
                        .rollouts
                        .get(&worker_rollout_id)
                        .map(RolloutRecord::status)
                        .ok_or_else(|| ControlPlaneError::Internal {
                            message: format!(
                                "rollout {worker_rollout_id} disappeared before completion"
                            ),
                        });
                    drop(state);
                    on_complete(result);
                }
            })
            .map_err(|err| {
                runtime.finish_rollout(&pipeline_key, &rollout_id);
                ControlPlaneError::Internal {
                    message: err.to_string(),
                }
            })?;
        Ok(initial_status)
    }

    pub(super) fn spawn_shutdown_for_engine_operation(
        self: &Arc<Self>,
        plan: CandidateShutdownPlan,
        engine_operation_id: Option<&str>,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        let shutdown_id = plan.shutdown.shutdown_id.clone();
        let pipeline_key = plan.pipeline_key.clone();
        let initial_status = plan.shutdown.status();
        self.insert_shutdown_for_engine_operation(
            &pipeline_key,
            plan.shutdown.clone(),
            engine_operation_id,
        )?;
        let runtime = Arc::clone(self);
        let shutdown_runtime = Arc::clone(&runtime);
        let shutdown_cleanup_runtime = Arc::clone(&runtime);
        let worker_pipeline_key = pipeline_key.clone();
        let worker_shutdown_id = shutdown_id.clone();
        let worker_thread_name = format!(
            "shutdown-{}-{}",
            pipeline_key.pipeline_group_id().as_ref(),
            pipeline_key.pipeline_id().as_ref()
        );
        let _shutdown_handle = thread::Builder::new()
            .name(worker_thread_name.clone())
            .spawn(move || {
                if let Err(panic) =
                    catch_unwind(AssertUnwindSafe(|| shutdown_runtime.run_shutdown(plan)))
                {
                    shutdown_cleanup_runtime.handle_shutdown_worker_panic(
                        &worker_pipeline_key,
                        &worker_shutdown_id,
                        worker_thread_name,
                        panic,
                    );
                }
            })
            .map_err(|err| {
                runtime.update_shutdown(&pipeline_key, &shutdown_id, |shutdown| {
                    shutdown.state = ShutdownLifecycleState::Failed;
                    shutdown.failure_reason = Some(err.to_string());
                });
                ControlPlaneError::Internal {
                    message: err.to_string(),
                }
            })?;
        Ok(initial_status)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: more independent plans are ready than there are slots and the first rollout is slow.
    /// Guarantees: admission stops at the limit and finishing a later rollout admits exactly one more.
    #[test]
    fn reconcile_schedule_refills_one_slot_without_waiting_for_the_batch() {
        let count = MAX_RECONCILE_WORKERS + 2;
        let mut schedule = ReconcileSchedule::new((0..count).map(|_| Vec::new()));
        let started: Vec<_> = std::iter::from_fn(|| schedule.admit()).collect();
        assert_eq!(started, (0..MAX_RECONCILE_WORKERS).collect::<Vec<_>>());
        schedule.finish(started[1], true);
        assert_eq!(schedule.admit(), Some(MAX_RECONCILE_WORKERS));
        assert_eq!(schedule.admit(), None);
        schedule.finish(started[0], true);
        assert_eq!(schedule.admit(), Some(MAX_RECONCILE_WORKERS + 1));
    }
}
