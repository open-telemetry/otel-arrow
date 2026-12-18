// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Live reconfiguration runtime for controller-owned pipelines.
//!
//! This module is the controller's internal state machine for live pipeline
//! rollout and shutdown. It translates admin control-plane requests into
//! concrete runtime-instance changes, tracks active and terminal operations,
//! reconciles pipeline-thread exits with controller bookkeeping, and compacts
//! observed state once old generations are no longer needed for coordination.
//!
//! The submodules intentionally split the lifecycle by concern:
//! planning validates requests and records accepted operations, execution runs
//! rollout/shutdown workers, runtime owns per-instance launch and exit
//! reporting, and state contains the shared in-memory model.

use super::*;
use chrono::Utc;
use otel_arrow_dfe_admin::{
    ConfigChangeAction, ConfigChangeStatus, ControlPlane, ControlPlaneError,
    EngineConfigReconcileRequest, EngineConfigReconcileState, EngineConfigReconcileStatus,
    GroupDeleteStatus, PipelineDeleteStatus, PipelineDetails,
    PipelineRolloutState as ApiPipelineRolloutState,
    PipelineRolloutSummary as ApiPipelineRolloutSummary, PipelineShutdownInitiator,
    ReconfigureRequest, RolloutCoreStatus, RolloutStatus, ShutdownCoreStatus, ShutdownStatus,
};
use otel_arrow_dfe_config::settings::telemetry::logs::LogLevel;
use otel_arrow_dfe_engine::topology::NumaTopology;
use otel_arrow_dfe_state::conditions::ConditionStatus;
use otel_arrow_dfe_state::phase::PipelinePhase;
use otel_arrow_dfe_state::pipeline_status::{
    PipelineRolloutState, PipelineRolloutSummary, RuntimeInstanceKey,
};
use std::any::Any;
use std::backtrace::Backtrace;
use std::collections::VecDeque;
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

mod execution;
mod extension_scopes;
mod planning;
mod runtime;
mod state;

#[cfg(test)]
use self::state::TERMINAL_OPERATION_RETENTION_TTL;
use self::state::{
    ActiveRuntimeCoreState, CandidateRolloutPlan, CandidateShutdownPlan, ControllerRuntimeState,
    PipelineOperationKind, PipelineOperationReservationState, RolloutAction, RolloutCoreProgress,
    RolloutExecutionError, RolloutLifecycleState, RolloutRecord, RuntimeInstanceLifecycle,
    RuntimeInstanceRecord, RuntimeRecoveryState, ShutdownCoreProgress, ShutdownLifecycleState,
    ShutdownRecord, TERMINAL_ROLLOUT_RETENTION_LIMIT, TERMINAL_SHUTDOWN_RETENTION_LIMIT,
    TopicRuntimeProfile, is_expired, timestamp_now,
};
pub(crate) use self::state::{
    LogicalPipelineDeployment, PanicReport, RuntimeInstanceError, RuntimeInstanceExit,
};

/// Logical diagnostic thread ID; CPU affinity is selected independently by core ID.
const OBSERVABILITY_THREAD_ID: usize = 0;

/// Bounded time for a runtime thread to finish after its graceful drain deadline.
///
/// The engine uses the drain deadline to force-stop unresolved node work, so the
/// runtime thread can only report that forced exit after the deadline. Pipeline
/// extensions may then consume their own bounded five-second shutdown window.
#[cfg(not(test))]
const PIPELINE_SHUTDOWN_COMPLETION_GRACE: Duration = Duration::from_secs(10);

/// Short completion grace for unit tests that exercise both sides of the deadline.
#[cfg(test)]
const PIPELINE_SHUTDOWN_COMPLETION_GRACE: Duration = Duration::from_secs(1);

/// Returns the controller deadline for observing an instance's terminal exit.
fn pipeline_shutdown_completion_deadline(drain_deadline: Instant) -> Instant {
    drain_deadline + PIPELINE_SHUTDOWN_COMPLETION_GRACE
}

fn is_observability_instance(key: &DeployedPipelineKey) -> bool {
    key.pipeline_group_id.as_ref() == SYSTEM_PIPELINE_GROUP_ID
        && key.pipeline_id.as_ref() == SYSTEM_OBSERVABILITY_PIPELINE_ID
}

/// Startup-only work to perform once the controller has admitted the launch.
pub(super) enum PipelineLaunch {
    FirstBootstrapCore,
    Regular,
    Observability(
        InternalTelemetrySettings,
        std_mpsc::SyncSender<Result<(), EngineError>>,
    ),
}

/// Shared live-control runtime used by the admin control plane and workers.
///
/// `ControllerRuntime` is the synchronization point for logical pipeline
/// records, deployed runtime instances, rollout/shutdown histories, observed
/// state updates, and topic/runtime registries. All mutable controller state is
/// kept behind `state`; pipeline execution threads report back through a
/// `Weak<ControllerRuntime<_>>` so they do not keep the controller alive during
/// teardown.
pub(super) struct ControllerRuntime<PData: 'static + Clone + Send + Sync + std::fmt::Debug> {
    /// Factory used to build runtime pipelines for new instances.
    pipeline_factory: &'static PipelineFactory<PData>,
    /// Static controller context cloned into launched pipeline threads.
    controller_context: ControllerContext,
    /// Mutable observed-state store used for compaction and status updates.
    observed_state_store: ObservedStateStore,
    /// Read handle used by wait paths to observe readiness and phase changes.
    observed_state_handle: ObservedStateHandle,
    /// Reporter used for lifecycle and runtime-error events.
    engine_event_reporter: ObservedEventReporter,
    /// Metrics reporter cloned into launched runtime instances.
    metrics_reporter: MetricsReporter,
    /// Immutable capability catalogs for engine and pipeline-group extensions.
    extension_scope_registry: ExtensionScopeRegistry,
    /// Topic registry shared by all runtime instances.
    declared_topics: DeclaredTopics<PData>,
    /// Immutable engine-wide requirements for transport-header representation.
    context_runtime_requirements: ContextRuntimeRequirements,
    /// Controller-wide core ids available for policy-based allocation.
    available_core_ids: Vec<CoreId>,
    /// Controller-owned topology snapshot used for live rollout placement metadata.
    topology: NumaTopology,
    /// Tracing setup cloned into launched runtime threads.
    engine_tracing_setup: TracingSetup,
    /// Applies initial and reconciled log-level directives to every tracing setup.
    log_filter_handle: RuntimeLogFilterHandle,
    /// Runtime telemetry reporting cadence.
    telemetry_reporting_interval: Duration,
    /// Memory-pressure signal fanout shared with pipeline runtimes.
    memory_pressure_tx: tokio::sync::watch::Sender<MemoryPressureChanged>,
    /// All mutable live-control state protected by a single mutex.
    state: Mutex<ControllerRuntimeState>,
    /// Wakes global shutdown waiters when runtime instance liveness changes.
    state_changed: Condvar,
    /// One-shot test handoff after releasing the instance exit's state lock.
    #[cfg(test)]
    after_instance_exit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// One-shot test observation after ownership release but before claiming a deferred failure.
    #[cfg(test)]
    before_deferred_recovery_claim: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// One-shot test handoff while a recovery worker owns a pending replacement.
    #[cfg(test)]
    before_recovery_backoff: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// One-shot test handoff before publishing a fatal recovery error.
    #[cfg(test)]
    before_recovery_failure: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Retains recovery thread handles so tests can join all background work.
    #[cfg(test)]
    recovery_workers: Mutex<Vec<thread::JoinHandle<()>>>,
    work_coordinator_budget: Arc<work_coordinator::HostSupervisor>,
    /// Some while the single redelivery worker is running. One request per claimed instance sender.
    coordinator_shutdown_retries: Mutex<Option<Vec<runtime::CoordinatorShutdown>>>,
}

/// Keeps observability alive until controller-owned telemetry has been handed off.
///
/// The existing runtime mutex and condition variable synchronize the controller
/// with the global shutdown coordinator; dropping the guard also releases error paths.
pub(super) struct ControllerTelemetryGuard<
    'a,
    PData: 'static + Clone + Send + Sync + std::fmt::Debug,
> {
    runtime: &'a ControllerRuntime<PData>,
}

impl<PData: 'static + Clone + Send + Sync + std::fmt::Debug> Drop
    for ControllerTelemetryGuard<'_, PData>
{
    fn drop(&mut self) {
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.controller_telemetry_pending = false;
        self.runtime.state_changed.notify_all();
    }
}

/// Thin adapter that exposes `ControllerRuntime` through the admin trait.
struct ControllerControlPlane<PData: 'static + Clone + Send + Sync + std::fmt::Debug> {
    runtime: Arc<ControllerRuntime<PData>>,
}

/// Result of launching one pipeline runtime thread.
///
/// The controller stores the `control_sender` while the instance is active and
/// drops it after shutdown is requested so the pipeline can observe control
/// channel closure once node tasks finish.
pub(super) struct LaunchedPipelineThread<PData> {
    coordinator_owner: Option<std::sync::Weak<state::DeploymentCoordinators>>,
    /// Concrete deployed instance key for the launched runtime thread.
    pub(super) pipeline_key: DeployedPipelineKey,
    /// Admin sender used by live control to send shutdown to the instance.
    pub(super) control_sender: Arc<dyn PipelineAdminSender>,
    /// Compiled context bindings used by this runtime instance.
    pub(super) context_bindings: Arc<CompiledContextBindings>,
    /// Write-once cross-thread startup linearization marker.
    ///
    /// The asynchronous lifecycle event channel remains the observable source of
    /// pipeline state, but an immediate runtime exit can be observed before its
    /// preceding ready event is reduced. The runtime stores this marker with
    /// `Release` before publishing `EngineEvent::ready`; rollout waits load it
    /// with `Acquire` so crossing readiness wins over any later exit.
    pub(super) startup_ready: Arc<std::sync::atomic::AtomicBool>,
    /// Keeps the launch result tied to the pipeline data type.
    pub(super) _marker: std::marker::PhantomData<PData>,
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControllerRuntime<PData>
{
    #[allow(clippy::too_many_arguments)]
    /// Builds the resident controller runtime used by live reconfiguration.
    pub(super) fn new(
        pipeline_factory: &'static PipelineFactory<PData>,
        controller_context: ControllerContext,
        observed_state_store: ObservedStateStore,
        observed_state_handle: ObservedStateHandle,
        engine_event_reporter: ObservedEventReporter,
        metrics_reporter: MetricsReporter,
        extension_scope_registry: ExtensionScopeRegistry,
        declared_topics: DeclaredTopics<PData>,
        context_runtime_requirements: ContextRuntimeRequirements,
        context_bindings: Arc<CompiledContextBindings>,
        available_core_ids: Vec<CoreId>,
        topology: NumaTopology,
        engine_tracing_setup: TracingSetup,
        log_filter_handle: RuntimeLogFilterHandle,
        telemetry_reporting_interval: Duration,
        memory_pressure_tx: tokio::sync::watch::Sender<MemoryPressureChanged>,
        live_config: OtelDataflowSpec,
    ) -> Self {
        log_filter_handle.apply(live_config.engine.telemetry.logs.level.as_ref());
        Self {
            pipeline_factory,
            controller_context,
            observed_state_store,
            observed_state_handle,
            engine_event_reporter,
            metrics_reporter,
            extension_scope_registry,
            declared_topics,
            context_runtime_requirements,
            available_core_ids,
            topology,
            engine_tracing_setup,
            log_filter_handle,
            telemetry_reporting_interval,
            memory_pressure_tx,
            state: Mutex::new(ControllerRuntimeState {
                live_config,
                config_revision: 0,
                latest_context_bindings: context_bindings,
                logical_pipelines: HashMap::new(),
                observability_deployment: None,
                runtime_instances: HashMap::new(),
                launching_instances: HashMap::new(),
                pending_instance_failures: HashSet::new(),
                runtime_recoveries: HashMap::new(),
                deferred_runtime_recoveries: HashMap::new(),
                pipeline_operation_reservations: HashMap::new(),
                pending_instance_exits: HashMap::new(),
                rollouts: HashMap::new(),
                active_rollouts: HashMap::new(),
                terminal_rollouts: HashMap::new(),
                shutdowns: HashMap::new(),
                active_shutdowns: HashMap::new(),
                terminal_shutdowns: HashMap::new(),
                generation_counters: HashMap::new(),
                active_instances: 0,
                active_engine_operation: None,
                next_reconcile_id: 0,
                next_rollout_id: 0,
                next_shutdown_id: 0,
                next_placement_generation: 1,
                next_thread_id: OBSERVABILITY_THREAD_ID + 1,
                next_recovery_id: 0,
                next_pipeline_operation_reservation_id: 0,
                first_error: None,
                instance_wait_released: false,
                #[cfg(test)]
                backoff_wait_started: None,
                #[cfg(test)]
                producer_drain_wait_started: None,
                #[cfg(test)]
                recovery_shutdown_wait_started: None,
                #[cfg(test)]
                shutdown_exit_wait_started: None,
                global_shutdown_requested: false,
                global_shutdown_exits: HashMap::new(),
                global_shutdown_deadline: None,
                observability_shutdown_deadline: None,
                shutdown_retries: HashMap::new(),
                global_shutdown_coordinators: 0,
                controller_telemetry_pending: false,
            }),
            state_changed: Condvar::new(),
            #[cfg(test)]
            after_instance_exit: Mutex::new(None),
            #[cfg(test)]
            before_deferred_recovery_claim: Mutex::new(None),
            #[cfg(test)]
            before_recovery_backoff: Mutex::new(None),
            #[cfg(test)]
            before_recovery_failure: Mutex::new(None),
            #[cfg(test)]
            recovery_workers: Mutex::new(Vec::new()),
            work_coordinator_budget: Arc::new(work_coordinator::HostSupervisor::new(128)),
            coordinator_shutdown_retries: Mutex::new(None),
        }
    }

    /// Seeds the runtime registry with a pipeline already committed at startup.
    pub(super) fn register_committed_pipeline(&self, deployment: &LogicalPipelineDeployment) {
        let pipeline_key = PipelineKey::new(
            deployment.resolved.pipeline_group_id.clone(),
            deployment.resolved.pipeline_id.clone(),
        );
        self.observed_state_store.set_pipeline_active_cores(
            pipeline_key.clone(),
            deployment
                .placement
                .cores
                .iter()
                .map(|core| core.core_id.id),
        );
        self.observed_state_store
            .set_pipeline_active_generation(pipeline_key.clone(), deployment.baseline_generation);

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        _ = state
            .generation_counters
            .insert(pipeline_key.clone(), deployment.baseline_generation + 1);
        _ = state
            .logical_pipelines
            .insert(pipeline_key, deployment.clone());
    }

    /// Allocates the next controller-local logical thread identifier.
    pub(super) fn next_thread_id(&self) -> usize {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let thread_id = state.next_thread_id;
        state.next_thread_id += 1;
        thread_id
    }

    /// Returns the declared-topic registry shared with launched pipelines.
    pub(super) fn declared_topics(&self) -> &DeclaredTopics<PData> {
        &self.declared_topics
    }

    /// Resolves the shared providers inherited by one pipeline.
    pub(super) fn inherited_extensions_for_pipeline(
        &self,
        pipeline_group_id: &PipelineGroupId,
        pipeline: &PipelineConfig,
    ) -> InheritedExtensionRegistrations {
        self.extension_scope_registry.registrations_for_pipeline(
            pipeline_group_id,
            pipeline.extensions(),
            pipeline
                .node_iter()
                .flat_map(|(_, node)| node.capabilities.values()),
        )
    }

    /// Exposes the runtime as the admin control-plane trait object.
    pub(super) fn control_plane(self: &Arc<Self>) -> Arc<dyn ControlPlane> {
        Arc::new(ControllerControlPlane {
            runtime: Arc::clone(self),
        })
    }

    /// Checks whether a logical pipeline still has an explicit or recovery owner.
    fn pipeline_has_active_operation_locked(
        state: &ControllerRuntimeState,
        pipeline_key: &PipelineKey,
    ) -> bool {
        state.active_rollouts.contains_key(pipeline_key)
            || state.active_shutdowns.contains_key(pipeline_key)
            || state
                .pipeline_operation_reservations
                .contains_key(pipeline_key)
            || state
                .runtime_recoveries
                .iter()
                .any(|((key, _), recovery)| key == pipeline_key && recovery.worker_id.is_some())
    }

    /// Applies a terminal instance exit to controller state after the instance
    /// has been registered as active.
    fn apply_instance_exit_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &DeployedPipelineKey,
        exit: &RuntimeInstanceExit,
    ) -> bool {
        let Some(instance) = state.runtime_instances.get_mut(pipeline_key) else {
            return false;
        };
        if !matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active) {
            return false;
        }
        instance.lifecycle = RuntimeInstanceLifecycle::Exited(exit.clone());
        _ = state.shutdown_retries.remove(pipeline_key);
        state.active_instances = state.active_instances.saturating_sub(1);
        let logical_pipeline_key = PipelineKey::new(
            pipeline_key.pipeline_group_id.clone(),
            pipeline_key.pipeline_id.clone(),
        );
        Self::prune_exited_runtime_instances_for_pipeline_locked(state, &logical_pipeline_key)
    }

    /// Marks a rollout terminal and enqueues it for bounded retention.
    fn record_terminal_rollout_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        rollout_id: &str,
        now: Instant,
    ) {
        let mut enqueue = false;
        if let Some(rollout) = state.rollouts.get_mut(rollout_id)
            && rollout.state.is_terminal()
            && rollout.completed_at.is_none()
        {
            rollout.completed_at = Some(now);
            enqueue = true;
        }
        if enqueue {
            state
                .terminal_rollouts
                .entry(pipeline_key.clone())
                .or_default()
                .push_back(rollout_id.to_owned());
        }
        Self::prune_terminal_rollout_queue_locked(state, pipeline_key, now);
    }

    /// Evicts expired or over-cap terminal rollout snapshots for one pipeline.
    fn prune_terminal_rollout_queue_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        now: Instant,
    ) {
        while let Some((rollout_id, queue_len)) =
            state.terminal_rollouts.get(pipeline_key).and_then(|queue| {
                queue
                    .front()
                    .cloned()
                    .map(|rollout_id| (rollout_id, queue.len()))
            })
        {
            let should_evict = queue_len > TERMINAL_ROLLOUT_RETENTION_LIMIT
                || state
                    .rollouts
                    .get(&rollout_id)
                    .is_none_or(|rollout| is_expired(rollout.completed_at, now));
            if !should_evict {
                break;
            }

            if let Some(evicted_id) = state
                .terminal_rollouts
                .get_mut(pipeline_key)
                .and_then(VecDeque::pop_front)
            {
                _ = state.rollouts.remove(&evicted_id);
            }
        }

        if state
            .terminal_rollouts
            .get(pipeline_key)
            .is_some_and(VecDeque::is_empty)
        {
            _ = state.terminal_rollouts.remove(pipeline_key);
        }
    }

    /// Marks a shutdown terminal and enqueues it for bounded retention.
    fn record_terminal_shutdown_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        shutdown_id: &str,
        now: Instant,
    ) {
        let mut enqueue = false;
        if let Some(shutdown) = state.shutdowns.get_mut(shutdown_id)
            && shutdown.state.is_terminal()
            && shutdown.completed_at.is_none()
        {
            shutdown.completed_at = Some(now);
            enqueue = true;
        }
        if enqueue {
            state
                .terminal_shutdowns
                .entry(pipeline_key.clone())
                .or_default()
                .push_back(shutdown_id.to_owned());
        }
        Self::prune_terminal_shutdown_queue_locked(state, pipeline_key, now);
    }

    /// Evicts expired or over-cap terminal shutdown snapshots for one pipeline.
    fn prune_terminal_shutdown_queue_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &PipelineKey,
        now: Instant,
    ) {
        while let Some((shutdown_id, queue_len)) = state
            .terminal_shutdowns
            .get(pipeline_key)
            .and_then(|queue| {
                queue
                    .front()
                    .cloned()
                    .map(|shutdown_id| (shutdown_id, queue.len()))
            })
        {
            let should_evict = queue_len > TERMINAL_SHUTDOWN_RETENTION_LIMIT
                || state
                    .shutdowns
                    .get(&shutdown_id)
                    .is_none_or(|shutdown| is_expired(shutdown.completed_at, now));
            if !should_evict {
                break;
            }

            if let Some(evicted_id) = state
                .terminal_shutdowns
                .get_mut(pipeline_key)
                .and_then(VecDeque::pop_front)
            {
                _ = state.shutdowns.remove(&evicted_id);
            }
        }

        if state
            .terminal_shutdowns
            .get(pipeline_key)
            .is_some_and(VecDeque::is_empty)
        {
            _ = state.terminal_shutdowns.remove(pipeline_key);
        }
    }

    /// Runs TTL/cap eviction across all retained terminal operation history.
    fn prune_terminal_operation_history_locked(state: &mut ControllerRuntimeState, now: Instant) {
        let rollout_keys: Vec<_> = state.terminal_rollouts.keys().cloned().collect();
        for pipeline_key in rollout_keys {
            Self::prune_terminal_rollout_queue_locked(state, &pipeline_key, now);
        }

        let shutdown_keys: Vec<_> = state.terminal_shutdowns.keys().cloned().collect();
        for pipeline_key in shutdown_keys {
            Self::prune_terminal_shutdown_queue_locked(state, &pipeline_key, now);
        }
    }

    /// Drops exited runtime instances once no active controller work still needs them.
    fn prune_exited_runtime_instances_for_pipeline_locked(
        state: &mut ControllerRuntimeState,
        pipeline_key: &PipelineKey,
    ) -> bool {
        if Self::pipeline_has_active_operation_locked(state, pipeline_key) {
            return false;
        }

        state.runtime_instances.retain(|deployed_key, instance| {
            if deployed_key.pipeline_group_id != *pipeline_key.pipeline_group_id()
                || deployed_key.pipeline_id != *pipeline_key.pipeline_id()
            {
                return true;
            }

            matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
        });
        true
    }

    /// Opportunistically trims retained rollout and shutdown history.
    fn prune_retained_operation_history(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::prune_terminal_operation_history_locked(&mut state, Instant::now());
    }

    /// Trims exited instances and terminal history for one logical pipeline.
    fn prune_pipeline_runtime_and_history(&self, pipeline_key: &PipelineKey) {
        let should_compact = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let should_compact =
                Self::prune_exited_runtime_instances_for_pipeline_locked(&mut state, pipeline_key);
            Self::prune_terminal_rollout_queue_locked(&mut state, pipeline_key, Instant::now());
            Self::prune_terminal_shutdown_queue_locked(&mut state, pipeline_key, Instant::now());
            should_compact
        };
        if should_compact {
            self.compact_pipeline_observed_instances(pipeline_key);
        }
    }

    /// Keeps active non-serving instances visible without changing probe selection.
    fn compact_pipeline_observed_instances(&self, pipeline_key: &PipelineKey) {
        let active_instances = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .runtime_instances
                .iter()
                .filter(|(key, instance)| {
                    key.pipeline_group_id == *pipeline_key.pipeline_group_id()
                        && key.pipeline_id == *pipeline_key.pipeline_id()
                        && matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active)
                })
                .map(|(key, _)| RuntimeInstanceKey {
                    core_id: key.core_id,
                    deployment_generation: key.deployment_generation,
                })
                .collect::<Vec<_>>()
        };
        self.observed_state_store
            .compact_pipeline_instances(pipeline_key, active_instances);
    }
}

impl<
    PData: 'static + Clone + Send + Sync + std::fmt::Debug + ReceivedAtNode + Unwindable + FlowMetricHook,
> ControlPlane for ControllerControlPlane<PData>
{
    fn shutdown_all(&self, timeout_secs: u64) -> Result<(), ControlPlaneError> {
        self.runtime.request_shutdown_all(timeout_secs)
    }

    fn has_active_instances(&self) -> bool {
        let state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.has_pending_lifecycle_work()
    }

    fn shutdown_pipeline(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
        initiator: PipelineShutdownInitiator,
    ) -> Result<ShutdownStatus, ControlPlaneError> {
        self.runtime.request_shutdown_pipeline_with_initiator(
            pipeline_group_id,
            pipeline_id,
            timeout_secs,
            initiator,
        )
    }

    fn reconfigure_pipeline(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        request: ReconfigureRequest,
    ) -> Result<RolloutStatus, ControlPlaneError> {
        self.runtime
            .request_reconfigure_pipeline(pipeline_group_id, pipeline_id, &request)
    }

    fn pipeline_details(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
    ) -> Result<Option<PipelineDetails>, ControlPlaneError> {
        self.runtime.pipeline_details_snapshot(&PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        ))
    }

    fn rollout_status(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        rollout_id: &str,
    ) -> Result<Option<RolloutStatus>, ControlPlaneError> {
        let expected_key = PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        );
        let Some(status) = self.runtime.rollout_status_snapshot(rollout_id) else {
            return Ok(None);
        };
        let actual_key =
            PipelineKey::new(status.pipeline_group_id.clone(), status.pipeline_id.clone());
        if actual_key != expected_key {
            return Err(ControlPlaneError::RolloutNotFound);
        }
        Ok(Some(status))
    }

    fn shutdown_status(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        shutdown_id: &str,
    ) -> Result<Option<ShutdownStatus>, ControlPlaneError> {
        let expected_key = PipelineKey::new(
            pipeline_group_id.to_owned().into(),
            pipeline_id.to_owned().into(),
        );
        let Some(status) = self.runtime.shutdown_status_snapshot(shutdown_id) else {
            return Ok(None);
        };
        let actual_key =
            PipelineKey::new(status.pipeline_group_id.clone(), status.pipeline_id.clone());
        if actual_key != expected_key {
            return Err(ControlPlaneError::ShutdownNotFound);
        }
        Ok(Some(status))
    }

    fn group_details(
        &self,
        pipeline_group_id: &str,
    ) -> Result<Option<PipelineGroupConfig>, ControlPlaneError> {
        Ok(self
            .runtime
            .group_details_snapshot(&pipeline_group_id.to_owned().into()))
    }

    fn create_group(
        &self,
        pipeline_group_id: &str,
        group: PipelineGroupConfig,
    ) -> Result<PipelineGroupConfig, ControlPlaneError> {
        self.runtime.create_group(pipeline_group_id, group)
    }

    fn set_log_level(&self, level: Option<LogLevel>) -> Result<LogLevel, ControlPlaneError> {
        let _guard = self
            .runtime
            .begin_named_engine_operation("set-log-level".into())?;
        self.runtime.log_filter_handle.apply(level.as_ref());
        let mut state = self
            .runtime
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.live_config.engine.telemetry.logs.level != level {
            state.live_config.engine.telemetry.logs.level = level;
            state.config_revision += 1;
        }
        Ok(self.runtime.log_filter_handle.effective_level())
    }

    fn engine_config_snapshot(&self) -> Result<OtelDataflowSpec, ControlPlaneError> {
        Ok(self.runtime.engine_config_snapshot())
    }

    fn reconcile_engine_config(
        &self,
        request: EngineConfigReconcileRequest,
    ) -> Result<EngineConfigReconcileStatus, ControlPlaneError> {
        self.runtime.reconcile_engine_config(request)
    }

    fn delete_pipeline(
        &self,
        pipeline_group_id: &str,
        pipeline_id: &str,
        timeout_secs: u64,
    ) -> Result<PipelineDeleteStatus, ControlPlaneError> {
        self.runtime
            .request_delete_pipeline(pipeline_group_id, pipeline_id, timeout_secs)
    }

    fn delete_group(
        &self,
        pipeline_group_id: &str,
        timeout_secs: u64,
    ) -> Result<GroupDeleteStatus, ControlPlaneError> {
        self.runtime
            .request_delete_group(pipeline_group_id, timeout_secs)
    }
}

#[cfg(test)]
#[path = "../live_control_tests.rs"]
mod tests;

/// Constructs the real control plane for OpAMP state-directory invariant tests.
#[cfg(test)]
pub(crate) fn state_directory_test_control_plane(
    config: &OtelDataflowSpec,
) -> Arc<dyn ControlPlane> {
    tests::test_runtime(config).control_plane()
}
