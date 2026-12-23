// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shared state types for the live-control runtime.
//!
//! This module intentionally contains mostly data and small conversion helpers.
//! Planning, execution, and runtime-instance management all mutate these
//! records through `ControllerRuntime` while holding the runtime mutex.

use super::*;

/// Maximum terminal rollout records retained per logical pipeline.
pub(super) const TERMINAL_ROLLOUT_RETENTION_LIMIT: usize = 32;
/// Maximum terminal shutdown records retained per logical pipeline.
pub(super) const TERMINAL_SHUTDOWN_RETENTION_LIMIT: usize = 32;
/// Maximum age for terminal rollout/shutdown records kept in memory.
pub(super) const TERMINAL_OPERATION_RETENTION_TTL: Duration = Duration::from_secs(24 * 60 * 60);

pub(super) fn panic_payload_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[derive(Debug, Clone)]
/// Structured panic capture with public and diagnostic renderings.
///
/// Rollout/shutdown workers and runtime thread watchers use this type to keep
/// operator-visible failure messages concise while preserving thread context
/// and a forced backtrace for internal telemetry.
pub(crate) struct PanicReport {
    pub(super) kind: &'static str,
    pub(super) payload_message: String,
    pub(super) thread_name: Option<String>,
    pub(super) thread_id: Option<usize>,
    pub(super) core_id: Option<usize>,
    pub(super) backtrace: String,
}

impl PanicReport {
    /// Captures a panic payload plus best-effort worker/thread context.
    pub(crate) fn capture(
        kind: &'static str,
        panic: Box<dyn Any + Send>,
        thread_name: Option<String>,
        thread_id: Option<usize>,
        core_id: Option<usize>,
    ) -> Self {
        Self {
            kind,
            payload_message: panic_payload_message(&*panic),
            thread_name,
            thread_id,
            core_id,
            backtrace: Backtrace::force_capture().to_string(),
        }
    }

    /// Returns the short message stored in public rollout/shutdown status.
    pub(super) fn summary_message(&self) -> String {
        format!("{} panicked: {}", self.kind, self.payload_message)
    }

    /// Returns the diagnostic message used as internal error source detail.
    pub(super) fn detail_message(&self) -> String {
        let mut context = Vec::new();
        if let Some(thread_name) = &self.thread_name {
            context.push(format!("thread_name={thread_name}"));
        }
        if let Some(thread_id) = self.thread_id {
            context.push(format!("thread_id={thread_id}"));
        }
        if let Some(core_id) = self.core_id {
            context.push(format!("core_id={core_id}"));
        }

        let mut detail = self.summary_message();
        if !context.is_empty() {
            detail.push_str("\ncontext: ");
            detail.push_str(&context.join(", "));
        }
        detail.push_str("\nbacktrace:\n");
        detail.push_str(&self.backtrace);
        detail
    }

    /// Converts the panic report into the observed-state error payload.
    pub(super) fn error_summary(&self) -> ErrorSummary {
        ErrorSummary::Pipeline {
            error_kind: "panic".into(),
            message: self.summary_message(),
            source: Some(self.detail_message()),
        }
    }
}

#[derive(Debug, Clone)]
/// Error recorded when a deployed runtime instance exits unsuccessfully.
pub(crate) struct RuntimeInstanceError {
    pub(super) error_kind: String,
    pub(super) message: String,
    pub(super) detail: Option<String>,
}

impl RuntimeInstanceError {
    /// Builds a plain runtime error without panic diagnostics.
    pub(crate) fn runtime(message: String) -> Self {
        Self {
            error_kind: "runtime".into(),
            message,
            detail: None,
        }
    }

    /// Builds a runtime error from structured panic diagnostics.
    pub(crate) fn from_panic(report: PanicReport) -> Self {
        Self {
            error_kind: "panic".into(),
            message: report.summary_message(),
            detail: Some(report.detail_message()),
        }
    }

    /// Converts the runtime error into the observed-state error payload.
    pub(super) fn error_summary(&self) -> ErrorSummary {
        ErrorSummary::Pipeline {
            error_kind: self.error_kind.clone(),
            message: self.message.clone(),
            source: self.detail.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Execution strategy selected for a rollout request.
pub(super) enum RolloutAction {
    Create,
    NoOp,
    Replace,
    Resize,
}

impl RolloutAction {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::NoOp => "noop",
            Self::Replace => "replace",
            Self::Resize => "resize",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Internal lifecycle for one rollout operation.
pub(super) enum RolloutLifecycleState {
    Pending,
    Running,
    Succeeded,
    Failed,
    RollingBack,
    RollbackFailed,
}

impl RolloutLifecycleState {
    const fn as_pipeline_rollout_state(self) -> PipelineRolloutState {
        match self {
            Self::Pending => PipelineRolloutState::Pending,
            Self::Running => PipelineRolloutState::Running,
            Self::Succeeded => PipelineRolloutState::Succeeded,
            Self::Failed => PipelineRolloutState::Failed,
            Self::RollingBack => PipelineRolloutState::RollingBack,
            Self::RollbackFailed => PipelineRolloutState::RollbackFailed,
        }
    }

    const fn as_api_pipeline_rollout_state(self) -> ApiPipelineRolloutState {
        match self {
            Self::Pending => ApiPipelineRolloutState::Pending,
            Self::Running => ApiPipelineRolloutState::Running,
            Self::Succeeded => ApiPipelineRolloutState::Succeeded,
            Self::Failed => ApiPipelineRolloutState::Failed,
            Self::RollingBack => ApiPipelineRolloutState::RollingBack,
            Self::RollbackFailed => ApiPipelineRolloutState::RollbackFailed,
        }
    }

    pub(super) const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::RollbackFailed)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Internal lifecycle for one pipeline shutdown operation.
pub(super) enum ShutdownLifecycleState {
    Pending,
    Running,
    Succeeded,
    Failed,
}

impl ShutdownLifecycleState {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
        }
    }

    pub(super) const fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed)
    }
}

#[derive(Debug, Clone)]
/// Per-core progress row within a rollout operation.
pub(super) struct RolloutCoreProgress {
    pub(super) core_id: usize,
    pub(super) previous_generation: Option<u64>,
    pub(super) target_generation: u64,
    pub(super) state: String,
    pub(super) updated_at: String,
    pub(super) detail: Option<String>,
}

#[derive(Debug, Clone)]
/// In-memory rollout record retained for active and recent terminal lookups.
pub(super) struct RolloutRecord {
    pub(super) rollout_id: String,
    pub(super) pipeline_group_id: PipelineGroupId,
    pub(super) pipeline_id: PipelineId,
    pub(super) action: RolloutAction,
    pub(super) state: RolloutLifecycleState,
    pub(super) target_generation: u64,
    pub(super) previous_generation: Option<u64>,
    /// Drain timeout requested with the rollout, reused for panic cleanup.
    pub(super) drain_timeout_secs: u64,
    /// Target core-allocation strategy, used to mirror startup reservation semantics.
    pub(super) target_core_allocation_strategy: CoreAllocationStrategy,
    pub(super) started_at: String,
    pub(super) updated_at: String,
    pub(super) failure_reason: Option<String>,
    /// Full target placement reserved by this rollout while it is active.
    pub(super) target_placement: PipelinePlacement,
    pub(super) cores: Vec<RolloutCoreProgress>,
    pub(super) completed_at: Option<Instant>,
}

impl RolloutRecord {
    /// Creates the initial in-memory record for a rollout operation.
    pub(super) fn new(
        rollout_id: String,
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        action: RolloutAction,
        target_generation: u64,
        previous_generation: Option<u64>,
        drain_timeout_secs: u64,
        target_core_allocation_strategy: CoreAllocationStrategy,
        target_placement: PipelinePlacement,
        cores: Vec<RolloutCoreProgress>,
    ) -> Self {
        let now = timestamp_now();
        Self {
            rollout_id,
            pipeline_group_id,
            pipeline_id,
            action,
            state: RolloutLifecycleState::Pending,
            target_generation,
            previous_generation,
            drain_timeout_secs,
            target_core_allocation_strategy,
            started_at: now.clone(),
            updated_at: now,
            failure_reason: None,
            target_placement,
            cores,
            completed_at: None,
        }
    }

    /// Builds the compact rollout summary exposed through observed state.
    pub(super) fn summary(&self) -> PipelineRolloutSummary {
        PipelineRolloutSummary {
            rollout_id: self.rollout_id.clone(),
            state: self.state.as_pipeline_rollout_state(),
            target_generation: self.target_generation,
            started_at: self.started_at.clone(),
            updated_at: self.updated_at.clone(),
            failure_reason: self.failure_reason.clone(),
        }
    }

    /// Builds the admin-facing rollout summary embedded in pipeline details.
    pub(super) fn api_summary(&self) -> ApiPipelineRolloutSummary {
        ApiPipelineRolloutSummary {
            rollout_id: self.rollout_id.clone(),
            state: self.state.as_api_pipeline_rollout_state(),
            target_generation: self.target_generation,
            started_at: self.started_at.clone(),
            updated_at: self.updated_at.clone(),
            failure_reason: self.failure_reason.clone(),
        }
    }

    /// Materializes the full rollout status returned by the control plane.
    pub(super) fn status(&self) -> RolloutStatus {
        RolloutStatus {
            rollout_id: self.rollout_id.clone(),
            pipeline_group_id: self.pipeline_group_id.clone(),
            pipeline_id: self.pipeline_id.clone(),
            action: self.action.as_str().to_owned(),
            state: self.state.as_api_pipeline_rollout_state(),
            target_generation: self.target_generation,
            previous_generation: self.previous_generation,
            started_at: self.started_at.clone(),
            updated_at: self.updated_at.clone(),
            failure_reason: self.failure_reason.clone(),
            cores: self
                .cores
                .iter()
                .map(|core| RolloutCoreStatus {
                    core_id: core.core_id,
                    previous_generation: core.previous_generation,
                    target_generation: core.target_generation,
                    state: core.state.clone(),
                    updated_at: core.updated_at.clone(),
                    detail: core.detail.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone)]
/// Per-instance progress row within a shutdown operation.
pub(super) struct ShutdownCoreProgress {
    pub(super) core_id: usize,
    pub(super) deployment_generation: u64,
    pub(super) state: String,
    pub(super) updated_at: String,
    pub(super) detail: Option<String>,
}

#[derive(Debug, Clone)]
/// In-memory shutdown record retained for active and recent terminal lookups.
pub(super) struct ShutdownRecord {
    pub(super) shutdown_id: String,
    pub(super) pipeline_group_id: PipelineGroupId,
    pub(super) pipeline_id: PipelineId,
    pub(super) state: ShutdownLifecycleState,
    pub(super) initiator: Option<PipelineShutdownInitiator>,
    pub(super) started_at: String,
    pub(super) updated_at: String,
    pub(super) failure_reason: Option<String>,
    pub(super) cores: Vec<ShutdownCoreProgress>,
    pub(super) completed_at: Option<Instant>,
}

impl ShutdownRecord {
    /// Creates the initial in-memory record for a pipeline shutdown operation.
    pub(super) fn new(
        shutdown_id: String,
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        initiator: Option<PipelineShutdownInitiator>,
        cores: Vec<ShutdownCoreProgress>,
    ) -> Self {
        let now = timestamp_now();
        Self {
            shutdown_id,
            pipeline_group_id,
            pipeline_id,
            state: ShutdownLifecycleState::Pending,
            initiator,
            started_at: now.clone(),
            updated_at: now,
            failure_reason: None,
            cores,
            completed_at: None,
        }
    }

    /// Materializes the full shutdown status returned by the control plane.
    pub(super) fn status(&self) -> ShutdownStatus {
        ShutdownStatus {
            shutdown_id: self.shutdown_id.clone(),
            pipeline_group_id: self.pipeline_group_id.clone(),
            pipeline_id: self.pipeline_id.clone(),
            state: self.state.as_str().to_owned(),
            initiator: self.initiator,
            started_at: self.started_at.clone(),
            updated_at: self.updated_at.clone(),
            failure_reason: self.failure_reason.clone(),
            cores: self
                .cores
                .iter()
                .map(|core| ShutdownCoreStatus {
                    core_id: core.core_id,
                    deployment_generation: core.deployment_generation,
                    state: core.state.clone(),
                    updated_at: core.updated_at.clone(),
                    detail: core.detail.clone(),
                })
                .collect(),
        }
    }
}

/// Controller-owned record for one deployed runtime instance.
pub(super) struct RuntimeInstanceRecord {
    /// Exact Basic deployment, including a candidate which has not committed yet.
    pub(super) coordinator_owner: Option<std::sync::Weak<DeploymentCoordinators>>,
    // The controller drops this sender once shutdown is requested so the
    // pipeline control loop can observe channel closure after node tasks exit.
    pub(super) control_sender: Option<Arc<dyn PipelineAdminSender>>,
    /// A rollout or per-pipeline drain already offered to this instance.
    /// The runtime ignores further shutdown messages once draining.
    pub(super) drain_deadline: Option<Instant>,
    /// Compiled context bindings used by this runtime instance.
    pub(super) context_bindings: Arc<CompiledContextBindings>,
    /// Write-once marker that synchronously linearizes readiness before later runtime exit.
    ///
    /// This is controller/runtime lifecycle coordination only, not shared data-path state.
    /// See [`LaunchedPipelineThread::startup_ready`] for the event-channel ordering rationale.
    pub(super) startup_ready: Arc<std::sync::atomic::AtomicBool>,
    pub(super) lifecycle: RuntimeInstanceLifecycle,
}

#[derive(Debug, Clone)]
/// Runtime-instance liveness as understood by the controller.
pub(super) enum RuntimeInstanceLifecycle {
    /// The pipeline thread is still expected to be running.
    Active,
    /// The pipeline thread reported a terminal exit.
    Exited(RuntimeInstanceExit),
}

#[derive(Debug, Clone)]
/// Terminal result reported by a deployed pipeline runtime thread.
pub(crate) enum RuntimeInstanceExit {
    /// The runtime exited normally after drain/shutdown.
    Success,
    /// The runtime exited due to a pipeline error or panic.
    Error(RuntimeInstanceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Explicit per-pipeline operation reserving lifecycle ownership.
pub(super) enum PipelineOperationKind {
    /// A create, resize, replace, or no-op rollout.
    Rollout,
    /// A graceful pipeline shutdown.
    Shutdown,
}

#[derive(Debug, Clone, Copy)]
/// Planning-stage reservation that closes the cancel-to-insert ownership gap.
pub(super) struct PipelineOperationReservationState {
    /// Monotonic token used to reject cleanup from an older guard.
    pub(super) reservation_id: u64,
    /// Operation behavior used when a runtime fails during the reservation.
    pub(super) kind: PipelineOperationKind,
}

#[derive(Debug, Clone)]
/// Controller state for one logical pipeline core's recovery streak.
pub(super) struct RuntimeRecoveryState {
    /// Generation currently selected to serve this logical core.
    pub(super) serving_generation: u64,
    /// Compiled context bindings to reuse when restarting this generation.
    pub(super) context_bindings: Arc<CompiledContextBindings>,
    /// Replacement launches consumed in the current failure streak.
    pub(super) restart_count: usize,
    /// Time at which the current serving replacement reported ready.
    pub(super) ready_since: Option<Instant>,
    /// Active recovery worker id, if a worker currently owns this core.
    pub(super) worker_id: Option<u64>,
    /// Candidate generation currently being launched or observed.
    pub(super) candidate_generation: Option<u64>,
    /// Whether an explicit controller operation has cancelled this worker.
    pub(super) cancel_requested: bool,
}

/// Shared across all instances and no-op updates of one logical deployment.
#[derive(Debug, Default)]
pub(super) struct DeploymentCoordinators {
    pub(super) hosts:
        std::sync::OnceLock<Result<Arc<work_coordinator::PipelineCoordinators>, String>>,
    pub(super) failure: std::sync::OnceLock<String>,
}

#[derive(Debug, Clone)]
/// Runtime-ready deployment description for a logical pipeline.
pub(crate) struct LogicalPipelineDeployment {
    pub(super) resolved: ResolvedPipelineConfig,
    /// Inherited provider snapshot captured when this logical config was committed.
    pub(super) inherited_extensions: InheritedExtensionRegistrations,
    /// Compiled context bindings for this deployment generation.
    pub(super) context_bindings: Arc<CompiledContextBindings>,
    /// Generation established when this logical deployment was created or replaced.
    /// Preserved across resize; recovered cores may serve newer generations.
    pub(super) baseline_generation: u64,
    pub(super) placement: PipelinePlacement,
    pub(super) placement_generation: u64,
    pub(super) listener_group_snapshot: Arc<ListenerGroupSnapshot>,
    pub(super) work_coordinators: Arc<DeploymentCoordinators>,
}

impl LogicalPipelineDeployment {
    pub(crate) fn new(
        resolved: ResolvedPipelineConfig,
        inherited_extensions: InheritedExtensionRegistrations,
        context_bindings: Arc<CompiledContextBindings>,
        baseline_generation: u64,
        placement: PipelinePlacement,
        listener_group_snapshot: Arc<ListenerGroupSnapshot>,
    ) -> Self {
        Self {
            resolved,
            inherited_extensions,
            context_bindings,
            baseline_generation,
            placement,
            placement_generation: listener_group_snapshot.generation,
            listener_group_snapshot,
            work_coordinators: Arc::default(),
        }
    }

    /// Returns placement metadata for one worker core.
    pub(super) fn core(&self, core_id: usize) -> Option<CorePlacement> {
        self.placement
            .cores
            .iter()
            .copied()
            .find(|core| core.core_id.id == core_id)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
/// Topic runtime properties that cannot be mutated by live rollout.
pub(super) struct TopicRuntimeProfile {
    pub(super) backend: TopicBackendKind,
    pub(super) policies: otel_arrow_dfe_config::topic::TopicPolicies,
    pub(super) selected_mode: InferredTopicMode,
}

/// Complete mutable state protected by `ControllerRuntime::state`.
///
/// Keep mutations that enforce lifecycle invariants on `ControllerRuntime` so
/// they can update observed state and wake condition variables consistently.
/// Read-only ownership predicates live here so every recovery path classifies
/// explicit operations identically.
pub(super) struct ControllerRuntimeState {
    /// Latest accepted full engine config, including committed live changes.
    pub(super) live_config: OtelDataflowSpec,
    /// Monotonic revision for committed logical config changes.
    pub(super) config_revision: u64,
    /// Latest node-binding snapshot compiled for the committed live configuration.
    pub(super) latest_context_bindings: Arc<CompiledContextBindings>,
    /// Committed logical pipelines keyed by group/pipeline id.
    pub(super) logical_pipelines: HashMap<PipelineKey, LogicalPipelineDeployment>,
    /// System observability participates in host supervision, outside live configuration.
    pub(super) observability_deployment: Option<LogicalPipelineDeployment>,
    /// Deployed runtime instances keyed by group/pipeline/core/generation.
    pub(super) runtime_instances: HashMap<DeployedPipelineKey, RuntimeInstanceRecord>,
    /// Launch reservations retained until registration, including exits before registration.
    pub(super) launching_instances: HashMap<DeployedPipelineKey, RuntimeInstanceRecord>,
    /// Failed exits awaiting error or recovery bookkeeping, bounded by in-flight callbacks.
    pub(super) pending_instance_failures: HashSet<DeployedPipelineKey>,
    /// Per-core restart streak and active recovery-worker state.
    pub(super) runtime_recoveries: HashMap<(PipelineKey, usize), RuntimeRecoveryState>,
    /// Runtime failures held while an explicit operation owns their lifecycle.
    pub(super) deferred_runtime_recoveries:
        HashMap<DeployedPipelineKey, (Arc<CompiledContextBindings>, RuntimeInstanceError)>,
    /// Planning-stage lifecycle reservations keyed by logical pipeline.
    pub(super) pipeline_operation_reservations:
        HashMap<PipelineKey, PipelineOperationReservationState>,
    // Synthetic tests can report exits without creating a launch reservation.
    // Reconcile those exits when the test registers the instance.
    pub(super) pending_instance_exits: HashMap<DeployedPipelineKey, RuntimeInstanceExit>,
    /// Rollout snapshots retained for active and recent terminal lookups.
    pub(super) rollouts: HashMap<String, RolloutRecord>,
    /// Active rollout id per logical pipeline; presence causes operation conflict.
    pub(super) active_rollouts: HashMap<PipelineKey, String>,
    /// FIFO terminal rollout ids per logical pipeline for cap/TTL eviction.
    pub(super) terminal_rollouts: HashMap<PipelineKey, VecDeque<String>>,
    /// Shutdown snapshots retained for active and recent terminal lookups.
    pub(super) shutdowns: HashMap<String, ShutdownRecord>,
    /// Active shutdown id per logical pipeline; presence causes operation conflict.
    pub(super) active_shutdowns: HashMap<PipelineKey, String>,
    /// FIFO terminal shutdown ids per logical pipeline for cap/TTL eviction.
    pub(super) terminal_shutdowns: HashMap<PipelineKey, VecDeque<String>>,
    /// Next deployment generation to assign for each logical pipeline.
    pub(super) generation_counters: HashMap<PipelineKey, u64>,
    /// Count of runtime instances still launching or active.
    pub(super) active_instances: usize,
    /// Whether engine-wide shutdown has been accepted and closed new launch admission.
    pub(super) global_shutdown_requested: bool,
    /// Exit reports outlive runtime compaction and pipeline deletion. Admission is
    /// closed, so at most one result per instance in the shutdown snapshot is kept.
    pub(super) global_shutdown_exits: HashMap<DeployedPipelineKey, Result<(), String>>,
    /// First accepted producer drain deadline.
    pub(super) global_shutdown_deadline: Option<Instant>,
    /// Published after producer drain (or timeout) and the controller's final telemetry handoff.
    pub(super) observability_shutdown_deadline: Option<Instant>,
    /// Full control queues awaiting another shutdown send, at most one per instance.
    pub(super) shutdown_retries: HashMap<DeployedPipelineKey, Arc<dyn PipelineAdminSender>>,
    /// Number of phased global-shutdown coordinators still running.
    pub(super) global_shutdown_coordinators: usize,
    /// Holds observability open while the controller hands off terminal telemetry.
    pub(super) controller_telemetry_pending: bool,
    /// Active engine-scoped live operation, if any.
    pub(super) active_engine_operation: Option<String>,
    /// Monotonic full-config reconciliation id suffix.
    pub(super) next_reconcile_id: u64,
    /// Monotonic rollout id suffix.
    pub(super) next_rollout_id: u64,
    /// Monotonic shutdown id suffix.
    pub(super) next_shutdown_id: u64,
    /// Monotonic placement metadata generation for live-control launches.
    pub(super) next_placement_generation: u64,
    /// Monotonic logical runtime-thread id used for diagnostics.
    pub(super) next_thread_id: usize,
    /// Monotonic recovery-worker id used to reject stale workers.
    pub(super) next_recovery_id: u64,
    /// Monotonic pipeline-operation reservation id.
    pub(super) next_pipeline_operation_reservation_id: u64,
    /// First runtime failure surfaced to global controller shutdown handling.
    pub(super) first_error: Option<String>,
    /// One-way latch that releases `wait_until_all_instances_exit` even while
    /// runtime instances are still active. Set when the engine must tear down
    /// regardless of whether the graceful drain completes -- e.g. a controller
    /// extension failed at runtime -- so the main thread never blocks forever on
    /// a stalled drain.
    pub(super) instance_wait_released: bool,
    /// One-shot acknowledgements sent under the state lock immediately before each wait.
    #[cfg(test)]
    pub(super) backoff_wait_started: Option<std_mpsc::Sender<()>>,
    #[cfg(test)]
    pub(super) producer_drain_wait_started: Option<std_mpsc::Sender<()>>,
    #[cfg(test)]
    pub(super) recovery_shutdown_wait_started: Option<std_mpsc::Sender<Instant>>,
    #[cfg(test)]
    pub(super) shutdown_exit_wait_started: Option<std_mpsc::Sender<(DeployedPipelineKey, Instant)>>,
}

impl ControllerRuntimeState {
    /// Includes failed-exit callbacks until their error or recovery state is published.
    pub(super) fn has_unfinished_instances(&self) -> bool {
        self.active_instances > 0 || !self.pending_instance_failures.is_empty()
    }

    /// Both shutdown phases include launch reservations and unfinished failure processing.
    pub(super) fn active_instance_keys(&self) -> impl Iterator<Item = &DeployedPipelineKey> {
        self.runtime_instances
            .iter()
            .chain(self.launching_instances.iter())
            .filter(|(_, instance)| matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active))
            .map(|(key, _)| key)
            .chain(self.pending_instance_failures.iter())
    }

    pub(super) fn active_producer_keys(&self) -> impl Iterator<Item = &DeployedPipelineKey> {
        self.active_instance_keys()
            .filter(|key| !is_observability_instance(key))
    }

    /// Fallback when a coordinator cannot wait for each producer individually.
    pub(super) fn producer_completion_deadline(&self) -> Option<Instant> {
        let global = self.global_shutdown_deadline?;
        let drain = self
            .active_producer_keys()
            .filter_map(|key| self.runtime_instances.get(key)?.drain_deadline)
            .fold(global, Instant::max);
        Some(pipeline_shutdown_completion_deadline(drain))
    }

    /// Claim once under the registration lock; dispatch and retry outside it.
    pub(super) fn take_shutdown_sender(
        &mut self,
        key: &DeployedPipelineKey,
    ) -> Option<Arc<dyn PipelineAdminSender>> {
        self.shutdown_retries.remove(key).or_else(|| {
            self.runtime_instances
                .get_mut(key)
                .filter(|instance| matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active))
                .and_then(|instance| instance.control_sender.take())
        })
    }

    /// Automatic drain must also wait for scheduled recovery, even while a rollout owns it.
    pub(super) fn has_pending_producer_work(&self) -> bool {
        self.active_producer_keys().next().is_some()
            || self
                .deferred_runtime_recoveries
                .keys()
                .any(|key| !is_observability_instance(key))
            || self.runtime_recoveries.iter().any(|((key, _), recovery)| {
                recovery.worker_id.is_some()
                    && !(key.pipeline_group_id().as_ref() == SYSTEM_PIPELINE_GROUP_ID
                        && key.pipeline_id().as_ref() == SYSTEM_OBSERVABILITY_PIPELINE_ID)
            })
    }

    /// Looks up the current launch before any terminal record retained for a reused key.
    pub(super) fn runtime_instance(
        &self,
        deployed_key: &DeployedPipelineKey,
    ) -> Option<&RuntimeInstanceRecord> {
        self.launching_instances
            .get(deployed_key)
            .or_else(|| self.runtime_instances.get(deployed_key))
    }

    pub(super) fn coordinator_deployment(
        &self,
        key: &PipelineKey,
    ) -> Option<&LogicalPipelineDeployment> {
        if key.pipeline_group_id().as_ref() == SYSTEM_PIPELINE_GROUP_ID
            && key.pipeline_id().as_ref() == SYSTEM_OBSERVABILITY_PIPELINE_ID
        {
            self.observability_deployment.as_ref()
        } else {
            self.logical_pipelines.get(key)
        }
    }

    /// Returns whether an explicit operation currently owns this pipeline.
    pub(super) fn recovery_preempted(&self, pipeline_key: &PipelineKey) -> bool {
        self.global_shutdown_requested
            || self.active_rollouts.contains_key(pipeline_key)
            || self.active_shutdowns.contains_key(pipeline_key)
            || self
                .pipeline_operation_reservations
                .contains_key(pipeline_key)
            || self.active_engine_operation.is_some()
    }

    /// Returns whether shutdown owns failures instead of deferring recovery.
    pub(super) fn recovery_in_shutdown_context(&self, pipeline_key: &PipelineKey) -> bool {
        self.global_shutdown_requested
            || self.active_shutdowns.contains_key(pipeline_key)
            || self
                .pipeline_operation_reservations
                .get(pipeline_key)
                .is_some_and(|reservation| reservation.kind == PipelineOperationKind::Shutdown)
    }

    /// Returns true if there is pending lifecycle work that prevents immediate shutdown completion.
    pub(super) fn has_pending_lifecycle_work(&self) -> bool {
        self.has_unfinished_instances()
            || !self.deferred_runtime_recoveries.is_empty()
            || self
                .runtime_recoveries
                .values()
                .any(|r| r.worker_id.is_some())
            || self
                .runtime_instances
                .values()
                .any(|instance| matches!(instance.lifecycle, RuntimeInstanceLifecycle::Active))
            || !self.active_rollouts.is_empty()
            || !self.active_shutdowns.is_empty()
            || self.active_engine_operation.is_some()
            || !self.pipeline_operation_reservations.is_empty()
            || self.global_shutdown_coordinators > 0
    }
}

#[derive(Debug)]
/// Fully validated rollout plan ready for background execution.
///
/// The planner precomputes generation ids, target core sets, resize deltas,
/// operation records, and timeouts so the worker can execute without
/// reinterpreting the admin request.
pub(super) struct CandidateRolloutPlan {
    /// Logical pipeline targeted by the rollout.
    pub(super) pipeline_key: PipelineKey,
    pub(super) pipeline_group_id: PipelineGroupId,
    pub(super) pipeline_id: PipelineId,
    /// Execution strategy selected by request classification.
    pub(super) action: RolloutAction,
    /// Runtime config revision used to build this plan.
    pub(super) base_config_revision: u64,
    /// Current committed deployment, absent for create rollouts.
    pub(super) current_deployment: Option<LogicalPipelineDeployment>,
    /// Prospective deployment installed only after the rollout succeeds.
    pub(super) target_deployment: LogicalPipelineDeployment,
    /// Core allocation from the committed record.
    pub(super) current_assigned_cores: Vec<usize>,
    /// Core allocation requested by the candidate config.
    pub(super) target_assigned_cores: Vec<usize>,
    /// Active serving generation observed for each core before the rollout.
    pub(super) current_serving_generations: HashMap<usize, u64>,
    /// Cores present in both current and target assignments.
    pub(super) common_assigned_cores: Vec<usize>,
    /// Cores present only in the target assignment.
    pub(super) added_assigned_cores: Vec<usize>,
    /// Cores present only in the current assignment.
    pub(super) removed_assigned_cores: Vec<usize>,
    /// Cores to launch for resize-only rollouts.
    pub(super) resize_start_cores: Vec<usize>,
    /// Cores to drain for resize-only rollouts.
    pub(super) resize_stop_cores: Vec<usize>,
    /// Initial rollout status record to insert before spawning a worker.
    pub(super) rollout: RolloutRecord,
    /// Per-step readiness timeout in seconds.
    pub(super) step_timeout_secs: u64,
    /// Drain timeout in seconds for old instances.
    pub(super) drain_timeout_secs: u64,
}

#[derive(Debug)]
/// Fully validated shutdown plan ready for background execution.
pub(super) struct CandidateShutdownPlan {
    /// Logical pipeline targeted by the shutdown.
    pub(super) pipeline_key: PipelineKey,
    /// Initial shutdown status record to insert before spawning a worker.
    pub(super) shutdown: ShutdownRecord,
    /// Active deployed instances that must exit for shutdown success.
    pub(super) target_instances: Vec<DeployedPipelineKey>,
    /// Per-instance shutdown timeout in seconds.
    pub(super) timeout_secs: u64,
}

/// Snapshot of active runtime generations for a logical pipeline.
pub(super) struct ActiveRuntimeCoreState {
    /// Active cores still running the committed generation.
    pub(super) current_generation_cores: Vec<usize>,
    /// Whether another active generation exists for the same logical pipeline.
    pub(super) has_foreign_active_generations: bool,
    /// Selected active serving generation for each core.
    pub(super) serving_generations: HashMap<usize, u64>,
}

/// Returns a fresh RFC3339 timestamp for externally visible status updates.
pub(super) fn timestamp_now() -> String {
    Utc::now().to_rfc3339()
}

/// Returns whether a terminal operation snapshot has exceeded retention TTL.
pub(super) fn is_expired(completed_at: Option<Instant>, now: Instant) -> bool {
    completed_at
        .and_then(|completed_at| now.checked_duration_since(completed_at))
        .is_some_and(|age| age >= TERMINAL_OPERATION_RETENTION_TTL)
}

#[derive(Debug)]
/// Rollout worker failure category used to distinguish rollback failures.
pub(super) enum RolloutExecutionError {
    /// The rollout failed before or outside rollback handling.
    Failed(String),
    /// Rollback was attempted but did not restore the previous runtime shape.
    RollbackFailed(String),
}
