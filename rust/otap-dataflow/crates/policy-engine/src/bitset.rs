// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Lazily allocated dense bitset and reusable scratch buffer pool backed by Arrow buffer
//! primitives for predicate and rule masks.

// Crate-internal bitset and pool are exercised by unit tests until downstream engine modules wire
// them up.
#![allow(dead_code)]

use arrow_array::{Array, BooleanArray};
use arrow_buffer::bit_chunk_iterator::{BitChunks, UnalignedBitChunk};
use arrow_buffer::bit_iterator::BitIndexU32Iterator;
use arrow_buffer::{BooleanBuffer, MutableBuffer, NullBuffer, bit_util};

/// Lazily allocated dense bitset backed by an Arrow [`MutableBuffer`] of LSB-first packed bits.
///
/// Remains empty (0 heap bytes) until the first bit is inserted. Keeps byte length a multiple of
/// 8 bytes (64-bit words) so Arrow's word-wise bitwise helpers, [`BitIndexU32Iterator`], and
/// zero-copy [`BooleanBuffer`] handoff work without extra copies.
#[derive(Debug)]
pub(crate) struct DenseBitset {
    buf: MutableBuffer,
}

impl Default for DenseBitset {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for DenseBitset {
    fn clone(&self) -> Self {
        if self.buf.is_empty() {
            return Self::new();
        }
        let mut buf = MutableBuffer::with_capacity(self.buf.len());
        buf.extend_from_slice(self.buf.as_slice());
        Self { buf }
    }
}

impl PartialEq for DenseBitset {
    fn eq(&self, other: &Self) -> bool {
        let a = self.buf.as_slice();
        let b = other.buf.as_slice();
        let min_len = a.len().min(b.len());
        a[..min_len] == b[..min_len]
            && a[min_len..].iter().all(|&byte| byte == 0)
            && b[min_len..].iter().all(|&byte| byte == 0)
    }
}

impl Eq for DenseBitset {}

impl DenseBitset {
    /// Creates an empty bitset with zero heap allocation.
    #[inline]
    #[must_use]
    pub(crate) fn new() -> Self {
        Self {
            buf: MutableBuffer::new(0),
        }
    }

    /// Creates a dense bitset with all bits in `0..num_rows` set, reusing a buffer from `pool`.
    #[must_use]
    pub(crate) fn full_with_pool(num_rows: usize, pool: &mut BitsetBufferPool) -> Self {
        if num_rows == 0 {
            return Self::new();
        }
        let num_bytes = num_rows.div_ceil(64) * 8;
        let mut buf = pool.take_filled(num_bytes, u8::MAX);
        let rem = num_rows & 63;
        if rem != 0 {
            let tail = ((1u64 << rem) - 1).to_le_bytes();
            buf.as_slice_mut()[num_bytes - 8..num_bytes].copy_from_slice(&tail);
        }
        Self { buf }
    }

    /// Creates a bitset containing all indices from `iter` (used in unit tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn from_indices(iter: impl IntoIterator<Item = u32>) -> Self {
        let mut bs = Self::new();
        for idx in iter {
            bs.insert(idx);
        }
        bs
    }

    #[inline]
    fn bit_len(&self) -> usize {
        self.buf.len() * 8
    }

    /// Returns the number of allocated 64-bit words currently stored in this bitset.
    #[inline]
    #[must_use]
    pub(crate) fn word_len(&self) -> usize {
        self.buf.len() / 8
    }

    /// Returns the 64-bit word at `word_idx` (caller must ensure `word_idx < self.word_len()`).
    #[inline]
    #[must_use]
    pub(crate) fn word_at(&self, word_idx: usize) -> u64 {
        let start = word_idx * 8;
        let s = &self.buf.as_slice()[start..start + 8];
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    }

    /// Returns `true` if no bits are set.
    #[inline]
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.buf.as_slice().iter().all(|&b| b == 0)
    }

    /// Returns the number of set bits.
    #[inline]
    #[must_use]
    pub(crate) fn len(&self) -> u64 {
        UnalignedBitChunk::new(self.buf.as_slice(), 0, self.bit_len()).count_ones() as u64
    }

    /// Returns the number of set bits within `0..num_bits`.
    #[inline]
    #[must_use]
    pub(crate) fn count_ones_prefix(&self, num_bits: usize) -> usize {
        let bits = num_bits.min(self.bit_len());
        UnalignedBitChunk::new(self.buf.as_slice(), 0, bits).count_ones()
    }

    /// Returns `true` if `idx` is set.
    #[inline]
    #[must_use]
    pub(crate) fn contains(&self, idx: u32) -> bool {
        let bit = idx as usize;
        bit < self.bit_len() && bit_util::get_bit(self.buf.as_slice(), bit)
    }

    /// Sets bit `idx`, growing the backing buffer as needed.
    #[inline]
    pub(crate) fn insert(&mut self, idx: u32) {
        let bit = idx as usize;
        let needed_bytes = ((bit >> 6) + 1) * 8;
        if needed_bytes > self.buf.len() {
            self.buf.resize(needed_bytes, 0);
        }
        bit_util::set_bit(self.buf.as_slice_mut(), bit);
    }

    /// Sets bit `idx`, drawing a pre-zeroed backing buffer of at least `min_words` 64-bit words
    /// from `pool` on first insertion.
    #[inline]
    pub(crate) fn insert_with_pool(
        &mut self,
        idx: u32,
        min_words: usize,
        pool: &mut BitsetBufferPool,
    ) {
        let bit = idx as usize;
        if bit < self.bit_len() {
            bit_util::set_bit(self.buf.as_slice_mut(), bit);
            return;
        }
        self.insert_grow_with_pool(bit, min_words, pool);
    }

    #[cold]
    fn insert_grow_with_pool(&mut self, bit: usize, min_words: usize, pool: &mut BitsetBufferPool) {
        let needed_bytes = min_words.max((bit >> 6) + 1) * 8;
        if self.buf.capacity() == 0 {
            self.buf = pool.take_zeroed(needed_bytes);
        } else {
            self.buf.resize(needed_bytes, 0);
        }
        bit_util::set_bit(self.buf.as_slice_mut(), bit);
    }

    /// Computes `self |= other` in place, drawing a backing buffer from `pool` when `self` has no
    /// allocation yet.
    #[inline]
    pub(crate) fn or_assign_with_pool(&mut self, other: &Self, pool: &mut BitsetBufferPool) {
        if other.buf.is_empty() {
            return;
        }
        if self.buf.is_empty() {
            if other.is_empty() {
                return;
            }
            if self.buf.capacity() == 0 {
                self.buf = pool.take_slice(other.buf.as_slice());
            } else {
                self.buf.extend_from_slice(other.buf.as_slice());
            }
            return;
        }
        if self.buf.len() < other.buf.len() {
            self.buf.resize(other.buf.len(), 0);
        }
        bit_util::apply_bitwise_binary_op(
            self.buf.as_slice_mut(),
            0,
            other.buf.as_slice(),
            0,
            other.bit_len(),
            |a, b| a | b,
        );
    }

    /// Builds a [`DenseBitset`] from an Arrow [`BooleanArray`] intersected with an optional `mask`.
    ///
    /// When `nulls_match` is `false`, null entries evaluate to `0`. When `nulls_match` is `true`,
    /// null entries within `0..arr.len()` evaluate to `1` (used for OTAP `default_values_optional`
    /// columns whose null slots encode a matching default value). Remains empty (zero allocation)
    /// if no bits survive.
    #[must_use]
    pub(crate) fn from_boolean_array(
        arr: &BooleanArray,
        nulls_match: bool,
        mask: Option<&Self>,
        pool: &mut BitsetBufferPool,
    ) -> Self {
        let mut out = Self::new();
        out.or_boolean_array_with_pool(arr, nulls_match, mask, pool);
        out
    }

    /// Bitwise-ORs an Arrow [`BooleanArray`] (intersected with optional `mask`) into `self`.
    ///
    /// Lazily draws a backing buffer from `pool` only when at least one non-zero word is produced.
    pub(crate) fn or_boolean_array_with_pool(
        &mut self,
        arr: &BooleanArray,
        nulls_match: bool,
        mask: Option<&Self>,
        pool: &mut BitsetBufferPool,
    ) {
        self.or_boolean_array_impl(arr, false, nulls_match, mask, pool);
    }

    /// Bitwise-ORs valid `false` slots of an Arrow [`BooleanArray`] (intersected with optional
    /// `mask`) into `self`. Null entries evaluate to `0`.
    pub(crate) fn or_negated_boolean_array_with_pool(
        &mut self,
        arr: &BooleanArray,
        mask: Option<&Self>,
        pool: &mut BitsetBufferPool,
    ) {
        self.or_boolean_array_impl(arr, true, false, mask, pool);
    }

    fn or_boolean_array_impl(
        &mut self,
        arr: &BooleanArray,
        invert: bool,
        nulls_match: bool,
        mask: Option<&Self>,
        pool: &mut BitsetBufferPool,
    ) {
        let len = arr.len();
        if len == 0 || mask.is_some_and(Self::is_empty) {
            return;
        }
        let num_words = len.div_ceil(64);
        let max_words = match mask {
            Some(m) => num_words.min(m.word_len()),
            None => num_words,
        };
        if max_words == 0 {
            return;
        }
        let val_chunks = arr.values().bit_chunks();
        let mut val_iter = val_chunks.iter_padded();
        let null_chunks = arr.nulls().map(|n| n.inner().bit_chunks());
        let mut null_iter = null_chunks.as_ref().map(|c| c.iter_padded());
        let rem = len & 63;
        let last_word_idx = num_words - 1;
        let last_mask = if rem == 0 {
            u64::MAX
        } else {
            (1u64 << rem) - 1
        };

        for wi in 0..max_words {
            let v = val_iter.next().unwrap_or(0);
            let n = null_iter
                .as_mut()
                .map_or(u64::MAX, |it| it.next().unwrap_or(0));
            let m = mask.map_or(u64::MAX, |bs| bs.word_at(wi));
            let tail = if wi == last_word_idx {
                last_mask
            } else {
                u64::MAX
            };
            let bits = if invert {
                !v & n
            } else if nulls_match {
                v | !n
            } else {
                v & n
            };
            let w = bits & tail & m;
            if w != 0 {
                self.or_word_with_pool(wi, w, max_words, pool);
            }
        }
    }

    /// Builds a [`DenseBitset`] of valid row indices in `0..num_rows` by word-wise intersecting
    /// `col_nulls`, `parent_nulls`, and an optional `mask`.
    ///
    /// When `Some`, `col_nulls` and `parent_nulls` must have length `num_rows`.
    #[must_use]
    pub(crate) fn from_validity_buffers(
        num_rows: usize,
        col_nulls: Option<&NullBuffer>,
        parent_nulls: Option<&NullBuffer>,
        mask: Option<&Self>,
        pool: &mut BitsetBufferPool,
    ) -> Self {
        debug_assert!(col_nulls.is_none_or(|n| n.len() == num_rows));
        debug_assert!(parent_nulls.is_none_or(|n| n.len() == num_rows));
        if num_rows == 0 || mask.is_some_and(Self::is_empty) {
            return Self::new();
        }
        if col_nulls.is_none() && parent_nulls.is_none() && mask.is_none() {
            return Self::full_with_pool(num_rows, pool);
        }
        let mut out = Self::new();
        let num_words = num_rows.div_ceil(64);
        let max_words = match mask {
            Some(m) => num_words.min(m.word_len()),
            None => num_words,
        };
        if max_words == 0 {
            return out;
        }
        let col_chunks = col_nulls.map(|n| n.inner().bit_chunks());
        let mut col_iter = col_chunks.as_ref().map(|c| c.iter_padded());
        let parent_chunks = parent_nulls.map(|n| n.inner().bit_chunks());
        let mut parent_iter = parent_chunks.as_ref().map(|c| c.iter_padded());
        let rem = num_rows & 63;
        let last_word_idx = num_words - 1;
        let last_mask = if rem == 0 {
            u64::MAX
        } else {
            (1u64 << rem) - 1
        };

        for wi in 0..max_words {
            let c = col_iter
                .as_mut()
                .map_or(u64::MAX, |it| it.next().unwrap_or(0));
            let p = parent_iter
                .as_mut()
                .map_or(u64::MAX, |it| it.next().unwrap_or(0));
            let m = mask.map_or(u64::MAX, |bs| bs.word_at(wi));
            let tail = if wi == last_word_idx {
                last_mask
            } else {
                u64::MAX
            };
            let w = c & p & m & tail;
            if w != 0 {
                out.or_word_with_pool(wi, w, max_words, pool);
            }
        }
        out
    }

    /// Sets bits from `word` at `word_idx`, lazily drawing a backing buffer from `pool` when
    /// `self` has no allocation yet.
    #[inline]
    pub(crate) fn or_word_with_pool(
        &mut self,
        word_idx: usize,
        word: u64,
        min_words: usize,
        pool: &mut BitsetBufferPool,
    ) {
        if word == 0 {
            return;
        }
        let byte_start = word_idx * 8;
        let byte_end = byte_start + 8;
        if byte_end > self.buf.len() {
            let needed_bytes = min_words.max(word_idx + 1) * 8;
            if self.buf.capacity() == 0 {
                self.buf = pool.take_zeroed(needed_bytes);
            } else {
                self.buf.resize(needed_bytes, 0);
            }
        }
        for (dst, src) in self.buf.as_slice_mut()[byte_start..byte_end]
            .iter_mut()
            .zip(word.to_le_bytes())
        {
            *dst |= src;
        }
    }

    /// Computes `self |= other` in place.
    #[inline]
    pub(crate) fn or_assign(&mut self, other: &Self) {
        if other.buf.is_empty() {
            return;
        }
        if self.buf.len() < other.buf.len() {
            self.buf.resize(other.buf.len(), 0);
        }
        bit_util::apply_bitwise_binary_op(
            self.buf.as_slice_mut(),
            0,
            other.buf.as_slice(),
            0,
            other.bit_len(),
            |a, b| a | b,
        );
    }

    /// Computes `self &= other` in place.
    #[inline]
    pub(crate) fn and_assign(&mut self, other: &Self) {
        if self.buf.is_empty() {
            return;
        }
        let common_bytes = self.buf.len().min(other.buf.len());
        if common_bytes == 0 {
            self.buf.clear();
            return;
        }
        bit_util::apply_bitwise_binary_op(
            self.buf.as_slice_mut(),
            0,
            other.buf.as_slice(),
            0,
            common_bytes * 8,
            |a, b| a & b,
        );
        self.buf.truncate(common_bytes);
    }

    /// Computes `self &= !other` (`self - other`) in place.
    #[inline]
    pub(crate) fn sub_assign(&mut self, other: &Self) {
        let common_bytes = self.buf.len().min(other.buf.len());
        if common_bytes == 0 {
            return;
        }
        bit_util::apply_bitwise_binary_op(
            self.buf.as_slice_mut(),
            0,
            other.buf.as_slice(),
            0,
            common_bytes * 8,
            |a, b| a & !b,
        );
    }

    /// Clones `self` using a recycled backing buffer from `pool` when non-empty.
    #[must_use]
    pub(crate) fn clone_with_pool(&self, pool: &mut BitsetBufferPool) -> Self {
        if self.is_empty() {
            return Self::new();
        }
        Self {
            buf: pool.take_slice(self.buf.as_slice()),
        }
    }

    /// Returns a new bitset containing `self & other`, drawing its buffer from `pool`.
    #[must_use]
    pub(crate) fn and_with_pool(&self, other: &Self, pool: &mut BitsetBufferPool) -> Self {
        let common_words = self.word_len().min(other.word_len());
        if common_words == 0 {
            return Self::new();
        }
        let common_bits = common_words * 64;
        let mut out = Self::new();
        for (wi, (a, b)) in BitChunks::new(self.buf.as_slice(), 0, common_bits)
            .iter()
            .zip(BitChunks::new(other.buf.as_slice(), 0, common_bits).iter())
            .enumerate()
        {
            let v = a & b;
            if v != 0 {
                out.or_word_with_pool(wi, v, common_words, pool);
            }
        }
        out
    }

    /// Returns a new bitset containing `self - other`, drawing its buffer from `pool`.
    #[must_use]
    pub(crate) fn sub_with_pool(&self, other: &Self, pool: &mut BitsetBufferPool) -> Self {
        let self_words = self.word_len();
        if self_words == 0 {
            return Self::new();
        }
        let other_words = other.word_len();
        let mut out = Self::new();
        for (wi, a) in BitChunks::new(self.buf.as_slice(), 0, self.bit_len())
            .iter()
            .enumerate()
        {
            let b = if wi < other_words {
                other.word_at(wi)
            } else {
                0
            };
            let v = a & !b;
            if v != 0 {
                out.or_word_with_pool(wi, v, self_words, pool);
            }
        }
        out
    }

    /// Returns a new bitset containing `self & other`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn and(&self, other: &Self) -> Self {
        let mut pool = BitsetBufferPool::default();
        self.and_with_pool(other, &mut pool)
    }

    /// Returns a new bitset containing `self - other`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn sub(&self, other: &Self) -> Self {
        if self.buf.is_empty() {
            return Self::new();
        }
        let mut out = self.clone();
        out.sub_assign(other);
        out
    }

    /// Returns a new bitset containing `self | other`.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn or(&self, other: &Self) -> Self {
        let mut out = self.clone();
        out.or_assign(other);
        out
    }

    /// Returns the number of bits set in both `self` and `other` without allocating.
    #[inline]
    #[must_use]
    pub(crate) fn intersection_len(&self, other: &Self) -> u64 {
        let common_bits = self.buf.len().min(other.buf.len()) * 8;
        if common_bits == 0 {
            return 0;
        }
        BitChunks::new(self.buf.as_slice(), 0, common_bits)
            .iter()
            .zip(BitChunks::new(other.buf.as_slice(), 0, common_bits).iter())
            .map(|(a, b)| u64::from((a & b).count_ones()))
            .sum()
    }

    /// Iterates over all set bit indices in ascending order using Arrow's [`BitIndexU32Iterator`].
    #[inline]
    pub(crate) fn iter(&self) -> BitIndexU32Iterator<'_> {
        BitIndexU32Iterator::new(self.buf.as_slice(), 0, self.bit_len())
    }

    /// Consumes `self` and hands its backing Arrow [`MutableBuffer`] directly to an Apache Arrow
    /// [`BooleanBuffer`] of `num_rows` bits without copying already-allocated words.
    ///
    /// After Arrow filtering finishes, callers can pass the resulting [`BooleanBuffer`] to
    /// [`BitsetBufferPool::recycle_boolean_buffer`] to reclaim the allocation when uniquely owned.
    #[must_use]
    pub(crate) fn into_boolean_buffer(mut self, num_rows: usize) -> BooleanBuffer {
        let needed_bytes = bit_util::ceil(num_rows, 8);
        if self.buf.len() < needed_bytes {
            self.buf.resize(needed_bytes, 0);
        }
        BooleanBuffer::new(self.buf.into(), 0, num_rows)
    }

    /// Copies the lowest `num_rows` bits into an Apache Arrow [`BooleanBuffer`] without consuming
    /// `self`.
    #[must_use]
    pub(crate) fn to_boolean_buffer(&self, num_rows: usize) -> BooleanBuffer {
        let needed_bytes = bit_util::ceil(num_rows, 8);
        let mut buf = MutableBuffer::with_capacity(needed_bytes);
        let copy_len = self.buf.len().min(needed_bytes);
        buf.extend_from_slice(&self.buf.as_slice()[..copy_len]);
        if copy_len < needed_bytes {
            buf.resize(needed_bytes, 0);
        }
        BooleanBuffer::new(buf.into(), 0, num_rows)
    }
}

/// Maximum number of recycled [`MutableBuffer`]s retained by [`BitsetBufferPool`].
pub(crate) const MAX_POOLED_BUFFERS: usize = 256;

/// Maximum per-buffer word capacity retained by [`BitsetBufferPool`] (`1024` words = 8 KiB,
/// covering up to 65,536 rows without retaining transient burst allocations indefinitely).
pub(crate) const MAX_POOLED_BUFFER_WORDS: usize = 1024;

const MAX_POOLED_BUFFER_BYTES: usize = MAX_POOLED_BUFFER_WORDS * 8;

/// Bounded reusable pool of Arrow [`MutableBuffer`] backing buffers for [`DenseBitset`].
///
/// Recycled across stages and batches inside `EvaluationScratch` so untouched predicates
/// allocate zero heap bytes while active predicates reuse pre-allocated Arrow buffers.
#[derive(Debug, Default)]
pub(crate) struct BitsetBufferPool {
    free_buffers: Vec<MutableBuffer>,
}

impl BitsetBufferPool {
    /// Pops a recycled buffer (or allocates a new one) filled with `fill` to `num_bytes` bytes.
    fn take_filled(&mut self, num_bytes: usize, fill: u8) -> MutableBuffer {
        if num_bytes <= MAX_POOLED_BUFFER_BYTES
            && let Some(mut buf) = self.free_buffers.pop()
        {
            buf.clear();
            buf.resize(num_bytes, fill);
            buf
        } else if fill == 0 {
            MutableBuffer::from_len_zeroed(num_bytes)
        } else {
            let mut buf = MutableBuffer::with_capacity(num_bytes);
            buf.resize(num_bytes, fill);
            buf
        }
    }

    /// Pops a recycled buffer (or allocates a new one) zero-initialized to `num_bytes` bytes.
    fn take_zeroed(&mut self, num_bytes: usize) -> MutableBuffer {
        self.take_filled(num_bytes, 0)
    }

    /// Pops a recycled buffer (or allocates a new one) initialized with a copy of `src`.
    fn take_slice(&mut self, src: &[u8]) -> MutableBuffer {
        if src.len() <= MAX_POOLED_BUFFER_BYTES
            && let Some(mut buf) = self.free_buffers.pop()
        {
            buf.clear();
            buf.extend_from_slice(src);
            buf
        } else {
            let mut buf = MutableBuffer::with_capacity(src.len());
            buf.extend_from_slice(src);
            buf
        }
    }

    #[inline]
    fn recycle_mutable(&mut self, buf: MutableBuffer) {
        let cap = buf.capacity();
        if cap > 0 && cap <= MAX_POOLED_BUFFER_BYTES && self.free_buffers.len() < MAX_POOLED_BUFFERS
        {
            self.free_buffers.push(buf);
        }
    }

    /// Returns a single bitset's backing buffer to the pool if within pool count and size bounds.
    #[inline]
    pub(crate) fn recycle(&mut self, bs: DenseBitset) {
        self.recycle_mutable(bs.buf);
    }

    /// Reclaims a uniquely owned [`BooleanBuffer`]'s underlying Arrow allocation back into the
    /// pool if within pool count and size bounds.
    #[inline]
    pub(crate) fn recycle_boolean_buffer(&mut self, buf: BooleanBuffer) {
        if let Ok(mutable) = buf.into_inner().into_mutable() {
            self.recycle_mutable(mutable);
        }
    }

    /// Returns all eligible backing buffers in `bitsets` to the pool for reuse.
    pub(crate) fn recycle_vec(&mut self, bitsets: &mut Vec<DenseBitset>) {
        for bs in bitsets.drain(..) {
            self.recycle(bs);
        }
    }

    #[cfg(test)]
    pub(crate) fn free_len(&self) -> usize {
        self.free_buffers.len()
    }
}
