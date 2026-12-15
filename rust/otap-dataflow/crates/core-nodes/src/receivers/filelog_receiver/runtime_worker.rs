// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::{PathPolicy, TruncatePolicy, ValidatedInputs},
    delivery::{Attempt, CheckpointOutcome, Correlation, Delivery, RetainedBatch, SendOutcome},
    discovery::{
        Observation, ProbeBudget, ScanCompletion, ScanLimits, ScanReason, Scanner,
        VerificationError,
        reconcile::{
            AdmissionChange, AdmissionError, BindingRole, IdentityFeedback, OfferToken,
            ReconcileLimits, Reconciler, Replacement, TrackedFile, TrackedId,
        },
    },
    identity::{
        Admission, AssociationScan, Candidate, CommittedAdmission, IdentityError, IdentityOwner,
        PreparedAdmission, ReaderSeed,
        decision::{Anchor, Context, Decision},
        lease::{LeaseError, LeaseGuard, LeaseRegistry},
    },
    scheduler::{
        BatchSink, Permission, ReaderKey, Reason, Scheduler, Transition,
        batch::Batcher,
        io::{LinuxIo, ReaderIo},
    },
    source::{FileAccessError, FileLocator, PinnedSource, SourceFile, SymlinkPolicy},
    startup::WorkerInputs,
    workers::{Cancellation, Discovery, Input, Publish, ReadCheckpoint},
};
use futures::FutureExt;
use otel_arrow_dfe_engine::control::CallData;
use otel_arrow_dfe_filelog_checkpoint::{self as cp, FileId, store::Durability};
use smallvec::SmallVec;
use std::{
    cell::RefCell,
    collections::HashMap,
    ffi::CString,
    fs::File,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::Arc,
    task::{Wake, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;

pub(super) type Failure = Box<dyn std::error::Error + Send + Sync>;
const SCHEDULER_STEPS_PER_TURN: usize = 64;
const ADMISSION_STALE_LIMIT: u8 = 2;
pub(super) const REGISTRATION_GROUP: usize = 8;
const DISCOVERY_WARNING_INTERVAL: Duration = Duration::from_secs(60);
const ADMISSION_WARNING_INTERVAL: Duration = Duration::from_secs(60);

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = "urn:otel:receiver:filelog",
    target = "otel.receiver.filelog",
);

#[derive(PartialEq, Eq)]
pub(super) enum WorkerExit {
    Drained,
    Stopped,
}

pub(super) enum Command {
    Drain,
    #[cfg(test)]
    Inspect(flume::Sender<(u64, usize)>),
    #[cfg(test)]
    InspectFiles(flume::Sender<super::runtime_tests::FilesSnapshot>),
    #[cfg(test)]
    InspectProbeBudget(flume::Sender<Arc<ProbeBudget>>),
    #[cfg(test)]
    InspectRetained(flume::Sender<Vec<usize>>),
    #[cfg(test)]
    CheckReopen(flume::Sender<Result<(), FileAccessError>>),
    #[cfg(test)]
    Evict,
    #[cfg(test)]
    InjectPartialWrite(usize),
    Sent(Correlation, SendOutcome),
    Completion(CallData, bool),
}
pub(super) struct Source {
    path: PathBuf,
    resolved_parent: PathBuf,
    parent_locator: FileLocator,
    locator: FileLocator,
    size: u64,
    fingerprint: Vec<u8>,
}

impl Source {
    fn open(
        &self,
        scanner: &mut Scanner<PathPolicy>,
        cancel: &Cancellation,
    ) -> Result<SourceFile, FileAccessError> {
        scanner.open_reserved(&self.path, || self.pin(cancel), || cancel.is_cancelled())
    }

    fn open_verified_parent(&self) -> Result<File, FileAccessError> {
        let parent = self.path.parent().ok_or(FileAccessError::InvalidName)?;
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        // The lexical root may be an alias. Check that it still names the
        // discovered directory, then pin the verified physical parent without
        // following any replacement symlink.
        if parent != self.resolved_parent {
            let current_parent = FileLocator::from_metadata(&std::fs::metadata(parent)?);
            if current_parent != self.parent_locator {
                return Err(FileAccessError::LocatorChanged {
                    actual: current_parent,
                });
            }
        }
        let directory = openat2(
            CWD,
            &self.resolved_parent,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .map_err(std::io::Error::from)?;
        let directory = File::from(directory);
        let opened_parent = FileLocator::from_metadata(&directory.metadata()?);
        if opened_parent != self.parent_locator {
            return Err(FileAccessError::LocatorChanged {
                actual: opened_parent,
            });
        }
        Ok(directory)
    }

    /// Returns whether the verified parent directory still has the locator observed at discovery.
    fn parent_unchanged(&self) -> bool {
        self.open_verified_parent().is_ok()
    }

    fn pin(&self, cancel: &Cancellation) -> Result<PinnedSource, FileAccessError> {
        let name = CString::new(
            self.path
                .file_name()
                .ok_or(FileAccessError::InvalidName)?
                .as_bytes(),
        )
        .map_err(|_| FileAccessError::InvalidName)?;
        let directory = self.open_verified_parent()?;
        PinnedSource::open_at(
            &directory,
            &name,
            SymlinkPolicy::Reject,
            Some(self.locator),
            || cancel.is_cancelled(),
        )
    }
}

pub(super) struct DiscoveryState {
    scanner: Scanner<PathPolicy>,
    reconcile: Reconciler,
    literal: Option<PathBuf>,
    started: Instant,
}

struct Member {
    source: Source,
    token: OfferToken,
}

pub(super) struct Offer {
    members: SmallVec<[Member; 1]>,
    state: Box<DiscoveryState>,
    reply: oneshot::Sender<Box<DiscoveryState>>,
}

// Worker-only. Plans correspond to the leading members in discovery order.
// At most one further member is scanning; no lease crosses the handoff.
struct Pending {
    offer: Offer,
    plans: Vec<PreparedAdmission>,
    scan: Option<AssociationScan>,
    commit: bool,
    stale_admissions: u8,
    at: Instant,
}

impl Pending {
    fn new(offer: Offer, at: Instant) -> Self {
        Self {
            plans: Vec::new(),
            offer,
            scan: None,
            commit: false,
            stale_admissions: 0,
            at,
        }
    }

    fn needs_empty_window(&self) -> bool {
        self.commit || self.stale_admissions >= ADMISSION_STALE_LIMIT
    }

    fn feedback(&mut self, index: usize, feedback: IdentityFeedback) -> Result<(), Failure> {
        let member = self.offer.members.remove(index);
        let state = &mut self.offer.state;
        state
            .reconcile
            .acknowledge(member.token, feedback, state.started.elapsed())?;
        Ok(())
    }

    fn stage(&mut self, plan: PreparedAdmission) {
        let independent = plan.independent_registration(&self.plans);
        if independent || self.plans.is_empty() {
            if self.plans.capacity() == 0 {
                self.plans.reserve_exact(self.offer.members.len());
            }
            self.plans.push(plan);
        }
        // Leave a dependent member unacknowledged and prepare it again
        // against the committed prefix. Resumes and resets run alone.
        self.commit = !independent || self.plans.len() == self.offer.members.len();
    }

    /// One open, association step or revalidation per turn, just as for a
    /// singleton. A stale cursor invalidates the entire speculative prefix.
    fn prepare(
        &mut self,
        owner: &mut IdentityOwner,
        intake: &Intake,
        cancel: &Cancellation,
        settings: &ValidatedInputs,
        warnings: &mut AdmissionWarnings,
        #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
    ) -> Result<(), Failure> {
        let index = self.plans.len();
        let source = &self.offer.members[index].source;
        let open = || source.open(&mut self.offer.state.scanner, cancel);
        #[cfg(test)]
        let advancing = self.scan.as_ref().is_some_and(|scan| !scan.is_complete());
        let result = match self.scan.take() {
            None => {
                #[cfg(test)]
                if let Some(probe) = probe {
                    probe.before_admission();
                }
                owner.prepare(
                    Candidate {
                        path: &source.path,
                        locator: source.locator,
                        size: source.size,
                        fingerprint: &source.fingerprint,
                        context: Context::Unrelated,
                    },
                    &intake.budget,
                    SystemTime::now(),
                    open,
                    || cancel.is_cancelled(),
                )
            }
            Some(mut scan) if !scan.is_complete() => owner
                .advance_association(&mut scan, || cancel.is_cancelled())
                .map(|_| {
                    #[cfg(test)]
                    if !scan.is_complete()
                        && let Some(probe) = probe
                    {
                        probe.before_admission();
                    }
                    Admission::Scanning(scan)
                }),
            Some(scan) => {
                let result =
                    owner.finish_prepare(scan, &intake.budget, SystemTime::now(), open, || {
                        cancel.is_cancelled()
                    });
                if matches!(result, Ok(Admission::Scanning(_))) {
                    self.at = self
                        .at
                        .checked_add(settings.settings().discovery.reconcile_interval)
                        .ok_or("admission deadline overflow")?;
                }
                result
            }
        };
        #[cfg(test)]
        if matches!(result, Err(IdentityError::StalePlan))
            && let Some(probe) = probe
        {
            use super::runtime_tests::AdmissionStage;
            probe.stale_plan(if advancing {
                AdmissionStage::Advance
            } else {
                AdmissionStage::Finish
            });
        }
        let admission = classify_lease(
            classify_admission_open(result),
            source.locator,
            settings.checkpoint_id(),
            warnings,
            self.at,
        )?;
        let feedback = match admission {
            Some(Admission::Scanning(scan)) => {
                self.scan = Some(scan);
                return Ok(());
            }
            Some(Admission::Ready(plan)) => {
                self.stage(plan);
                return Ok(());
            }
            // An earlier registration can turn an age-filtered candidate
            // into an association. Do not reject it on the old revision.
            Some(Admission::Ignored) if index != 0 => {
                self.commit = true;
                return Ok(());
            }
            None | Some(Admission::Ignored) => IdentityFeedback::Rejected,
            Some(Admission::Deferred) => IdentityFeedback::Deferred,
            Some(Admission::NeedsCapacity) => IdentityFeedback::NeedsCapacity,
            Some(Admission::Quarantined(id)) => {
                warn_admission_blocked(warnings, self.at, id, "Quarantined");
                IdentityFeedback::Rejected
            }
            Some(Admission::ProfileBlocked(id)) => {
                warn_admission_blocked(warnings, self.at, id, "ProfileIncompatible");
                IdentityFeedback::Rejected
            }
        };
        self.feedback(index, feedback)?;
        self.commit = index != 0 && index == self.offer.members.len();
        #[cfg(test)]
        if let Some(probe) = probe {
            probe.rescan_requested();
        }
        Ok(())
    }

    #[cfg_attr(test, allow(clippy::too_many_arguments))]
    fn register(
        &mut self,
        owner: &mut IdentityOwner,
        next_tracked: &mut u64,
        endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
        cancel: &Cancellation,
        backoff: Duration,
        on_drain: impl FnMut(),
        #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
    ) -> Result<Vec<(TrackedId, CommittedAdmission)>, Failure> {
        let selected = owner.select_batch(std::mem::take(&mut self.plans))?;
        // A multi-member group consists only of net-new registrations.
        // Hence capacity can reject only a suffix, never a hole in the group.
        for _ in selected.needs_capacity {
            self.feedback(selected.ready.len(), IdentityFeedback::NeedsCapacity)?;
        }
        if selected.ready.is_empty() {
            self.commit = false;
            return Ok(Vec::new());
        }
        let mut tracked_ids = Vec::with_capacity(selected.ready.len());
        let mut changes = Vec::with_capacity(selected.ready.len());
        for (member, plan) in self.offer.members.iter().zip(&selected.ready) {
            let quarantine = matches!(
                plan.decision(),
                Decision::Register {
                    anchor: Anchor::Quarantine,
                    ..
                }
            );
            let tracked_id = TrackedId(*next_tracked);
            tracked_ids.push(tracked_id);
            changes.push(AdmissionChange {
                token: member.token,
                file: TrackedFile {
                    id: tracked_id,
                    locator: member.source.locator,
                    binding: Some(member.source.path.clone()),
                    role: if quarantine {
                        BindingRole::Unverified
                    } else {
                        BindingRole::Live
                    },
                    active: !quarantine,
                    resident: !quarantine,
                },
                replace_id: None,
            });
            *next_tracked = next_tracked.checked_add(1).ok_or("tracked ID exhausted")?;
        }
        let state = &mut self.offer.state;
        let mut outcomes = Vec::new();
        let _ = state
            .reconcile
            .admit_batch(changes, |_candidates| {
                #[cfg(test)]
                if let Some(probe) = probe {
                    for candidate in _candidates {
                        probe.before_registration(owner, &candidate.path);
                    }
                }
                if cancel.is_cancelled() {
                    return Err(super::workers::ChannelError::Cancelled.into());
                }
                outcomes = commit_registration(
                    owner,
                    selected.ready,
                    endpoint,
                    backoff,
                    on_drain,
                    #[cfg(test)]
                    probe.map(|probe| (probe, cancel)),
                )?;
                Ok::<_, Failure>(Some(state.started.elapsed()))
            })
            .map_err(|error| match error {
                AdmissionError::Preflight(error) => Failure::from(error),
                AdmissionError::Commit(error) => error,
            })?;
        Ok(tracked_ids.into_iter().zip(outcomes).collect())
    }
}

pub(super) struct ScannerSetup {
    state: Box<DiscoveryState>,
    group_limit: usize,
    interval: Duration,
    jitter: u8,
    delivery_paused: tokio::sync::watch::Receiver<bool>,
    #[cfg(test)]
    probe: Option<super::runtime_tests::Probe>,
}

impl ScannerSetup {
    fn new(
        scanner: Scanner<PathPolicy>,
        settings: &ValidatedInputs,
        delivery_paused: tokio::sync::watch::Receiver<bool>,
        capacity_available: bool,
        admission_limit: usize,
    ) -> Result<Self, Failure> {
        let config = settings.settings();
        let literal = if config.include.len() == 1 {
            scanner.literal_target(&config.include[0])
        } else {
            None
        };
        // A single literal has only one admissible stable binding. Do not allocate
        // or reset the full wildcard candidate table on each literal lookup.
        let population = if literal.is_some() { 1 } else { u64::MAX };
        let mut reconcile = Reconciler::new(ReconcileLimits {
            tracked: usize::try_from(config.limits.max_tracked_files.min(population))?,
            pending: usize::try_from(config.limits.max_pending_candidates.min(population))?,
            offers: usize::try_from(config.limits.max_open_files.min(population))?,
            path_bytes: ScanLimits::default().path_bytes,
            fingerprint_bytes: usize::try_from(config.identity.fingerprint_bytes)?,
        })?;
        reconcile.set_identity_capacity_available(capacity_available);
        Ok(Self {
            group_limit: REGISTRATION_GROUP.min(admission_limit),
            state: Box::new(DiscoveryState {
                scanner,
                reconcile,
                literal,
                started: Instant::now(),
            }),
            interval: config.discovery.reconcile_interval,
            jitter: u8::try_from(config.discovery.reconcile_jitter_percent)?,
            delivery_paused,
            #[cfg(test)]
            probe: None,
        })
    }
}

/// Latest source-read permission shared by discovery and admission/scheduling.
#[derive(Clone)]
pub(super) struct Intake {
    pub(super) budget: Arc<ProbeBudget>,
    pub(super) paused: tokio::sync::watch::Receiver<bool>,
}

// Probe reservations cross the two fixed workers; wake the reader without
// polling or making its worker-local scheduler and path policy shared.
struct ReaderWake(tokio::sync::Notify);

impl Wake for ReaderWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

impl Intake {
    fn discovery_ready(
        &self,
        delivery_paused: &tokio::sync::watch::Receiver<bool>,
        cancel: &Cancellation,
    ) -> bool {
        if !*self.paused.borrow() && !*delivery_paused.borrow() {
            return !cancel.is_cancelled();
        }
        let mut paused = self.paused.clone();
        let mut delivery = delivery_paused.clone();
        futures::executor::block_on(async {
            loop {
                if !*paused.borrow() && !*delivery.borrow() {
                    return !cancel.is_cancelled();
                }
                tokio::select! {
                    _ = cancel.cancelled() => return false,
                    result = paused.changed() => if result.is_err() { return false; },
                    result = delivery.changed() => if result.is_err() { return false; },
                }
            }
        })
    }

    /// A pressure transition wakes an idle worker even if it has no read deadline.
    fn wait(
        &mut self,
        endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
        observations: bool,
        deadline: Option<Instant>,
        probe_ready: &tokio::sync::Notify,
    ) -> Result<Option<Input<Offer, Command>>, super::workers::ChannelError> {
        futures::executor::block_on(async {
            tokio::select! {
                biased;
                changed = self.paused.changed() => {
                    changed.map_err(|_| super::workers::ChannelError::Cancelled)?;
                    Ok(None)
                }
                input = endpoint.wait_until(observations, deadline) => input.map(Some),
                _ = probe_ready.notified() => Ok(None),
            }
        })
    }
}

pub(super) fn discover(
    setup: ScannerSetup,
    channels: Discovery<Offer>,
    intake: Intake,
    cancel: Cancellation,
) -> Result<(), Failure> {
    let ScannerSetup {
        mut state,
        group_limit,
        interval,
        jitter,
        delivery_paused,
        #[cfg(test)]
        probe,
    } = setup;
    let source_paused = || *intake.paused.borrow() || *delivery_paused.borrow();
    let source_cancelled = || cancel.is_cancelled() || source_paused();
    let discovery_ready = || {
        #[cfg(test)]
        if *delivery_paused.borrow()
            && let Some(probe) = &probe
        {
            probe.discovery_paused();
        }
        intake.discovery_ready(&delivery_paused, &cancel)
    };
    let mut generation = 0u64;
    let mut last_warning: Option<Instant> = None;
    let mut last_replacement_warning: Option<Instant> = None;
    while !cancel.is_cancelled() {
        if !discovery_ready() {
            return Ok(());
        }
        generation = generation
            .checked_add(1)
            .ok_or("discovery generation exhausted")?;
        state
            .reconcile
            .begin(generation, state.started.elapsed(), rand::random())?;
        #[cfg(test)]
        if let Some(probe) = &probe {
            probe.discovery_pass();
        }
        let mut warning = None;
        let completion = if let Some(file) = &state.literal {
            // Keep literal lookup independent of unrelated directory entries.
            let observed =
                lookup_literal(&mut state.scanner, &intake.budget, source_cancelled, file);
            match observed {
                Ok(source) => {
                    state.reconcile.observe(
                        generation,
                        &Observation {
                            path: source.path,
                            locator: Some(source.locator),
                            size: Some(source.size),
                            modified: None,
                            fingerprint: source.fingerprint,
                            reason: None,
                            errno: None,
                        },
                        state.started.elapsed(),
                        |_| {},
                    )?;
                    ScanCompletion {
                        generation,
                        complete: true,
                        cancelled: false,
                        observations: 1,
                    }
                }
                Err(failure) => {
                    warning = Some(failure);
                    ScanCompletion {
                        generation,
                        complete: false,
                        cancelled: cancel.is_cancelled(),
                        observations: 0,
                    }
                }
            }
        } else {
            let mut failed = None;
            let DiscoveryState {
                scanner,
                reconcile,
                started,
                ..
            } = &mut *state;
            let completion = scanner.scan(generation, &intake.budget, source_cancelled, |batch| {
                for observation in batch {
                    if let Some(reason) = observation.reason
                        && reason.invalidates_coverage()
                    {
                        warning = Some((reason, observation.errno));
                    }
                    if let Err(error) =
                        reconcile.observe(generation, observation, started.elapsed(), |_| {})
                    {
                        failed = Some(error);
                        return false;
                    }
                }
                true
            });
            if let Some(error) = failed {
                return Err(error.into());
            }
            completion
        };
        if !discovery_ready() {
            return Ok(());
        }
        // Even an empty binding worklist must refresh required root context.
        match state
            .scanner
            .binding_batch(&intake.budget, source_cancelled)
        {
            Ok(mut batch) => {
                while let Some(id) = state.reconcile.next_binding_check() {
                    if !discovery_ready() {
                        return Ok(());
                    }
                    let request = state
                        .reconcile
                        .binding_request(id)
                        .ok_or("missing binding request")?;
                    let check = batch.check(request.path, request.parent)?;
                    state.reconcile.apply_binding_check(
                        generation,
                        id,
                        check,
                        state.started.elapsed(),
                        |_| {},
                    )?;
                }
            }
            Err(error) => state
                .reconcile
                .apply_binding_batch_error(generation, &error, |_| {})?,
        }
        let _ = state
            .reconcile
            .finish(completion, state.started.elapsed(), |_| {})?;
        loop {
            if !discovery_ready() {
                return Ok(());
            }
            let mut members = SmallVec::<[Member; 1]>::new();
            let mut skipped = None;
            let mut interrupted = false;
            for offer in state.reconcile.offers()?.take(group_limit) {
                if source_cancelled() {
                    interrupted = true;
                    break;
                }
                let candidate = offer.candidate;
                if candidate.replacement != Replacement::Unrelated {
                    skipped = Some((offer.token, IdentityFeedback::Rejected));
                    break;
                }
                let source = match lookup_literal(
                    &mut state.scanner,
                    &intake.budget,
                    source_cancelled,
                    &candidate.path,
                ) {
                    Ok(source) if source.locator == candidate.locator => source,
                    _ => {
                        skipped = Some((offer.token, IdentityFeedback::Deferred));
                        break;
                    }
                };
                if members.len() == 1 {
                    members.reserve_exact(group_limit - 1);
                }
                members.push(Member {
                    source,
                    token: offer.token,
                });
            }
            if let Some((token, feedback)) = skipped {
                // Rotation/lifecycle integration is not enabled by this stable-file slice.
                if feedback == IdentityFeedback::Rejected
                    && last_replacement_warning
                        .is_none_or(|last| last.elapsed() >= DISCOVERY_WARNING_INTERVAL)
                {
                    last_replacement_warning = Some(Instant::now());
                    otel_warn!(
                        "filelog_receiver.discovery_failed",
                        generation = generation,
                        reason = "ReplacementUnsupported",
                        errno = 0_i64,
                        message = "Filelog ignored a replacement at an admitted path; this experimental receiver supports stable files only"
                    );
                }
                state
                    .reconcile
                    .acknowledge(token, feedback, state.started.elapsed())?;
            }
            if members.is_empty() {
                if skipped.is_some() || interrupted {
                    continue;
                }
                break;
            }
            let (reply, result) = oneshot::channel();
            if channels
                .observe(Offer {
                    members,
                    state,
                    reply,
                })
                .is_err()
            {
                return Ok(());
            }
            let decision = futures::executor::block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    result = result => result.ok(),
                }
            });
            let Some(returned) = decision else {
                // Drain may discard an unadmitted offer while existing delivery
                // still needs this worker group to remain alive.
                futures::executor::block_on(cancel.cancelled());
                return Ok(());
            };
            state = returned;
        }
        if let Some((reason, errno)) = warning
            && (reason.invalidates_coverage()
                || matches!(
                    reason,
                    ScanReason::Content | ScanReason::Unsupported | ScanReason::LeafLoop
                ))
            && reason != ScanReason::Cancelled
            && last_warning.is_none_or(|last| last.elapsed() >= DISCOVERY_WARNING_INTERVAL)
        {
            last_warning = Some(Instant::now());
            let detail = format!("{reason:?}");
            otel_warn!(
                "filelog_receiver.discovery_failed",
                generation = generation,
                reason = detail.as_str(),
                errno = i64::from(errno.unwrap_or(0)),
                message = "Filelog discovery could not verify or read its configured source"
            );
        }
        let delay = super::discovery::reconcile::reconcile_delay(interval, jitter, rand::random())
            .expect("validated reconciliation delay");
        if cancel.wait(delay).is_err() {
            return Ok(());
        }
    }
    Ok(())
}

// A literal include needs one verified lookup, regardless of sibling count or enumeration order.
fn lookup_literal(
    scanner: &mut Scanner<PathPolicy>,
    budget: &ProbeBudget,
    mut cancelled: impl FnMut() -> bool,
    file: &std::path::Path,
) -> Result<Source, (ScanReason, Option<i32>)> {
    scanner.check_verification().map_err(|e| {
        let reason = if matches!(e, VerificationError::Descriptors(..)) {
            ScanReason::DescriptorExhausted
        } else {
            ScanReason::VerificationUnavailable
        };
        (reason, e.source_error().raw_os_error())
    })?;
    let mut bindings = scanner
        .candidate_batch(file, budget, &mut cancelled)
        .map_err(|e| (e.reason, e.errno))?;
    let (check, physical_parent) = bindings
        .check_with_parent(file, None)
        .map_err(|reason| (reason, None))?;
    match (check.observation, physical_parent, check.parent) {
        (
            Observation {
                reason: None,
                path,
                locator: Some(locator),
                size: Some(size),
                fingerprint,
                ..
            },
            Some(parent),
            Some(parent_locator),
        ) => Ok(Source {
            resolved_parent: parent.to_owned(),
            parent_locator,
            path: path.clone(),
            locator: *locator,
            size: *size,
            fingerprint: fingerprint.clone(),
        }),
        (observation, _, _) => Err((
            observation.reason.unwrap_or(ScanReason::Coverage),
            observation.errno,
        )),
    }
}

/// Returns false when shutdown interrupts a startup handoff.
fn startup_send(
    cancel: &Cancellation,
    message: &'static str,
    send: impl FnOnce() -> bool,
) -> Result<bool, Failure> {
    if cancel.is_cancelled() {
        return Ok(false);
    }
    let sent = send();
    if cancel.is_cancelled() {
        Ok(false)
    } else if sent {
        Ok(true)
    } else {
        Err(message.into())
    }
}

struct ReaderEntry {
    file_id: FileId,
    tracked_id: TrackedId,
    epoch: u32,
    locator: FileLocator,
    lifecycle: ReaderLifecycle,
}

enum ReaderLifecycle {
    Normal,
    Truncating,
    Failing(String),
}

struct PendingTruncateProbe {
    file_id: FileId,
    tracked_id: TrackedId,
    locator: FileLocator,
    source: Source,
    lease: LeaseGuard,
    old_epoch: u32,
    next_epoch: u32,
    advisory_path: cp::AdvisoryPath,
    retry_at: Instant,
    attempts: u32,
}

fn is_not_found_error(error: &FileAccessError) -> bool {
    error
        .os_error()
        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
}

fn is_transient_probe_error(error: &FileAccessError) -> bool {
    if matches!(error, FileAccessError::PolicyUnavailable(_)) {
        return true;
    }
    error.os_error().is_some_and(|e| {
        matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
            || matches!(e.raw_os_error(), Some(libc::EMFILE | libc::ENFILE))
    })
}

fn truncate_probe_backoff(attempts: u32, initial: Duration, max: Duration) -> Duration {
    let shift = attempts.min(10);
    initial.saturating_mul(1u32 << shift).min(max)
}

fn now_unix_nano() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
        .min(u64::MAX.into()) as u64
}

pub(super) fn run(
    startup: WorkerInputs,
    mut endpoint: ReadCheckpoint<Offer, Attempt, Command>,
    scanner_tx: oneshot::Sender<ScannerSetup>,
    ready: oneshot::Sender<()>,
    mut intake: Intake,
    cancel: Cancellation,
    #[cfg(test)] probe: Option<super::runtime_tests::Probe>,
) -> Result<WorkerExit, Failure> {
    let WorkerInputs {
        settings,
        store,
        scanner,
    } = startup;
    #[cfg(test)]
    let store = {
        let mut store = store;
        if let Some(probe) = &probe {
            probe.configure_store(&mut store);
        }
        store
    };
    let leases = LeaseRegistry::process().owner(
        settings.checkpoint_id(),
        IdentityOwner::required_lease_capacity(&settings)?,
    )?;
    let mut owner = IdentityOwner::new(store, leases, &settings)?;
    let worker_now = || {
        #[cfg(test)]
        if let Some(clock) = probe.as_ref().and_then(|p| p.sync_clock.as_ref()) {
            return *clock.now.borrow();
        }
        Instant::now()
    };
    let batcher = Batcher::new(&settings, worker_now, now_unix_nano);
    let mut delivery = Delivery::new(batcher, &settings)?;
    let sources = RefCell::new(HashMap::<ReaderKey, Source>::new());
    // Path matchers own mutable regex scratch, so each worker needs its own policy.
    let reader_paths = PathPolicy::compile(
        &settings.settings().include,
        &settings.settings().exclude,
        std::path::Path::new(""),
    )?;
    let validator = RefCell::new(scanner.reader_validator(reader_paths)?);
    let open = |key| {
        let sources = sources.borrow();
        let source = sources.get(&key).ok_or(FileAccessError::InvalidName)?;
        source.open(&mut validator.borrow_mut(), &cancel)
    };
    let io = LinuxIo(|key, _: &mut dyn FnMut() -> bool| open(key).map_err(Into::into));
    let mut scheduler = Scheduler::from_inputs(
        io,
        &settings,
        SCHEDULER_STEPS_PER_TURN,
        Arc::clone(&intake.budget),
        worker_now(),
    )
    .map_err(|e| format!("scheduler setup: {e:?}"))?;
    let probe_initial_backoff = settings.settings().retry.initial_backoff;
    let store_backoff = settings.settings().retry.max_backoff;
    let on_truncate = settings.settings().rotation.on_truncate;
    let ignored_header_bytes = settings.settings().identity.ignored_header_bytes;
    let fingerprint_bytes = settings.settings().identity.fingerprint_bytes as usize;
    let tracked_limit = usize::try_from(settings.settings().limits.max_tracked_files)?;
    let (discovery_pause, delivery_paused) = tokio::sync::watch::channel(false);
    let setup = ScannerSetup::new(
        scanner,
        &settings,
        delivery_paused,
        owner.state()?.records().len() < tracked_limit,
        owner.admission_limit(),
    )?;
    #[cfg(test)]
    let setup = {
        let mut setup = setup;
        setup.probe = probe.clone();
        setup
    };
    if !startup_send(&cancel, "discovery worker stopped", || {
        scanner_tx.send(setup).is_ok()
    })? {
        return Ok(WorkerExit::Stopped);
    }
    if !startup_send(&cancel, "receiver stopped", || ready.send(()).is_ok())? {
        return Ok(WorkerExit::Stopped);
    }
    #[cfg(test)]
    {
        if let Some(clock) = probe.as_ref().and_then(|p| p.sync_clock.as_ref()) {
            let now = clock.now.clone();
            scheduler.set_monotonic_clock(Box::new(move || *now.borrow()));
            endpoint.test_clock = Some(clock.now.clone());
        }
    }
    let mut readers = HashMap::<FileId, ReaderKey>::new();
    let mut reader_entries = HashMap::<ReaderKey, ReaderEntry>::new();
    let mut pending_truncates = Vec::<PendingTruncateProbe>::new();
    let mut next_tracked = 0u64;
    let mut pending: Option<Pending> = None;
    let mut warnings = AdmissionWarnings::default();
    let probe_wake = Arc::new(ReaderWake(tokio::sync::Notify::new()));
    let waker = Waker::from(Arc::clone(&probe_wake));
    let mut discovery_blocked = false;
    let mut set_discovery_blocked = |blocked| {
        if discovery_blocked != blocked {
            discovery_blocked = blocked;
            let _ = discovery_pause.send_replace(blocked);
        }
    };
    while !cancel.is_cancelled() {
        if probe_wake.0.notified().now_or_never().is_some() {
            scheduler.probe_available();
        }
        let permission = Permission {
            read: true,
            process: true,
            memory: !*intake.paused.borrow_and_update(),
        };
        #[cfg(test)]
        if let Some(p) = &probe {
            p.observe_pause(!permission.memory);
        }
        let now = worker_now();
        let sync = delivery.sync(&mut owner, now)?;
        #[cfg(test)]
        if matches!(sync, super::delivery::SyncOutcome::Synced)
            && let Some(clock) = probe.as_ref().and_then(|p| p.sync_clock.as_ref())
        {
            clock
                .synced
                .try_send(owner.synced_sequence())
                .expect("report live sync");
        }
        let _ = sync;
        while !cancel.is_cancelled()
            && let CheckpointOutcome::Applied(progress) = delivery.checkpoint(&mut owner, now)?
        {
            for delta in progress {
                let key = *readers
                    .get(&delta.file_id)
                    .ok_or("missing acknowledged reader")?;
                let record = owner
                    .state()?
                    .get(&delta.file_id)
                    .ok_or("missing checkpoint")?;
                scheduler
                    .observe_applied(key, record)
                    .map_err(|e| format!("apply progress: {e:?}"))?;
                #[cfg(test)]
                if let Some(probe) = &probe {
                    probe.applied(record.committed_offset, owner.state()?.generation());
                }
            }
            scheduler.resume_sink();
        }
        // Refresh after checkpoint sync/apply so slow fsync does not carry pre-I/O time into this turn.
        let now = worker_now();
        let admission_needs_empty_window =
            pending.as_ref().is_some_and(Pending::needs_empty_window);
        set_discovery_blocked(
            delivery.is_draining()
                || delivery.builder_mut(now).is_none()
                || (admission_needs_empty_window
                    && delivery.builder().builder.retained().is_some()),
        );
        let intake_allowed = permission.memory && !delivery.is_draining();
        if intake_allowed
            && pending.is_none()
            && let Some(offer) = endpoint.try_observation()
        {
            pending = Some(Pending::new(offer, now));
        }
        if intake_allowed
            && let Some(group) = pending.as_ref()
            && group.at <= now
            && let Some(sink) = delivery.builder_mut(now)
        {
            // Normally interleave scans with readers. Repeated compaction can
            // invalidate every scan, so settle delivery and briefly prioritize
            // this offer without removing bounded steps or control handling.
            let needs_empty_window = group.needs_empty_window();
            if needs_empty_window {
                sink.builder.seal()?;
            }
            if !needs_empty_window || sink.builder.retained().is_none() {
                let mut group = pending.take().expect("pending admission");
                group.at = now;
                let step = if group.commit {
                    group.register(
                        &mut owner,
                        &mut next_tracked,
                        &mut endpoint,
                        &cancel,
                        settings.settings().retry.max_backoff,
                        || {
                            begin_drain(
                                &mut scheduler,
                                &mut delivery,
                                &mut pending,
                                &mut set_discovery_blocked,
                                #[cfg(test)]
                                probe.as_ref(),
                            )
                        },
                        #[cfg(test)]
                        probe.as_ref(),
                    )
                } else {
                    group
                        .prepare(
                            &mut owner,
                            &intake,
                            &cancel,
                            &settings,
                            &mut warnings,
                            #[cfg(test)]
                            probe.as_ref(),
                        )
                        .map(|()| Vec::new())
                };
                match step {
                    Err(error)
                        if matches!(
                            error.downcast_ref::<IdentityError>(),
                            Some(IdentityError::StalePlan)
                        ) =>
                    {
                        #[cfg(test)]
                        if group.commit
                            && let Some(probe) = &probe
                        {
                            probe.stale_plan(super::runtime_tests::AdmissionStage::Commit);
                        }
                        pending = Some(Pending {
                            stale_admissions: group.stale_admissions.saturating_add(1),
                            ..Pending::new(group.offer, now)
                        });
                    }
                    Err(error) => return Err(error),
                    Ok(_) if delivery.is_draining() || cancel.is_cancelled() => {}
                    Ok(outcomes) => {
                        if !outcomes.is_empty() {
                            group.stale_admissions = 0;
                            group.commit = false;
                        }
                        for (mut member, (tracked_id, outcome)) in
                            group.offer.members.drain(..outcomes.len()).zip(outcomes)
                        {
                            match outcome {
                                CommittedAdmission::Reader(seed) => {
                                    let id = seed.file_id;
                                    let locator = seed.lease.locator();
                                    let record =
                                        owner.state()?.get(&id).ok_or("missing registered file")?;
                                    let epoch = record.file_epoch;
                                    let key = scheduler
                                        .admit(seed)
                                        .map_err(|_| "reader admission failed")?;
                                    delivery
                                        .builder_mut(now)
                                        .ok_or("batcher unavailable")?
                                        .register(
                                            key,
                                            id,
                                            epoch,
                                            record.committed_offset,
                                            record.framing_resume,
                                            &record.advisory_path,
                                        )?;
                                    let _ = readers.insert(id, key);
                                    let _ = reader_entries.insert(
                                        key,
                                        ReaderEntry {
                                            file_id: id,
                                            tracked_id,
                                            epoch,
                                            locator,
                                            lifecycle: ReaderLifecycle::Normal,
                                        },
                                    );
                                    member.source.fingerprint = Vec::new();
                                    let _ = sources.borrow_mut().insert(key, member.source);
                                }
                                CommittedAdmission::Quarantined { file_id, .. } => {
                                    warn_admission_blocked(
                                        &mut warnings,
                                        worker_now(),
                                        file_id,
                                        "Quarantined",
                                    );
                                }
                            }
                        }
                        if group.offer.members.is_empty() {
                            let mut offer = group.offer;
                            offer.state.reconcile.set_identity_capacity_available(
                                owner.state()?.records().len() < tracked_limit,
                            );
                            let _ = offer.reply.send(offer.state);
                        } else {
                            pending = Some(group);
                        }
                    }
                }
            }
        }
        let mut deadline = None;
        let draining = delivery.is_draining();
        if draining {
            for pending_probe in pending_truncates.drain(..) {
                pending_probe.lease.release()?;
            }
        }
        let mut failing_pending = false;
        if let Some(sink) = delivery.builder_mut(now) {
            let failing_key = reader_entries.iter().find_map(|(&key, entry)| {
                matches!(entry.lifecycle, ReaderLifecycle::Failing(_)).then_some((key, entry.epoch))
            });
            if let Some((key, epoch)) = failing_key {
                failing_pending = true;
                sink.builder.seal()?;
                if sink.builder.retained().is_none() && !sink.unresolved(key, epoch) {
                    let reason = match &reader_entries[&key].lifecycle {
                        ReaderLifecycle::Failing(reason) => reason.clone(),
                        _ => unreachable!("checked failing reader"),
                    };
                    for pending_probe in pending_truncates.drain(..) {
                        let _ = pending_probe.lease.release();
                    }
                    let _ = owner.sync_checkpoint()?;
                    return Err(reason.into());
                }
            }
        }
        let mut truncate_cancelled = false;
        if !failing_pending && !draining {
            let mut ready_probes: Vec<(PendingTruncateProbe, Option<SourceFile>)> = Vec::new();
            let truncating_keys: Vec<ReaderKey> = reader_entries
                .iter()
                .filter_map(|(&key, entry)| {
                    matches!(entry.lifecycle, ReaderLifecycle::Truncating).then_some(key)
                })
                .collect();
            if !truncating_keys.is_empty()
                && let Some(sink) = delivery.builder_mut(now)
            {
                let any_unresolved = truncating_keys
                    .iter()
                    .any(|key| sink.unresolved(*key, reader_entries[key].epoch));
                if any_unresolved {
                    sink.builder.seal()?;
                }
                if sink.builder.retained().is_none() {
                    for key in truncating_keys {
                        let epoch = reader_entries[&key].epoch;
                        if sink.unresolved(key, epoch) {
                            continue;
                        }
                        let entry = reader_entries
                            .remove(&key)
                            .expect("checked truncating entry");
                        let _ = readers.remove(&entry.file_id);
                        let source = sources
                            .borrow_mut()
                            .remove(&key)
                            .ok_or("missing truncating source")?;
                        let record = owner
                            .state()?
                            .get(&entry.file_id)
                            .ok_or("missing checkpoint")?;
                        let old_epoch = record.file_epoch;
                        let applied_resume = record.framing_resume;
                        let advisory_path = record.advisory_path.clone();
                        let next_epoch = old_epoch
                            .checked_add(1)
                            .ok_or("file epoch exhausted during truncate reset")?;
                        let _ = scheduler.unpin(key);
                        let (lease, handle) = scheduler
                            .discard_for_reset(key, sink, applied_resume)
                            .map_err(|e| format!("truncate reset retire: {e:?}"))?;
                        ready_probes.push((
                            PendingTruncateProbe {
                                file_id: entry.file_id,
                                tracked_id: entry.tracked_id,
                                locator: entry.locator,
                                source,
                                lease,
                                old_epoch,
                                next_epoch,
                                advisory_path,
                                retry_at: now,
                                attempts: 0,
                            },
                            handle,
                        ));
                    }
                }
            }
            if delivery.builder().builder.retained().is_none()
                && delivery.builder_mut(now).is_some()
            {
                let mut idx = 0;
                while idx < pending_truncates.len() {
                    if pending_truncates[idx].retry_at <= now {
                        ready_probes.push((pending_truncates.swap_remove(idx), None));
                    } else {
                        idx += 1;
                    }
                }
            }
            for (mut pending_probe, handle) in ready_probes {
                if delivery.is_draining() {
                    pending_probe.lease.release()?;
                    continue;
                }
                let probed = match handle {
                    Some(file) => Some(probe_truncated_stream(
                        &file,
                        pending_probe.locator,
                        ignored_header_bytes,
                        fingerprint_bytes,
                        &cancel,
                    )),
                    None => intake.budget.try_reserve().map(|_reservation| {
                        pending_probe
                            .source
                            .open(&mut validator.borrow_mut(), &cancel)
                            .and_then(|file| {
                                probe_truncated_stream(
                                    &file,
                                    pending_probe.locator,
                                    ignored_header_bytes,
                                    fingerprint_bytes,
                                    &cancel,
                                )
                            })
                    }),
                };
                match probed {
                    None => {
                        let delay = truncate_probe_backoff(
                            pending_probe.attempts,
                            probe_initial_backoff,
                            store_backoff,
                        );
                        pending_probe.attempts = pending_probe.attempts.saturating_add(1);
                        pending_probe.retry_at = now
                            .checked_add(delay)
                            .ok_or("truncate probe retry deadline overflow")?;
                        pending_truncates.push(pending_probe);
                    }
                    Some(Ok((observed_size, new_fingerprint))) => {
                        let op = cp::Operation::ResetAfterTruncate(cp::ResetAfterTruncate {
                            file_id: pending_probe.file_id,
                            expected_active_epoch: pending_probe.old_epoch,
                            observed_truncated_size: observed_size,
                            resulting_epoch: pending_probe.next_epoch,
                            new_committed_offset: 0,
                            new_framing_resume: cp::FramingResume::Clean,
                            new_fingerprint: new_fingerprint.clone(),
                            reset_time_unix_nano: now_unix_nano(),
                            reason_code: 1,
                        });
                        if let Err(error) = append_durable(
                            &mut owner,
                            vec![op],
                            &mut endpoint,
                            store_backoff,
                            || {
                                begin_drain(
                                    &mut scheduler,
                                    &mut delivery,
                                    &mut pending,
                                    &mut set_discovery_blocked,
                                    #[cfg(test)]
                                    probe.as_ref(),
                                );
                            },
                        ) {
                            let _ = pending_probe.lease.release();
                            for leftover in pending_truncates.drain(..) {
                                let _ = leftover.lease.release();
                            }
                            return Err(error);
                        }
                        otel_warn!(
                            "filelog_receiver.truncated_reset",
                            old_epoch = pending_probe.old_epoch,
                            new_epoch = pending_probe.next_epoch,
                            observed_size = observed_size,
                            message = "Filelog detected truncation under on_truncate=read_new and reset to offset 0"
                        );
                        #[cfg(test)]
                        if let Some(probe) = &probe {
                            probe.truncated_reset(pending_probe.next_epoch);
                        }
                        if delivery.is_draining() {
                            pending_probe.lease.release()?;
                            continue;
                        }
                        let seed = ReaderSeed {
                            decision: Decision::Resume(pending_probe.file_id),
                            file_id: pending_probe.file_id,
                            epoch: pending_probe.next_epoch,
                            offset: 0,
                            resume: cp::FramingResume::Clean,
                            frontier: cp::CommittedFrontierWindow::empty(),
                            fingerprint: new_fingerprint,
                            lease: pending_probe.lease,
                        };
                        let new_key = scheduler
                            .admit(seed)
                            .map_err(|_| "reader re-admission after truncate failed")?;
                        delivery
                            .builder_mut(now)
                            .ok_or("batcher unavailable")?
                            .register(
                                new_key,
                                pending_probe.file_id,
                                pending_probe.next_epoch,
                                0,
                                cp::FramingResume::Clean,
                                &pending_probe.advisory_path,
                            )?;
                        let _ = readers.insert(pending_probe.file_id, new_key);
                        let _ = reader_entries.insert(
                            new_key,
                            ReaderEntry {
                                file_id: pending_probe.file_id,
                                tracked_id: pending_probe.tracked_id,
                                epoch: pending_probe.next_epoch,
                                locator: pending_probe.locator,
                                lifecycle: ReaderLifecycle::Normal,
                            },
                        );
                        let _ = sources.borrow_mut().insert(new_key, pending_probe.source);
                        scheduler.resume_sink();
                    }
                    Some(Err(error))
                        if (matches!(error, FileAccessError::LocatorChanged { .. })
                            || is_not_found_error(&error))
                            && pending_probe.source.parent_unchanged() =>
                    {
                        // The truncated file was concurrently replaced or unlinked.
                        pending_probe.lease.release()?;
                        let _ = owner.sync_checkpoint()?;
                    }
                    Some(Err(error)) if is_transient_probe_error(&error) => {
                        let delay = truncate_probe_backoff(
                            pending_probe.attempts,
                            probe_initial_backoff,
                            store_backoff,
                        );
                        pending_probe.attempts = pending_probe.attempts.saturating_add(1);
                        pending_probe.retry_at = now
                            .checked_add(delay)
                            .ok_or("truncate probe retry deadline overflow")?;
                        pending_truncates.push(pending_probe);
                    }
                    Some(Err(FileAccessError::Cancelled)) => {
                        pending_probe.lease.release()?;
                        truncate_cancelled = true;
                        break;
                    }
                    Some(Err(error)) => {
                        let _ = pending_probe.lease.release();
                        for leftover in pending_truncates.drain(..) {
                            let _ = leftover.lease.release();
                        }
                        return Err(error.into());
                    }
                }
            }
        }
        if truncate_cancelled {
            break;
        }
        let draining = delivery.is_draining();
        let admission_priority = pending.as_ref().is_some_and(Pending::needs_empty_window);
        if !failing_pending
            && let Some(sink) = delivery.builder_mut(now)
            && sink.builder.retained().is_none()
        {
            let scheduling = Permission {
                read: permission.read && !admission_priority,
                process: permission.process && !admission_priority,
                // Intake is already closed during drain. Complete owned data
                // within its existing reservations even under hard pressure.
                memory: permission.memory || draining,
            };
            let turn = scheduler.turn(now, scheduling, sink, &waker, || cancel.is_cancelled());
            #[cfg(test)]
            if draining {
                assert_eq!(turn.bytes, 0, "drain must not perform another source read");
            }
            #[cfg(test)]
            if matches!(turn.reason, Reason::Probe)
                && let Some(probe) = &probe
            {
                probe.probe_waiting();
            }
            #[cfg(test)]
            if matches!(turn.reason, Reason::Eof)
                && let Some(probe) = &probe
            {
                probe.eof();
                if let Some(key) = turn.key {
                    probe.file_eof(&sources.borrow()[&key].path);
                }
            }
            if draining && matches!(turn.reason, Reason::Idle | Reason::Paused) {
                sink.builder.seal()?;
                if turn.key.is_none()
                    && matches!(turn.reason, Reason::Idle)
                    && sink.builder.retained().is_none()
                {
                    for pending_probe in pending_truncates.drain(..) {
                        pending_probe.lease.release()?;
                    }
                    let _ = owner.sync_checkpoint()?;
                    return Ok(WorkerExit::Drained);
                }
            }
            deadline = match turn.reason {
                Reason::Progress
                | Reason::Eof
                | Reason::Capacity
                | Reason::Descriptors
                | Reason::Probe
                | Reason::Retry(_)
                | Reason::OpenBackoff => Some(now),
                Reason::Idle if turn.key.is_some() => Some(now),
                Reason::Idle | Reason::Paused => scheduler.next_deadline(scheduling, sink),
                Reason::Cancelled => break,
                Reason::Transition(change @ (Transition::Shrunk | Transition::Changed)) => {
                    let key = turn.key.ok_or("missing transition reader")?;
                    let entry = reader_entries
                        .get_mut(&key)
                        .ok_or("missing transition reader entry")?;
                    if on_truncate == TruncatePolicy::ReadNew {
                        entry.lifecycle = ReaderLifecycle::Truncating;
                    } else {
                        entry.lifecycle = ReaderLifecycle::Failing(format!(
                            "stable file reader stopped: Transition({change:?})"
                        ));
                    }
                    Some(now)
                }
                other => return Err(format!("stable file reader stopped: {other:?}").into()),
            };
        }
        let admission_waiting_on_window =
            admission_priority && delivery.builder().builder.retained().is_some();
        set_discovery_blocked(
            delivery.is_draining()
                || delivery.builder_mut(now).is_none()
                || admission_waiting_on_window,
        );
        // A drain never waits out a retry backoff to start another attempt.
        let mut handled_command = false;
        while let Some(attempt) = delivery.next_attempt(now)? {
            #[cfg(test)]
            if let Some(probe) = &probe {
                probe.before_publication(pending.as_ref().is_some_and(|group| group.commit));
            }
            let mut pending_attempt = attempt;
            loop {
                match endpoint.publish_until(pending_attempt, None)? {
                    Publish::Sent => break,
                    Publish::Command { batch, command } => {
                        handled_command = true;
                        apply_command(
                            command,
                            &mut delivery,
                            &mut scheduler,
                            &mut pending,
                            &mut set_discovery_blocked,
                            worker_now(),
                            #[cfg(test)]
                            true,
                            #[cfg(test)]
                            &mut owner,
                            #[cfg(test)]
                            &readers,
                            #[cfg(test)]
                            &sources,
                            #[cfg(test)]
                            &intake,
                            #[cfg(test)]
                            &open,
                            #[cfg(test)]
                            probe.as_ref(),
                        )?;
                        if delivery.is_stopped() {
                            break;
                        }
                        pending_attempt = batch;
                    }
                    Publish::Deadline(_) => unreachable!("untimed publish has no deadline"),
                }
            }
            if delivery.is_stopped() {
                break;
            }
        }
        if handled_command {
            // Re-enter the loop immediately so newly received Acks, retries, or Drain are serviced.
            continue;
        }
        #[cfg(test)]
        if delivery.is_draining()
            && let (Some(probe), Some(retry_at)) = (&probe, delivery.retry_deadline())
        {
            probe.drain_event(super::runtime_tests::DrainEvent::RetryInterrupted {
                retry_at,
                checked_at: now,
            });
        }
        let intake_allowed = intake_allowed && !delivery.is_draining();
        let admission_deadline = pending
            .as_ref()
            .filter(|_| {
                intake_allowed
                    && delivery.builder_mut(now).is_some()
                    && !admission_waiting_on_window
            })
            .map(|group| group.at);
        let truncate_deadline = (intake_allowed && delivery.builder_mut(now).is_some())
            .then(|| pending_truncates.iter().map(|p| p.retry_at).min())
            .flatten();
        #[cfg(test)]
        if let Some(probe) = &probe {
            probe.retry_deadline(delivery.retry_deadline());
            if admission_waiting_on_window
                && let Some(group) = &pending
                && group.commit
            {
                assert!(
                    admission_deadline.is_none(),
                    "registration must park behind delivery"
                );
                probe.registration_waiting(group.plans.len());
            }
        }
        let next = deadline
            .into_iter()
            .chain(delivery.next_deadline())
            .chain(admission_deadline)
            .chain(truncate_deadline)
            .min();
        let next_input = match intake.wait(
            &mut endpoint,
            intake_allowed && pending.is_none(),
            next,
            &probe_wake.0,
        ) {
            Ok(Some(input)) => Ok(input),
            Ok(None) => {
                scheduler.probe_available();
                continue;
            }
            Err(error) => Err(error),
        };
        match next_input {
            Ok(Input::Command(command)) => apply_command(
                command,
                &mut delivery,
                &mut scheduler,
                &mut pending,
                &mut set_discovery_blocked,
                worker_now(),
                #[cfg(test)]
                false,
                #[cfg(test)]
                &mut owner,
                #[cfg(test)]
                &readers,
                #[cfg(test)]
                &sources,
                #[cfg(test)]
                &intake,
                #[cfg(test)]
                &open,
                #[cfg(test)]
                probe.as_ref(),
            )?,
            Ok(Input::Deadline) => {}
            Ok(Input::Observation(offer)) => {
                pending = Some(Pending::new(offer, worker_now()));
            }
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => return Err(e.into()),
        }
    }
    for pending_probe in pending_truncates.drain(..) {
        pending_probe.lease.release()?;
    }
    let _ = owner.sync_checkpoint()?;
    Ok(WorkerExit::Stopped)
}

#[allow(clippy::too_many_arguments)]
fn apply_command<I, C>(
    command: Command,
    delivery: &mut Delivery<Batcher<C>>,
    scheduler: &mut Scheduler<I>,
    pending: &mut Option<Pending>,
    pause_discovery: &mut impl FnMut(bool),
    now: Instant,
    #[cfg(test)] during_publication: bool,
    #[cfg(test)] owner: &mut IdentityOwner,
    #[cfg(test)] readers: &HashMap<FileId, ReaderKey>,
    #[cfg(test)] sources: &RefCell<HashMap<ReaderKey, Source>>,
    #[cfg(test)] intake: &Intake,
    #[cfg(test)] open: &impl Fn(ReaderKey) -> Result<SourceFile, FileAccessError>,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<(), Failure>
where
    I: ReaderIo,
    C: Fn() -> Instant,
{
    match command {
        Command::Sent(id, result) => delivery.sent(id, result, now)?,
        Command::Completion(data, ack) => {
            let _applied = delivery.complete(&data, ack, now)?;
            #[cfg(test)]
            if _applied && let Some(probe) = probe {
                probe.completed(&data, ack);
            }
        }
        #[cfg(test)]
        Command::Evict => {
            let key = *readers.values().next().ok_or("missing test reader")?;
            scheduler
                .evict_for_test(key, delivery.builder())
                .map_err(|e| format!("eviction failed: {e:?}"))?;
        }
        #[cfg(test)]
        Command::InjectPartialWrite(bytes) => {
            owner.inject_write_failure_after(bytes);
        }
        #[cfg(test)]
        Command::CheckReopen(reply) => {
            let _reservation = intake
                .budget
                .try_reserve()
                .ok_or("unexpected reopen probe contention")?;
            let key = *readers.values().next().ok_or("missing test reader")?;
            let _ = reply.try_send(open(key).map(drop));
        }
        #[cfg(test)]
        Command::Inspect(reply) => {
            let id = readers.keys().next().ok_or("missing test reader")?;
            let record = owner.state()?.get(id).ok_or("missing checkpoint")?;
            let _ = reply.try_send((record.committed_offset, delivery.builder().frames));
        }
        #[cfg(test)]
        Command::InspectProbeBudget(reply) => {
            let _ = reply.try_send(Arc::clone(&intake.budget));
        }
        #[cfg(test)]
        Command::InspectFiles(reply) => {
            let sources = sources.borrow();
            let offsets = readers
                .iter()
                .map(|(id, key)| {
                    Ok((
                        sources[key].path.clone(),
                        *id,
                        owner
                            .state()?
                            .get(id)
                            .ok_or("missing checkpoint")?
                            .committed_offset,
                    ))
                })
                .collect::<Result<Vec<_>, Failure>>()?;
            let _ = reply.try_send((offsets, delivery.builder().frames));
        }
        #[cfg(test)]
        Command::InspectRetained(reply) => {
            use super::delivery::RetainedBatch;
            let items = (0..delivery.builder().retained_len())
                .map(|i| {
                    delivery
                        .builder()
                        .retained_at(i)
                        .expect("valid retained index")
                        .records
                        .num_items()
                })
                .collect();
            let _ = reply.try_send(items);
        }
        Command::Drain => {
            #[cfg(test)]
            if during_publication && let Some(probe) = probe {
                probe.publication_drain();
            }
            begin_drain(
                scheduler,
                delivery,
                pending,
                pause_discovery,
                #[cfg(test)]
                probe,
            );
        }
    }
    Ok(())
}

/// Probe current truncated stream size and bounded prefix without entering decoding or framing.
fn probe_truncated_stream(
    source: &SourceFile,
    expected: FileLocator,
    ignored_header_bytes: u64,
    fingerprint_bytes: usize,
    cancel: &Cancellation,
) -> Result<(u64, Vec<u8>), FileAccessError> {
    let meta = source.metadata(|| cancel.is_cancelled())?;
    let actual = FileLocator::from_metadata(&meta);
    if actual != expected {
        return Err(FileAccessError::LocatorChanged { actual });
    }
    let observed_size = meta.len();
    let mut buf = vec![0u8; fingerprint_bytes];
    let mut count = 0usize;
    let mut interrupted = 0u8;
    while count < buf.len() {
        let position = ignored_header_bytes
            .checked_add(count as u64)
            .ok_or(FileAccessError::InvalidRange)?;
        match source.read_at(position, &mut buf[count..], || cancel.is_cancelled()) {
            Ok(0) => break,
            Ok(n) => count += n,
            Err(error)
                if error
                    .os_error()
                    .is_some_and(|e| e.kind() == ErrorKind::Interrupted)
                    && interrupted < 8 =>
            {
                interrupted += 1;
            }
            Err(error) => return Err(error),
        }
    }
    buf.truncate(count);
    Ok((observed_size, buf))
}

/// Append a required durability-synced lifecycle operation, settling any pending WAL write.
fn append_durable(
    owner: &mut IdentityOwner,
    operations: Vec<cp::Operation>,
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    backoff: Duration,
    mut on_drain: impl FnMut(),
) -> Result<(), Failure> {
    let mut result = owner.append_checkpoint(operations, Durability::Sync);
    while matches!(result, Err(IdentityError::PendingWrite(_))) {
        let retry_at = Instant::now()
            .checked_add(backoff)
            .ok_or("checkpoint retry deadline overflow")?;
        match endpoint.next_until(false, Some(retry_at))? {
            Input::Command(Command::Drain) => on_drain(),
            Input::Deadline => {}
            _ => return Err("unexpected input while settling lifecycle checkpoint".into()),
        }
        result = owner.resolve_pending().and_then(|resolved| {
            if resolved.admissions.is_empty() {
                Ok(resolved.receipt)
            } else {
                Err(IdentityError::StalePlan)
            }
        });
    }
    let _ = result?;
    Ok(())
}

fn begin_drain(
    scheduler: &mut Scheduler<impl ReaderIo>,
    delivery: &mut Delivery<impl RetainedBatch>,
    pending: &mut Option<Pending>,
    pause_discovery: &mut impl FnMut(bool),
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) {
    *pending = None;
    scheduler.stop_source_reads();
    delivery.begin_drain();
    pause_discovery(true);
    #[cfg(test)]
    if let Some(probe) = probe {
        probe.drain_event(super::runtime_tests::DrainEvent::IntakeStopped);
    }
}

/// Commit once. Pending outcomes and leases stay with the owner until resolution.
fn commit_registration(
    owner: &mut IdentityOwner,
    plans: Vec<PreparedAdmission>,
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    backoff: Duration,
    mut on_drain: impl FnMut(),
    #[cfg(test)] probe: Option<(&super::runtime_tests::Probe, &Cancellation)>,
) -> Result<Vec<CommittedAdmission>, Failure> {
    let count = plans.len();
    let mut result = owner.commit_batch(plans);
    while matches!(result, Err(IdentityError::PendingWrite(_))) {
        let retry_at = Instant::now()
            .checked_add(backoff)
            .ok_or("registration retry deadline overflow")?;
        #[cfg(test)]
        if let Some((probe, cancel)) = probe {
            probe.pending_registration(cancel);
        }
        match endpoint.next_until(false, Some(retry_at))? {
            // Settle the outstanding WAL operation, but do not start its reader.
            Input::Command(Command::Drain) => {
                on_drain();
            }
            Input::Deadline => {}
            _ => return Err("unexpected input while resolving registration".into()),
        }
        result = owner.resolve_pending().map(|resolved| resolved.admissions);
    }
    validate_registration(result?, count, owner.is_stopped())
}

fn validate_registration(
    mut outcomes: Vec<CommittedAdmission>,
    count: usize,
    stopped: bool,
) -> Result<Vec<CommittedAdmission>, Failure> {
    for outcome in &mut outcomes {
        if let CommittedAdmission::Quarantined { release_error, .. } = outcome
            && let Some(error) = release_error.take()
        {
            return Err(error.into());
        }
    }
    if outcomes.len() != count || stopped {
        return Err("invalid registration completion".into());
    }
    Ok(outcomes)
}

/// Scenario: Quarantine committed but releasing the locator lease stopped the owner.
/// Guarantees: The original registry error reaches the receiver, and stopped or incomplete results cannot publish.
#[cfg(test)]
#[test]
fn grouped_registration_preserves_quarantine_release_error() {
    let quarantine = |release_error| CommittedAdmission::Quarantined {
        decision: Decision::Register {
            anchor: Anchor::Quarantine,
            superseded: None,
            reset: true,
        },
        file_id: FileId::from_bytes([1; 16]),
        release_error,
    };
    let error = validate_registration(vec![quarantine(Some(LeaseError::Integrity))], 1, true)
        .expect_err("cleanup stopped the owner");
    assert!(matches!(
        error.downcast_ref::<LeaseError>(),
        Some(LeaseError::Integrity)
    ));
    assert!(validate_registration(vec![quarantine(None)], 1, true).is_err());
    assert!(validate_registration(vec![quarantine(None)], 2, false).is_err());
}

#[derive(Default)]
struct AdmissionWarnings {
    blocked: WarningBudget,
    lease: WarningBudget,
}

#[derive(Default)]
struct WarningBudget {
    last: Option<Instant>,
    #[cfg(test)]
    emitted: usize,
}

impl WarningBudget {
    fn emit(&mut self, now: Instant, emit: impl FnOnce()) {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < ADMISSION_WARNING_INTERVAL)
        {
            return;
        }
        self.last = Some(now);
        emit();
        #[cfg(test)]
        {
            self.emitted += 1;
        }
    }
}

fn warn_admission_blocked(
    warnings: &mut AdmissionWarnings,
    now: Instant,
    file_id: FileId,
    reason: &'static str,
) {
    warnings.blocked.emit(now, || {
        let file_id = hex::encode(file_id.as_bytes());
        otel_warn!(
            "filelog_receiver.admission_blocked",
            file_id = file_id.as_str(),
            failure_reason = reason,
            message = "Filelog skipped a blocked checkpoint identity; inspect its retained quarantine or framing profile before attempting recovery"
        );
    });
}

/// Scenario: Lease conflicts, quarantine and incompatible profiles recur during two reporting intervals.
/// Guarantees: External conflicts and blocked identities each emit once per interval, regardless of file count.
#[cfg(test)]
#[test]
fn admission_warning_budgets_are_independent() {
    // Count calls at the worker boundary, independent of process-wide tracing filters.
    let start = Instant::now();
    let mut warnings = AdmissionWarnings::default();
    for (seconds, expected) in [(0, 1), (59, 1), (60, 2)] {
        let now = start + Duration::from_secs(seconds);
        for inode in 1..=2 {
            let conflict = LeaseError::Conflict {
                owner: "other".into(),
                same_owner: false,
            };
            assert!(
                classify_lease(
                    Err(conflict.into()),
                    FileLocator { device: 1, inode },
                    "node",
                    &mut warnings,
                    now
                )
                .unwrap()
                .is_none()
            );
            let id = FileId::from_bytes(u128::from(inode).to_be_bytes());
            warn_admission_blocked(&mut warnings, now, id, "Quarantined");
            warn_admission_blocked(&mut warnings, now, id, "ProfileIncompatible");
        }
        assert_eq!(warnings.blocked.emitted, expected);
        assert_eq!(warnings.lease.emitted, expected);
    }
}

/// Scenario: Cancellation races with a startup send after the worker checked for shutdown.
/// Guarantees: A failed send observed during shutdown is a clean stop.
#[cfg(test)]
#[test]
fn scanner_setup_cancelled_during_send() {
    let workers = super::workers::Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let (tx, rx) = oneshot::channel();
    let sent = startup_send(&cancel, "discovery worker stopped", || {
        let _ = cancel.cancel();
        drop(rx);
        tx.send(()).is_ok()
    });
    assert!(!sent.unwrap());
}

/// Scenario: A blocked checkpoint identity and an external lease conflict both produce events.
/// Guarantees: The actual Filelog tracing events retain their names, WARN/ERROR levels and component target.
#[cfg(test)]
#[test]
fn admission_warning_event_metadata() {
    use tracing_subscriber::prelude::*;

    // A scoped subscriber alone still shares callsite interest with parallel tests.
    const CHILD: &str = "OTAP_FILELOG_ADMISSION_EVENT_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "receivers::filelog_receiver::runtime_worker::admission_warning_event_metadata",
            ])
            .env(CHILD, "1")
            .output()
            .expect("run isolated tracing test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated tracing test: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    struct Capture(flume::Sender<&'static tracing::Metadata<'static>>);
    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            self.0.try_send(event.metadata()).expect("capture event");
        }
    }

    let (tx, rx) = flume::bounded(2);
    let subscriber = tracing_subscriber::registry().with(Capture(tx));
    tracing::subscriber::with_default(subscriber, || {
        let now = Instant::now();
        let mut warnings = AdmissionWarnings::default();
        warn_admission_blocked(
            &mut warnings,
            now,
            FileId::from_bytes([1; 16]),
            "Quarantined",
        );
        let conflict = LeaseError::Conflict {
            owner: "other".into(),
            same_owner: false,
        };
        let _ = classify_lease(
            Err(conflict.into()),
            FileLocator {
                device: 1,
                inode: 2,
            },
            "node",
            &mut warnings,
            now,
        )
        .unwrap();
    });
    for (name, level) in [
        ("filelog_receiver.admission_blocked", tracing::Level::WARN),
        ("filelog.local_locator_conflict", tracing::Level::ERROR),
    ] {
        let event = rx.try_recv().expect("emitted event");
        assert_eq!(event.name(), name);
        assert_eq!(*event.level(), level);
        assert_eq!(event.target(), "otel.receiver.filelog");
    }
}

// None rejects only this offer: retaining its age could let persistent
// conflicts take every slot forever. Self-conflicts still fail closed.
fn classify_lease(
    result: Result<Admission, IdentityError>,
    locator: FileLocator,
    requester: &str,
    warnings: &mut AdmissionWarnings,
    now: Instant,
) -> Result<Option<Admission>, IdentityError> {
    let Err(IdentityError::Lease(LeaseError::Conflict {
        owner,
        same_owner: false,
    })) = result
    else {
        return result.map(Some);
    };
    warnings.lease.emit(now, || {
        otel_error!(
            "filelog.local_locator_conflict",
            filelog_lease_owner = %owner,
            filelog_lease_requester = %requester,
            filelog_locator = %format_args!("{}:{}", locator.device, locator.inode),
            message = "Filelog skipped a source leased by another reader until fresh discovery"
        );
    });
    Ok(None)
}

/// Scenario: The worker encounters an external lease or its own existing logical lease.
/// Guarantees: Only the external conflict loses its offer; the same-owner invariant failure remains terminal.
#[cfg(test)]
#[test]
fn registration_lease_conflict_distinguishes_owners() {
    let locator = FileLocator {
        device: 1,
        inode: 2,
    };
    let registry = Arc::new(LeaseRegistry::default());
    let owner = registry.owner("node", 2).unwrap();
    let other = registry.owner("node", 1).unwrap();
    let _held = owner.acquire(locator).unwrap();
    let classify = |error| {
        classify_lease(
            Err(IdentityError::Lease(error)),
            locator,
            "node",
            &mut AdmissionWarnings::default(),
            Instant::now(),
        )
    };
    assert!(matches!(
        classify(other.acquire(locator).unwrap_err()),
        Ok(None)
    ));
    assert!(matches!(
        classify(owner.acquire(locator).unwrap_err()),
        Err(IdentityError::Lease(LeaseError::Conflict {
            same_owner: true,
            ..
        }))
    ));
}

fn classify_admission_open(
    result: Result<Admission, IdentityError>,
) -> Result<Admission, IdentityError> {
    match result {
        // The observation no longer authorizes a read. Return it for fresh discovery.
        Err(IdentityError::Source(
            FileAccessError::Excluded | FileAccessError::PolicyUnavailable(_),
        )) => Ok(Admission::Deferred),
        Err(IdentityError::Source(error))
            if matches!(
                error.os_error().and_then(std::io::Error::raw_os_error),
                Some(libc::EMFILE | libc::ENFILE)
            ) =>
        {
            Ok(Admission::Deferred)
        }
        other => other,
    }
}

/// Scenario: a literal include shares its directory with unrelated files and enumeration has one work unit.
/// Guarantees: targeted discovery verifies the selected file and its fingerprint even when a full traversal is incomplete.
#[cfg(test)]
#[test]
fn literal_lookup_does_not_consume_directory_enumeration_budget() {
    use super::workers::Workers;
    let dir = tempfile::tempdir().unwrap();
    for i in 0..8 {
        std::fs::write(dir.path().join(format!("other-{i}")), b"unrelated").unwrap();
    }
    let file = dir.path().join("app.log");
    std::fs::write(&file, b"hello\n").unwrap();
    let mut scanner = test_scanner(&file, 1);
    let budget = Arc::new(ProbeBudget::default());
    let pass = scanner.scan(
        1,
        &budget,
        || false,
        |observations| {
            assert!(
                !observations
                    .iter()
                    .any(|obs| obs.path == file && obs.reason.is_none())
            );
            true
        },
    );
    assert!(!pass.complete);
    let workers = Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let (out, mut input, _pipeline) = super::workers::channels::<Offer, (), ()>(
        std::num::NonZeroUsize::MIN,
        std::num::NonZeroUsize::MIN,
        std::num::NonZeroUsize::MIN,
        cancel.clone(),
        cancel.clone(),
    );
    let (_pause, paused) = tokio::sync::watch::channel(false);
    let intake = Intake { budget, paused };
    let settings = super::config::Config {
        include: vec![file.to_str().unwrap().into()],
        ..Default::default()
    }
    .compile("group", "main", "logs", dir.path())
    .unwrap();
    let (_delivery_pause, delivery_paused) = tokio::sync::watch::channel(false);
    let setup = ScannerSetup::new(scanner, settings.inputs(), delivery_paused, true, 1).unwrap();
    std::thread::scope(|scope| {
        let stop = cancel.clone();
        let _worker = scope.spawn(move || discover(setup, out, intake, stop).unwrap());
        let received = input.next_until(true, Some(Instant::now() + Duration::from_secs(60)));
        let _ = cancel.cancel();
        let Input::Observation(offer) = received.unwrap() else {
            panic!("expected verified literal file");
        };
        assert_eq!(
            offer.members[0].source.locator,
            FileLocator::from_metadata(&std::fs::metadata(&file).unwrap())
        );
        assert_eq!(offer.members[0].source.fingerprint, b"hello\n");
    });
}

#[cfg(test)]
fn test_scanner(file: &std::path::Path, work_units: u64) -> Scanner<PathPolicy> {
    use super::{
        config::Config,
        discovery::{ScanConfig, ScanLimits},
    };
    let (_, paths) = Config {
        include: vec![file.to_str().expect("UTF-8 fixture").into()],
        ..Config::default()
    }
    .compile("group", "main", "logs", file.parent().expect("file parent"))
    .expect("compile paths")
    .into_parts();
    Scanner::new(
        ScanConfig {
            recursive: false,
            include_roots: paths.include_roots().to_vec(),
            exclusion_roots: Vec::new(),
            symlinks: SymlinkPolicy::Reject,
            checkpoint_namespace: FileLocator {
                device: u64::MAX,
                inode: u64::MAX,
            },
            limits: ScanLimits {
                work_units,
                ..ScanLimits::default()
            },
        },
        paths,
    )
    .expect("scanner")
}

/// Scenario: a verified root alias is retargeted to another directory with a hard link to the same file.
/// Guarantees: matching the leaf locator alone cannot admit a changed parent.
#[cfg(test)]
#[test]
fn retargeted_root_with_same_leaf_requires_new_observation() {
    use std::{fs, os::unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let verified = dir.path().join("verified");
    let other = dir.path().join("other");
    fs::create_dir(&verified).unwrap();
    fs::create_dir(&other).unwrap();
    fs::write(verified.join("app.log"), b"hello\n").unwrap();
    fs::hard_link(verified.join("app.log"), other.join("app.log")).unwrap();
    let alias = dir.path().join("current");
    symlink(&verified, &alias).unwrap();
    let file = alias.join("app.log");
    let mut scanner = test_scanner(&file, 1);
    let workers = super::workers::Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let source = lookup_literal(
        &mut scanner,
        &ProbeBudget::default(),
        || cancel.is_cancelled(),
        &file,
    )
    .unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&other, &alias).unwrap();
    let replacement = FileLocator::from_metadata(&fs::metadata(&other).unwrap());
    assert!(
        matches!(source.open(&mut scanner, &cancel),Err(FileAccessError::LocatorChanged{actual}) if actual == replacement)
    );
}

/// Scenario: a regular file under a root alias is replaced by a leaf symlink to its original inode.
/// Guarantees: both fresh discovery and reopening the previous offer reject the symlink.
#[cfg(test)]
#[test]
fn root_alias_does_not_authorize_leaf_symlinks() {
    use std::{fs, os::unix::fs::symlink};
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let alias = dir.path().join("current");
    symlink(&real, &alias).unwrap();
    let file = alias.join("app.log");
    fs::write(&file, b"hello\n").unwrap();
    let mut scanner = test_scanner(&file, 1);
    let workers = super::workers::Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let budget = ProbeBudget::default();
    let source = lookup_literal(&mut scanner, &budget, || cancel.is_cancelled(), &file).unwrap();
    fs::rename(&file, real.join("original")).unwrap();
    symlink("original", &file).unwrap();
    assert!(lookup_literal(&mut scanner, &budget, || cancel.is_cancelled(), &file).is_err());
    assert!(matches!(
        source.open(&mut scanner, &cancel),
        Err(FileAccessError::NotRegular)
    ));
}

/// Scenario: targeted lookup receives a relative filename or a name exceeding the configured byte bound.
/// Guarantees: malformed names report a policy error and oversized names report the resource limit.
#[cfg(test)]
#[test]
fn literal_lookup_classifies_invalid_names() {
    let dir = tempfile::tempdir().unwrap();
    let mut scanner = test_scanner(&dir.path().join("app.log"), 1);
    let workers = super::workers::Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let budget = ProbeBudget::default();
    let overlong = dir
        .path()
        .join("a".repeat(ScanLimits::default().path_bytes));
    assert!(matches!(
        lookup_literal(
            &mut scanner,
            &budget,
            || cancel.is_cancelled(),
            std::path::Path::new("app.log")
        ),
        Err((ScanReason::Policy, None))
    ));
    assert!(matches!(
        lookup_literal(&mut scanner, &budget, || cancel.is_cancelled(), &overlong),
        Err((ScanReason::Limit, None))
    ));
}

/// Scenario: `probe_truncated_stream` reads a truncated file with an ignored header offset, an empty file, and a mismatched locator.
/// Guarantees: bounded prefixes respect `ignored_header_bytes`, empty files return size zero with an empty fingerprint, and locator mismatches return `LocatorChanged`.
#[cfg(test)]
#[test]
fn probe_truncated_stream_handles_header_offset_empty_and_locator_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("app.log");
    std::fs::write(&file, b"HDR:payload-bytes").unwrap();
    let mut scanner = test_scanner(&file, 1);
    let workers = super::workers::Workers::new(Duration::from_secs(5)).unwrap();
    let cancel = workers.cancellation();
    let source = lookup_literal(
        &mut scanner,
        &ProbeBudget::default(),
        || cancel.is_cancelled(),
        &file,
    )
    .unwrap();
    let opened = source.open(&mut scanner, &cancel).unwrap();

    let (size, fp) = probe_truncated_stream(&opened, source.locator, 4, 7, &cancel).unwrap();
    assert_eq!(size, 17);
    assert_eq!(fp, b"payload");

    let wrong = FileLocator {
        device: source.locator.device,
        inode: source.locator.inode.wrapping_add(1),
    };
    assert!(matches!(
        probe_truncated_stream(&opened, wrong, 0, 16, &cancel),
        Err(FileAccessError::LocatorChanged { actual }) if actual == source.locator
    ));

    std::fs::write(&file, b"").unwrap();
    let (empty_size, empty_fp) =
        probe_truncated_stream(&opened, source.locator, 4, 16, &cancel).unwrap();
    assert_eq!(empty_size, 0);
    assert!(empty_fp.is_empty());
}

/// Scenario: truncate probe error helpers classify `NotFound`, transient OS/policy errors, terminal errors, and backoff growth.
/// Guarantees: `NotFound` and transient conditions are distinguished from terminal errors and retry backoff is bounded by `max`.
#[cfg(test)]
#[test]
fn probe_error_classifiers_distinguish_not_found_transient_and_terminal() {
    let not_found = FileAccessError::Io(std::io::Error::from(ErrorKind::NotFound));
    assert!(is_not_found_error(&not_found));
    assert!(!is_transient_probe_error(&not_found));

    let would_block = FileAccessError::Io(std::io::Error::from(ErrorKind::WouldBlock));
    let interrupted = FileAccessError::Io(std::io::Error::from(ErrorKind::Interrupted));
    let emfile = FileAccessError::Io(std::io::Error::from_raw_os_error(libc::EMFILE));
    let enfile = FileAccessError::Io(std::io::Error::from_raw_os_error(libc::ENFILE));
    let policy_unavailable =
        FileAccessError::PolicyUnavailable(std::io::Error::from(ErrorKind::Other));
    for err in [would_block, interrupted, emfile, enfile, policy_unavailable] {
        assert!(!is_not_found_error(&err));
        assert!(is_transient_probe_error(&err));
    }

    let denied = FileAccessError::Io(std::io::Error::from(ErrorKind::PermissionDenied));
    assert!(!is_not_found_error(&denied));
    assert!(!is_transient_probe_error(&denied));
    assert!(!is_transient_probe_error(&FileAccessError::NotRegular));

    let initial = Duration::from_millis(50);
    let max = Duration::from_millis(300);
    assert_eq!(
        truncate_probe_backoff(0, initial, max),
        Duration::from_millis(50)
    );
    assert_eq!(
        truncate_probe_backoff(1, initial, max),
        Duration::from_millis(100)
    );
    assert_eq!(
        truncate_probe_backoff(2, initial, max),
        Duration::from_millis(200)
    );
    assert_eq!(
        truncate_probe_backoff(3, initial, max),
        Duration::from_millis(300)
    );
    assert_eq!(
        truncate_probe_backoff(99, initial, max),
        Duration::from_millis(300)
    );
}
