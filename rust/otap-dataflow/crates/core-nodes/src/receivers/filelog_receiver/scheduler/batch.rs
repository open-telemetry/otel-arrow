// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Concrete batch adapter; no delivery authorization or checkpoint writes.

use super::super::{
    batch::{BatchBuilder, BatchError, Record},
    config::{FileMetadata, ValidatedInputs},
    delivery::{BatchView, RetainedBatch},
    metadata::FileMetadataAttributes,
};
use super::{Frame, ReaderKey};
use hashbrown::HashMap;
use std::{rc::Rc, time::Instant};

pub(crate) use super::super::batch::Flow;

/// Owned framed output. Source ranges and boundary/fragment evidence stay intact.
#[derive(Debug)]
pub(crate) struct Output {
    pub file_id: super::cp::FileId,
    pub key: ReaderKey,
    pub epoch: u32,
    pub frame: Frame,
    pub frontier: super::cp::CommittedFrontierWindow,
}

/// Failure explicitly returns ownership. The scheduler retains this output and
/// stops; composition must dispose it with the reader's unresolved work.
pub(crate) struct Rejected {
    pub output: Output,
}

/// Preflight includes retained batch/carry-over state
/// and all known record/byte/progress-mark limits. It runs before *every* framing
/// step, including empty-input replay, and before every source operation.
/// A preflight Stop pauses all readers, including readers already represented in
/// the batch. Composition must seal/resolve the batch or service its flush
/// deadline, then call `resume_sink` once the blocking condition clears.
///
/// Before the first turn, composition registers bounded context for each reader
/// key: file ID, epoch, initial offset and framing resume from its identity seed,
/// plus configured file metadata. The sink validates output against that context.
/// Registration and metadata updates belong to the concrete sink adapter.
///
/// Composition must service the concrete sink's flush deadline even when no
/// reader is ready or source work is paused. Reader deadlines alone are not a
/// batch timer; deadline polling must not depend on another source event.
/// The batch-builder integration must also flush when descriptor eviction finds
/// no eligible victim, then resolve progress before retrying protected readers.
pub(crate) trait BatchSink {
    fn preflight(&mut self, key: ReaderKey, epoch: u32) -> Flow;
    /// Service batch timers before starting a turn; concrete sinks sample their own clock.
    fn poll(&mut self, _now: Instant) -> Flow {
        Flow::Continue
    }
    /// Exposed even when all readers are idle or paused.
    fn next_deadline(&self) -> Option<Instant> {
        None
    }
    fn failed(&self) -> bool {
        false
    }
    /// Descriptor pressure and fail-policy idle completion must resolve an open
    /// batch before pinned handles are reclaimed or a decode failure halts work.
    fn flush(&mut self) -> Flow {
        Flow::Continue
    }
    /// Both success values consume ownership. Stop retains at most one carry-over
    /// and blocks further source/framing work. Acceptance freezes file metadata
    /// and observed time, including for carry-over; later updates cannot rewrite
    /// accepted output. After authorized batch progress application, admit any
    /// carry-over into the next batch before composition calls `resume_sink`.
    // Return the owned frame inline: failure must not allocate to preserve it.
    #[allow(clippy::result_large_err)]
    fn offer(&mut self, output: Output) -> Result<Flow, Rejected>;
    /// True while this reader/epoch owns progress in an open batch, retained
    /// batch, or carry-over. Sealing, sending, or Ack alone cannot clear the
    /// eviction veto: retained progress must be applied by its authority first.
    /// Carry-over keeps the veto after the preceding batch is released.
    fn unresolved(&self, key: ReaderKey, epoch: u32) -> bool;
}

struct Source {
    file_id: super::cp::FileId,
    epoch: u32,
    next_offset: u64,
    resume: super::cp::FramingResume,
    metadata: Rc<FileMetadataAttributes>,
}

/// One worker's source context and concrete batch storage; no extra handoff queue.
pub(crate) struct Batcher<C = fn() -> Instant> {
    pub builder: BatchBuilder,
    #[cfg(all(test, feature = "experimental-filelog"))]
    pub(crate) frames: usize,
    sources: HashMap<ReaderKey, Source>,
    max_sources: usize,
    monotonic_time: C,
    observed_time: fn() -> u64,
    metadata_policy: FileMetadata,
    failure: Option<BatchError>,
}

impl<C: Fn() -> Instant> Batcher<C> {
    pub(crate) fn new(
        inputs: &ValidatedInputs,
        monotonic_time: C,
        observed_time: fn() -> u64,
    ) -> Self {
        Self {
            builder: BatchBuilder::new(inputs),
            #[cfg(all(test, feature = "experimental-filelog"))]
            frames: 0,
            sources: HashMap::new(),
            max_sources: inputs.settings().limits.max_tracked_files as usize,
            monotonic_time,
            observed_time,
            metadata_policy: inputs.settings().include_file_metadata,
            failure: None,
        }
    }

    /// Register alongside Scheduler::admit, from the same authoritative seed.
    pub(crate) fn register(
        &mut self,
        key: ReaderKey,
        file_id: super::cp::FileId,
        epoch: u32,
        offset: u64,
        resume: super::cp::FramingResume,
        path: &super::cp::AdvisoryPath,
    ) -> Result<(), BatchError> {
        if self.sources.len() == self.max_sources
            || self
                .sources
                .iter()
                .any(|(registered, source)| registered.0 == key.0 || source.file_id == file_id)
        {
            return Err(BatchError::Progress);
        }
        let _ = self.sources.insert(
            key,
            Source {
                file_id,
                epoch,
                next_offset: offset,
                resume,
                metadata: Rc::new(FileMetadataAttributes::project(self.metadata_policy, path)),
            },
        );
        Ok(())
    }

    /// Only the scheduler removes registrations. All checks precede mutation;
    /// a missing/stale registration is an error, not evidence of resolved progress.
    pub(super) fn unregister(
        &mut self,
        key: ReaderKey,
        file_id: super::cp::FileId,
        epoch: u32,
        applied_offset: u64,
        applied_resume: super::cp::FramingResume,
    ) -> Result<(), BatchError> {
        let source = self.sources.get(&key).ok_or(BatchError::Progress)?;
        if source.file_id != file_id
            || source.epoch != epoch
            || source.next_offset != applied_offset
            || source.resume != applied_resume
        {
            return Err(BatchError::Progress);
        }
        if self.failure().is_some() || self.builder.unresolved(file_id, epoch) {
            return Err(BatchError::Stopped);
        }
        let _ = self.sources.remove(&key);
        Ok(())
    }

    /// Refresh bounded path evidence without rewriting any accepted output.
    pub(crate) fn update_metadata(
        &mut self,
        key: ReaderKey,
        path: &super::cp::AdvisoryPath,
    ) -> Result<(), BatchError> {
        self.sources
            .get_mut(&key)
            .ok_or(BatchError::Progress)?
            .metadata = Rc::new(FileMetadataAttributes::project(self.metadata_policy, path));
        Ok(())
    }

    pub(crate) fn failure(&self) -> Option<&BatchError> {
        self.failure.as_ref().or_else(|| self.builder.failure())
    }
}

impl<C: Fn() -> Instant> BatchSink for Batcher<C> {
    fn poll(&mut self, _now: Instant) -> Flow {
        if self.failure().is_some() {
            return Flow::Stop;
        }
        self.builder
            .poll((self.monotonic_time)())
            .unwrap_or(Flow::Stop)
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.builder.next_deadline()
    }

    fn failed(&self) -> bool {
        self.failure().is_some()
    }

    fn preflight(&mut self, key: ReaderKey, epoch: u32) -> Flow {
        if self.failure().is_some() {
            return Flow::Stop;
        }
        let Some(source) = self.sources.get(&key) else {
            // Scheduler preflight only receives live keys. Missing registration
            // is a composition error, not temporary downstream pressure.
            self.failure = Some(BatchError::Progress);
            return Flow::Stop;
        };
        if source.epoch != epoch {
            self.failure = Some(BatchError::Progress);
            return Flow::Stop;
        }
        // Empty bodies are legal, but continuation fragment attributes are mandatory.
        let minimum = super::super::batch::RECORD_OVERHEAD
            + super::super::batch::metadata_size(&source.metadata)
            + if matches!(source.resume, super::cp::FramingResume::Continuation { .. }) {
                super::super::batch::fragment_attribute_size()
            } else {
                0
            };
        self.builder
            .preflight(source.file_id, epoch, minimum, (self.monotonic_time)())
            .unwrap_or(Flow::Stop)
    }

    fn offer(&mut self, output: Output) -> Result<Flow, Rejected> {
        let failed = self.failure().is_some();
        let Some(source) = self.sources.get_mut(&output.key) else {
            return Err(Rejected { output });
        };
        let valid = source.file_id == output.file_id
            && source.epoch == output.epoch
            && source.next_offset == output.frame.range().start
            && super::super::batch::follows(source.resume, &output.frame);
        if !valid || failed {
            self.failure = Some(BatchError::Progress);
            return Err(Rejected { output });
        }
        let key = output.key;
        let end = output.frame.range().end;
        let resume = output.frame.resume();
        let record = Record {
            file_id: output.file_id,
            epoch: output.epoch,
            frame: output.frame,
            frontier: output.frontier,
            observed_time_unix_nano: (self.observed_time)(),
            metadata: Rc::clone(&source.metadata),
        };
        match self.builder.offer(record, (self.monotonic_time)()) {
            Ok(flow) => {
                #[cfg(all(test, feature = "experimental-filelog"))]
                {
                    self.frames += 1;
                }
                source.next_offset = end;
                source.resume = resume;
                Ok(flow)
            }
            Err(rejected) => {
                self.failure = Some(rejected.error);
                let record = rejected.record;
                Err(Rejected {
                    output: Output {
                        file_id: record.file_id,
                        key,
                        epoch: record.epoch,
                        frame: record.frame,
                        frontier: record.frontier,
                    },
                })
            }
        }
    }

    fn flush(&mut self) -> Flow {
        if self.failure().is_some()
            || self.builder.seal().is_err()
            || self.builder.retained().is_some()
        {
            Flow::Stop
        } else {
            Flow::Continue
        }
    }

    fn unresolved(&self, key: ReaderKey, epoch: u32) -> bool {
        self.sources.get(&key).is_some_and(|source| {
            source.epoch == epoch && self.builder.unresolved(source.file_id, epoch)
        })
    }
}

impl<C: Fn() -> Instant> RetainedBatch for Batcher<C> {
    type Error = BatchError;

    fn failure(&self) -> Option<BatchError> {
        Batcher::failure(self).cloned()
    }

    fn retained_len(&self) -> usize {
        self.builder.retained_len()
    }

    fn retained_at(&self, index: usize) -> Option<BatchView<'_>> {
        self.builder.retained_at(index).map(|batch| BatchView {
            records: &batch.records,
            progress: &batch.progress,
            record_count: batch.record_count as u64,
            body_bytes: batch.body_bytes,
        })
    }

    fn release_records(&mut self, index: usize) {
        self.builder.release_records(index);
    }

    fn release_applied(
        &mut self,
        applied: &[super::cp::UpdateProgress],
        now: Instant,
    ) -> Result<(), BatchError> {
        self.builder.release_applied(applied, now)
    }
}
