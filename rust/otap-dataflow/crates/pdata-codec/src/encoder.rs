// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Encoding extension contract and prepared-output ownership model.
//!
//! Encoders are pipeline-local, reusable instances. Simple implementations can
//! return owned [`Bytes`] from [`PdataEncoder::encode`]. Implementations with a
//! scratch buffer can override [`PdataEncoder::prepare_encode`] and let a
//! synchronous consumer inspect that buffer before deciding whether an
//! asynchronous send requires detached owned bytes.

use bytes::Bytes;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::otlp::{BoundedBuf, ProtoBuffer};

use crate::CodecError;

/// Converts native OTAP Arrow records into complete encoded batches.
///
/// Instances are created lazily from a startup-resolved encoding plan and then
/// reused within one pipeline runtime. Every successful result must be
/// independently decodable; stream-relative dictionaries or state are outside
/// the pdata codec contract.
///
/// The runtime validates the records' signal against codec metadata before it
/// invokes an encoder and ensures implementation failures carry the resolved
/// codec identity and encode operation.
///
/// Implementations that only produce owned bytes need to implement [`Self::encode`].
/// Implementations with reusable storage should also override
/// [`Self::prepare_encode`] to avoid an intermediate allocation on synchronous
/// output paths.
pub trait PdataEncoder: Send {
    /// Encodes native records into an independently decodable owned batch.
    ///
    /// Ownership of `records` permits destructive or move-based encoders. The
    /// returned bytes can cross an async suspension without further detachment.
    fn encode(&mut self, records: OtapArrowRecords) -> Result<Bytes, CodecError>;

    /// Prepares output that may borrow reusable encoder storage.
    ///
    /// The default clones the records and delegates to [`Self::encode`]. A
    /// scratch-buffer implementation can return [`EncodeOutput::buffer`]. The
    /// output must be consumed or detached before another mutable codec access.
    fn prepare_encode<'a>(
        &'a mut self,
        records: &mut OtapArrowRecords,
    ) -> Result<EncodeOutput<'a>, CodecError> {
        self.encode(records.clone()).map(EncodeOutput::bytes)
    }
}

enum OutputStorage<'a> {
    Bytes(Bytes),
    Buffer(BufferOutput<'a>),
}

struct BufferOutput<'a> {
    buffer: &'a mut ProtoBuffer,
    max_retained_capacity: usize,
}

impl Drop for BufferOutput<'_> {
    fn drop(&mut self) {
        self.buffer.retain_capacity(self.max_retained_capacity);
    }
}

/// Prepared encoded output backed by owned bytes or reusable scratch storage.
///
/// Use [`AsRef`] while a synchronous transport can consume the output before
/// returning control. Use [`Self::into_bytes`] before an asynchronous send; it
/// produces owned bytes so no borrow of codec state crosses `.await`, detaching
/// scratch storage without copying only when unused slack is small and
/// otherwise copying into exact-sized bytes while keeping the scratch buffer
/// warm. [`Self::copy_into_bytes`] always keeps reusable storage attached at
/// the cost of a copy when the output is scratch-backed.
pub struct EncodeOutput<'a>(OutputStorage<'a>);

impl<'a> EncodeOutput<'a> {
    /// Wraps independently owned bytes.
    #[must_use]
    pub fn bytes(bytes: Bytes) -> Self {
        Self(OutputStorage::Bytes(bytes))
    }

    /// Borrows reusable codec storage for synchronous consumption.
    #[must_use]
    pub fn buffer(buffer: &'a mut ProtoBuffer, max_retained_capacity: usize) -> Self {
        Self(OutputStorage::Buffer(BufferOutput {
            buffer,
            max_retained_capacity,
        }))
    }

    /// Produces owned bytes for an asynchronous send.
    ///
    /// Scratch-backed output detaches zero-copy when unused slack is at most
    /// 12.5% (`capacity - len <= capacity / 8`, roughly one `jemalloc` large
    /// size-class step) to bound retained slack per in-flight send. Otherwise
    /// it returns tightly sized [`Bytes`] while keeping reusable scratch
    /// attached (or dropping oversized scratch before restoring the cap).
    #[must_use]
    pub fn into_bytes(self) -> Bytes {
        match self.0 {
            OutputStorage::Bytes(bytes) => bytes,
            OutputStorage::Buffer(output) => {
                let len = output.buffer.len();
                let capacity = output.buffer.capacity();
                if len > 0 && capacity - len <= capacity / 8 {
                    let (bytes, capacity) = output.buffer.take_into_bytes();
                    let target = capacity
                        .min(output.max_retained_capacity)
                        .min(output.buffer.limit());
                    output.buffer.ensure_capacity(target);
                    bytes
                } else if len > 0 && capacity > output.max_retained_capacity {
                    // The oversized scratch allocation will be discarded on drop anyway.
                    // Copy first, then drop the oversized scratch before allocating the
                    // capped replacement so peak heap never holds oversized scratch,
                    // copied bytes, and replacement buffer simultaneously (and avoid
                    // `Vec::shrink_to_fit`, which triggers costly `mremap` syscalls on
                    // large allocations).
                    let bytes = Bytes::copy_from_slice(output.buffer.as_ref());
                    let target = output.max_retained_capacity.min(output.buffer.limit());
                    drop(output.buffer.take_into_bytes());
                    output.buffer.ensure_capacity(target);
                    bytes
                } else {
                    Bytes::copy_from_slice(output.buffer.as_ref())
                }
            }
        }
    }

    /// Keeps scratch attached and copies only when output uses that scratch.
    #[must_use]
    pub fn copy_into_bytes(self) -> Bytes {
        match self.0 {
            OutputStorage::Bytes(bytes) => bytes,
            OutputStorage::Buffer(output) => Bytes::copy_from_slice(output.buffer.as_ref()),
        }
    }
}

impl AsRef<[u8]> for EncodeOutput<'_> {
    fn as_ref(&self) -> &[u8] {
        match &self.0 {
            OutputStorage::Bytes(bytes) => bytes,
            OutputStorage::Buffer(output) => output.buffer.as_ref(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: Scratch-backed output uses only half of its allocated capacity.
    /// Guarantees: `into_bytes` returns exact-sized bytes without pinning slack
    /// and keeps the warm scratch allocation attached in place.
    #[test]
    fn into_bytes_copies_and_keeps_warm_scratch_when_slack_exceeds_threshold() {
        const CAP: usize = 1024 * 1024;
        const LEN: usize = 512 * 1024;
        let mut buffer = ProtoBuffer::with_capacity(CAP);
        buffer.try_extend_slice(&vec![0xAB; LEN]).unwrap();

        let output = EncodeOutput::buffer(&mut buffer, CAP);
        let scratch_ptr = output.as_ref().as_ptr();
        let bytes = output.into_bytes();

        assert_eq!(bytes.len(), LEN);
        assert_ne!(bytes.as_ptr(), scratch_ptr);
        assert_eq!(Vec::from(bytes).capacity(), LEN);
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), CAP);
        assert_eq!(buffer.as_ref().as_ptr(), scratch_ptr);
    }

    /// Scenario: Scratch-backed output fills at least 87.5% of its capacity.
    /// Guarantees: `into_bytes` detaches zero-copy and restores scratch up to
    /// the retained cap.
    #[test]
    fn into_bytes_detaches_zero_copy_when_slack_within_threshold() {
        const CAP: usize = 1024 * 1024;
        const LEN: usize = 950 * 1024;
        let mut buffer = ProtoBuffer::with_capacity(CAP);
        buffer.try_extend_slice(&vec![0xCD; LEN]).unwrap();

        let output = EncodeOutput::buffer(&mut buffer, CAP);
        let scratch_ptr = output.as_ref().as_ptr();
        let bytes = output.into_bytes();

        assert_eq!(bytes.len(), LEN);
        assert_eq!(bytes.as_ptr(), scratch_ptr);
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), CAP);
    }

    /// Scenario: Scratch-backed output lands on and just past the exact 12.5% slack cutoff,
    /// including a non-multiple-of-8 capacity.
    /// Guarantees: `capacity - len <= capacity / 8` detaches zero-copy while one byte more
    /// slack copies into exact-sized bytes and retains the scratch buffer in place.
    #[test]
    fn into_bytes_enforces_exact_slack_boundary() {
        for cap in [1024 * 1024usize, 15usize] {
            let max_detach_slack = cap / 8;
            let detach_len = cap - max_detach_slack;
            let copy_len = detach_len - 1;

            // Exact boundary: detaches zero-copy.
            let mut buffer = ProtoBuffer::with_capacity(cap);
            let actual_cap = buffer.capacity();
            assert_eq!(actual_cap, cap);
            buffer.try_extend_slice(&vec![0x5A; detach_len]).unwrap();
            let output = EncodeOutput::buffer(&mut buffer, cap);
            let scratch_ptr = output.as_ref().as_ptr();
            let bytes = output.into_bytes();
            assert_eq!(bytes.len(), detach_len);
            assert_eq!(bytes.as_ptr(), scratch_ptr);
            assert!(buffer.is_empty());
            assert_eq!(buffer.capacity(), cap);

            // One byte over boundary: copies into exact-sized Bytes, keeps scratch.
            let mut buffer = ProtoBuffer::with_capacity(cap);
            buffer.try_extend_slice(&vec![0xA5; copy_len]).unwrap();
            let output = EncodeOutput::buffer(&mut buffer, cap);
            let scratch_ptr = output.as_ref().as_ptr();
            let bytes = output.into_bytes();
            assert_eq!(bytes.len(), copy_len);
            assert_ne!(bytes.as_ptr(), scratch_ptr);
            assert_eq!(Vec::from(bytes).capacity(), copy_len);
            assert!(buffer.is_empty());
            assert_eq!(buffer.capacity(), cap);
            assert_eq!(buffer.as_ref().as_ptr(), scratch_ptr);
        }
    }

    /// Scenario: Scratch-backed output is empty after a prior large allocation.
    /// Guarantees: `into_bytes` returns empty bytes without freeing and
    /// reallocating the warm scratch buffer.
    #[test]
    fn into_bytes_keeps_scratch_attached_for_empty_output() {
        const CAP: usize = 64 * 1024;
        let mut buffer = ProtoBuffer::with_capacity(CAP);
        let scratch_ptr = buffer.as_ref().as_ptr();

        let bytes = EncodeOutput::buffer(&mut buffer, CAP).into_bytes();

        assert!(bytes.is_empty());
        assert_eq!(buffer.capacity(), CAP);
        assert_eq!(buffer.as_ref().as_ptr(), scratch_ptr);
    }

    /// Scenario: Output grows past `max_retained_capacity` with either high or low slack.
    /// Guarantees: Retained scratch capacity is always bounded and high-slack
    /// output does not pin oversized capacity in detached bytes.
    #[test]
    fn into_bytes_bounds_retained_capacity_after_oversized_burst() {
        const MAX_RETAINED: usize = 64 * 1024;
        const OVERSIZED_CAP: usize = 128 * 1024;

        // High-slack burst: exact-sized bytes returned, scratch restored to cap.
        let mut buffer = ProtoBuffer::with_capacity(OVERSIZED_CAP);
        let high_slack_len = 70 * 1024;
        buffer
            .try_extend_slice(&vec![0x11; high_slack_len])
            .unwrap();
        let bytes = EncodeOutput::buffer(&mut buffer, MAX_RETAINED).into_bytes();
        assert_eq!(bytes.len(), high_slack_len);
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), MAX_RETAINED);
        assert_ne!(buffer.as_ref().as_ptr(), bytes.as_ptr());
        assert_eq!(Vec::from(bytes).capacity(), high_slack_len);

        // Low-slack burst: detached zero-copy, scratch restored up to cap.
        let mut buffer = ProtoBuffer::with_capacity(OVERSIZED_CAP);
        let low_slack_len = 120 * 1024;
        buffer.try_extend_slice(&vec![0x22; low_slack_len]).unwrap();
        let output = EncodeOutput::buffer(&mut buffer, MAX_RETAINED);
        let ptr = output.as_ref().as_ptr();
        let bytes = output.into_bytes();
        assert_eq!(bytes.len(), low_slack_len);
        assert_eq!(bytes.as_ptr(), ptr);
        assert!(buffer.is_empty());
        assert_eq!(buffer.capacity(), MAX_RETAINED);
        assert_ne!(buffer.as_ref().as_ptr(), bytes.as_ptr());
    }
}
