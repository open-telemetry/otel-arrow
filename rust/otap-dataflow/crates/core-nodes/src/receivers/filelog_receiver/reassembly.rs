// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pluggable format-level reassembly boundary for source framing.
//!
//! Format-level reassemblers (for example, containerd CRI `P`/`F` assembly)
//! sit between raw source bytes and completed logical records so downstream
//! processors and OPL can parse complete payloads without owning transport
//! state. The receiver keeps ownership of source offsets, bounded partial-state
//! slots, timers, backpressure, and Ack-gated checkpoint persistence.

use std::{fmt::Debug, sync::Arc};

use otel_arrow_dfe_filelog_checkpoint::ReassemblerProfile;
use thiserror::Error;

use super::{
    framer::{LineError, PartialCompletion},
    multiline::{RecordCompletion, RecordStart, RecordStep},
};

/// Configuration, caller-contract, or terminal format-reassembly failure.
#[derive(Clone, Debug, Error)]
pub enum ReassemblyError {
    /// Invalid bounds, encoding, or continuation coordinates.
    #[error("invalid format reassembler configuration or continuation")]
    InvalidConfig,
    /// Caller must finish the active partial completion with its original reason.
    #[error("format reassembly completion is already in progress")]
    CompletionInProgress,
    /// Physical-line framing or decoding error.
    #[error(transparent)]
    Line(#[from] LineError),
    /// Bounded buffer allocation failed.
    #[error("format reassembly buffer allocation failed")]
    Allocation,
    /// Format-specific terminal failure message.
    #[error("format reassembly failed: {0}")]
    Format(String),
}

/// Failure with exact fresh-input consumption; failed-frame bytes remain unauthorized.
#[derive(Clone, Debug, Error)]
#[error("{error} (consumed {consumed} source bytes)")]
pub struct ReassemblyFailure {
    /// Fresh source bytes accepted by this failing call.
    pub consumed: usize,
    /// Failure reason.
    pub error: ReassemblyError,
}

/// Factory and static resource/profile contract for a pluggable format-level reassembler.
///
/// Implementations stay decoupled from file discovery, descriptors, batching,
/// and checkpoint I/O so the same reassembler logic can be reused across
/// formats and future stream receivers. `Send + Sync` is required because
/// `CompiledConfig` transfers to the blocking read/checkpoint worker thread
/// (`Send + 'static`) and `Scheduler::from_inputs` clones an `Arc` handle from
/// `&ValidatedInputs`; implementations must expose immutable factory metadata
/// without cross-thread mutable state.
pub trait FormatReassemblerFactory: Debug + Send + Sync {
    /// Stable format-reassembler profile metadata bound into the checkpoint
    /// framing-profile digest so enabling or changing reassembly prevents
    /// unsafe checkpoint reuse.
    fn profile(&self) -> ReassemblerProfile;

    /// Conservative peak heap bytes retained by one reassembler instance,
    /// including `size_of::<Self>()` for the boxed state, transient buffer
    /// growth overlap, and the retained body capacity of one concurrently
    /// rejected `RecordFrame`, charged against partial-state slot admission.
    /// Must return a constant value for the lifetime of the factory.
    fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError>;

    /// Extra raw source-byte lookahead the receiver must retain in its source
    /// history window so it can compute committed frontier windows at emitted
    /// record boundaries without coupling the reassembler to checkpoint
    /// internals. Must cover the maximum `history_end - frame.frame_range.end`
    /// lag (in raw source bytes, not decoded bytes) whenever a frame is emitted;
    /// otherwise frontier lookup fails with an accounting fault.
    fn lookahead_bytes(&self) -> usize {
        0
    }

    /// Maximum emitted logical record body size in bytes admitted into batches.
    /// Must be nonzero and no greater than `framing.max_record_bytes`.
    fn max_body_bytes(&self) -> usize;

    /// Whether idle completion can fail (for example, on an incomplete decoded
    /// unit under `on_decode_error: fail`), requiring the receiver to flush
    /// earlier open-batch records before invoking `complete_partial(Idle)`.
    fn can_fail_on_idle_completion(&self) -> bool {
        false
    }

    /// Construct one per-source stateful reassembler at a caller-validated
    /// source boundary (`start`).
    fn create(&self, start: RecordStart) -> Result<Box<dyn FormatReassembler>, ReassemblyError>;
}

/// Per-source stateful format-level reassembler.
///
/// Instances are constructed and driven exclusively on the single synchronous
/// read/checkpoint worker thread, so `Send` is not required. Consumes source
/// bytes in bounded steps and emits complete (or bounded
/// split/truncated/idle/EOF) logical `RecordFrame`s whose `frame_range`
/// covers the contributing source bytes. Source progress, retries, multiline
/// composition, and Ack-gated checkpoints stay outside the reassembler.
///
/// This initial contract operates as a raw-byte peer to `LineFramer` and
/// `MultilineFramer` and is limited to contiguous, single-stream reassembly
/// (`RecordFrame` carries one contiguous `frame_range`). Interleaved streams
/// requiring non-contiguous contributing range sets and downstream multiline
/// composition are outside this initial boundary (see
/// `docs/filelog-receiver.md#future-format-level-reassembly`).
pub trait FormatReassembler {
    /// Advance reassembly with fresh source bytes starting at `offset` (or
    /// empty `input` to drain buffered output). Emits at most one frame and
    /// retains no borrowed reference to `input`.
    ///
    /// Contract invariants enforced or relied upon by the scheduler and batcher:
    /// - `consumed` must satisfy `consumed <= input.len()` and `offset + consumed`
    ///   must not overflow `u64` (on both `Ok` and `Err`).
    /// - `advanced` must be `true` whenever `input` is non-empty, `consumed > 0`,
    ///   or `frame.is_some()`. Implementations must buffer incomplete input
    ///   internally; returning `advanced: false` with remaining bytes fails closed
    ///   because the scheduler discards the read buffer before the next read.
    /// - Emitted `frame_range` values must be contiguous (`start == prev.end` and
    ///   `start < end`). Split fragments (`fragment: Some(...)`) may be emitted
    ///   only when `framing.max_log_size_behavior` is `Split`.
    /// - The scheduler may drop this instance immediately after any complete
    ///   record (or at EOF when `pending_source_start()` is `None`) and later
    ///   recreate it at `RecordStart::ResumeAt(end)`.
    fn next(&mut self, offset: u64, input: &[u8]) -> Result<RecordStep, ReassemblyFailure>;

    /// Complete buffered state on a caller-authorized EOF-gated idle timeout
    /// or confirmed permanent rotation EOF. Takes no fresh input bytes, so
    /// failures report `ReassemblyError` directly.
    ///
    /// Callers repeat `complete_partial` with the same `reason` until
    /// `complete == true`; interleaved `next` calls or a mismatched `reason`
    /// should return `ReassemblyError::CompletionInProgress`. Flushed outputs
    /// must report `RecordEnding::Idle` or `RecordEnding::PermanentEof` rather
    /// than `RecordEnding::FormatComplete`.
    fn complete_partial(
        &mut self,
        reason: PartialCompletion,
    ) -> Result<RecordCompletion, ReassemblyError>;

    /// Earliest source offset of any buffered, unemitted bytes, or `None` when
    /// idle at a clean record boundary.
    fn pending_source_start(&self) -> Option<u64>;

    /// Heap capacity currently retained by this reassembler instance,
    /// unconditionally including `size_of::<Self>()` for its boxed state (the
    /// scheduler's `Partial::used` accounts only for the fat pointer).
    fn retained_capacity(&self) -> usize;
}

/// Validated, frozen factory handle and resource parameters captured once at
/// configuration time so compile-time admission and scheduler slot accounting
/// cannot drift across repeated calls.
#[derive(Clone, Debug)]
pub(crate) struct ReassemblerConfig {
    pub(crate) factory: Arc<dyn FormatReassemblerFactory>,
    pub(crate) payload_peak_bytes: usize,
    pub(crate) lookahead_bytes: usize,
    pub(crate) can_fail_on_idle_completion: bool,
}

impl ReassemblerConfig {
    /// Snapshot a factory's static resource parameters once.
    pub(crate) fn new(factory: Arc<dyn FormatReassemblerFactory>) -> Result<Self, ReassemblyError> {
        let payload_peak_bytes = factory.payload_peak_bytes()?;
        let lookahead_bytes = factory.lookahead_bytes();
        let can_fail_on_idle_completion = factory.can_fail_on_idle_completion();
        Ok(Self {
            factory,
            payload_peak_bytes,
            lookahead_bytes,
            can_fail_on_idle_completion,
        })
    }
}

#[cfg(test)]
pub(crate) struct NoopReassembler;

#[cfg(test)]
impl FormatReassembler for NoopReassembler {
    fn next(&mut self, _offset: u64, _input: &[u8]) -> Result<RecordStep, ReassemblyFailure> {
        Ok(RecordStep {
            consumed: 0,
            frame: None,
            advanced: false,
        })
    }

    fn complete_partial(
        &mut self,
        _reason: PartialCompletion,
    ) -> Result<RecordCompletion, ReassemblyError> {
        Ok(RecordCompletion {
            frame: None,
            complete: true,
        })
    }

    fn pending_source_start(&self) -> Option<u64> {
        None
    }

    fn retained_capacity(&self) -> usize {
        size_of::<Self>()
    }
}

#[cfg(test)]
#[derive(Debug)]
pub(crate) struct StubFactory {
    pub(crate) profile: ReassemblerProfile,
    pub(crate) peak_bytes: Result<usize, ReassemblyError>,
    pub(crate) lookahead: usize,
    pub(crate) max_body: usize,
    pub(crate) fail_create: bool,
}

#[cfg(test)]
impl StubFactory {
    pub(crate) fn new(max_body: usize) -> Self {
        Self {
            profile: ReassemblerProfile {
                id: "stub-v1".into(),
                config_bytes: Vec::new(),
            },
            peak_bytes: Ok(1024),
            lookahead: 0,
            max_body,
            fail_create: false,
        }
    }
}

#[cfg(test)]
impl FormatReassemblerFactory for StubFactory {
    fn profile(&self) -> ReassemblerProfile {
        self.profile.clone()
    }

    fn payload_peak_bytes(&self) -> Result<usize, ReassemblyError> {
        self.peak_bytes.clone()
    }

    fn lookahead_bytes(&self) -> usize {
        self.lookahead
    }

    fn max_body_bytes(&self) -> usize {
        self.max_body
    }

    fn create(&self, _start: RecordStart) -> Result<Box<dyn FormatReassembler>, ReassemblyError> {
        if self.fail_create {
            return Err(ReassemblyError::InvalidConfig);
        }
        Ok(Box::new(NoopReassembler))
    }
}

#[cfg(test)]
mod tests {
    use super::super::{framer::LineFramer, multiline::MultilineFramer, partial_state::Framing};

    /// Scenario: Format reassemblers are boxed inside `partial_state::Framing`.
    /// Guarantees: Adding the `Reassembler` variant does not grow `Framing` beyond the baseline `Line`/`Multiline` enum layout when reassembly is disabled.
    #[test]
    fn boxed_reassembler_adds_no_inline_framing_overhead() {
        #[allow(dead_code, clippy::large_enum_variant)]
        enum BaselineFraming {
            Line(LineFramer),
            Multiline(MultilineFramer),
        }

        assert!(size_of::<Box<dyn super::FormatReassembler>>() <= size_of::<MultilineFramer>());
        assert_eq!(size_of::<Framing>(), size_of::<BaselineFraming>());
    }
}
