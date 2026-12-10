// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::PathPolicy,
    delivery::{Attempt, CheckpointOutcome, Correlation, Delivery, SendOutcome},
    discovery::{Observation, ProbeBudget, ScanReason, Scanner, VerificationError},
    identity::{
        Admission, Candidate, CommittedAdmission, IdentityError, IdentityOwner, ReaderSeed,
        decision::Context, lease::LeaseRegistry,
    },
    scheduler::{Permission, Reason, Scheduler, batch::Batcher, io::LinuxIo},
    source::{FileAccessError, FileLocator, PinnedSource, SourceFile, SymlinkPolicy},
    startup::WorkerInputs,
    workers::{Cancellation, Discovery, Input, Publish, ReadCheckpoint},
};
use otel_arrow_dfe_engine::control::CallData;
use std::{
    ffi::CString,
    fs::File,
    os::unix::ffi::OsStrExt,
    path::PathBuf,
    sync::Arc,
    task::Waker,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;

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
    InspectRetained(flume::Sender<Vec<usize>>),
    #[cfg(test)]
    CheckReopen(flume::Sender<Result<(), FileAccessError>>),
    #[cfg(test)]
    Evict,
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

    fn pin(&self, cancel: &Cancellation) -> Result<PinnedSource, FileAccessError> {
        let parent = self.path.parent().ok_or(FileAccessError::InvalidName)?;
        let name = CString::new(
            self.path
                .file_name()
                .ok_or(FileAccessError::InvalidName)?
                .as_bytes(),
        )
        .map_err(|_| FileAccessError::InvalidName)?;
        use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat2};
        // The lexical root may be an alias. Check that it still names the
        // discovered directory, then pin the verified physical parent without
        // following any replacement symlink. Open the leaf relative to that fd.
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
        PinnedSource::open_at(
            &directory,
            &name,
            SymlinkPolicy::Reject,
            Some(self.locator),
            || cancel.is_cancelled(),
        )
    }
}

enum AdmissionReply {
    Rescan(Box<Scanner<PathPolicy>>),
    Committed,
}

pub(super) struct Offer {
    source: Source,
    scanner: Box<Scanner<PathPolicy>>,
    reply: oneshot::Sender<AdmissionReply>,
}

/// Latest source-read permission shared by discovery and admission/scheduling.
#[derive(Clone)]
pub(super) struct Intake {
    pub(super) budget: Arc<ProbeBudget>,
    pub(super) paused: tokio::sync::watch::Receiver<bool>,
}

impl Intake {
    /// A pressure transition wakes an idle worker even if it has no read deadline.
    fn wait(
        &mut self,
        endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
        observations: bool,
        deadline: Option<Instant>,
    ) -> Result<Option<Input<Offer, Command>>, super::workers::ChannelError> {
        futures::executor::block_on(async {
            tokio::select! {
                biased;
                changed = self.paused.changed() => {
                    changed.map_err(|_| super::workers::ChannelError::Cancelled)?;
                    Ok(None)
                }
                input = endpoint.wait_until(observations, deadline) => input.map(Some),
            }
        })
    }
}

pub(super) fn discover(
    scanner: Scanner<PathPolicy>,
    channels: Discovery<Offer>,
    mut intake: Intake,
    cancel: Cancellation,
    interval: Duration,
    jitter: u8,
    file: &std::path::Path,
) {
    let mut scanner = Box::new(scanner);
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
            let (reply, result) = oneshot::channel();
            if let Err(error) = channels.observe(Offer {
                source,
                scanner,
                reply,
            }) {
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
            let decision = futures::executor::block_on(async {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    result = result => result.ok(),
                }
            });
            match decision {
                Some(AdmissionReply::Committed) => {
                    // Returning from either worker cancels its sibling.
                    futures::executor::block_on(cancel.cancelled());
                    return;
                }
                Some(AdmissionReply::Rescan(returned)) => scanner = returned,
                None => return,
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

pub(super) type ScannerSetup = (Scanner<PathPolicy>, Duration, u8);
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
    let batcher = Batcher::new(&settings, worker_now, || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
            .min(u64::MAX.into()) as u64
    });
    let mut delivery = Delivery::new(batcher, &settings)?;
    let binding =
        std::cell::OnceCell::<(Source, std::cell::RefCell<Box<Scanner<PathPolicy>>>)>::new();
    let open = || {
        let (source, scanner) = binding.get().ok_or(FileAccessError::InvalidName)?;
        source.open(&mut scanner.borrow_mut(), &cancel)
    };
    let io = LinuxIo(|_, _: &mut dyn FnMut() -> bool| open().map_err(Into::into));
    let mut scheduler = Scheduler::from_inputs(
        io,
        &settings,
        SCHEDULER_STEPS_PER_TURN,
        Arc::clone(&intake.budget),
        worker_now(),
    )
    .map_err(|e| format!("scheduler setup: {e:?}"))?;
    let reconcile_interval = settings.settings().discovery.reconcile_interval;
    scanner_tx
        .send((
            scanner,
            reconcile_interval,
            u8::try_from(settings.settings().discovery.reconcile_jitter_percent)?,
        ))
        .map_err(|_| "discovery worker stopped")?;
    ready.send(()).map_err(|_| "receiver stopped")?;
    let Some((offer, seed)) = await_admission(
        &mut endpoint,
        &mut owner,
        &mut intake,
        &cancel,
        reconcile_interval,
        settings.settings().retry.max_backoff,
        #[cfg(test)]
        probe.as_ref(),
    )?
    else {
        return Ok(WorkerExit::Drained);
    };
    let _ = binding.get_or_init(|| (offer.source, std::cell::RefCell::new(offer.scanner)));
    let _ = offer.reply.send(AdmissionReply::Committed);
    #[cfg(test)]
    {
        endpoint.test_clock = probe
            .as_ref()
            .and_then(|p| p.sync_clock.as_ref())
            .map(|clock| clock.now.clone());
    }
    let id = seed.file_id;
    let record = owner.state()?.get(&id).ok_or("missing registered file")?;
    let key = scheduler
        .admit(seed)
        .map_err(|_| "reader admission failed")?;
    delivery
        .builder_mut(worker_now())
        .ok_or("batcher unavailable")?
        .register(
            key,
            id,
            record.file_epoch,
            record.committed_offset,
            record.framing_resume,
            &record.advisory_path,
        )?;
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
        while !cancel.is_cancelled()
            && let CheckpointOutcome::Applied(_) = delivery.checkpoint(&mut owner, now)?
        {
            scheduler
                .observe_applied(key, owner.state()?.get(&id).ok_or("missing checkpoint")?)
                .map_err(|e| format!("apply progress: {e:?}"))?;
            #[cfg(test)]
            if let Some(probe) = &probe {
                probe.applied(
                    owner
                        .state()?
                        .get(&id)
                        .ok_or("missing checkpoint")?
                        .committed_offset,
                );
            }
            scheduler.resume_sink();
        }
        let mut deadline = None;
        let draining = delivery.is_draining();
        if let Some(sink) = delivery.builder_mut(now) {
            let turn = scheduler.turn(now, permission, sink, Waker::noop(), || {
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
            deadline = match turn.reason {
                Reason::Progress | Reason::Eof => Some(now),
                Reason::Idle | Reason::Paused | Reason::Retry(_) | Reason::OpenBackoff => {
                    scheduler.next_deadline(permission, sink)
                }
                Reason::Cancelled => break,
                other => return Err(format!("stable file reader stopped: {other:?}").into()),
            };
        }
        // A drain never waits out a retry backoff to start another attempt.
        let mut handled_command = false;
        while let Some(attempt) = delivery.next_attempt(now)? {
            let mut pending = attempt;
            loop {
                match endpoint.publish_until(pending, None)? {
                    Publish::Sent => break,
                    Publish::Command { batch, command } => {
                        handled_command = true;
                        apply_command(
                            command,
                            &mut delivery,
                            &mut scheduler,
                            worker_now(),
                            #[cfg(test)]
                            &owner,
                            #[cfg(test)]
                            id,
                            #[cfg(test)]
                            key,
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
                        pending = batch;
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
        let next = deadline.into_iter().chain(delivery.next_deadline()).min();
        let next_input = match intake.wait(&mut endpoint, false, next) {
            Ok(Some(input)) => Ok(input),
            Ok(None) => continue,
            Err(error) => Err(error),
        };
        match next_input {
            Ok(Input::Command(command)) => apply_command(
                command,
                &mut delivery,
                &mut scheduler,
                worker_now(),
                #[cfg(test)]
                &owner,
                #[cfg(test)]
                id,
                #[cfg(test)]
                key,
                #[cfg(test)]
                &intake,
                #[cfg(test)]
                &open,
                #[cfg(test)]
                probe.as_ref(),
            )?,
            Ok(Input::Deadline) => {}
            Ok(Input::Observation(_)) => unreachable!("intake is disabled"),
            Err(_) if cancel.is_cancelled() => break,
            Err(e) => return Err(e.into()),
        }
    }
    let _ = owner.sync_checkpoint()?;
    Ok(WorkerExit::Stopped)
}

#[allow(clippy::too_many_arguments)]
fn apply_command<I, C>(
    command: Command,
    delivery: &mut Delivery<Batcher<C>>,
    scheduler: &mut Scheduler<I>,
    now: Instant,
    #[cfg(test)] owner: &IdentityOwner,
    #[cfg(test)] id: otel_arrow_dfe_filelog_checkpoint::FileId,
    #[cfg(test)] key: super::scheduler::ReaderKey,
    #[cfg(test)] intake: &Intake,
    #[cfg(test)] open: &impl Fn() -> Result<SourceFile, FileAccessError>,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<(), Failure>
where
    I: super::scheduler::ReaderIo,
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
            scheduler
                .evict_for_test(key, delivery.builder())
                .map_err(|e| format!("eviction failed: {e:?}"))?;
        }
        #[cfg(test)]
        Command::CheckReopen(reply) => {
            let _reservation = intake
                .budget
                .try_reserve()
                .ok_or("unexpected reopen probe contention")?;
            let _ = reply.try_send(open().map(drop));
        }
        #[cfg(test)]
        Command::Inspect(reply) => {
            let record = owner.state()?.get(&id).ok_or("missing checkpoint")?;
            let _ = reply.try_send((record.committed_offset, delivery.builder().frames));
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
            scheduler.stop_source_reads();
            delivery.begin_drain();
            #[cfg(test)]
            if let Some(probe) = probe {
                probe.drain_event(super::runtime_tests::DrainEvent::IntakeStopped);
            }
        }
    }
    Ok(())
}

/// Between preparation, each bounded association step, and commit, service worker control.
fn await_admission(
    endpoint: &mut ReadCheckpoint<Offer, Attempt, Command>,
    owner: &mut IdentityOwner,
    intake: &mut Intake,
    cancel: &Cancellation,
    reconcile_interval: Duration,
    store_backoff: Duration,
    #[cfg(test)] probe: Option<&super::runtime_tests::Probe>,
) -> Result<Option<(Offer, ReaderSeed)>, Failure> {
    let mut pending: Option<(Instant, Offer, Admission)> = None;
    loop {
        let allowed = !*intake.paused.borrow_and_update();
        #[cfg(test)]
        if let Some(p) = probe {
            p.observe_pause(!allowed);
        }
        let deadline = pending.as_ref().filter(|_| allowed).map(|(at, ..)| *at);
        let Some(input) = intake.wait(endpoint, allowed && pending.is_none(), deadline)? else {
            continue;
        };
        match input {
            Input::Command(Command::Drain) => return Ok(None),
            Input::Command(_) => return Err("unexpected delivery command before admission".into()),
            Input::Observation(mut offer) => {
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
                    context: Context::Unrelated,
                };
                let admission = classify_admission_open(owner.prepare(
                    candidate,
                    &intake.budget,
                    SystemTime::now(),
                    || source.open(&mut offer.scanner, cancel),
                    || cancel.is_cancelled(),
                ))?;
                pending = Some((Instant::now(), offer, admission));
            }
            Input::Deadline => {
                let (_, mut offer, admission) =
                    pending.take().ok_or("missing pending admission")?;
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
                            || offer.source.open(&mut offer.scanner, cancel),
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
                        let _ = offer.reply.send(AdmissionReply::Rescan(offer.scanner));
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
        std::num::NonZeroUsize::MIN,
        cancel.clone(),
        cancel.clone(),
    );
    let (_pause, paused) = tokio::sync::watch::channel(false);
    let intake = Intake { budget, paused };
    std::thread::scope(|scope| {
        let stop = cancel.clone();
        let path = &file;
        let _worker = scope
            .spawn(move || discover(scanner, out, intake, stop, Duration::from_secs(1), 0, path));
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
