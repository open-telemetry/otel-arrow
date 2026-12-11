// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::{PathPolicy, TruncatePolicy},
    delivery::{Attempt, CheckpointOutcome, Correlation, Delivery, SendOutcome},
    discovery::{Observation, ProbeBudget, ScanReason, Scanner, VerificationError},
    identity::{
        Admission, Candidate, CommittedAdmission, IdentityError, IdentityOwner, ReaderSeed,
        decision::{Context, Decision},
        lease::{LeaseGuard, LeaseRegistry},
    },
    scheduler::{
        BatchSink, Permission, ReaderKey, Reason, Scheduler, Transition, batch::Batcher,
        io::LinuxIo,
    },
    source::{FileAccessError, FileLocator, PinnedSource, SourceFile, SymlinkPolicy},
    startup::WorkerInputs,
    workers::{Cancellation, Discovery, Input, ReadCheckpoint},
};
use otel_arrow_dfe_engine::control::CallData;
use otel_arrow_dfe_filelog_checkpoint::{self as cp, store::Durability};
use std::{
    cell::RefCell,
    ffi::CString,
    fs::File,
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    task::{Wake, Waker},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, oneshot, watch};

pub(super) type Failure = Box<dyn std::error::Error + Send + Sync>;
const SCHEDULER_STEPS_PER_TURN: usize = 64;
const DISCOVERY_WARNING_INTERVAL: Duration = Duration::from_secs(60);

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

    /// Returns true if the verified parent directory still has the locator observed at discovery.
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

pub(super) struct Offer {
    source: Source,
    reply: oneshot::Sender<()>,
}

struct ProbeWake(Notify);

impl Wake for ProbeWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.notify_one();
    }
}

enum WaitOutcome {
    PausedChanged,
    ProbeReady,
    Input(Input<Offer, Command>),
}

/// Latest source-read permission shared by discovery and admission/scheduling.
#[derive(Clone)]
pub(super) struct Intake {
    pub(super) budget: Arc<ProbeBudget>,
    pub(super) paused: watch::Receiver<bool>,
}

impl Intake {
    /// A pressure or probe-budget transition wakes an idle worker even without a read deadline.
    fn wait(
        &mut self,
        endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
        observations: bool,
        deadline: Option<Instant>,
        probe: Option<&Notify>,
    ) -> Result<WaitOutcome, super::workers::ChannelError> {
        futures::executor::block_on(async {
            tokio::select! {
                biased;
                changed = self.paused.changed() => {
                    changed.map_err(|_| super::workers::ChannelError::Cancelled)?;
                    Ok(WaitOutcome::PausedChanged)
                }
                _ = async {
                    match probe {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending().await,
                    }
                } => Ok(WaitOutcome::ProbeReady),
                input = endpoint.wait_until(observations, deadline) => {
                    input.map(WaitOutcome::Input)
                }
            }
        })
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn discover(
    mut scanner: Scanner<PathPolicy>,
    active_locator: watch::Receiver<Option<FileLocator>>,
    channels: Discovery<Offer>,
    mut intake: Intake,
    cancel: Cancellation,
    interval: Duration,
    jitter: u8,
    file: &std::path::Path,
) {
    let mut generation = 0u64;
    let mut last_warning: Option<Instant> = None;
    while !cancel.is_cancelled() {
        if *intake.paused.borrow() {
            let resumed = futures::executor::block_on(async {
                tokio::select! {
                    _ = cancel.cancelled() => false,
                    result = intake.paused.wait_for(|paused| !*paused) => result.is_ok(),
                }
            });
            if !resumed {
                return;
            }
        }
        generation += 1;
        let observed = lookup_literal(&mut scanner, &intake.budget, &cancel, file);
        if cancel.is_cancelled() {
            return;
        }
        if let Ok(source) = observed {
            // Skip re-offering while the configured path still resolves to the active inode.
            if *active_locator.borrow() != Some(source.locator) {
                let (reply, result) = oneshot::channel();
                if let Err(error) = channels.observe(Offer { source, reply }) {
                    if !cancel.is_cancelled() {
                        let detail = error.to_string();
                        otel_warn!(
                            "filelog_receiver.observation_channel_closed",
                            error = detail.as_str(),
                            message = "Filelog discovery could not hand off a verified observation"
                        );
                    }
                    return;
                }
                let settled = futures::executor::block_on(async {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => false,
                        result = result => result.is_ok(),
                    }
                });
                if !settled {
                    return;
                }
            }
        } else if let Err((reason, errno)) = observed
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
            return;
        }
    }
}

// A literal include needs one verified lookup, regardless of sibling count or enumeration order.
fn lookup_literal(
    scanner: &mut Scanner<PathPolicy>,
    budget: &ProbeBudget,
    cancel: &Cancellation,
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
        .binding_batch(budget, || cancel.is_cancelled())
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

pub(super) type ScannerSetup = (
    Scanner<PathPolicy>,
    watch::Receiver<Option<FileLocator>>,
    Duration,
    u8,
);

struct ActiveReader {
    key: ReaderKey,
    file_id: cp::FileId,
    epoch: u32,
    locator: FileLocator,
    transition: ReaderTransition,
}

struct PendingTruncateProbe {
    lease: LeaseGuard,
    old_epoch: u32,
    next_epoch: u32,
    advisory_path: cp::AdvisoryPath,
    retry_at: Instant,
    attempts: u32,
}

enum ReaderTransition {
    Normal,
    Truncating {
        pending_probe: Option<Box<PendingTruncateProbe>>,
    },
    Rotating {
        offer: Option<Box<Offer>>,
        eof_since: Option<Instant>,
        eof_confirmed: bool,
        terminal_framed: bool,
        lost_handle: bool,
    },
    Failing(String),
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
        opener,
    } = startup;
    let opener = Rc::new(RefCell::new(opener));
    #[cfg(test)]
    let store = {
        let mut store = store;
        if let Some(probe) = &probe {
            probe.configure_store(&mut store);
        }
        store
    };
    let leases = LeaseRegistry::process().owner(
        "filelog",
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
    let binding: Rc<RefCell<Option<Source>>> = Rc::new(RefCell::new(None));
    let open_binding = Rc::clone(&binding);
    let open_scanner = Rc::clone(&opener);
    let open_cancel = cancel.clone();
    let open = move || {
        let source = open_binding.borrow();
        let source = source.as_ref().ok_or(FileAccessError::InvalidName)?;
        let mut guard = open_scanner.borrow_mut();
        source.open(&mut guard, &open_cancel)
    };
    let check_open = open.clone();
    let io = LinuxIo(move |_, _: &mut dyn FnMut() -> bool| open().map_err(Into::into));
    let mut scheduler = Scheduler::from_inputs(
        io,
        &settings,
        SCHEDULER_STEPS_PER_TURN,
        Arc::clone(&intake.budget),
        worker_now(),
    )
    .map_err(|e| format!("scheduler setup: {e:?}"))?;
    let reconcile_interval = settings.settings().discovery.reconcile_interval;
    let probe_initial_backoff = settings.settings().retry.initial_backoff;
    let store_backoff = settings.settings().retry.max_backoff;
    let on_truncate = settings.settings().rotation.on_truncate;
    let rotate_wait = settings.settings().rotation.rotate_wait;
    let ignored_header_bytes = settings.settings().identity.ignored_header_bytes;
    let fingerprint_bytes = settings.settings().identity.fingerprint_bytes as usize;
    let (active_locator_tx, active_locator_rx) = watch::channel(None);
    scanner_tx
        .send((
            scanner,
            active_locator_rx,
            reconcile_interval,
            u8::try_from(settings.settings().discovery.reconcile_jitter_percent)?,
        ))
        .map_err(|_| "discovery worker stopped")?;
    ready.send(()).map_err(|_| "receiver stopped")?;
    let Some((offer, seed)) = await_admission(
        &mut endpoint,
        &mut owner,
        &opener,
        &mut intake,
        &cancel,
        reconcile_interval,
        store_backoff,
        Context::Unrelated,
        None,
        #[cfg(test)]
        probe.as_ref(),
    )?
    else {
        return Ok(WorkerExit::Drained);
    };
    let mut active = install_reader(
        offer,
        seed,
        &binding,
        &active_locator_tx,
        &owner,
        &mut scheduler,
        delivery
            .builder_mut(worker_now())
            .ok_or("batcher unavailable")?,
    )?;
    let probe_wake = Arc::new(ProbeWake(Notify::new()));
    let probe_waker = Waker::from(Arc::clone(&probe_wake));
    #[cfg(test)]
    {
        endpoint.test_clock = probe
            .as_ref()
            .and_then(|p| p.sync_clock.as_ref())
            .map(|clock| clock.now.clone());
    }
    while !cancel.is_cancelled() {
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
        if let CheckpointOutcome::Applied(_) = delivery.checkpoint(&mut owner, now)? {
            scheduler
                .observe_applied(
                    active.key,
                    owner
                        .state()?
                        .get(&active.file_id)
                        .ok_or("missing checkpoint")?,
                )
                .map_err(|e| format!("apply progress: {e:?}"))?;
            #[cfg(test)]
            if let Some(probe) = &probe {
                probe.applied(
                    owner
                        .state()?
                        .get(&active.file_id)
                        .ok_or("missing checkpoint")?
                        .committed_offset,
                );
            }
            scheduler.resume_sink();
        }
        let mut deadline = None;
        let draining = delivery.is_draining();
        let mut switched = false;
        if let Some(sink) = delivery.builder_mut(now) {
            match &mut active.transition {
                ReaderTransition::Normal => {
                    let turn = scheduler.turn(now, permission, sink, &probe_waker, || {
                        cancel.is_cancelled()
                    });
                    #[cfg(test)]
                    if matches!(turn.reason, Reason::Eof)
                        && let Some(probe) = &probe
                    {
                        probe.eof();
                    }
                    if draining && matches!(turn.reason, Reason::Idle | Reason::Paused) {
                        sink.builder.seal()?;
                        if sink.builder.retained().is_none() {
                            let _ = owner.sync_checkpoint()?;
                            return Ok(WorkerExit::Drained);
                        }
                    }
                    match turn.reason {
                        Reason::Progress | Reason::Eof => deadline = Some(now),
                        Reason::Idle
                        | Reason::Paused
                        | Reason::Probe
                        | Reason::Retry(_)
                        | Reason::OpenBackoff => {
                            deadline = scheduler.next_deadline(permission, sink);
                        }
                        Reason::Cancelled => break,
                        Reason::Transition(Transition::Shrunk | Transition::Changed)
                            if on_truncate == TruncatePolicy::ReadNew =>
                        {
                            active.transition = ReaderTransition::Truncating {
                                pending_probe: None,
                            };
                            deadline = Some(now);
                        }
                        Reason::Transition(Transition::Replaced)
                            if binding
                                .borrow()
                                .as_ref()
                                .is_some_and(Source::parent_unchanged) =>
                        {
                            active.transition = ReaderTransition::Rotating {
                                offer: None,
                                eof_since: None,
                                eof_confirmed: true,
                                terminal_framed: true,
                                lost_handle: true,
                            };
                            deadline = Some(now);
                        }
                        other => {
                            return Err(format!("stable file reader stopped: {other:?}").into());
                        }
                    }
                }
                ReaderTransition::Truncating { pending_probe } => {
                    let probe_input = if let Some(pending) = pending_probe.as_mut() {
                        if draining {
                            let pending = *pending_probe.take().expect("pending truncate probe");
                            pending.lease.release()?;
                            let _ = owner.sync_checkpoint()?;
                            return Ok(WorkerExit::Drained);
                        }
                        if now < pending.retry_at {
                            deadline = Some(pending.retry_at);
                            None
                        } else {
                            Some((*pending_probe.take().expect("pending truncate probe"), None))
                        }
                    } else {
                        sink.builder.seal()?;
                        if sink.builder.retained().is_none()
                            && !sink.unresolved(active.key, active.epoch)
                        {
                            if draining {
                                let _ = owner.sync_checkpoint()?;
                                return Ok(WorkerExit::Drained);
                            }
                            let record = owner
                                .state()?
                                .get(&active.file_id)
                                .ok_or("missing checkpoint")?;
                            let old_epoch = record.file_epoch;
                            let applied_resume = record.framing_resume;
                            let advisory_path = record.advisory_path.clone();
                            let next_epoch = old_epoch
                                .checked_add(1)
                                .ok_or("file epoch exhausted during truncate reset")?;
                            let _ = scheduler.unpin(active.key);
                            let (lease, handle) = scheduler
                                .discard_for_reset(active.key, sink, applied_resume)
                                .map_err(|e| format!("truncate reset retire: {e:?}"))?;
                            Some((
                                PendingTruncateProbe {
                                    lease,
                                    old_epoch,
                                    next_epoch,
                                    advisory_path,
                                    retry_at: now,
                                    attempts: 0,
                                },
                                handle,
                            ))
                        } else {
                            None
                        }
                    };
                    if let Some((mut pending, handle)) = probe_input {
                        let probed = match handle {
                            Some(file) => Some(probe_truncated_stream(
                                &file,
                                active.locator,
                                ignored_header_bytes,
                                fingerprint_bytes,
                                &cancel,
                            )),
                            None => intake.budget.try_reserve().map(|_reservation| {
                                check_open().and_then(|file| {
                                    probe_truncated_stream(
                                        &file,
                                        active.locator,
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
                                    pending.attempts,
                                    probe_initial_backoff,
                                    store_backoff,
                                );
                                pending.attempts = pending.attempts.saturating_add(1);
                                pending.retry_at = now
                                    .checked_add(delay)
                                    .ok_or("truncate probe retry deadline overflow")?;
                                deadline = Some(pending.retry_at);
                                *pending_probe = Some(Box::new(pending));
                            }
                            Some(Ok((observed_size, new_fingerprint))) => {
                                let op =
                                    cp::Operation::ResetAfterTruncate(cp::ResetAfterTruncate {
                                        file_id: active.file_id,
                                        expected_active_epoch: pending.old_epoch,
                                        observed_truncated_size: observed_size,
                                        resulting_epoch: pending.next_epoch,
                                        new_committed_offset: 0,
                                        new_framing_resume: cp::FramingResume::Clean,
                                        new_fingerprint: new_fingerprint.clone(),
                                        reset_time_unix_nano: now_unix_nano(),
                                        reason_code: 1,
                                    });
                                match append_durable(
                                    &mut owner,
                                    vec![op],
                                    &mut endpoint,
                                    store_backoff,
                                ) {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        pending.lease.release()?;
                                        return Ok(WorkerExit::Drained);
                                    }
                                    Err(error) => {
                                        let _ = pending.lease.release();
                                        return Err(error);
                                    }
                                }
                                otel_warn!(
                                    "filelog_receiver.truncated_reset",
                                    old_epoch = pending.old_epoch,
                                    new_epoch = pending.next_epoch,
                                    observed_size = observed_size,
                                    message = "Filelog detected truncation under on_truncate=read_new and reset to offset 0"
                                );
                                #[cfg(test)]
                                if let Some(probe) = &probe {
                                    probe.truncated_reset(pending.next_epoch);
                                }
                                let seed = ReaderSeed {
                                    decision: Decision::Resume(active.file_id),
                                    file_id: active.file_id,
                                    epoch: pending.next_epoch,
                                    offset: 0,
                                    resume: cp::FramingResume::Clean,
                                    frontier: cp::CommittedFrontierWindow::empty(),
                                    fingerprint: new_fingerprint,
                                    lease: pending.lease,
                                };
                                let new_key = scheduler
                                    .admit(seed)
                                    .map_err(|_| "reader re-admission after truncate failed")?;
                                sink.register(
                                    new_key,
                                    active.file_id,
                                    pending.next_epoch,
                                    0,
                                    cp::FramingResume::Clean,
                                    &pending.advisory_path,
                                )?;
                                active.key = new_key;
                                active.epoch = pending.next_epoch;
                                active.transition = ReaderTransition::Normal;
                                scheduler.resume_sink();
                                switched = true;
                            }
                            Some(Err(error))
                                if (matches!(error, FileAccessError::LocatorChanged { .. })
                                    || is_not_found_error(&error))
                                    && binding
                                        .borrow()
                                        .as_ref()
                                        .is_some_and(Source::parent_unchanged) =>
                            {
                                // The truncated file was concurrently replaced or unlinked.
                                pending.lease.release()?;
                                let _ = owner.sync_checkpoint()?;
                                let _ = active_locator_tx.send_replace(None);
                                let Some(next_active) = admit_replacement(
                                    None,
                                    &mut endpoint,
                                    &mut owner,
                                    &opener,
                                    &mut intake,
                                    &cancel,
                                    reconcile_interval,
                                    store_backoff,
                                    &binding,
                                    &active_locator_tx,
                                    &mut scheduler,
                                    sink,
                                    #[cfg(test)]
                                    probe.as_ref(),
                                )?
                                else {
                                    return Ok(WorkerExit::Drained);
                                };
                                active = next_active;
                                switched = true;
                            }
                            Some(Err(error)) if is_transient_probe_error(&error) => {
                                let delay = truncate_probe_backoff(
                                    pending.attempts,
                                    probe_initial_backoff,
                                    store_backoff,
                                );
                                pending.attempts = pending.attempts.saturating_add(1);
                                pending.retry_at = now
                                    .checked_add(delay)
                                    .ok_or("truncate probe retry deadline overflow")?;
                                deadline = Some(pending.retry_at);
                                *pending_probe = Some(Box::new(pending));
                            }
                            Some(Err(FileAccessError::Cancelled)) => {
                                pending.lease.release()?;
                                break;
                            }
                            Some(Err(error)) => {
                                pending.lease.release()?;
                                return Err(error.into());
                            }
                        }
                    }
                }
                ReaderTransition::Rotating {
                    eof_since,
                    eof_confirmed,
                    terminal_framed,
                    lost_handle,
                    ..
                } => {
                    if !*eof_confirmed && !*lost_handle {
                        if let Some(since) = *eof_since {
                            let confirm_at = since
                                .checked_add(rotate_wait)
                                .ok_or("rotate_wait deadline overflow")?;
                            if now >= confirm_at
                                && permission.read
                                && permission.process
                                && permission.memory
                            {
                                // Wake after rotate_wait so a final probe confirms no late bytes arrived.
                                scheduler.wake_reader(active.key);
                            }
                        }
                        let turn = scheduler.turn(now, permission, sink, &probe_waker, || {
                            cancel.is_cancelled()
                        });
                        if turn.bytes > 0 {
                            *eof_since = None;
                        }
                        if draining && matches!(turn.reason, Reason::Idle | Reason::Paused) {
                            sink.builder.seal()?;
                            if sink.builder.retained().is_none()
                                && !sink.unresolved(active.key, active.epoch)
                            {
                                let _ = owner.sync_checkpoint()?;
                                return Ok(WorkerExit::Stopped);
                            }
                        }
                        match turn.reason {
                            Reason::Progress => {
                                *eof_since = None;
                                deadline = Some(now);
                            }
                            Reason::Eof => {
                                let since = *eof_since.get_or_insert(now);
                                let confirm_at = since
                                    .checked_add(rotate_wait)
                                    .ok_or("rotate_wait deadline overflow")?;
                                if now >= confirm_at {
                                    *eof_confirmed = true;
                                } else {
                                    deadline = scheduler
                                        .next_deadline(permission, sink)
                                        .into_iter()
                                        .chain(Some(confirm_at))
                                        .min();
                                }
                            }
                            Reason::Transition(Transition::Replaced) => *lost_handle = true,
                            Reason::Transition(Transition::Shrunk | Transition::Changed)
                                if on_truncate == TruncatePolicy::ReadNew =>
                            {
                                *lost_handle = true;
                            }
                            Reason::Transition(
                                change @ (Transition::Shrunk | Transition::Changed),
                            ) => {
                                active.transition = ReaderTransition::Failing(format!(
                                    "rotated file reader stopped: Transition({change:?})"
                                ));
                                continue;
                            }
                            Reason::Idle
                            | Reason::Paused
                            | Reason::Probe
                            | Reason::Retry(_)
                            | Reason::OpenBackoff => {
                                let mut next = scheduler.next_deadline(permission, sink);
                                if matches!(turn.reason, Reason::Idle)
                                    && permission.read
                                    && permission.process
                                    && permission.memory
                                    && let Some(since) = *eof_since
                                {
                                    let confirm_at = since
                                        .checked_add(rotate_wait)
                                        .ok_or("rotate_wait deadline overflow")?;
                                    next = next.into_iter().chain(Some(confirm_at)).min();
                                }
                                deadline = next;
                            }
                            Reason::Cancelled => break,
                            other => {
                                return Err(
                                    format!("rotated file reader stopped: {other:?}").into()
                                );
                            }
                        }
                    }
                    if *eof_confirmed && !*terminal_framed && !*lost_handle {
                        sink.builder.seal()?;
                        if sink.builder.retained().is_none()
                            && !sink.unresolved(active.key, active.epoch)
                        {
                            if draining {
                                let _ = owner.sync_checkpoint()?;
                                return Ok(WorkerExit::Stopped);
                            }
                            match scheduler.complete_permanent_eof(active.key, sink) {
                                Ok(true) => *terminal_framed = true,
                                Ok(false) => {
                                    sink.builder.seal()?;
                                }
                                Err(reason) => {
                                    return Err(format!(
                                        "rotated file terminal framing stopped: {reason:?}"
                                    )
                                    .into());
                                }
                            }
                        }
                    }
                    if (*eof_confirmed && *terminal_framed) || *lost_handle {
                        sink.builder.seal()?;
                        if sink.builder.retained().is_none()
                            && !sink.unresolved(active.key, active.epoch)
                        {
                            if draining {
                                let _ = owner.sync_checkpoint()?;
                                return Ok(if *lost_handle {
                                    WorkerExit::Drained
                                } else {
                                    WorkerExit::Stopped
                                });
                            }
                            let was_lost = *lost_handle;
                            let ReaderTransition::Rotating { offer, .. } =
                                std::mem::replace(&mut active.transition, ReaderTransition::Normal)
                            else {
                                unreachable!("checked rotating transition")
                            };
                            let _ = scheduler.unpin(active.key);
                            let record = owner
                                .state()?
                                .get(&active.file_id)
                                .ok_or("missing checkpoint")?;
                            let (offset, epoch, guard, resume) = (
                                record.committed_offset,
                                record.file_epoch,
                                record.committed_frontier_guard,
                                record.framing_resume,
                            );
                            if !was_lost && resume == cp::FramingResume::Clean {
                                let finalize_op =
                                    cp::Operation::UpdateProgress(cp::UpdateProgress {
                                        file_id: active.file_id,
                                        expected_committed_offset: offset,
                                        expected_file_epoch: epoch,
                                        new_committed_offset: offset,
                                        new_committed_frontier_guard: guard,
                                        new_framing_resume: cp::FramingResume::Clean,
                                        new_last_seen_time_unix_nano: now_unix_nano(),
                                        finalize: true,
                                    });
                                let continue_after_finalize = append_durable(
                                    &mut owner,
                                    vec![finalize_op],
                                    &mut endpoint,
                                    store_backoff,
                                )?;
                                let lease = scheduler
                                    .retire(active.key, sink)
                                    .map_err(|e| format!("retire rotated reader: {e:?}"))?;
                                lease.release()?;
                                if !continue_after_finalize {
                                    return Ok(WorkerExit::Drained);
                                }
                            } else {
                                if was_lost {
                                    otel_warn!(
                                        "filelog_receiver.rotated_without_handle",
                                        committed_offset = offset,
                                        message = "Filelog switched after rotation without an open handle to the old inode"
                                    );
                                }
                                let (lease, _) = scheduler
                                    .discard_for_reset(active.key, sink, resume)
                                    .map_err(|e| format!("retire evicted rotated reader: {e:?}"))?;
                                lease.release()?;
                                let _ = owner.sync_checkpoint()?;
                            }
                            let _ = active_locator_tx.send_replace(None);
                            let Some(next_active) = admit_replacement(
                                offer.map(|o| *o),
                                &mut endpoint,
                                &mut owner,
                                &opener,
                                &mut intake,
                                &cancel,
                                reconcile_interval,
                                store_backoff,
                                &binding,
                                &active_locator_tx,
                                &mut scheduler,
                                sink,
                                #[cfg(test)]
                                probe.as_ref(),
                            )?
                            else {
                                return Ok(WorkerExit::Drained);
                            };
                            active = next_active;
                            switched = true;
                        }
                    }
                }
                ReaderTransition::Failing(reason) => {
                    sink.builder.seal()?;
                    if sink.builder.retained().is_none()
                        && !sink.unresolved(active.key, active.epoch)
                    {
                        let _ = owner.sync_checkpoint()?;
                        return Err(reason.clone().into());
                    }
                }
            }
        }
        if switched {
            continue;
        }
        // A drain never waits out a retry backoff to start another attempt.
        if let Some(attempt) = delivery.next_attempt(now)? {
            let mut command_error = None;
            endpoint.publish(attempt, |command| {
                if matches!(command, Command::Drain) {
                    scheduler.stop_source_reads();
                    delivery.begin_drain();
                    #[cfg(test)]
                    if let Some(probe) = &probe {
                        probe.drain_event(super::runtime_tests::DrainEvent::IntakeStopped);
                    }
                } else if let Command::Completion(data, ack) = command {
                    if let Err(e) = delivery.complete(&data, ack, worker_now()) {
                        command_error = Some(e);
                    }
                } else {
                    command_error = Some(super::delivery::DeliveryError::Invariant);
                }
            })?;
            if let Some(error) = command_error {
                return Err(error.into());
            }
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
        let accept_observations = matches!(active.transition, ReaderTransition::Normal)
            && !delivery.is_draining()
            && permission.memory;
        let next = deadline.into_iter().chain(delivery.next_deadline()).min();
        let next_input = match intake.wait(
            &mut endpoint,
            accept_observations,
            next,
            Some(&probe_wake.0),
        ) {
            Ok(WaitOutcome::Input(input)) => Ok(input),
            Ok(WaitOutcome::PausedChanged) => continue,
            Ok(WaitOutcome::ProbeReady) => {
                scheduler.probe_available();
                continue;
            }
            Err(error) => Err(error),
        };
        match next_input {
            Ok(Input::Command(Command::Sent(id, result))) => {
                delivery.sent(id, result, worker_now())?
            }
            Ok(Input::Command(Command::Completion(data, ack))) => {
                let _ = delivery.complete(&data, ack, worker_now())?;
            }
            #[cfg(test)]
            Ok(Input::Command(Command::Evict)) => {
                scheduler
                    .evict_for_test(active.key, delivery.builder())
                    .map_err(|e| format!("eviction failed: {e:?}"))?;
            }
            #[cfg(test)]
            Ok(Input::Command(Command::InjectPartialWrite(bytes))) => {
                owner.inject_write_failure_after(bytes);
            }
            #[cfg(test)]
            Ok(Input::Command(Command::CheckReopen(reply))) => {
                let _reservation = intake
                    .budget
                    .try_reserve()
                    .ok_or("unexpected reopen probe contention")?;
                let _ = reply.try_send(check_open().map(drop));
            }
            #[cfg(test)]
            Ok(Input::Command(Command::Inspect(reply))) => {
                let record = owner
                    .state()?
                    .get(&active.file_id)
                    .ok_or("missing checkpoint")?;
                let _ = reply.try_send((record.committed_offset, delivery.builder().frames));
            }
            Ok(Input::Command(Command::Drain)) => {
                scheduler.stop_source_reads();
                delivery.begin_drain();
                #[cfg(test)]
                if let Some(probe) = &probe {
                    probe.drain_event(super::runtime_tests::DrainEvent::IntakeStopped);
                }
            }
            Ok(Input::Deadline) => {}
            Ok(Input::Observation(offer)) => {
                if offer.source.locator == active.locator {
                    let _ = offer.reply.send(());
                } else {
                    // Pin the open rotated descriptor and wake it immediately to drain trailing bytes.
                    let _ = scheduler.pin(active.key);
                    scheduler.wake_reader(active.key);
                    active.transition = ReaderTransition::Rotating {
                        offer: Some(Box::new(offer)),
                        eof_since: None,
                        eof_confirmed: false,
                        terminal_framed: false,
                        lost_handle: false,
                    };
                }
            }
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => return Err(e.into()),
        }
    }
    if let ReaderTransition::Truncating {
        pending_probe: Some(pending),
    } = active.transition
    {
        pending.lease.release()?;
    }
    let _ = owner.sync_checkpoint()?;
    Ok(WorkerExit::Stopped)
}

#[allow(clippy::too_many_arguments)]
fn admit_replacement<O, C: Fn() -> Instant>(
    initial_offer: Option<Offer>,
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    owner: &mut IdentityOwner,
    opener: &Rc<RefCell<Scanner<PathPolicy>>>,
    intake: &mut Intake,
    cancel: &Cancellation,
    reconcile_interval: Duration,
    store_backoff: Duration,
    binding: &Rc<RefCell<Option<Source>>>,
    active_locator: &watch::Sender<Option<FileLocator>>,
    scheduler: &mut Scheduler<LinuxIo<O>>,
    sink: &mut Batcher<C>,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<Option<ActiveReader>, Failure>
where
    O: FnMut(
        ReaderKey,
        &mut dyn FnMut() -> bool,
    ) -> Result<SourceFile, super::scheduler::AccessFailure>,
{
    let Some((offer, seed)) = await_admission(
        endpoint,
        owner,
        opener,
        intake,
        cancel,
        reconcile_interval,
        store_backoff,
        Context::Replacement,
        initial_offer,
        #[cfg(test)]
        probe,
    )?
    else {
        let _ = owner.sync_checkpoint()?;
        return Ok(None);
    };
    let active = install_reader(offer, seed, binding, active_locator, owner, scheduler, sink)?;
    scheduler.resume_sink();
    Ok(Some(active))
}

fn install_reader<O, C: Fn() -> Instant>(
    offer: Offer,
    seed: ReaderSeed,
    binding: &Rc<RefCell<Option<Source>>>,
    active_locator: &watch::Sender<Option<FileLocator>>,
    owner: &IdentityOwner,
    scheduler: &mut Scheduler<LinuxIo<O>>,
    sink: &mut Batcher<C>,
) -> Result<ActiveReader, Failure>
where
    O: FnMut(
        ReaderKey,
        &mut dyn FnMut() -> bool,
    ) -> Result<SourceFile, super::scheduler::AccessFailure>,
{
    let locator = seed.lease.locator();
    let file_id = seed.file_id;
    let record = owner
        .state()?
        .get(&file_id)
        .ok_or("missing registered file")?;
    let epoch = record.file_epoch;
    let committed_offset = record.committed_offset;
    let framing_resume = record.framing_resume;
    let advisory_path = record.advisory_path.clone();
    *binding.borrow_mut() = Some(offer.source);
    let _ = active_locator.send_replace(Some(locator));
    let _ = offer.reply.send(());
    let key = scheduler
        .admit(seed)
        .map_err(|_| "reader admission failed")?;
    sink.register(
        key,
        file_id,
        epoch,
        committed_offset,
        framing_resume,
        &advisory_path,
    )?;
    Ok(ActiveReader {
        key,
        file_id,
        epoch,
        locator,
        transition: ReaderTransition::Normal,
    })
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
/// Returns `Ok(false)` if shutdown drain arrived while settling.
fn append_durable(
    owner: &mut IdentityOwner,
    operations: Vec<cp::Operation>,
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    backoff: Duration,
) -> Result<bool, Failure> {
    let mut result = owner.append_checkpoint(operations, Durability::Sync);
    let mut draining = false;
    while matches!(result, Err(IdentityError::PendingWrite(_))) {
        let retry_at = Instant::now()
            .checked_add(backoff)
            .ok_or("checkpoint retry deadline overflow")?;
        match endpoint.next_until(false, Some(retry_at))? {
            Input::Command(Command::Drain) => draining = true,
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
    Ok(!draining)
}

/// Between preparation, each bounded association step, and commit, service worker control.
#[allow(clippy::too_many_arguments)]
fn await_admission(
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    owner: &mut IdentityOwner,
    opener: &Rc<RefCell<Scanner<PathPolicy>>>,
    intake: &mut Intake,
    cancel: &Cancellation,
    reconcile_interval: Duration,
    store_backoff: Duration,
    context: Context,
    mut initial_offer: Option<Offer>,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<Option<(Offer, ReaderSeed)>, Failure> {
    let mut pending: Option<(Instant, Offer, Admission)> = None;
    loop {
        let allowed = !*intake.paused.borrow_and_update();
        #[cfg(test)]
        if let Some(p) = probe {
            p.observe_pause(!allowed);
        }
        if allowed
            && pending.is_none()
            && let Some(offer) = initial_offer.take()
        {
            let admission = prepare_offer(
                &offer,
                owner,
                opener,
                &intake.budget,
                cancel,
                context,
                #[cfg(test)]
                probe,
            )?;
            pending = Some((Instant::now(), offer, admission));
            continue;
        }
        let deadline = pending.as_ref().filter(|_| allowed).map(|(at, ..)| *at);
        let accept_observations = allowed && pending.is_none() && initial_offer.is_none();
        let WaitOutcome::Input(input) =
            intake.wait(endpoint, accept_observations, deadline, None)?
        else {
            continue;
        };
        match input {
            Input::Command(Command::Drain) => return Ok(None),
            Input::Command(_) => return Err("unexpected delivery command before admission".into()),
            Input::Observation(offer) => {
                let admission = prepare_offer(
                    &offer,
                    owner,
                    opener,
                    &intake.budget,
                    cancel,
                    context,
                    #[cfg(test)]
                    probe,
                )?;
                pending = Some((Instant::now(), offer, admission));
            }
            Input::Deadline => {
                let (_, offer, admission) = pending.take().ok_or("missing pending admission")?;
                match admission {
                    Admission::Scanning(mut scan) if !scan.is_complete() => {
                        let _ = owner.advance_association(&mut scan, || cancel.is_cancelled())?;
                        #[cfg(test)]
                        if !scan.is_complete()
                            && let Some(probe) = probe
                        {
                            probe.before_admission();
                        }
                        pending = Some((Instant::now(), offer, Admission::Scanning(scan)));
                    }
                    Admission::Scanning(scan) => {
                        let next = classify_admission_open(owner.finish_prepare(
                            scan,
                            &intake.budget,
                            SystemTime::now(),
                            || {
                                let mut guard = opener.borrow_mut();
                                offer.source.open(&mut guard, cancel)
                            },
                            || cancel.is_cancelled(),
                        ))?;
                        // A busy verification probe returns the completed cursor and its lease.
                        // Wait for the next retry or control message without rescanning the table.
                        let now = Instant::now();
                        let at = if matches!(next, Admission::Scanning(_)) {
                            now.checked_add(reconcile_interval)
                                .ok_or("admission probe retry deadline overflow")?
                        } else {
                            now
                        };
                        pending = Some((at, offer, next));
                    }
                    Admission::Ready(plan) => {
                        let seed = commit_registration(
                            owner,
                            plan,
                            endpoint,
                            store_backoff,
                            #[cfg(test)]
                            probe,
                        )?;
                        return Ok(seed.map(|seed| (offer, seed)));
                    }
                    Admission::Ignored | Admission::Deferred => {
                        let _ = offer.reply.send(());
                        #[cfg(test)]
                        if let Some(probe) = probe {
                            probe.rescan_requested();
                        }
                    }
                    other => return Err(format!("file admission: {other:?}").into()),
                }
            }
        }
    }
}

fn prepare_offer(
    offer: &Offer,
    owner: &mut IdentityOwner,
    opener: &Rc<RefCell<Scanner<PathPolicy>>>,
    budget: &ProbeBudget,
    cancel: &Cancellation,
    context: Context,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<Admission, IdentityError> {
    #[cfg(test)]
    if let Some(probe) = probe {
        probe.before_admission();
    }
    let source = &offer.source;
    let candidate = Candidate {
        path: &source.path,
        locator: source.locator,
        size: source.size,
        fingerprint: &source.fingerprint,
        context,
    };
    classify_admission_open(owner.prepare(
        candidate,
        budget,
        SystemTime::now(),
        || {
            let mut guard = opener.borrow_mut();
            source.open(&mut guard, cancel)
        },
        || cancel.is_cancelled(),
    ))
}

/// Commit once. A pending registration and its lease remain with this owner until resolution.
fn commit_registration(
    owner: &mut IdentityOwner,
    plan: super::identity::PreparedAdmission,
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    backoff: Duration,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<Option<ReaderSeed>, Failure> {
    let mut result = owner.commit(plan);
    let mut draining = false;
    while matches!(result, Err(IdentityError::PendingWrite(_))) {
        let retry_at = Instant::now()
            .checked_add(backoff)
            .ok_or("registration retry deadline overflow")?;
        #[cfg(test)]
        if let Some(probe) = probe {
            probe.pending_registration();
        }
        match endpoint.next_until(false, Some(retry_at))? {
            // Settle the outstanding WAL operation, but do not start its reader.
            Input::Command(Command::Drain) => draining = true,
            Input::Deadline => {}
            _ => return Err("unexpected input while resolving registration".into()),
        }
        result = owner.resolve_pending().and_then(|resolved| {
            let [admission] = resolved
                .admissions
                .try_into()
                .map_err(|_| IdentityError::StalePlan)?;
            Ok(admission)
        });
    }
    let CommittedAdmission::Reader(seed) = result? else {
        return Err("file quarantined".into());
    };
    Ok((!draining).then_some(seed))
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
        cancel.clone(),
        cancel.clone(),
    );
    let (_pause, paused) = watch::channel(false);
    let (_active_tx, active_rx) = watch::channel(None);
    let intake = Intake { budget, paused };
    std::thread::scope(|scope| {
        let stop = cancel.clone();
        let path = &file;
        let _worker = scope.spawn(move || {
            discover(
                scanner,
                active_rx,
                out,
                intake,
                stop,
                Duration::from_secs(1),
                0,
                path,
            )
        });
        let received = input.next_until(true, Some(Instant::now() + Duration::from_secs(60)));
        let _ = cancel.cancel();
        let Input::Observation(offer) = received.unwrap() else {
            panic!("expected verified literal file");
        };
        assert_eq!(
            offer.source.locator,
            FileLocator::from_metadata(&std::fs::metadata(&file).unwrap())
        );
        assert_eq!(offer.source.fingerprint, b"hello\n");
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
    let source = lookup_literal(&mut scanner, &ProbeBudget::default(), &cancel, &file).unwrap();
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
    let source = lookup_literal(&mut scanner, &budget, &cancel, &file).unwrap();
    fs::rename(&file, real.join("original")).unwrap();
    symlink("original", &file).unwrap();
    assert!(lookup_literal(&mut scanner, &budget, &cancel, &file).is_err());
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
        .join("a".repeat(super::discovery::ScanLimits::default().path_bytes));
    assert!(matches!(
        lookup_literal(
            &mut scanner,
            &budget,
            &cancel,
            std::path::Path::new("app.log")
        ),
        Err((ScanReason::Policy, None))
    ));
    assert!(matches!(
        lookup_literal(&mut scanner, &budget, &cancel, &overlong),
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
    let source = lookup_literal(&mut scanner, &ProbeBudget::default(), &cancel, &file).unwrap();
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
