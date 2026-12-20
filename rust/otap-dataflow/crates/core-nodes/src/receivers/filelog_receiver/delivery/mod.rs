// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded multi-in-flight retained-batch delivery. See `../docs/delivery.md` for worker boundaries.

use super::{
    config::{RetryExhaustion, ValidatedInputs},
    identity::{IdentityError, IdentityOwner},
};
use otel_arrow_dfe_channel::error::SendError;
use otel_arrow_dfe_engine::{
    Interests, MessageSourceLocalEffectHandlerExtension, ProducerEffectHandlerExtension,
    control::{CallData, Context8u8},
    error::TypedError,
};
use otel_arrow_dfe_filelog_checkpoint::{self as cp, store::Durability};
use otel_arrow_dfe_otap::pdata::{Context, OtapPdata};
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use std::{
    collections::VecDeque,
    future::Future,
    time::{Duration, Instant},
};

/// Borrowed view of the batch builder's retained output. No ownership transfer.
pub(crate) struct BatchView<'a> {
    pub records: &'a OtapArrowRecords,
    pub progress: &'a [cp::UpdateProgress],
    pub record_count: u64,
    pub body_bytes: u64,
}

/// Batch-builder access used by delivery without transferring retained ownership.
/// Implement with `retained_len()`, `retained_at()`, `release_records()`, and `release_applied()`.
/// Carry-over stays in that builder.
pub(crate) trait RetainedBatch {
    type Error: std::error::Error + Send + Sync + 'static;
    fn failure(&self) -> Option<Self::Error>;
    fn retained_len(&self) -> usize;
    fn retained_at(&self, index: usize) -> Option<BatchView<'_>>;
    /// Drop Arrow payload buffers for an already-acknowledged retained batch while
    /// preserving its progress for ordered checkpointing and eviction vetoes.
    fn release_records(&mut self, _index: usize) {}
    fn release_applied(
        &mut self,
        applied: &[cp::UpdateProgress],
        now: Instant,
    ) -> Result<(), Self::Error>;
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum DeliveryError {
    #[error("unsupported filelog explicit-loss delivery policy")]
    UnsupportedLossPolicy,
    #[error("filelog delivery invariant violated")]
    Invariant,
    #[error("filelog delivery counter or deadline exhausted")]
    Exhausted,
    #[error("filelog delivery retry budget exhausted")]
    RetryExhausted,
    #[error("filelog batch builder failed")]
    Batch(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Checkpoint(#[from] IdentityError),
}

/// The component responsible for resolving an outstanding authority write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingOwner {
    Batch,
    Growth,
    Host,
}

/// Recoverable blocking, optionally carrying the failure that established it.
#[derive(Debug)]
pub(crate) struct Blocked {
    pub owner: PendingOwner,
    pub cause: Option<IdentityError>,
}
impl Blocked {
    fn waiting(owner: PendingOwner) -> Self {
        Self { owner, cause: None }
    }
}

/// Errors are terminal; a blocked result keeps the original batch owned and live.
#[derive(Debug)]
pub(crate) enum CheckpointOutcome {
    Applied(Vec<cp::UpdateProgress>),
    NotReady,
    Blocked(Blocked),
}

/// Required synchronization and optional maintenance have distinct outcomes.
#[derive(Debug)]
pub(crate) enum SyncOutcome {
    NotReady,
    Synced,
    Blocked(Blocked),
    MaintenanceRejected(IdentityError),
}

/// Foreign work needs a host wakeup; only growth initiated here has a local retry timer.
#[derive(Clone, Copy, Debug)]
enum StoreBlock {
    Host,
    Growth(Instant),
}

/// Opaque identity carried through the engine, not inferred from payload attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Correlation {
    batch: u64,
    attempt: u64,
}
impl Correlation {
    pub(crate) fn calldata(self) -> CallData {
        [Context8u8::from(self.batch), Context8u8::from(self.attempt)]
            .into_iter()
            .collect()
    }
    pub(crate) fn from_calldata(data: &CallData) -> Option<Self> {
        (data.len() == 2).then(|| Self {
            batch: data[0].into(),
            attempt: data[1].into(),
        })
    }
}

/// One shared-buffer clone for the bounded worker-to-pipeline handoff slot.
pub(crate) struct Attempt {
    pub correlation: Correlation,
    pub output: AttemptOutput,
    records: OtapArrowRecords,
}

#[derive(Clone, Copy)]
pub(crate) struct AttemptOutput {
    pub retry: bool,
    pub first_publication: bool,
    pub record_count: u64,
    pub body_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SendOutcome {
    Accepted,
    Retryable,
    Cancelled,
}

/// Run on the async pipeline task. Subscription precedes publication. Cancellation
/// drops only this attempt's clone; the worker continues owning unresolved data.
/// The caller must service lifecycle/control while this future is pending.
pub(crate) async fn send_attempt<H>(
    handler: &H,
    attempt: Attempt,
    cancel: impl Future<Output = ()>,
) -> Result<SendOutcome, TypedError<OtapPdata>>
where
    H: ProducerEffectHandlerExtension<OtapPdata>
        + MessageSourceLocalEffectHandlerExtension<OtapPdata>,
{
    let mut data = OtapPdata::new(Context::default(), attempt.records.into());
    handler.subscribe_to(
        Interests::ACKS | Interests::NACKS,
        attempt.correlation.calldata(),
        &mut data,
    );
    tokio::select! {
        biased;
        _ = cancel => Ok(SendOutcome::Cancelled),
        result = handler.send_message_with_source_node(data) => match result {
            Ok(()) => Ok(SendOutcome::Accepted),
            Err(TypedError::ChannelSendError(SendError::Closed(_))) => Ok(SendOutcome::Retryable),
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotPhase {
    Sending,
    Awaiting,
    Backoff(Instant),
    Authorized,
    Resolving(Instant),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, otel_arrow_dfe_telemetry_macros::AttributeEnum)]
pub(super) enum PauseReason {
    DownstreamNack,
    ClosedOutput,
}

/// Per-batch delivery state inside the bounded ordered in-flight window.
struct Slot {
    phase: SlotPhase,
    correlation: Correlation,
    used: u64,
    delay: Duration,
    /// Latched once this slot enters retry backoff so no new reads or slots are admitted
    /// until the retried batch is Acked and checkpointed.
    retrying: bool,
    published: bool,
    exhausted: bool,
}

/// Worker-local state; all checkpoint methods execute on the read/checkpoint worker.
/// Maintains an ordered window of up to `batch.max_in_flight` sealed batches.
/// `slots[i]` maps 1-to-1 to `builder.retained_at(i)`, and checkpointing advances
/// strictly from the contiguous Acked prefix at the head of the window.
pub(crate) struct Delivery<B> {
    builder: B,
    max_in_flight: usize,
    stopped: bool,
    draining: bool,
    next_batch_id: u64,
    slots: VecDeque<Slot>,
    max_attempts: u64,
    initial_backoff: Duration,
    max_backoff: Duration,
    exhaustion: RetryExhaustion,
    sync_interval: Duration,
    sync_due: Option<Instant>,
    store_block: Option<StoreBlock>,
    pub stale_completions: u64,
    pub(super) retry_exhausted: u64,
    pub(super) pause: Option<(PauseReason, Instant)>,
    paused_slots: usize,
}

impl<B: RetainedBatch> Delivery<B> {
    pub fn new(builder: B, inputs: &ValidatedInputs) -> Result<Self, DeliveryError> {
        let config = inputs.settings();
        // Loss authorization needs its own observable policy integration before use.
        if config.on_retry_exhaustion == RetryExhaustion::DropAndContinue {
            return Err(DeliveryError::UnsupportedLossPolicy);
        }
        let max_in_flight = config.batch.max_in_flight as usize;
        Ok(Self {
            builder,
            max_in_flight,
            stopped: false,
            draining: false,
            next_batch_id: 0,
            slots: VecDeque::with_capacity(max_in_flight),
            max_attempts: config.retry.max_attempts,
            initial_backoff: config.retry.initial_backoff,
            max_backoff: config.retry.max_backoff,
            exhaustion: config.on_retry_exhaustion,
            sync_interval: config.checkpoint.sync_interval,
            sync_due: None,
            store_block: None,
            stale_completions: 0,
            retry_exhausted: 0,
            pause: None,
            paused_slots: 0,
        })
    }

    pub(super) fn begin_drain(&mut self) {
        self.draining = true;
    }

    pub(super) fn is_draining(&self) -> bool {
        self.draining
    }

    #[cfg(test)]
    pub(super) fn retry_deadline(&self) -> Option<Instant> {
        self.slots
            .iter()
            .filter_map(|slot| match slot.phase {
                SlotPhase::Backoff(at) => Some(at),
                _ => None,
            })
            .min()
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    fn is_resolving_batch(&self) -> bool {
        self.slots
            .front()
            .is_some_and(|slot| matches!(slot.phase, SlotPhase::Resolving(_)))
    }

    /// True while any in-flight slot has entered retry backoff (including `DeliveryPaused`)
    /// and has not yet been applied and released.
    fn has_retrying_slot(&self) -> bool {
        self.slots.iter().any(|slot| slot.retrying)
    }

    pub(super) fn reads_blocked_by_delivery(&self) -> bool {
        self.builder.retained_len() == self.max_in_flight || self.has_retrying_slot()
    }

    /// Inspect unresolved builder state for scheduler pins without permitting source work.
    pub fn builder(&self) -> &B {
        &self.builder
    }

    /// Permit source/builder work only while the in-flight window has capacity and no
    /// store block, pending checkpoint resolution, active retry/pause, or overdue sync requires attention.
    pub fn builder_mut(&mut self, now: Instant) -> Option<&mut B> {
        (!self.stopped
            && self.store_block.is_none()
            && !self.is_resolving_batch()
            && !self.has_retrying_slot()
            && self.builder.failure().is_none()
            && self.builder.retained_len() < self.max_in_flight
            && self.sync_due.is_none_or(|at| now < at))
        .then_some(&mut self.builder)
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        if self.stopped {
            return None;
        }
        match self.store_block {
            Some(StoreBlock::Host) => return None,
            Some(StoreBlock::Growth(at)) => return Some(at),
            None => {}
        }
        // An unresolved append must settle before sync or retries can run; do not spin on an overdue sync.
        if let Some(SlotPhase::Resolving(at)) = self.slots.front().map(|slot| slot.phase) {
            return Some(at);
        }
        let retry = if self.draining {
            None
        } else {
            self.slots
                .iter()
                .filter_map(|slot| match slot.phase {
                    SlotPhase::Backoff(at) => Some(at),
                    _ => None,
                })
                .min()
        };
        retry.into_iter().chain(self.sync_due).min()
    }

    /// Cancel is terminal for this coordinator and never releases the builder.
    /// Worker teardown may drop it only after all worker access has ceased.
    pub fn cancel(&mut self) {
        self.stopped = true;
    }

    fn fail<T>(&mut self, error: DeliveryError) -> Result<T, DeliveryError> {
        self.stopped = true;
        Err(error)
    }

    /// Creates the next due retry or first attempt for a newly sealed batch up to `max_in_flight`.
    /// Pending sends and completions can never time out into Ack.
    pub fn next_attempt(&mut self, now: Instant) -> Result<Option<Attempt>, DeliveryError> {
        if self.stopped {
            return Ok(None);
        }
        if let Some(error) = self.builder.failure() {
            return self.fail(DeliveryError::Batch(Box::new(error)));
        }
        if self.store_block.is_some()
            || self.is_resolving_batch()
            || self.sync_due.is_some_and(|at| now >= at)
        {
            return Ok(None);
        }
        // Prioritize due retries in window order so an earlier Nacked batch unblocks checkpointing first.
        let slot_idx = if !self.draining
            && let Some(idx) = self
                .slots
                .iter()
                .position(|slot| matches!(slot.phase, SlotPhase::Backoff(at) if now >= at))
        {
            idx
        } else if !self.has_retrying_slot()
            && self.slots.len() < self.max_in_flight
            && self.slots.len() < self.builder.retained_len()
        {
            let Some(batch) = self.next_batch_id.checked_add(1) else {
                return self.fail(DeliveryError::Exhausted);
            };
            self.next_batch_id = batch;
            self.slots.push_back(Slot {
                phase: SlotPhase::Sending,
                correlation: Correlation { batch, attempt: 0 },
                used: 0,
                delay: self.initial_backoff,
                retrying: false,
                published: false,
                exhausted: false,
            });
            self.slots.len() - 1
        } else {
            return Ok(None);
        };
        let Some(attempt) = self.slots[slot_idx].correlation.attempt.checked_add(1) else {
            return self.fail(DeliveryError::Exhausted);
        };
        let Some(batch) = self.builder.retained_at(slot_idx) else {
            return self.fail(DeliveryError::Invariant);
        };
        if batch.progress.is_empty() || batch.progress.len() > cp::WAL_MAX_OPS_PER_TX as usize {
            return self.fail(DeliveryError::Invariant);
        }
        let records = batch.records.clone();
        let slot = &mut self.slots[slot_idx];
        slot.correlation.attempt = attempt;
        slot.used = slot.used.saturating_add(1).min(self.max_attempts);
        slot.phase = SlotPhase::Sending;
        Ok(Some(Attempt {
            correlation: slot.correlation,
            output: AttemptOutput {
                retry: attempt > 1,
                first_publication: !slot.published,
                record_count: batch.record_count,
                body_bytes: batch.body_bytes,
            },
            records,
        }))
    }

    /// Host forwards publication outcome before forwarding completions for this attempt.
    pub fn sent(
        &mut self,
        id: Correlation,
        outcome: SendOutcome,
        now: Instant,
    ) -> Result<(), DeliveryError> {
        if self.stopped {
            return Ok(());
        }
        let Some(idx) = self.slots.iter().position(|slot| slot.correlation == id) else {
            return self.fail(DeliveryError::Invariant);
        };
        if self.slots[idx].phase != SlotPhase::Sending {
            return self.fail(DeliveryError::Invariant);
        }
        match outcome {
            SendOutcome::Accepted => {
                self.slots[idx].phase = SlotPhase::Awaiting;
                self.slots[idx].published = true;
            }
            SendOutcome::Retryable => return self.retry(idx, now, PauseReason::ClosedOutput),
            SendOutcome::Cancelled => self.cancel(),
        }
        Ok(())
    }

    /// Forward only engine aggregate Ack/Nack calldata, never individual destination outcomes.
    pub fn complete(
        &mut self,
        calldata: &CallData,
        ack: bool,
        now: Instant,
    ) -> Result<bool, DeliveryError> {
        let idx = (!self.stopped)
            .then(|| Correlation::from_calldata(calldata))
            .flatten()
            .and_then(|id| self.slots.iter().position(|slot| slot.correlation == id));
        let Some(idx) = idx else {
            self.stale_completions = self.stale_completions.saturating_add(1);
            return Ok(false);
        };
        if self.slots[idx].phase == SlotPhase::Sending {
            return self.fail(DeliveryError::Invariant);
        }
        if self.slots[idx].phase != SlotPhase::Awaiting {
            self.stale_completions = self.stale_completions.saturating_add(1);
            return Ok(false);
        }
        if ack {
            self.slots[idx].phase = SlotPhase::Authorized;
            if self.slots[idx].exhausted {
                self.paused_slots -= 1;
                if self.paused_slots == 0 {
                    self.pause = None;
                }
            }
            // Release Arrow buffers immediately so an out-of-order Ack behind an unacked
            // head batch does not pin payload memory while waiting to checkpoint.
            self.builder.release_records(idx);
        } else {
            self.retry(idx, now, PauseReason::DownstreamNack)?;
        }
        Ok(true)
    }

    fn retry(
        &mut self,
        idx: usize,
        now: Instant,
        reason: PauseReason,
    ) -> Result<(), DeliveryError> {
        let slot = &mut self.slots[idx];
        let delay = if slot.used >= self.max_attempts {
            if !slot.exhausted {
                slot.exhausted = true;
                self.retry_exhausted = self.retry_exhausted.saturating_add(1);
                if self.exhaustion == RetryExhaustion::Pause {
                    self.paused_slots += 1;
                    let _ = self.pause.get_or_insert((reason, now));
                }
            }
            if self.exhaustion == RetryExhaustion::Fail {
                return self.fail(DeliveryError::RetryExhausted);
            }
            self.max_backoff
        } else {
            slot.delay
        };
        let Some(at) = now.checked_add(delay) else {
            return self.fail(DeliveryError::Exhausted);
        };
        slot.delay = slot
            .delay
            .checked_mul(2)
            .unwrap_or(self.max_backoff)
            .min(self.max_backoff);
        slot.phase = SlotPhase::Backoff(at);
        slot.retrying = true;
        Ok(())
    }

    /// Observe authority state before source admission and after host-owned mutations.
    /// Never infer transaction ownership from its returned admissions: ownership was
    /// recorded when the operation started. The host must not resolve our writes.
    fn observe_authority(
        &mut self,
        owner: &IdentityOwner,
    ) -> Result<Option<PendingOwner>, DeliveryError> {
        if owner.is_stopped() {
            return self.fail(IdentityError::Stopped.into());
        }
        let ours = if self.is_resolving_batch() {
            Some(PendingOwner::Batch)
        } else if matches!(self.store_block, Some(StoreBlock::Growth(_))) {
            Some(PendingOwner::Growth)
        } else {
            None
        };
        if let Some(ours) = ours {
            if !owner.has_pending_write() {
                return self.fail(DeliveryError::Invariant);
            }
            return Ok(Some(ours));
        }
        if owner.has_pending_write() {
            self.store_block = Some(StoreBlock::Host);
            Ok(Some(PendingOwner::Host))
        } else {
            self.store_block = None;
            Ok(None)
        }
    }

    /// Store retries currently use the configured maximum delivery backoff. This
    /// is a bounded worker wakeup, independent of the delivery attempt budget.
    fn store_retry_at(&mut self, now: Instant) -> Result<Instant, DeliveryError> {
        match now.checked_add(self.max_backoff) {
            Some(at) => Ok(at),
            None => self.fail(DeliveryError::Exhausted),
        }
    }

    /// Append once after the head batch is authorized, or resolve exactly that pending append.
    /// Out-of-order Acks behind an unacked head wait here so checkpoint order stays strict.
    /// Applied progress is returned for scheduler evidence refresh before resumption.
    /// Only terminal outcomes return Err; recoverable failures preserve their cause.
    pub fn checkpoint(
        &mut self,
        owner: &mut IdentityOwner,
        now: Instant,
    ) -> Result<CheckpointOutcome, DeliveryError> {
        if self.stopped {
            return Ok(CheckpointOutcome::NotReady);
        }
        if let Some(on @ (PendingOwner::Host | PendingOwner::Growth)) =
            self.observe_authority(owner)?
        {
            return Ok(CheckpointOutcome::Blocked(Blocked::waiting(on)));
        }
        let resolving = match self.slots.front().map(|slot| slot.phase) {
            Some(SlotPhase::Authorized) => false,
            Some(SlotPhase::Resolving(at)) if now >= at => true,
            Some(SlotPhase::Resolving(_)) => {
                return Ok(CheckpointOutcome::Blocked(Blocked::waiting(
                    PendingOwner::Batch,
                )));
            }
            _ => return Ok(CheckpointOutcome::NotReady),
        };
        if let Some(error) = self.builder.failure() {
            return self.fail(DeliveryError::Batch(Box::new(error)));
        }
        let Some(batch) = self.builder.retained_at(0) else {
            return self.fail(DeliveryError::Invariant);
        };
        let progress = batch.progress.to_vec();
        let sync_due = if self.sync_interval.is_zero() || self.sync_due.is_some() {
            self.sync_due
        } else {
            match now.checked_add(self.sync_interval) {
                Some(at) => Some(at),
                None => return self.fail(DeliveryError::Exhausted),
            }
        };
        let result = if resolving {
            owner.resolve_pending().and_then(|resolved| {
                if resolved.admissions.is_empty() {
                    Ok(resolved.receipt)
                } else {
                    Err(IdentityError::StalePlan)
                }
            })
        } else {
            owner.append_checkpoint(
                progress
                    .iter()
                    .cloned()
                    .map(cp::Operation::UpdateProgress)
                    .collect(),
                if self.sync_interval.is_zero() {
                    Durability::Sync
                } else {
                    Durability::Deferred
                },
            )
        };
        match result {
            Ok(receipt) => {
                if self.sync_interval.is_zero() && !receipt.synced {
                    return self.fail(DeliveryError::Invariant);
                }
                self.sync_due = sync_due;
                // Application succeeded exactly once. Never reappend if release fails.
                self.stopped = true;
                self.builder
                    .release_applied(&progress, now)
                    .map_err(|error| DeliveryError::Batch(Box::new(error)))?;
                let _ = self.slots.pop_front();
                self.stopped = false;
                Ok(CheckpointOutcome::Applied(progress))
            }
            Err(error) if !owner.is_stopped() && owner.has_pending_write() => {
                let retry_at = self.store_retry_at(now)?;
                self.slots[0].phase = SlotPhase::Resolving(retry_at);
                Ok(CheckpointOutcome::Blocked(Blocked {
                    owner: PendingOwner::Batch,
                    cause: Some(error),
                }))
            }
            Err(error) => self.fail(error.into()),
        }
    }

    /// Observe host-owned work even without a due sync, and resolve only growth
    /// initiated by this coordinator. Call after host mutations, before source work.
    /// A successful required barrier clears its deadline even if optional growth fails.
    /// After a non-blocked success, service checkpoint and next_attempt before waiting:
    /// an Ack received during a growth block may have left immediately authorized work.
    pub fn sync(
        &mut self,
        owner: &mut IdentityOwner,
        now: Instant,
    ) -> Result<SyncOutcome, DeliveryError> {
        if self.stopped {
            return Ok(SyncOutcome::NotReady);
        }
        match self.observe_authority(owner)? {
            Some(on @ (PendingOwner::Host | PendingOwner::Batch)) => {
                return Ok(SyncOutcome::Blocked(Blocked::waiting(on)));
            }
            Some(PendingOwner::Growth) => {
                let Some(StoreBlock::Growth(at)) = self.store_block else {
                    unreachable!()
                };
                if now < at {
                    return Ok(SyncOutcome::Blocked(Blocked::waiting(PendingOwner::Growth)));
                }
                return match owner.resolve_pending() {
                    Ok(resolved) if resolved.admissions.is_empty() => {
                        self.store_block = None;
                        Ok(SyncOutcome::Synced)
                    }
                    Ok(_) => self.fail(DeliveryError::Invariant),
                    Err(error) if !owner.is_stopped() && owner.has_pending_write() => {
                        self.block_growth(error, now)
                    }
                    Err(error) => self.fail(error.into()),
                };
            }
            None => {}
        }
        if self.sync_due.is_none_or(|at| now < at) {
            return Ok(SyncOutcome::NotReady);
        }
        match owner.sync_checkpoint() {
            Ok(outcome) => {
                self.sync_due = None;
                match outcome.growth {
                    Ok(_) => Ok(SyncOutcome::Synced),
                    Err(error) if owner.is_stopped() => self.fail(error.into()),
                    Err(error) if owner.has_pending_write() => self.block_growth(error, now),
                    Err(error) => Ok(SyncOutcome::MaintenanceRejected(error)),
                }
            }
            Err(error) => self.fail(error.into()),
        }
    }

    fn block_growth(
        &mut self,
        error: IdentityError,
        now: Instant,
    ) -> Result<SyncOutcome, DeliveryError> {
        self.store_block = Some(StoreBlock::Growth(self.store_retry_at(now)?));
        Ok(SyncOutcome::Blocked(Blocked {
            owner: PendingOwner::Growth,
            cause: Some(error),
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests;
