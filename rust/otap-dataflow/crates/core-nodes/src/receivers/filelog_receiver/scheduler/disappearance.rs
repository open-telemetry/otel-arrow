// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::super::{
    config::Rotation,
    delivery::Delivery,
    discovery::{
        ScanReason,
        reconcile::{Evidence, PublishedReaderBinding, TrackedId},
    },
    identity::IdentityOwner,
    source::FileLocator,
};
use super::{LeaseGuard, LifecycleRefusal, ReaderIo, ReaderKey, Scheduler, batch::Batcher, cp};
use std::path::Path;
use std::time::{Duration, Instant};

struct EofInterval {
    offset: u64,
    first_observed: Instant,
    latest_turn_started: Instant,
}

/// Ordered discovery evidence for one reader generation.
#[derive(Default)]
pub(crate) struct Disappearance {
    pub(super) validated_locator: Option<FileLocator>,
    // Confirmation must start strictly after the first miss or latest failure.
    confirm_after: Option<Duration>,
    missing_this_pass: bool,
    confirmed_missing: bool,
    excluded: bool,
    // Publication authority survives handle changes and is consumed on installation.
    rebind_pass: Option<(TrackedId, u64)>,
    pub(super) evicted: bool,
    // The provisional handle predates the installed opener path.
    pub(super) rebound_since_open: bool,
    pub(super) absent_since: Option<Duration>,
    eof: Option<EofInterval>,
}

impl Disappearance {
    pub(super) fn set_evicted(&mut self, evicted: bool) {
        // A provisional handle can itself be evicted before its locator is
        // checked. Keep the original absence interval across that attempt.
        if self.evicted == evicted {
            return;
        }
        *self = Self {
            excluded: self.excluded,
            rebind_pass: self.rebind_pass,
            evicted,
            ..Self::default()
        };
    }

    pub(super) fn observe_eof(
        &mut self,
        offset: u64,
        turn_started: Instant,
        clock: impl FnOnce() -> Instant,
    ) {
        // A blocking probe can straddle the deadline. Measure from completion
        // of the first EOF to the start of a turn that successfully saw EOF.
        let interval = self.eof.get_or_insert_with(|| EofInterval {
            offset,
            first_observed: clock(),
            latest_turn_started: turn_started,
        });
        interval.latest_turn_started = turn_started;
    }

    pub(super) fn observe_growth(&mut self) {
        self.eof = None;
    }

    /// Carry disappearance evidence into a reset generation (such as `on_truncate: read_new`),
    /// clearing the old-epoch EOF interval so `rotate_wait` must elapse fresh on the new stream.
    pub(crate) fn into_reset_generation(mut self, locator: Option<FileLocator>) -> Self {
        self.eof = None;
        match locator {
            Some(locator) => {
                self.validated_locator = Some(locator);
                self.evicted = false;
                self.rebound_since_open = false;
                self.absent_since = None;
            }
            None => {
                if self.validated_locator.is_some() {
                    self.set_evicted(true);
                }
            }
        }
        self
    }

    /// Feed synchronous reconciler callbacks in order. The lifecycle owner maps
    /// this reader to its lifetime-unique discovery ID and forwards global events
    /// as well as this ID's events, including those from an unfinished pass.
    pub(crate) fn observe(&mut self, id: TrackedId, evidence: &Evidence<'_>) {
        if self.excluded {
            return;
        }
        match evidence {
            Evidence::Completed(pass) => {
                self.rebind_pass =
                    (pass.complete && !self.missing_this_pass).then_some((id, pass.generation));
                // An admitted reader may need a new opener path even before its
                // first validated handle, but cannot accumulate absence then.
                if !self.evicted && self.validated_locator.is_none() {
                    self.missing_this_pass = false;
                    return;
                }
                if self.evicted && pass.complete && self.missing_this_pass {
                    let _ = self.absent_since.get_or_insert(pass.finished);
                } else {
                    self.absent_since = None;
                }
                self.confirmed_missing = pass.complete
                    && self.missing_this_pass
                    && self.confirm_after.is_some_and(|end| pass.started > end);
                if pass.complete && self.missing_this_pass {
                    let _ = self.confirm_after.get_or_insert(pass.finished);
                } else if !pass.complete && self.confirm_after.is_some() {
                    self.confirm_after = Some(pass.finished);
                }
                self.missing_this_pass = false;
            }
            Evidence::Disappeared(file) if *file == id => {
                self.rebind_pass = None;
                self.missing_this_pass = true;
            }
            Evidence::Validated {
                file, observation, ..
            } if *file == id => {
                self.absent_since = None;
                self.rebind_pass = None;
                self.confirmed_missing = false;
                if self.validated_locator.is_some() && observation.locator == self.validated_locator
                {
                    self.reset_missing();
                    if let (Some(size), Some(eof)) = (observation.size, &self.eof)
                        && size > eof.offset
                    {
                        self.observe_growth();
                    }
                }
            }
            Evidence::Present(file) if *file == id => {
                self.absent_since = None;
                self.rebind_pass = None;
                self.confirmed_missing = false;
            }
            Evidence::Excluded(file) if *file == id => {
                self.reset_missing();
                self.excluded = true;
            }
            Evidence::RootChanged(_)
            | Evidence::ParentChanged(_)
            | Evidence::CoverageLost(ScanReason::RootChanged) => self.reset_missing(),
            Evidence::CoverageLost(_) => {
                self.absent_since = None;
                self.rebind_pass = None;
                self.confirmed_missing = false;
            }
            _ => {}
        }
    }

    fn reset_missing(&mut self) {
        self.rebind_pass = None;
        self.absent_since = None;
        self.confirmed_missing = false;
        self.confirm_after = None;
        self.missing_this_pass = false;
    }

    /// Sample at a point serialized with discovery delivery and read activity.
    /// Framing, delivery and durable progress remain separate preconditions.
    pub(crate) fn discovery_and_eof_inactivity_met(&self, rotation: &Rotation) -> bool {
        self.confirmed_missing
            && self.eof.as_ref().is_some_and(|interval| {
                interval
                    .latest_turn_started
                    .checked_duration_since(interval.first_observed)
                    .is_some_and(|idle| idle >= rotation.rotate_wait)
            })
    }

    /// Returns whether disappearance tracking currently holds pending or confirmed missing evidence.
    pub(crate) fn is_missing(&self) -> bool {
        self.confirm_after.is_some()
    }

    /// Returns whether two qualifying missing passes have confirmed disappearance.
    pub(crate) fn is_confirmed_missing(&self) -> bool {
        self.confirmed_missing
    }

    /// Returns whether the reader's descriptor is currently evicted.
    pub(crate) fn is_evicted(&self) -> bool {
        self.evicted
    }

    /// Returns whether a closed-handle reader has recorded complete-pass absence.
    pub(crate) fn has_closed_handle_absence(&self) -> bool {
        self.evicted && self.absent_since.is_some()
    }

    /// Earliest monotonic instant at which a serialized EOF recheck can satisfy
    /// `rotation.rotate_wait` after disappearance is confirmed.
    pub(crate) fn eof_recheck_deadline(&self, rotation: &Rotation) -> Option<Instant> {
        if !self.confirmed_missing {
            return None;
        }
        self.eof
            .as_ref()
            .and_then(|interval| interval.first_observed.checked_add(rotation.rotate_wait))
    }
}

/// High-severity lifecycle report. The absence clock starts at reconciliation
/// completion, even when delivery delays the handoff to the lifecycle owner.
#[must_use]
#[derive(Debug)]
pub(crate) struct LateWriteCaptureLimitation {
    pub file_id: cp::FileId,
    pub absent_since: Duration,
    pub lease: LeaseGuard,
}

impl<I: ReaderIo> Scheduler<I> {
    /// Forward ordered discovery evidence with the current path used by this
    /// reader's opener. Full evidence for an unchanged Live binding can resume
    /// the reader without publishing a new path or writing its checkpoint.
    /// When discovery observes a fingerprint or size mismatch for a resident
    /// reader's locator, arm handle revalidation before the next read.
    pub(crate) fn observe_discovery(
        &mut self,
        key: ReaderKey,
        id: TrackedId,
        evidence: &Evidence<'_>,
        opener_path: &Path,
    ) -> Result<bool, LifecycleRefusal> {
        if self.terminal.is_some() {
            return Err(LifecycleRefusal::Stopped);
        }
        let reader = self.reader_mut(key)?;
        if reader.read_state == super::ReadState::Halted {
            return Ok(false);
        }
        reader.disappearance.observe(id, evidence);
        let Evidence::Validated {
            file,
            observation,
            at_live_reader_binding,
        } = evidence
        else {
            return Ok(false);
        };
        if *file != id || observation.locator != Some(reader.lease.locator()) {
            return Ok(false);
        }
        let wake_for_revalidation = if reader.handle.is_some()
            && discovery_continuity_mismatch(&reader.evidence, &reader.window, observation)
        {
            reader.validation = Some(super::Validation::default());
            reader.failures == 0
        } else {
            false
        };
        let resume_live =
            *at_live_reader_binding && observation.path.as_os_str() == opener_path.as_os_str();
        if wake_for_revalidation {
            self.wake_reader(key);
        }
        if !resume_live {
            return Ok(false);
        }
        self.resume_awaiting_discovery(key)
    }

    /// Install the current publication and return whether a parked reader was queued.
    /// Running readers keep their existing scheduling and retry deadlines.
    /// The callback returns false if it cannot update this key and must then
    /// leave its path unchanged. No checkpoint or reader progress is changed.
    pub(crate) fn resume_after_rebind(
        &mut self,
        key: ReaderKey,
        binding: &PublishedReaderBinding,
        install_path: impl FnOnce(ReaderKey, &Path) -> bool,
    ) -> Result<bool, LifecycleRefusal> {
        if self.terminal.is_some() {
            return Err(LifecycleRefusal::Stopped);
        }
        let reader = self.reader_mut(key)?;
        if reader.read_state == super::ReadState::Halted || reader.disappearance.excluded {
            return Ok(false);
        }
        let Some(path) = binding.path_for(reader.disappearance.rebind_pass, reader.lease.locator())
        else {
            return Ok(false);
        };
        if !install_path(key, path) {
            return Err(LifecycleRefusal::BindingNotInstalled);
        }
        reader.disappearance.rebind_pass = None;
        reader.disappearance.rebound_since_open =
            reader.disappearance.evicted && reader.handle.is_some();
        self.resume_awaiting_discovery(key)
    }

    fn resume_awaiting_discovery(&mut self, key: ReaderKey) -> Result<bool, LifecycleRefusal> {
        let reader = self.reader_mut(key)?;
        if reader.read_state != super::ReadState::AwaitingDiscovery
            || reader.handle.is_some()
            || reader.disappearance.excluded
        {
            return Ok(false);
        }
        reader.read_state = super::ReadState::Running;
        self.ready.push_back(key.0 as usize);
        Ok(true)
    }

    /// Returns the earliest `rotate_wait` EOF recheck deadline for a running reader
    /// currently parked on an EOF timer (not on an error retry backoff) whose
    /// disappearance has been confirmed by discovery.
    pub(crate) fn next_eof_recheck_deadline(
        &self,
        key: ReaderKey,
        rotation: &Rotation,
    ) -> Option<Instant> {
        if self.terminal.is_some() {
            return None;
        }
        let id = usize::try_from(key.0).ok()?;
        let reader = self.readers.get(id)?.as_ref()?;
        if reader.key != key
            || reader.read_state != super::ReadState::Running
            || reader.failures != 0
        {
            return None;
        }
        // Check O(1) rotation eligibility before scanning `deadlines` so idle non-rotating readers stay O(1).
        let deadline = reader.disappearance.eof_recheck_deadline(rotation)?;
        self.deadlines
            .iter()
            .any(|(_, entry)| *entry == id)
            .then_some(deadline)
    }

    /// Sample after forwarding discovery callbacks, with source turns paused.
    /// The lifecycle owner reports this limitation and explicitly releases the lease.
    pub(crate) fn contain_disappearance<C: Fn() -> Instant>(
        &mut self,
        key: ReaderKey,
        delivery: &mut Delivery<Batcher<C>>,
        owner: &IdentityOwner,
        now: Instant,
    ) -> Result<LateWriteCaptureLimitation, LifecycleRefusal> {
        let reader = self.removable_reader(key)?;
        let absent_since = reader
            .disappearance
            .absent_since
            .filter(|_| reader.handle.is_none() && reader.read_state != super::ReadState::Halted)
            .ok_or(LifecycleRefusal::NoClosedHandleAbsence)?;
        if owner.is_stopped() || delivery.is_stopped() {
            return Err(LifecycleRefusal::Stopped);
        }
        if owner.has_pending_write() {
            return Err(LifecycleRefusal::PendingDelivery);
        }
        let sink = delivery
            .builder_mut(now)
            .ok_or(LifecycleRefusal::PendingDelivery)?;
        let file_id = reader.file_id;
        let record = owner
            .state()
            .map_err(|_| LifecycleRefusal::Stopped)?
            .get(&file_id)
            .ok_or(LifecycleRefusal::UnappliedProgress)?;
        if !reader.owns_active_record(record)
            || record.committed_offset != reader.evidence.applied_offset
            || record.committed_frontier_guard != reader.evidence.applied_guard
        {
            return Err(LifecycleRefusal::UnappliedProgress);
        }
        let lease = self.remove_reader(key, sink, record.framing_resume)?;
        Ok(LateWriteCaptureLimitation {
            file_id,
            absent_since,
            lease,
        })
    }
}

/// Returns whether a validated discovery observation for the same locator conflicts with
/// the reader's cached prefix fingerprint, size frontier, or overlapping provisional window.
fn discovery_continuity_mismatch(
    evidence: &super::Evidence,
    window: &super::Window,
    observation: &super::super::discovery::Observation,
) -> bool {
    let observed = &observation.fingerprint;
    if !evidence.fingerprint.is_empty() {
        let expected_end = evidence
            .fingerprint_offset
            .saturating_add(evidence.fingerprint.len() as u64);
        if observation.size.is_some_and(|size| size < expected_end) {
            return true;
        }
        if !observed.is_empty() && !observed.starts_with(&evidence.fingerprint) {
            return true;
        }
    }
    if observation.size.is_some_and(|size| {
        size < window
            .end
            .max(evidence.applied_offset)
            .max(evidence.resume_end)
    }) {
        return true;
    }
    if !observed.is_empty() && window.end > 0 {
        let win_bytes = window.bytes();
        let win_start = window.end - win_bytes.len() as u64;
        let fp_start = evidence.fingerprint_offset;
        let fp_end = fp_start.saturating_add(observed.len() as u64);
        let overlap_start = win_start.max(fp_start);
        let overlap_end = window.end.min(fp_end);
        if overlap_start < overlap_end {
            let win_off = (overlap_start - win_start) as usize;
            let fp_off = (overlap_start - fp_start) as usize;
            let len = (overlap_end - overlap_start) as usize;
            if win_bytes[win_off..win_off + len] != observed[fp_off..fp_off + len] {
                return true;
            }
        }
    }
    false
}
