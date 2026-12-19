// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Synchronous reader scheduling. See `../docs/scheduling.md`.
//!
//! `IdentityOwner` supplies readers after committed admission or validated recovery.
//! No method writes checkpoints or authorizes lifecycle transitions.

use super::discovery::{ProbeBudget, ReaderProbeRequest};
use super::identity::{ReaderSeed, lease::LeaseGuard};
use otel_arrow_dfe_filelog_checkpoint::{self as cp, CommittedFrontierGuard};
use std::collections::{BTreeSet, VecDeque};
use std::ops::Bound::{Excluded, Unbounded};
use std::sync::Arc;
use std::task::Waker;
use std::time::{Duration, Instant};

pub(crate) mod batch;
#[cfg(test)]
use batch::Rejected;
pub(crate) use batch::{BatchSink, Flow, Output};
mod disappearance;
pub(crate) use disappearance::Disappearance;
mod framing;
pub(crate) mod io;
use framing::Partial;
pub(crate) use framing::{Frame, FramingConfig, FramingFailure};
pub(crate) use io::{AccessFailure, ReaderIo};
use io::{Evidence, Validation};

/// Opaque worker-local (slot, generation), not a durable file identity.
/// Keys must not cross scheduler instances.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialOrd, PartialEq)]
pub(crate) struct ReaderKey(u64, u64);

/// Retired reader state returned by `Scheduler::discard_for_reset` so the worker can
/// probe the replacement stream and carry disappearance evidence into the reset generation.
pub(crate) struct DiscardedReader<H> {
    pub lease: LeaseGuard,
    pub handle: Option<H>,
    pub disappearance: Disappearance,
}

/// Independent authority from composition. Clearing one cause cannot clear others.
#[derive(Clone, Copy, Default)]
pub(crate) struct Permission {
    pub read: bool,
    pub process: bool,
    pub memory: bool,
}
impl Permission {
    fn allowed(self) -> bool {
        self.read && self.process && self.memory
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Transition {
    Replaced,
    Shrunk,
    Changed,
    Ineligible,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Fault {
    Configuration,
    DeadlineOverflow,
    Accounting,
    SinkRejected,
    SourceContract,
}
#[derive(Debug)]
pub(crate) enum Reason {
    Progress,
    Idle,
    Paused,
    Cancelled,
    Capacity,
    Descriptors,
    Probe,
    Eof,
    OpenBackoff,
    Retry(std::io::Error),
    Transition(Transition),
    Framing(FramingFailure),
    Source(super::source::FileAccessError),
    Terminal(Fault),
}
#[derive(Debug)]
pub(crate) struct Turn {
    pub key: Option<ReaderKey>,
    pub bytes: usize,
    pub steps: usize,
    pub reason: Reason,
    accepted_output: bool,
}

struct Limits {
    readers: usize,
    descriptors: usize,
    read_bytes: usize,
    steps: usize,
    partial_bytes: usize,
    eof_interval: Duration,
    force_flush_period: Duration,
}

#[derive(Clone, Debug)]
pub(crate) struct Window {
    end: u64,
    data: [u8; 64],
}
impl Window {
    fn empty() -> Self {
        Self {
            end: 0,
            data: [0; 64],
        }
    }
    fn bytes(&self) -> &[u8] {
        &self.data[..self.end.min(64) as usize]
    }
    fn append(&mut self, bytes: &[u8]) -> Result<(), Fault> {
        let end = self
            .end
            .checked_add(bytes.len() as u64)
            .ok_or(Fault::SourceContract)?;
        if bytes.len() >= 64 {
            self.data.copy_from_slice(&bytes[bytes.len() - 64..]);
        } else {
            let old = self.bytes().len();
            let keep = old.min(64 - bytes.len());
            self.data.copy_within(old - keep..old, 0);
            self.data[keep..keep + bytes.len()].copy_from_slice(bytes);
        }
        self.end = end;
        Ok(())
    }
    fn guard(&self) -> CommittedFrontierGuard {
        CommittedFrontierGuard::compute(self.end, self.bytes()).expect("exact frontier window")
    }
    fn checkpoint_window(&self) -> cp::CommittedFrontierWindow {
        cp::CommittedFrontierWindow::new(self.end, self.bytes()).expect("exact frontier window")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadState {
    Running,
    AwaitingDiscovery,
    Halted,
}

struct Reader<H> {
    file_id: cp::FileId,
    resume: cp::FramingResume,
    key: ReaderKey,
    epoch: u32,
    evidence: Evidence,
    handle: Option<H>,
    disappearance: Disappearance,
    validation: Option<Validation>,
    partial: Option<Partial>,
    window: Window,
    initial: bool,
    needs_input: bool,
    check_size: bool,
    service: u64,
    record_start: u64,
    failures: u8,
    last_service: u64,
    pinned: bool,
    read_state: ReadState,
    // A completed probe handoff is waiting for its first partial-state slot.
    awaiting_slot_after_open: bool,
    // Most recent source read activity while partial framing state is pending.
    last_activity: Option<Instant>,
    // EOF-gated idle flush deadline derived from last_activity + force_flush_period.
    idle_deadline: Option<Instant>,
    // Active explicit partial completion triggered by idle deadline expiry at EOF.
    idle_completing: bool,
    lease: LeaseGuard,
}

impl<H> Reader<H> {
    fn owns_active_record(&self, record: &cp::SnapshotRecord) -> bool {
        let locator = self.lease.locator();
        record.file_id == self.file_id
            && record.file_epoch == self.epoch
            && record.lifecycle_state == cp::LifecycleState::Active
            && record.locator
                == (cp::Locator::PosixDevIno {
                    dev: locator.device,
                    ino: locator.inode,
                })
    }
}

pub(crate) struct Scheduler<I: ReaderIo> {
    io: I,
    limits: Limits,
    framing: FramingConfig,
    matcher: Option<super::multiline_pattern::BoundaryMatcher>,
    readers: Vec<Option<Reader<I::Handle>>>,
    // Vacant slots carry their next generation. Exhausted generations are never reused.
    free: Vec<ReaderKey>,
    ready: VecDeque<usize>,
    waiting: VecDeque<usize>,
    blocked: VecDeque<usize>,
    probe_deferred: VecDeque<usize>,
    reactivate: usize,
    deadlines: BTreeSet<(Instant, usize)>,
    resident: BTreeSet<(u64, usize)>,
    clock: u64,
    monotonic_clock: Box<dyn Fn() -> Instant>,
    slots: usize,
    grants: BTreeSet<usize>,
    slot_bytes: usize,
    buffer: Vec<u8>,
    probe_budget: Arc<ProbeBudget>,
    probe_waiter: Option<(usize, ReaderProbeRequest)>,
    probe_ready: bool,
    fingerprint_offset: u64,
    // An eviction walk can yield to worker control without rescanning protected
    // prefixes. No reader is serviced until this bounded walk completes.
    selecting: Option<(usize, Option<(u64, usize)>)>,
    open_retry: Option<(Instant, u8)>,
    drain_cursor: Option<usize>,
    sink_stopped: bool,
    rejected: Option<Output>,
    terminal: Option<Fault>,
    #[cfg(test)]
    partial_creations: usize,
}

/// A refusal leaves reader ownership and batch registration intact.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum LifecycleRefusal {
    UnknownReader,
    NotResident,
    UnvalidatedHandle,
    NoClosedHandleAbsence,
    BindingNotInstalled,
    PendingDelivery,
    Pinned,
    Unfinished,
    RejectedOutput,
    UnappliedProgress,
    Stopped,
    Batch(super::batch::BatchError),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SeedRefusal {
    Capacity,
    InvalidSeed,
    Stopped,
}

#[derive(Debug)]
pub(crate) struct RejectedSeed {
    pub reason: SeedRefusal,
    pub seed: ReaderSeed,
}

impl<I: ReaderIo> Scheduler<I> {
    /// Build on the blocking worker from the same validated inputs as `IdentityOwner`.
    pub(crate) fn from_inputs(
        io: I,
        inputs: &super::config::ValidatedInputs,
        steps: usize,
        probe_budget: Arc<ProbeBudget>,
        now: Instant,
    ) -> Result<Self, Fault> {
        let config = inputs.settings();
        let framing = match inputs.grouping() {
            Some(mode) => FramingConfig::Multiline(
                super::multiline::MultilineConfig {
                    line: inputs.line(),
                    max_lines: config.framing.max_multiline_lines,
                    mode,
                },
                inputs.boundary().ok_or(Fault::Configuration)?.clone(),
            ),
            None => FramingConfig::Line(inputs.line()),
        };
        let limits = Limits {
            readers: usize::try_from(config.limits.max_tracked_files)
                .map_err(|_| Fault::Configuration)?,
            descriptors: usize::try_from(config.limits.max_open_files)
                .map_err(|_| Fault::Configuration)?,
            read_bytes: usize::try_from(config.limits.max_read_bytes_per_turn)
                .map_err(|_| Fault::Configuration)?,
            steps,
            partial_bytes: usize::try_from(config.limits.max_partial_state_bytes)
                .map_err(|_| Fault::Configuration)?,
            eof_interval: config.reader.eof_reprobe_interval,
            force_flush_period: config.framing.force_flush_period,
        };
        let mut scheduler = Self::new(io, limits, framing, probe_budget, now)?;
        scheduler.fingerprint_offset = config.identity.ignored_header_bytes;
        Ok(scheduler)
    }

    /// Consume the actual committed admission capability, retaining its lease.
    /// Refusal returns the intact seed; it does not release ownership or admit
    /// a replacement identity. No source open or checkpoint write occurs here.
    #[allow(clippy::result_large_err)]
    pub(crate) fn admit(&mut self, seed: ReaderSeed) -> Result<ReaderKey, RejectedSeed> {
        self.admit_with_handle(seed, None, None, false)
    }

    /// Consume a committed admission capability, optionally preserving an already
    /// validated open descriptor along with its disappearance evidence and rotation pin
    /// (for example across an `on_truncate: read_new` reset so the reader keeps its
    /// open rotated handle and cannot be evicted before finalization).
    #[allow(clippy::result_large_err)]
    pub(crate) fn admit_with_handle(
        &mut self,
        seed: ReaderSeed,
        handle: Option<I::Handle>,
        disappearance: Option<Disappearance>,
        pinned: bool,
    ) -> Result<ReaderKey, RejectedSeed> {
        use super::identity::decision::{Anchor, Decision};
        let decision_ok = match seed.decision {
            Decision::Resume(id) => id == seed.file_id,
            Decision::Register {
                anchor: Anchor::Beginning | Anchor::End,
                ..
            } => true,
            _ => false,
        };
        let refusal = if self.terminal.is_some() {
            Some(SeedRefusal::Stopped)
        } else if self.free.is_empty() && self.readers.len() == self.limits.readers {
            Some(SeedRefusal::Capacity)
        } else if !decision_ok || seed.frontier.end_offset() != seed.offset {
            Some(SeedRefusal::InvalidSeed)
        } else {
            None
        };
        if let Some(reason) = refusal {
            return Err(RejectedSeed { reason, seed });
        }
        let key = self.free.pop().unwrap_or_else(|| {
            let key = ReaderKey(self.readers.len() as u64, 0);
            self.readers.push(None);
            key
        });
        let id = key.0 as usize;
        let locator = seed.lease.locator();
        let mut window = Window::empty();
        window.end = seed.offset;
        window.data[..seed.frontier.bytes().len()].copy_from_slice(seed.frontier.bytes());
        let evidence = Evidence {
            locator,
            fingerprint: seed.fingerprint,
            fingerprint_offset: self.fingerprint_offset,
            applied_offset: seed.offset,
            resume_end: match seed.resume {
                cp::FramingResume::Continuation {
                    record_end_offset, ..
                } => record_end_offset,
                _ => 0,
            },
            applied_guard: window.guard(),
        };
        // Only retain the preserved handle when a descriptor slot and clock tick are available.
        let preserved = handle
            .filter(|_| self.resident.len() < self.limits.descriptors && self.clock < u64::MAX);
        let disappearance = match disappearance {
            Some(carried) => carried.into_reset_generation(preserved.as_ref().map(|_| locator)),
            None => {
                let mut fresh = Disappearance::default();
                if preserved.is_some() {
                    fresh.validated_locator = Some(locator);
                }
                fresh
            }
        };
        let mut last_service = 0;
        if preserved.is_some() {
            self.clock += 1;
            last_service = self.clock;
            let _ = self.resident.insert((last_service, id));
        }
        let pinned = preserved.is_some() && (pinned || disappearance.is_missing());
        self.readers[id] = Some(Reader {
            key,
            file_id: seed.file_id,
            epoch: seed.epoch,
            resume: seed.resume,
            evidence,
            handle: preserved,
            disappearance,
            validation: None,
            partial: None,
            window,
            initial: seed.offset == 0,
            needs_input: false,
            check_size: false,
            service: 0,
            record_start: seed.offset,
            failures: 0,
            last_service,
            pinned,
            read_state: ReadState::Running,
            awaiting_slot_after_open: false,
            last_activity: None,
            idle_deadline: None,
            idle_completing: false,
            lease: seed.lease,
        });
        self.ready.push_back(id);
        Ok(key)
    }

    /// Forward all ordered evidence, including failures from an unfinished pass.
    pub(crate) fn disappearance(&mut self, key: ReaderKey) -> Option<&mut Disappearance> {
        let reader = self
            .readers
            .get_mut(usize::try_from(key.0).ok()?)?
            .as_mut()?;
        (self.terminal.is_none() && reader.key == key && reader.read_state != ReadState::Halted)
            .then_some(&mut reader.disappearance)
    }

    /// Refresh cached evidence from authoritative applied state after the owner
    /// authorizes progress. This does not apply or persist a checkpoint.
    pub(crate) fn observe_applied(
        &mut self,
        key: ReaderKey,
        record: &cp::SnapshotRecord,
    ) -> Result<(), Fault> {
        let r = self
            .readers
            .get_mut(key.0 as usize)
            .and_then(Option::as_mut)
            .filter(|reader| reader.key == key)
            .ok_or(Fault::SourceContract)?;
        if !r.owns_active_record(record)
            || record.committed_offset < r.evidence.applied_offset
            || record.committed_offset > r.window.end
        {
            return Err(Fault::SourceContract);
        }
        if r.validation.is_some()
            && (r.evidence.applied_offset != record.committed_offset
                || r.evidence.applied_guard != record.committed_frontier_guard)
        {
            r.validation = Some(Validation::default());
        }
        r.evidence.applied_offset = record.committed_offset;
        r.evidence.applied_guard = record.committed_frontier_guard;
        Ok(())
    }

    /// Returns whether a live reader's descriptor is currently lifecycle-pinned.
    pub(crate) fn is_pinned(&self, key: ReaderKey) -> bool {
        self.readers
            .get(key.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|reader| reader.key == key && reader.pinned)
    }

    /// Protect a validated descriptor from eviction; this does not stop reads.
    pub(crate) fn pin(&mut self, key: ReaderKey) -> Result<(), LifecycleRefusal> {
        let reader = self.reader_mut(key)?;
        if reader.handle.is_none() {
            return Err(LifecycleRefusal::NotResident);
        }
        if reader.disappearance.validated_locator.is_none() {
            return Err(LifecycleRefusal::UnvalidatedHandle);
        }
        reader.pinned = true;
        Ok(())
    }

    /// Remove only the lifecycle pin, preserving all other eviction vetoes.
    pub(crate) fn unpin(&mut self, key: ReaderKey) -> Result<(), LifecycleRefusal> {
        let reader = self.reader_mut(key)?;
        if !reader.pinned {
            return Ok(());
        }
        reader.pinned = false;
        let position = (reader.last_service, key.0 as usize);
        // The scan resumes strictly after its last examined resident.
        if let Some((_, after)) = self.selecting.as_mut()
            && after.is_some_and(|last| position <= last)
        {
            *after = None;
        }
        self.resources_changed();
        Ok(())
    }

    fn reader_mut(&mut self, key: ReaderKey) -> Result<&mut Reader<I::Handle>, LifecycleRefusal> {
        self.readers
            .get_mut(key.0 as usize)
            .and_then(Option::as_mut)
            .filter(|reader| reader.key == key)
            .ok_or(LifecycleRefusal::UnknownReader)
    }

    /// Retire both worker-local registrations after composition stops reads,
    /// resolves delivery and observes applied progress. Refusal changes neither.
    /// The returned lease still excludes competing admission: composition owns
    /// any identity transition and explicit lease release. No checkpoint is written.
    pub(crate) fn retire<C: Fn() -> Instant>(
        &mut self,
        key: ReaderKey,
        sink: &mut batch::Batcher<C>,
    ) -> Result<LeaseGuard, LifecycleRefusal> {
        let reader = self.removable_reader(key)?;
        if reader.resume != cp::FramingResume::Clean
            || reader.partial.as_ref().is_some_and(Partial::unfinished)
        {
            return Err(LifecycleRefusal::Unfinished);
        }
        if reader.window.end != reader.evidence.applied_offset
            || reader.window.guard() != reader.evidence.applied_guard
        {
            return Err(LifecycleRefusal::UnappliedProgress);
        }
        self.remove_reader(key, sink, cp::FramingResume::Clean)
    }

    /// Unregister a reader after all open, retained, and carry-over progress has been
    /// applied, discarding any speculative unfinished partial state (for example on
    /// `on_truncate: read_new` reset). Returns the held lease and any resident handle
    /// for replacement evidence probing.
    pub(crate) fn discard_for_reset<C: Fn() -> Instant>(
        &mut self,
        key: ReaderKey,
        sink: &mut batch::Batcher<C>,
        applied_resume: cp::FramingResume,
    ) -> Result<DiscardedReader<I::Handle>, LifecycleRefusal> {
        let _ = self.removable_reader(key)?;
        self.remove_reader_with_handle(key, sink, applied_resume)
    }

    /// Move a running reader parked on a timer back to the ready queue immediately.
    pub(crate) fn wake_reader(&mut self, key: ReaderKey) {
        let Some(reader) = self
            .readers
            .get(key.0 as usize)
            .and_then(Option::as_ref)
            .filter(|reader| reader.key == key && reader.read_state == ReadState::Running)
        else {
            return;
        };
        let id = reader.key.0 as usize;
        let before = self.deadlines.len();
        self.deadlines.retain(|(_, entry)| *entry != id);
        if self.deadlines.len() != before && !self.ready.contains(&id) {
            self.ready.push_front(id);
        }
    }

    /// Freeze a validated resident reader at the permanent-EOF cancellation cutoff so
    /// no later source read or discovery update can alter its terminal frontier before
    /// D17 framing and retirement complete.
    pub(crate) fn halt_for_finalization(&mut self, key: ReaderKey) -> Result<(), LifecycleRefusal> {
        if self.terminal.is_some() {
            return Err(LifecycleRefusal::Stopped);
        }
        let reader = self.reader_mut(key)?;
        if reader.handle.is_none() {
            return Err(LifecycleRefusal::NotResident);
        }
        if reader.disappearance.validated_locator.is_none() {
            return Err(LifecycleRefusal::UnvalidatedHandle);
        }
        reader.read_state = ReadState::Halted;
        reader.idle_completing = false;
        reader.idle_deadline = None;
        let id = key.0 as usize;
        self.ready.retain(|entry| *entry != id);
        self.waiting.retain(|entry| *entry != id);
        self.blocked.retain(|entry| *entry != id);
        self.probe_deferred.retain(|entry| *entry != id);
        self.deadlines.retain(|(_, entry)| *entry != id);
        if self
            .probe_waiter
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            drop(self.probe_waiter.take());
            self.probe_ready = false;
        }
        if let Some((selected, after)) = self.selecting.as_mut() {
            if *selected == id {
                self.selecting = None;
            } else if after.is_some_and(|(_, victim)| victim == id) {
                *after = None;
            }
        }
        Ok(())
    }

    /// Recheck a resident reader's held descriptor against EOF while discovery is
    /// synchronized at the cancellation cutoff, halting it only if disappearance
    /// and EOF inactivity still hold and no unread bytes exist.
    pub(crate) fn confirm_permanent_eof(
        &mut self,
        key: ReaderKey,
        rotation: &super::config::Rotation,
        mut cancel: impl FnMut() -> bool,
    ) -> Result<bool, LifecycleRefusal> {
        if self.terminal.is_some() {
            return Err(LifecycleRefusal::Stopped);
        }
        let id = usize::try_from(key.0).map_err(|_| LifecycleRefusal::UnknownReader)?;
        let Some(reader) = self.readers.get_mut(id).and_then(Option::as_mut) else {
            return Err(LifecycleRefusal::UnknownReader);
        };
        if reader.key != key {
            return Err(LifecycleRefusal::UnknownReader);
        }
        if reader.read_state != ReadState::Running
            || !reader
                .disappearance
                .discovery_and_eof_inactivity_met(rotation)
        {
            return Ok(false);
        }
        let Some(handle) = reader.handle.as_ref() else {
            return Ok(false);
        };
        let expected_locator = reader.evidence.locator;
        let window_end = reader.window.end;
        let min_size = window_end.max(reader.evidence.resume_end);
        let probe = self.io.metadata(handle, &mut cancel);
        match probe {
            Ok((locator, size)) if locator == expected_locator && size == window_end => {
                self.halt_for_finalization(key)?;
                Ok(true)
            }
            Ok((locator, size)) if locator == expected_locator && size > window_end => {
                reader.disappearance.observe_growth();
                reader.check_size = false;
                self.wake_reader(key);
                Ok(false)
            }
            Ok((locator, size)) if locator != expected_locator || size < min_size => {
                reader.check_size = true;
                self.wake_reader(key);
                Ok(false)
            }
            Ok(_) | Err(_) => {
                self.wake_reader(key);
                Ok(false)
            }
        }
    }

    /// Returns whether a live reader currently has an evicted descriptor.
    pub(crate) fn is_reader_evicted(&self, key: ReaderKey) -> bool {
        self.readers
            .get(key.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|reader| reader.key == key && reader.disappearance.is_evicted())
    }

    /// Returns whether a reader has never completed its first validated open.
    pub(crate) fn is_reader_unvalidated(&self, key: ReaderKey) -> bool {
        self.readers
            .get(key.0 as usize)
            .and_then(Option::as_ref)
            .is_some_and(|reader| {
                reader.key == key && reader.disappearance.validated_locator.is_none()
            })
    }

    /// Override the monotonic clock used to timestamp first EOF observations in tests.
    #[cfg(all(test, feature = "experimental-filelog"))]
    pub(crate) fn set_eof_clock(&mut self, clock: Box<dyn Fn() -> Instant>) {
        self.monotonic_clock = clock;
    }

    /// Flush any pending unterminated or buffered multiline record after confirmed
    /// rotation EOF. Returns `Ok(true)` once terminal framing is complete, or
    /// `Ok(false)` when the sink stops and requires delivery/Ack before continuing.
    pub(crate) fn complete_permanent_eof(
        &mut self,
        key: ReaderKey,
        sink: &mut impl BatchSink,
    ) -> Result<bool, Reason> {
        if let Some(fault) = self.terminal {
            return Err(Reason::Terminal(fault));
        }
        if sink.failed() {
            self.terminal = Some(Fault::SinkRejected);
            return Err(Reason::Terminal(Fault::SinkRejected));
        }
        let id = key.0 as usize;
        if self
            .readers
            .get(id)
            .and_then(Option::as_ref)
            .is_none_or(|reader| reader.key != key)
        {
            return Err(Reason::Terminal(Fault::SourceContract));
        }
        let mut reader = self.readers[id].take().expect("checked reader");
        let result = (|| {
            if reader.partial.is_none() {
                return Ok(true);
            }
            loop {
                if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
                    if sink.failed() {
                        self.terminal = Some(Fault::SinkRejected);
                        return Err(Reason::Terminal(Fault::SinkRejected));
                    }
                    self.sink_stopped = true;
                    return Ok(false);
                }
                let step = reader
                    .partial
                    .as_mut()
                    .expect("checked partial")
                    .complete_partial(
                        super::framer::PartialCompletion::PermanentEof,
                        &mut self.matcher,
                    );
                if let Some(error) = step.error {
                    reader.read_state = ReadState::Halted;
                    return Err(Reason::Framing(error));
                }
                let (frame, complete) = (step.frame, step.complete);
                let mut flow = Flow::Continue;
                if let Some(frame) = frame {
                    let end = frame.range().end;
                    let boundary = match reader
                        .partial
                        .as_ref()
                        .expect("checked partial")
                        .boundary(end)
                    {
                        Ok(boundary) => boundary,
                        Err(fault) => {
                            self.terminal = Some(fault);
                            return Err(Reason::Terminal(fault));
                        }
                    };
                    if frame.complete_record() {
                        reader.record_start = end;
                        reader.resume = cp::FramingResume::Clean;
                    }
                    let output = Output {
                        file_id: reader.file_id,
                        key: reader.key,
                        epoch: reader.epoch,
                        frame,
                        frontier: boundary.checkpoint_window(),
                    };
                    match sink.offer(output) {
                        Ok(next_flow) => {
                            if sink.failed() {
                                self.terminal = Some(Fault::SinkRejected);
                                return Err(Reason::Terminal(Fault::SinkRejected));
                            }
                            flow = next_flow;
                        }
                        Err(rejected) => {
                            self.rejected = Some(rejected.output);
                            self.sink_stopped = true;
                            self.terminal = Some(Fault::SinkRejected);
                            return Err(Reason::Terminal(Fault::SinkRejected));
                        }
                    }
                }
                if flow == Flow::Stop {
                    self.sink_stopped = true;
                }
                if complete {
                    self.release_slot(id, &mut reader);
                    return Ok(true);
                }
                if flow == Flow::Stop {
                    return Ok(false);
                }
            }
        })();
        self.readers[id] = Some(reader);
        result
    }

    fn removable_reader(&self, key: ReaderKey) -> Result<&Reader<I::Handle>, LifecycleRefusal> {
        let reader = self
            .readers
            .get(key.0 as usize)
            .and_then(Option::as_ref)
            .filter(|reader| reader.key == key)
            .ok_or(LifecycleRefusal::UnknownReader)?;
        if reader.pinned {
            return Err(LifecycleRefusal::Pinned);
        }
        if self
            .rejected
            .as_ref()
            .is_some_and(|output| output.key == key)
        {
            return Err(LifecycleRefusal::RejectedOutput);
        }
        if self.terminal.is_some() {
            return Err(LifecycleRefusal::Stopped);
        }
        Ok(reader)
    }

    fn remove_reader<C: Fn() -> Instant>(
        &mut self,
        key: ReaderKey,
        sink: &mut batch::Batcher<C>,
        applied_resume: cp::FramingResume,
    ) -> Result<LeaseGuard, LifecycleRefusal> {
        let discarded = self.remove_reader_with_handle(key, sink, applied_resume)?;
        Ok(discarded.lease)
    }

    fn remove_reader_with_handle<C: Fn() -> Instant>(
        &mut self,
        key: ReaderKey,
        sink: &mut batch::Batcher<C>,
        applied_resume: cp::FramingResume,
    ) -> Result<DiscardedReader<I::Handle>, LifecycleRefusal> {
        // Both callers checked the key and lifecycle preconditions on this worker.
        // Unregister is the last fallible step and checks all accepted batch work.
        let reader = self.readers[key.0 as usize]
            .as_ref()
            .expect("validated reader");
        sink.unregister(
            key,
            reader.file_id,
            reader.epoch,
            reader.evidence.applied_offset,
            applied_resume,
        )
        .map_err(LifecycleRefusal::Batch)?;

        let id = key.0 as usize;
        self.ready.retain(|entry| *entry != id);
        self.waiting.retain(|entry| *entry != id);
        self.blocked.retain(|entry| *entry != id);
        self.probe_deferred.retain(|entry| *entry != id);
        self.deadlines.retain(|(_, entry)| *entry != id);
        if self
            .probe_waiter
            .as_ref()
            .is_some_and(|(owner, _)| *owner == id)
        {
            // Unlike clear_probe, cancellation must not requeue the retired reader.
            drop(self.probe_waiter.take());
            self.probe_ready = false;
        }
        if let Some((selected, after)) = self.selecting.as_mut() {
            if *selected == id {
                self.selecting = None;
            } else if after.is_some_and(|(_, victim)| victim == id) {
                *after = None;
            }
        }
        let mut reader = self.readers[id].take().expect("validated reader");
        let _ = self.resident.remove(&(reader.last_service, id));
        let handle = reader.handle.take();
        // Drops allocations before handing the reservation to another reader.
        self.release_slot(id, &mut reader);
        if let Some(generation) = key.1.checked_add(1) {
            self.free.push(ReaderKey(key.0, generation));
        }
        self.resources_changed();
        Ok(DiscardedReader {
            lease: reader.lease,
            handle,
            disappearance: reader.disappearance,
        })
    }

    fn new(
        io: I,
        limits: Limits,
        framing: FramingConfig,
        probe_budget: Arc<ProbeBudget>,
        now: Instant,
    ) -> Result<Self, Fault> {
        let slot_bytes = framing.slot_bytes(limits.read_bytes)?;
        if limits.readers == 0
            || limits.descriptors == 0
            || limits.read_bytes == 0
            || limits.steps < 2
            || limits.partial_bytes < slot_bytes
            || limits.eof_interval.is_zero()
            || now.checked_add(limits.eof_interval).is_none()
            || (!limits.force_flush_period.is_zero()
                && now.checked_add(limits.force_flush_period).is_none())
        {
            return Err(Fault::Configuration);
        }
        let matcher = framing.matcher();
        Ok(Self {
            buffer: vec![0; limits.read_bytes],
            ready: VecDeque::with_capacity(limits.readers),
            waiting: VecDeque::with_capacity(limits.readers),
            blocked: VecDeque::with_capacity(limits.readers),
            probe_deferred: VecDeque::with_capacity(limits.readers),
            readers: Vec::with_capacity(limits.readers),
            free: Vec::with_capacity(limits.readers),
            io,
            limits,
            framing,
            matcher,
            reactivate: 0,
            deadlines: BTreeSet::new(),
            resident: BTreeSet::new(),
            clock: 0,
            monotonic_clock: Box::new(Instant::now),
            slots: 0,
            grants: BTreeSet::new(),
            slot_bytes,
            probe_budget,
            probe_waiter: None,
            probe_ready: false,
            fingerprint_offset: 0,
            selecting: None,
            open_retry: None,
            drain_cursor: None,
            sink_stopped: false,
            rejected: None,
            terminal: None,
            #[cfg(test)]
            partial_creations: 0,
        })
    }

    /// Freeze each reader at its current read frontier. Existing framer input can
    /// still produce complete records while the worker drains an accepted batch.
    pub(crate) fn stop_source_reads(&mut self) {
        if self.drain_cursor.is_none() {
            self.drain_cursor = Some(0);
            self.clear_probe(None);
        }
    }

    #[cfg(test)]
    pub(crate) fn set_monotonic_clock(&mut self, clock: Box<dyn Fn() -> Instant>) {
        self.monotonic_clock = clock;
    }

    /// Explicit composition notification after batch resolution. Independent
    /// pressure/lifecycle permission is still required on the next turn.
    pub(crate) fn resume_sink(&mut self) {
        if self.rejected.is_none() {
            self.sink_stopped = false;
        }
        self.resources_changed();
    }
    /// Called for probe-release notification, delta resolution or pin changes.
    pub(crate) fn resources_changed(&mut self) {
        self.reactivate = self.blocked.len();
        self.probe_available();
    }
    /// Probe release wakes only its owner, without rescanning descriptor waiters.
    pub(crate) fn probe_available(&mut self) {
        self.probe_ready = self.probe_waiter.is_some();
    }

    fn clear_probe(&mut self, active: Option<usize>) {
        if let Some((id, request)) = self.probe_waiter.take() {
            drop(request);
            if Some(id) != active && self.selecting.map(|s| s.0) != Some(id) {
                self.ready.push_front(id);
            }
        }
        self.probe_ready = false;
    }
    pub(crate) fn next_deadline(
        &self,
        permission: Permission,
        sink: &impl BatchSink,
    ) -> Option<Instant> {
        if self.terminal.is_some() {
            return None;
        }
        let reader = if !permission.allowed() || self.sink_stopped || self.drain_cursor.is_some() {
            None
        } else {
            self.deadlines.first().map(|(at, _)| *at)
        };
        reader.into_iter().chain(sink.next_deadline()).min()
    }
    fn park_until(&mut self, id: usize, now: Instant, delay: Duration) -> Result<(), Fault> {
        let at = now.checked_add(delay).ok_or(Fault::DeadlineOverflow)?;
        // A reader leaves its prior queue before reaching here: no stale timer
        // records, cancellation generations, or repeated heap insertions.
        let _ = self.deadlines.insert((at, id));
        Ok(())
    }
    fn reserve_slot(&mut self, id: usize, reader: &mut Reader<I::Handle>) -> bool {
        if reader.partial.is_some() || self.grants.contains(&id) {
            reader.awaiting_slot_after_open = false;
            return true;
        }
        if self.slots == self.limits.partial_bytes / self.slot_bytes || !self.waiting.is_empty() {
            return false;
        }
        let _ = self.grants.insert(id);
        self.slots += 1;
        reader.awaiting_slot_after_open = false;
        true
    }
    fn release_slot(&mut self, id: usize, reader: &mut Reader<I::Handle>) {
        reader.idle_deadline = None;
        reader.idle_completing = false;
        reader.last_activity = None;
        let partial = reader.partial.take();
        let granted = self.grants.remove(&id);
        if partial.is_none() && !granted {
            return;
        }
        drop(partial);
        reader.initial &= reader.window.end == 0;
        if let Some(waiter) = self.waiting.pop_front() {
            let _ = self.grants.insert(waiter);
            self.ready.push_back(waiter);
        } else {
            self.slots -= 1;
        }
    }
    fn touch(&mut self, id: usize, reader: &mut Reader<I::Handle>) -> Result<(), Fault> {
        let _ = self.resident.remove(&(reader.last_service, id));
        self.clock = self.clock.checked_add(1).ok_or(Fault::SourceContract)?;
        reader.last_service = self.clock;
        let _ = self.resident.insert((self.clock, id));
        Ok(())
    }

    pub(crate) fn turn(
        &mut self,
        now: Instant,
        permission: Permission,
        sink: &mut impl BatchSink,
        wake: &Waker,
        mut cancel: impl FnMut() -> bool,
    ) -> Turn {
        let mut turn = Turn {
            key: None,
            bytes: 0,
            steps: 0,
            reason: Reason::Idle,
            accepted_output: false,
        };
        if let Some(fault) = self.terminal {
            self.clear_probe(None);
            turn.reason = Reason::Terminal(fault);
            return turn;
        }
        if cancel() {
            self.clear_probe(None);
            turn.reason = Reason::Cancelled;
            return turn;
        }
        let flow = sink.poll(now);
        if sink.failed() {
            self.clear_probe(None);
            self.terminal = Some(Fault::SinkRejected);
            turn.reason = Reason::Terminal(Fault::SinkRejected);
            return turn;
        }
        if flow == Flow::Stop {
            self.sink_stopped = true;
        }
        if !permission.allowed() || self.sink_stopped {
            self.clear_probe(None);
            self.resources_changed();
            turn.reason = Reason::Paused;
            return turn;
        }
        if let Some(mut id) = self.drain_cursor {
            // Future I/O readiness says nothing about bytes already retained.
            // Visit each live slot without reopening its pathname or reviving
            // readers parked by a lifecycle decision.
            while id < self.readers.len() && turn.steps < self.limits.steps {
                turn.steps += 1;
                if self.readers[id].as_ref().is_some_and(|r| {
                    r.read_state == ReadState::Running
                        && r.partial.is_some()
                        && (!r.needs_input || r.idle_completing)
                }) {
                    let mut reader = self.readers[id].take().expect("buffered reader");
                    turn.key = Some(reader.key);
                    let result =
                        self.process_input(id, &mut reader, now, sink, &mut cancel, &mut turn);
                    turn.reason = match result {
                        Ok(_) if sink.failed() => Reason::Terminal(Fault::SinkRejected),
                        Ok(reason) => reason,
                        Err(fault) => Reason::Terminal(fault),
                    };
                    match turn.reason {
                        Reason::Terminal(fault) => self.terminal = Some(fault),
                        Reason::Paused => self.sink_stopped = true,
                        Reason::Framing(_) => {
                            reader.read_state = ReadState::Halted;
                            if reader.partial.as_ref().is_none_or(|p| !p.unfinished()) {
                                self.release_slot(id, &mut reader);
                            }
                        }
                        _ => {}
                    }
                    self.readers[id] = Some(reader);
                    self.drain_cursor = Some(id + usize::from(matches!(turn.reason, Reason::Idle)));
                    return turn;
                }
                id += 1;
            }
            self.drain_cursor = Some(id);
            if id < self.readers.len() {
                turn.reason = Reason::Progress;
            }
            return turn;
        }
        while turn.steps < self.limits.steps && self.selecting.is_none() && !self.probe_ready {
            if self.probe_waiter.is_none() && !self.probe_deferred.is_empty() {
                let id = self
                    .probe_deferred
                    .pop_front()
                    .expect("deferred probe reader");
                self.ready.push_back(id);
                turn.steps += 1;
            } else if self.reactivate != 0 {
                self.reactivate -= 1;
                if let Some(id) = self.blocked.pop_front() {
                    self.ready.push_back(id);
                }
                turn.steps += 1;
            } else if self.deadlines.first().is_some_and(|(at, _)| *at <= now) {
                let (_, id) = self.deadlines.pop_first().expect("due deadline");
                self.ready.push_back(id);
                turn.steps += 1;
            } else {
                break;
            }
            if cancel() {
                self.clear_probe(None);
                turn.reason = Reason::Cancelled;
                return turn;
            }
        }
        if turn.steps == self.limits.steps {
            turn.reason = Reason::Progress;
            return turn;
        }
        let pending = if self.probe_ready {
            self.probe_ready = false;
            if let Some(previous) = self.selecting.take()
                && self.probe_waiter.as_ref().map(|p| p.0) != Some(previous.0)
            {
                self.ready.push_front(previous.0);
            }
            self.probe_waiter.as_ref().map(|p| (p.0, None))
        } else {
            self.selecting.take()
        };
        let (id, mut after) = match pending {
            Some(v) => v,
            None => match self.ready.pop_front() {
                Some(id) => (id, None),
                None => return turn,
            },
        };
        turn.steps += 1;
        let mut reader = self.readers[id].take().expect("queued reader");
        turn.key = Some(reader.key);
        let reason = self.serve(
            id,
            &mut reader,
            &mut after,
            now,
            sink,
            wake,
            &mut cancel,
            &mut turn,
        );
        let reason = match reason {
            Ok(_) if sink.failed() => {
                self.terminal = Some(Fault::SinkRejected);
                Reason::Terminal(Fault::SinkRejected)
            }
            Ok(r) => r,
            Err(f) => {
                self.terminal = Some(f);
                Reason::Terminal(f)
            }
        };
        if matches!(reason, Reason::Eof) {
            reader
                .disappearance
                .observe_eof(reader.window.end, now, &self.monotonic_clock);
        }
        // A capacity wait does not abandon another reader's probe handoff:
        // that reader can finish opening before reacquiring a partial slot.
        if matches!(
            reason,
            Reason::Paused | Reason::Cancelled | Reason::Terminal(_)
        ) {
            self.clear_probe(Some(id));
        }
        // Resource parking or a halt must not hold an empty payload slot.
        // Unfinished input keeps its reservation. Terminal faults (including
        // rejected output) do not release slots. Releasing empty capacity does
        // not release the lease or authorize retirement.
        if matches!(
            reason,
            Reason::Descriptors
                | Reason::Probe
                | Reason::OpenBackoff
                | Reason::Retry(_)
                | Reason::Transition(_)
                | Reason::Framing(_)
                | Reason::Source(_)
        ) && reader.partial.as_ref().is_none_or(|p| !p.unfinished())
        {
            self.release_slot(id, &mut reader);
        }
        match &reason {
            Reason::Progress | Reason::Cancelled => {
                if self.selecting.is_none() {
                    self.ready.push_back(id);
                }
            }
            Reason::Paused => {
                // Flushing a peer's batch has not spent this reader's output turn.
                if turn.accepted_output {
                    self.ready.push_back(id);
                } else {
                    self.ready.push_front(id);
                }
                self.sink_stopped = true;
            }
            Reason::Capacity => self.waiting.push_back(id),
            Reason::Descriptors => self.blocked.push_back(id),
            Reason::Probe => {
                if self.probe_waiter.as_ref().is_some_and(|p| p.0 != id) {
                    self.probe_deferred.push_back(id);
                }
            }
            Reason::Transition(Transition::Replaced | Transition::Ineligible)
                if reader.disappearance.evicted =>
            {
                drop(reader.handle.take());
                let _ = self.resident.remove(&(reader.last_service, id));
                if std::mem::take(&mut reader.disappearance.rebound_since_open) {
                    self.ready.push_back(id);
                } else {
                    reader.read_state = ReadState::AwaitingDiscovery;
                }
                self.resources_changed();
            }
            Reason::Transition(_) | Reason::Framing(_) | Reason::Source(_) => {
                reader.read_state = ReadState::Halted;
            }
            _ => {}
        }
        self.readers[id] = Some(reader);
        turn.reason = reason;
        turn
    }

    #[allow(clippy::too_many_arguments)]
    fn serve(
        &mut self,
        id: usize,
        reader: &mut Reader<I::Handle>,
        after: &mut Option<(u64, usize)>,
        now: Instant,
        sink: &mut impl BatchSink,
        wake: &Waker,
        cancel: &mut dyn FnMut() -> bool,
        turn: &mut Turn,
    ) -> Result<Reason, Fault> {
        if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
            return Ok(Reason::Paused);
        }
        if reader.handle.is_none() {
            if let Some((deadline, _)) = self.open_retry
                && now < deadline
            {
                self.park_until(id, now, deadline.duration_since(now))?;
                return Ok(Reason::OpenBackoff);
            }
            // Only the registered waiter may consume its vacant resident slot
            // and permit. Resident readers can still do useful work meanwhile.
            if self.probe_waiter.as_ref().is_some_and(|p| p.0 != id) {
                return Ok(Reason::Probe);
            }
        }
        // Only an already validated resident with no pending framing state can
        // observe unchanged EOF without reserving partial-state capacity.
        let empty_eof = reader.check_size
            && reader.handle.is_some()
            && reader.validation.is_none()
            && reader.partial.is_none()
            && reader.resume == cp::FramingResume::Clean;
        if empty_eof {
            if turn.steps == self.limits.steps {
                self.selecting = Some((id, None));
                return Ok(Reason::Progress);
            }
            if cancel() {
                return Ok(Reason::Cancelled);
            }
            // The serve-entry preflight precedes this source operation.
            turn.steps += 1;
            match self
                .io
                .metadata(reader.handle.as_ref().expect("resident"), cancel)
            {
                Ok((locator, size)) => {
                    if locator != reader.evidence.locator {
                        return Ok(Reason::Transition(Transition::Replaced));
                    }
                    if size < reader.window.end.max(reader.evidence.resume_end) {
                        return Ok(Reason::Transition(Transition::Shrunk));
                    }
                    if size == reader.window.end {
                        // Keep check_size armed and do not refresh last_service:
                        // idle readers remain preferred eviction candidates.
                        self.release_slot(id, reader);
                        self.park_until(id, now, self.limits.eof_interval)?;
                        reader.failures = 0;
                        return Ok(Reason::Eof);
                    }
                    reader.disappearance.observe_growth();
                    reader.check_size = false;
                }
                Err(error) => return self.access_failure(id, reader, error, now),
            }
        }
        // A pending probe already earned an open opportunity. Complete that
        // handoff before reacquiring partial capacity, so a resident slot holder
        // cannot make us discard it repeatedly. Fresh opens still reserve first.
        let completing_probe =
            reader.handle.is_none() && self.probe_waiter.as_ref().is_some_and(|p| p.0 == id);
        if !completing_probe
            && reader.handle.is_none()
            && reader.partial.is_none()
            && self.grants.contains(&id)
            && self.resident.len() == self.limits.descriptors
            && self.waiting.front().is_some_and(|waiter| {
                self.readers[*waiter]
                    .as_ref()
                    .is_some_and(|r| r.handle.is_some() && r.awaiting_slot_after_open)
            })
        {
            // Avoid crossing an unused memory grant with the next FIFO waiter's
            // newly opened descriptor. Otherwise each can evict the other before
            // either validates or reads when both resource limits are tight.
            self.release_slot(id, reader);
            return Ok(Reason::Capacity);
        }
        if !completing_probe && !self.reserve_slot(id, reader) {
            // Capacity waiting can outlive the observed growth. Recheck the
            // resident source when this reader eventually gets a slot.
            reader.check_size |= empty_eof;
            return Ok(Reason::Capacity);
        }
        if reader.handle.is_none() {
            while self.resident.len() == self.limits.descriptors {
                if turn.steps == self.limits.steps {
                    self.selecting = Some((id, *after));
                    return Ok(Reason::Progress);
                }
                if cancel() {
                    return Ok(Reason::Cancelled);
                }
                turn.steps += 1;
                let victim = match *after {
                    Some(last) => self
                        .resident
                        .range((Excluded(last), Unbounded))
                        .next()
                        .copied(),
                    None => self.resident.first().copied(),
                };
                let Some((stamp, victim)) = victim else {
                    if sink.flush() == Flow::Stop {
                        return Ok(Reason::Paused);
                    }
                    return Ok(Reason::Descriptors);
                };
                *after = Some((stamp, victim));
                let other = self.readers[victim].as_mut().expect("resident reader");
                if other.pinned || sink.unresolved(other.key, other.epoch) {
                    continue;
                }
                self.evict_handle(stamp, victim);
            }
            if turn.steps == self.limits.steps {
                self.selecting = Some((id, None));
                return Ok(Reason::Progress);
            }
            if cancel() {
                self.selecting = Some((id, None));
                return Ok(Reason::Cancelled);
            }
            let request = if let Some((owner, request)) = self.probe_waiter.take() {
                if owner != id {
                    return Err(Fault::SourceContract);
                }
                request
            } else {
                self.probe_budget
                    .request_reader(wake.clone())
                    .ok_or(Fault::SourceContract)?
            };
            request.register_waker(wake);
            let result = {
                let Some(_reservation) = request.try_reserve() else {
                    self.probe_waiter = Some((id, request));
                    return Ok(Reason::Probe);
                };
                turn.steps += 1;
                reader.disappearance.rebound_since_open = false;
                self.io.open(reader.key, cancel)
            };
            drop(request);
            match result {
                Ok(handle) => {
                    reader.handle = Some(handle);
                    reader.validation = Some(Validation::default());
                    self.open_retry = None;
                    self.touch(id, reader)?;
                }
                Err(e) => return self.access_failure(id, reader, e, now),
            }
        }
        if completing_probe && !self.reserve_slot(id, reader) {
            reader.awaiting_slot_after_open = true;
            // The probe request is released and the new descriptor is evictable.
            // Leave validation pending until FIFO partial capacity is granted;
            // no evidence or content reads occur while waiting for that slot.
            return Ok(Reason::Capacity);
        }
        while reader.validation.is_some() {
            if turn.steps == self.limits.steps || turn.bytes == self.limits.read_bytes {
                self.selecting = Some((id, None));
                return Ok(Reason::Progress);
            }
            if cancel() {
                return Ok(Reason::Cancelled);
            }
            if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
                return Ok(Reason::Paused);
            }
            turn.steps += 1;
            let n = self.limits.read_bytes - turn.bytes;
            match reader.validation.as_mut().expect("validation").step(
                &mut self.io,
                reader.handle.as_ref().expect("opened"),
                &reader.evidence,
                &reader.window,
                &mut self.buffer[..n],
                cancel,
            ) {
                Ok((done, bytes)) => {
                    // The first validation step checks the opened handle's locator.
                    // Installing an unverified handle alone cannot end absence.
                    reader.disappearance.set_evicted(false);
                    turn.bytes += bytes;
                    if done {
                        reader.disappearance.validated_locator = Some(reader.evidence.locator);
                        reader.validation = None;
                        reader.check_size = false;
                        reader.failures = 0;
                    }
                }
                Err(e) => {
                    reader.validation = Some(Validation::default());
                    return self.access_failure(id, reader, e, now);
                }
            }
        }
        if turn.steps == self.limits.steps || turn.bytes == self.limits.read_bytes {
            self.selecting = Some((id, None));
            return Ok(Reason::Progress);
        }
        if reader.check_size {
            if cancel() {
                return Ok(Reason::Cancelled);
            }
            if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
                return Ok(Reason::Paused);
            }
            turn.steps += 1;
            match self
                .io
                .metadata(reader.handle.as_ref().expect("opened"), cancel)
            {
                Ok((locator, size)) => {
                    reader.check_size = false;
                    if locator != reader.evidence.locator {
                        return Ok(Reason::Transition(Transition::Replaced));
                    }
                    if size < reader.window.end.max(reader.evidence.resume_end) {
                        return Ok(Reason::Transition(Transition::Shrunk));
                    }
                    if size > reader.window.end {
                        reader.disappearance.observe_growth();
                    }
                }
                Err(error) => return self.access_failure(id, reader, error, now),
            }
        }
        if reader.partial.is_none() {
            #[cfg(test)]
            {
                self.partial_creations += 1;
            }
            reader.partial = Some(self.framing.create(
                reader.window.end,
                reader.initial,
                &reader.window,
                reader.resume,
            )?);
            let _ = self.grants.remove(&id);
            reader.service = 0;
            // A newly constructed framer has no replay to drain. Reading first
            // also ensures a two-step turn can progress after resource parking.
            reader.needs_input = true;
        }
        self.touch(id, reader)?;
        self.process_input(id, reader, now, sink, cancel, turn)
    }

    fn process_input(
        &mut self,
        id: usize,
        reader: &mut Reader<I::Handle>,
        now: Instant,
        sink: &mut impl BatchSink,
        cancel: &mut dyn FnMut() -> bool,
        turn: &mut Turn,
    ) -> Result<Reason, Fault> {
        // Process owned remainder first. Moving the Vec avoids copying it or
        // borrowing reader storage across a frame/slot transfer.
        let mut owned = std::mem::take(&mut reader.partial.as_mut().expect("slot").input);
        let mut cursor = reader.partial.as_ref().expect("slot").cursor;
        let mut fresh_len = 0;
        let mut fresh = false;
        let mut read_once = false;
        let result = (|| loop {
            if turn.steps == self.limits.steps {
                break Ok(Reason::Progress);
            }
            if cancel() {
                break Ok(Reason::Cancelled);
            }
            if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
                break Ok(Reason::Paused);
            }
            if reader.idle_completing || !reader.needs_input {
                let (frame, error, advanced, completed_idle) = if reader.idle_completing {
                    turn.steps += 1;
                    let step = reader.partial.as_mut().expect("slot").complete_partial(
                        super::framer::PartialCompletion::Idle,
                        &mut self.matcher,
                    );
                    (step.frame, step.error, !step.complete, step.complete)
                } else {
                    let input = if fresh {
                        &self.buffer[cursor..fresh_len]
                    } else {
                        &owned[cursor..]
                    };
                    // Preserve the former 512-byte maximum per processing-budget unit,
                    // while allowing larger UTF-8 prefixes between cancellation checks.
                    const BYTES_PER_STEP: usize = 512;
                    let allowed = (self.limits.steps - turn.steps).saturating_mul(BYTES_PER_STEP);
                    let input = &input[..input.len().min(allowed)];
                    let step = reader
                        .partial
                        .as_mut()
                        .expect("slot")
                        .next(input, &mut self.matcher);
                    turn.steps += step.consumed.div_ceil(BYTES_PER_STEP).max(1);
                    cursor += step.consumed;
                    (step.frame, step.error, step.advanced, false)
                };
                if let Some(error) = error {
                    reader.idle_completing = false;
                    break Ok(Reason::Framing(error));
                }
                if completed_idle {
                    reader.idle_completing = false;
                    reader.idle_deadline = None;
                    reader.last_activity = None;
                }
                let mut sink_paused = false;
                if let Some(frame) = frame {
                    let end = frame.range().end;
                    let boundary = reader.partial.as_ref().expect("slot").boundary(end)?;
                    let complete = frame.complete_record();
                    if complete {
                        reader.service = reader
                            .service
                            .saturating_add(
                                end.checked_sub(reader.record_start)
                                    .ok_or(Fault::SourceContract)?,
                            )
                            .min(self.limits.read_bytes as u64);
                        reader.record_start = end;
                        reader.resume = cp::FramingResume::Clean;
                    }
                    let output = Output {
                        file_id: reader.file_id,
                        key: reader.key,
                        epoch: reader.epoch,
                        frame,
                        frontier: boundary.checkpoint_window(),
                    };
                    let offered = sink.offer(output);
                    let flow = match offered {
                        Ok(flow) => {
                            turn.accepted_output = true;
                            flow
                        }
                        Err(rejected) => {
                            self.rejected = Some(rejected.output);
                            self.sink_stopped = true;
                            break Err(Fault::SinkRejected);
                        }
                    };
                    if self.drain_cursor.is_none()
                        && complete
                        && reader.service >= self.limits.read_bytes as u64
                        && !self.waiting.is_empty()
                    {
                        // At a completed record, primitive replay/lookahead belongs
                        // exclusively to later work. There is no terminal error:
                        // this successful primitive step returned exactly one frame.
                        // Revalidation is mandatory even if the descriptor remains.
                        owned = Vec::new();
                        reader.window = boundary;
                        reader.initial = false;
                        reader.validation = Some(Validation::default());
                        self.release_slot(id, reader);
                        break Ok(if flow == Flow::Stop {
                            Reason::Paused
                        } else {
                            Reason::Capacity
                        });
                    }
                    if flow == Flow::Stop {
                        sink_paused = true;
                    }
                }
                if completed_idle {
                    owned = Vec::new();
                    cursor = 0;
                    reader.partial.as_mut().expect("slot").cursor = 0;
                    if !reader.partial.as_ref().expect("slot").unfinished() {
                        self.release_slot(id, reader);
                    }
                    reader.check_size = true;
                    reader.failures = 0;
                    if sink_paused {
                        break Ok(Reason::Paused);
                    }
                    if self.drain_cursor.is_some() {
                        break Ok(Reason::Idle);
                    }
                    self.park_until(id, now, self.limits.eof_interval)?;
                    break Ok(Reason::Eof);
                }
                if sink_paused {
                    break Ok(Reason::Paused);
                }
                if advanced {
                    continue;
                }
                reader.needs_input = true;
            }
            if self.drain_cursor.is_some() {
                break Ok(Reason::Idle);
            }
            if read_once || turn.bytes == self.limits.read_bytes {
                break Ok(Reason::Progress);
            }
            if cancel() {
                break Ok(Reason::Cancelled);
            }
            if sink.preflight(reader.key, reader.epoch) == Flow::Stop {
                break Ok(Reason::Paused);
            }
            if turn.steps == self.limits.steps {
                break Ok(Reason::Progress);
            }
            turn.steps += 1;
            let n = self.limits.read_bytes - turn.bytes;
            match self.io.read(
                reader.handle.as_ref().expect("opened"),
                reader.window.end,
                &mut self.buffer[..n],
                cancel,
            ) {
                Ok(0) => {
                    // Empty Vec capacities must actually be released before the
                    // reservation becomes available.
                    owned = Vec::new();
                    cursor = 0;
                    reader.partial.as_mut().expect("slot").cursor = 0;
                    let partial = reader.partial.as_ref().expect("slot");
                    let has_pending = partial.has_pending_bytes();
                    if !partial.unfinished() {
                        self.release_slot(id, reader);
                    } else if !self.limits.force_flush_period.is_zero() && has_pending {
                        // EOF arms the deadline measured from the most recent source activity.
                        let deadline = match reader.idle_deadline {
                            Some(existing) => existing,
                            None => {
                                let at = reader
                                    .last_activity
                                    .unwrap_or_else(|| (self.monotonic_clock)())
                                    .checked_add(self.limits.force_flush_period)
                                    .ok_or(Fault::DeadlineOverflow)?;
                                reader.idle_deadline = Some(at);
                                at
                            }
                        };
                        if now >= deadline {
                            if self.framing.fails_on_decode_error() && sink.flush() == Flow::Stop {
                                // Resolve earlier valid records in the open batch before idle
                                // completion can fail on an incomplete unit under fail policy.
                                reader.check_size = true;
                                reader.failures = 0;
                                break Ok(Reason::Paused);
                            }
                            reader.idle_completing = true;
                            reader.idle_deadline = None;
                            reader.failures = 0;
                            continue;
                        }
                        let delay = self.limits.eof_interval.min(deadline.duration_since(now));
                        reader.check_size = true;
                        self.park_until(id, now, delay)?;
                        reader.failures = 0;
                        break Ok(Reason::Eof);
                    }
                    reader.check_size = true;
                    self.park_until(id, now, self.limits.eof_interval)?;
                    reader.failures = 0;
                    break Ok(Reason::Eof);
                }
                Ok(bytes) if bytes <= n => {
                    reader.disappearance.observe_growth();
                    reader.window.append(&self.buffer[..bytes])?;
                    reader.failures = 0;
                    // Sample after the read completes so slow pre-read I/O cannot consume force_flush_period.
                    reader.last_activity = Some((self.monotonic_clock)());
                    reader.idle_deadline = None;
                    turn.bytes += bytes;
                    reader.needs_input = false;
                    fresh_len = bytes;
                    cursor = 0;
                    fresh = true;
                    read_once = true;
                }
                Ok(_) => break Err(Fault::SourceContract),
                Err(e) => break self.access_failure(id, reader, e, now),
            }
        })();
        if let Some(partial) = reader.partial.as_mut() {
            if fresh {
                owned.clear();
                if owned.capacity() < fresh_len - cursor {
                    owned
                        .try_reserve_exact(self.limits.read_bytes)
                        .map_err(|_| Fault::Accounting)?;
                }
                owned.extend_from_slice(&self.buffer[cursor..fresh_len]);
                cursor = 0;
            }
            partial.input = owned;
            partial.cursor = cursor;
            let returned = self
                .rejected
                .as_ref()
                .filter(|output| output.key == reader.key && output.epoch == reader.epoch)
                .map_or(0, |output| output.frame.retained_capacity());
            if partial
                .used()
                .checked_add(returned)
                .is_none_or(|used| used > self.slot_bytes)
            {
                return Err(Fault::Accounting);
            }
        }
        result
    }

    fn evict_handle(&mut self, stamp: u64, id: usize) {
        let reader = self.readers[id].as_mut().expect("resident reader");
        drop(reader.handle.take());
        reader.disappearance.set_evicted(true);
        reader.awaiting_slot_after_open = false;
        reader.validation = Some(Validation::default());
        let _ = self.resident.remove(&(stamp, id));
    }

    #[cfg(all(test, feature = "experimental-filelog"))]
    pub(crate) fn evict_for_test(
        &mut self,
        key: ReaderKey,
        sink: &impl BatchSink,
    ) -> Result<(), LifecycleRefusal> {
        let reader = self.removable_reader(key)?;
        if reader.handle.is_none() {
            return Err(LifecycleRefusal::NotResident);
        }
        if sink.unresolved(key, reader.epoch) {
            return Err(LifecycleRefusal::PendingDelivery);
        }
        self.evict_handle(reader.last_service, key.0 as usize);
        Ok(())
    }

    fn access_failure(
        &mut self,
        id: usize,
        reader: &mut Reader<I::Handle>,
        error: AccessFailure,
        now: Instant,
    ) -> Result<Reason, Fault> {
        match error {
            AccessFailure::Cancelled => Ok(Reason::Cancelled),
            AccessFailure::Transition(change) => Ok(Reason::Transition(change)),
            AccessFailure::Terminal(error) => Ok(Reason::Source(error)),
            AccessFailure::Environmental(error) => {
                reader.failures = reader.failures.saturating_add(1);
                let global = matches!(error.raw_os_error(), Some(libc::ENFILE | libc::EMFILE));
                let count = if global {
                    self.open_retry.map_or(1, |(_, n)| n.saturating_add(1))
                } else {
                    reader.failures
                };
                let delay =
                    Duration::from_millis((250u64 << count.saturating_sub(1).min(7)).min(30_000));
                if global {
                    self.open_retry = Some((
                        now.checked_add(delay).ok_or(Fault::DeadlineOverflow)?,
                        count,
                    ));
                }
                self.park_until(id, now, delay)?;
                Ok(Reason::Retry(error))
            }
        }
    }
}

#[cfg(test)]
mod tests;

/// Drives the real standalone `Partial::next()` for the isolated allocation test.
/// Each input must contain exactly one complete line.
#[cfg(feature = "bench")]
#[doc(hidden)]
pub fn allocation_test_reader() -> impl FnMut(&[u8]) -> super::framer::LineFrame {
    use super::{
        decoder::{Encoding, OnDecodeError},
        framer::{LineConfig, OversizeBehavior},
    };
    let cfg = FramingConfig::Line(LineConfig {
        encoding: Encoding::Utf8,
        on_decode_error: OnDecodeError::PreserveRaw,
        max_line_bytes: 4096,
        max_record_bytes: 4096,
        oversize: OversizeBehavior::Split,
    });
    let mut partial = cfg
        .create(0, false, &Window::empty(), cp::FramingResume::Clean)
        .expect("valid standalone allocation-test reader");
    move |input| {
        let mut rest = input;
        loop {
            let step = partial.next(rest, &mut None);
            assert!(step.advanced && step.error.is_none());
            rest = &rest[step.consumed..];
            if let Some(Frame::Line(frame)) = step.frame {
                assert!(rest.is_empty());
                return frame;
            }
        }
    }
}
