// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use arrow_array::{Array, BooleanArray};
use arrow_buffer::{BooleanBuffer, NullBuffer};

use crate::bitset::{BitsetBufferPool, DenseBitset, MAX_POOLED_BUFFER_WORDS, MAX_POOLED_BUFFERS};

/// Scenario: Exercise `DenseBitset` across 64-bit word boundaries (`0..500`), mismatched word
/// lengths, trailing zero words, Arrow `BooleanBuffer` conversion, and `BitsetBufferPool` buffer
/// reuse across cleared and freshly allocated bitsets.
/// Guarantees: Bitset set operations and `PartialEq` remain exact across mismatched backing
/// lengths, `to_boolean_buffer` matches `BooleanBuffer::collect_bool` bit-for-bit for every batch
/// size, and `BitsetBufferPool` recycles allocated buffers without losing capacity on cleared
/// bitsets.
#[test]
fn test_dense_bitset_ops_arrow_buffer_and_pool_reuse() {
    // 1. Empty, full, word-boundary inserts, iteration, and logical equality ignoring trailing zeroes.
    let mut init_pool = BitsetBufferPool::default();
    assert!(DenseBitset::new().is_empty());
    assert_eq!(DenseBitset::new().word_len(), 0);
    assert!(DenseBitset::full_with_pool(0, &mut init_pool).is_empty());
    let f64 = DenseBitset::full_with_pool(64, &mut init_pool);
    assert_eq!(f64.len(), 64);
    assert!(f64.contains(0));
    assert!(f64.contains(63));
    assert!(!f64.contains(64));

    let f65 = DenseBitset::full_with_pool(65, &mut init_pool);
    assert_eq!(f65.len(), 65);
    assert!(f65.contains(64));
    assert!(!f65.contains(65));

    let indices = [0u32, 1, 63, 64, 65, 127, 128, 191, 192, 500];
    let mut a = DenseBitset::new();
    for &idx in indices.iter().rev() {
        a.insert(idx);
    }
    assert_eq!(a.len(), indices.len() as u64);
    assert_eq!(a.iter().collect::<Vec<_>>(), indices);
    for &idx in &indices {
        assert!(a.contains(idx));
    }
    assert!(!a.contains(2));
    assert!(!a.contains(501));
    assert!(!a.contains(10_000));

    // Mismatched word lengths: `b` has 2 words, `a` has 8 words.
    let b = DenseBitset::from_indices([1, 63, 64, 100]);
    assert_eq!(a.intersection_len(&b), 3);
    assert_eq!(b.intersection_len(&a), 3);
    assert_eq!(a.and(&b).iter().collect::<Vec<_>>(), vec![1, 63, 64]);
    assert_eq!(b.and(&a).iter().collect::<Vec<_>>(), vec![1, 63, 64]);
    assert_eq!(
        a.sub(&b).iter().collect::<Vec<_>>(),
        vec![0, 65, 127, 128, 191, 192, 500]
    );
    assert_eq!(b.sub(&a).iter().collect::<Vec<_>>(), vec![100]);
    assert_eq!(
        a.or(&b).iter().collect::<Vec<_>>(),
        vec![0, 1, 63, 64, 65, 100, 127, 128, 191, 192, 500]
    );

    // Subtracting a bitset from itself leaves trailing zero words that compare equal to Empty.
    let mut cleared = a.clone();
    cleared.sub_assign(&a);
    assert!(cleared.is_empty());
    assert_eq!(cleared, DenseBitset::new());
    assert_eq!(DenseBitset::new(), cleared);

    // In-place and_assign with empty clears cleanly; or_assign grows cleanly.
    let mut grow = DenseBitset::new();
    grow.or_assign(&b);
    assert_eq!(grow, b);
    grow.and_assign(&DenseBitset::new());
    assert!(grow.is_empty());
    assert_eq!(grow, DenseBitset::new());

    // 2. to_boolean_buffer and zero-copy into_boolean_buffer bit-for-bit parity with
    //    BooleanBuffer::collect_bool (both when bitset has fewer words and more words than num_rows).
    for num_rows in [0usize, 1, 7, 63, 64, 65, 130] {
        let mut bs = DenseBitset::new();
        for r in (0..num_rows).step_by(3) {
            bs.insert(r as u32);
        }
        let expected = BooleanBuffer::collect_bool(num_rows, |i| bs.contains(i as u32));
        let fast = bs.to_boolean_buffer(num_rows);
        assert_eq!(
            fast, expected,
            "to_boolean_buffer mismatch at num_rows={num_rows}"
        );
        let owned = bs.into_boolean_buffer(num_rows);
        assert_eq!(
            owned, expected,
            "into_boolean_buffer mismatch at num_rows={num_rows}"
        );
    }
    // Truncation when bitset contains bits beyond num_rows, and zero-padding when empty.
    let over_bs = DenseBitset::from_indices([0, 3, 70, 129]);
    let expected_trunc = BooleanBuffer::collect_bool(10, |i| i == 0 || i == 3);
    assert_eq!(over_bs.to_boolean_buffer(10), expected_trunc);
    assert_eq!(over_bs.into_boolean_buffer(10), expected_trunc);
    assert_eq!(
        DenseBitset::new().to_boolean_buffer(65),
        BooleanBuffer::new_unset(65)
    );
    assert_eq!(
        DenseBitset::new().into_boolean_buffer(65),
        BooleanBuffer::new_unset(65)
    );

    // 3. BitsetBufferPool recycles active buffers, ignores zero-capacity bitsets, and reuses
    //    recycled allocations across insert_with_pool, full_with_pool, and or_assign_with_pool.
    let mut pool = BitsetBufferPool::default();
    let mut bs1 = DenseBitset::new();
    bs1.insert_with_pool(5, 2, &mut pool);
    bs1.insert_with_pool(200, 2, &mut pool); // grows past initial min_words=2
    assert_eq!(bs1.iter().collect::<Vec<_>>(), vec![5, 200]);
    let mut vec_bs = vec![bs1, DenseBitset::new()];
    pool.recycle_vec(&mut vec_bs);
    assert_eq!(pool.free_len(), 1); // Only the allocated bitset was recycled

    let full_pooled = DenseBitset::full_with_pool(65, &mut pool);
    assert_eq!(pool.free_len(), 0);
    assert_eq!(full_pooled, f65);
    assert!(DenseBitset::full_with_pool(0, &mut pool).is_empty());
    pool.recycle(full_pooled);
    assert_eq!(pool.free_len(), 1);

    // or_assign_with_pool skips allocating when `other` has only zero words, and reuses the
    // pooled buffer when `other` is non-empty.
    let mut target = DenseBitset::new();
    target.or_assign_with_pool(&cleared, &mut pool);
    assert_eq!(target.word_len(), 0);
    assert_eq!(pool.free_len(), 1);

    target.or_assign_with_pool(&b, &mut pool);
    assert_eq!(target, b);
    assert_eq!(pool.free_len(), 0);

    // Clearing via and_assign preserves capacity; subsequent pooled ops reuse it without pulling
    // another buffer from the pool.
    pool.recycle(DenseBitset::from_indices([10]));
    assert_eq!(pool.free_len(), 1);
    target.and_assign(&DenseBitset::new());
    assert!(target.is_empty());
    target.insert_with_pool(7, 1, &mut pool);
    assert_eq!(target.iter().collect::<Vec<_>>(), vec![7]);
    assert_eq!(pool.free_len(), 1);

    target.and_assign(&DenseBitset::new());
    target.or_assign_with_pool(&b, &mut pool);
    assert_eq!(target, b);
    assert_eq!(pool.free_len(), 1);

    target.and_assign(&DenseBitset::new());
    target.or_word_with_pool(0, 0b101, 1, &mut pool);
    assert_eq!(target.iter().collect::<Vec<_>>(), vec![0, 2]);
    assert_eq!(pool.free_len(), 1);
    pool.recycle(target);
    assert_eq!(pool.free_len(), 2);
}

/// Scenario: Convert Arrow `BooleanArray`s (including non-zero slice offsets) and `NullBuffer`s
/// into `DenseBitset`s with and without masks and `nulls_match`.
/// Guarantees: Exact bit-for-bit parity across word boundaries (`0..130`), zero leaked tail bits,
/// and bounded `BitsetBufferPool` buffer reuse.
#[test]
fn test_dense_bitset_arrow_interop_sliced_nulls_and_validity() {
    let mut pool = BitsetBufferPool::default();

    for len in [0usize, 1, 5, 63, 64, 65, 130] {
        let base_vals: Vec<Option<bool>> = (0..len + 70)
            .map(|i| match i % 5 {
                0 => None,
                1 | 3 => Some(true),
                _ => Some(false),
            })
            .collect();
        let full_arr = BooleanArray::from(base_vals);

        for offset in [0usize, 3, 65] {
            let sliced = full_arr.slice(offset, len);
            let mask = DenseBitset::from_indices((0..len as u32).filter(|i| i % 2 == 0));

            for nulls_match in [false, true] {
                // Unmasked
                let bs = DenseBitset::from_boolean_array(&sliced, nulls_match, None, &mut pool);
                let expected: Vec<u32> = (0..len)
                    .filter(|&i| {
                        if sliced.is_valid(i) {
                            sliced.value(i)
                        } else {
                            nulls_match
                        }
                    })
                    .map(|i| i as u32)
                    .collect();
                assert_eq!(
                    bs.iter().collect::<Vec<_>>(),
                    expected,
                    "len={len}, offset={offset}, nulls_match={nulls_match}"
                );
                pool.recycle(bs);

                // Masked
                let bs_m =
                    DenseBitset::from_boolean_array(&sliced, nulls_match, Some(&mask), &mut pool);
                let expected_m: Vec<u32> = expected
                    .iter()
                    .copied()
                    .filter(|&i| mask.contains(i))
                    .collect();
                assert_eq!(
                    bs_m.iter().collect::<Vec<_>>(),
                    expected_m,
                    "masked len={len}, offset={offset}, nulls_match={nulls_match}"
                );
                pool.recycle(bs_m);
            }

            // Negated (valid false only)
            let mut neg_bs = DenseBitset::new();
            neg_bs.or_negated_boolean_array_with_pool(&sliced, Some(&mask), &mut pool);
            let expected_neg: Vec<u32> = (0..len)
                .filter(|&i| sliced.is_valid(i) && !sliced.value(i) && mask.contains(i as u32))
                .map(|i| i as u32)
                .collect();
            assert_eq!(neg_bs.iter().collect::<Vec<_>>(), expected_neg);
            pool.recycle(neg_bs);

            // Validity buffers intersection
            let parent_nulls = NullBuffer::from((0..len).map(|i| i % 3 != 0).collect::<Vec<_>>());
            let val_bs = DenseBitset::from_validity_buffers(
                len,
                sliced.nulls(),
                Some(&parent_nulls),
                Some(&mask),
                &mut pool,
            );
            let expected_val: Vec<u32> = (0..len)
                .filter(|&i| {
                    sliced.is_valid(i) && parent_nulls.is_valid(i) && mask.contains(i as u32)
                })
                .map(|i| i as u32)
                .collect();
            assert_eq!(val_bs.iter().collect::<Vec<_>>(), expected_val);
            pool.recycle(val_bs);
        }
    }

    // All-nulls None validity returns all rows in 0..num_rows via full_with_pool fast path.
    let mut ref_pool = BitsetBufferPool::default();
    for all_valid_len in [0usize, 64, 65] {
        let all_valid =
            DenseBitset::from_validity_buffers(all_valid_len, None, None, None, &mut pool);
        assert_eq!(
            all_valid,
            DenseBitset::full_with_pool(all_valid_len, &mut ref_pool)
        );
        pool.recycle(all_valid);
    }

    // Empty mask short-circuits without allocating.
    let non_empty_arr = BooleanArray::from(vec![Some(true), Some(true)]);
    let empty_mask = DenseBitset::new();
    let masked_out =
        DenseBitset::from_boolean_array(&non_empty_arr, true, Some(&empty_mask), &mut pool);
    assert_eq!(masked_out.word_len(), 0);

    assert!(
        pool.free_len() <= 2,
        "pool leaked extra buffers: {}",
        pool.free_len()
    );
}

/// Scenario: Convert Arrow `BooleanArray`s whose null positions carry set (`1`) bits in the
/// underlying value buffer, non-nullable `BooleanArray`s (`nulls() == None`) across word
/// boundaries, OR-accumulation into an already populated `DenseBitset`, and selective low-row
/// masks over oversized (> `MAX_POOLED_BUFFER_WORDS * 64`) batches.
/// Guarantees: Null slots with underlying `1` value bits are excluded when `nulls_match` is
/// `false` and in negated mode, non-nullable inverted conversions never leak tail bits past
/// `arr.len()`, OR-accumulation preserves existing bits, and masked conversions bound allocated
/// words by `mask.words().len()` so buffers remain poolable.
#[test]
fn test_dense_bitset_arrow_set_null_bits_non_nullable_and_masked_word_cap() {
    let mut pool = BitsetBufferPool::default();

    // 1. Underlying value bits = 1 at null slots (falsifies `v & n` for nulls_match = false).
    for len in [1usize, 5, 63, 64, 65, 130] {
        let full_nulls = NullBuffer::from((0..len + 70).map(|i| i % 3 != 0).collect::<Vec<_>>());
        let all_ones = BooleanArray::new(BooleanBuffer::new_set(len + 70), Some(full_nulls));

        for offset in [0usize, 3, 65] {
            let sliced = all_ones.slice(offset, len);
            let bs_no_null = DenseBitset::from_boolean_array(&sliced, false, None, &mut pool);
            let expected_valid: Vec<u32> = (0..len)
                .filter(|&i| sliced.is_valid(i))
                .map(|i| i as u32)
                .collect();
            assert_eq!(
                bs_no_null.iter().collect::<Vec<_>>(),
                expected_valid,
                "nulls with set value bit leaked at len={len}, offset={offset}"
            );
            pool.recycle(bs_no_null);

            let bs_with_null = DenseBitset::from_boolean_array(&sliced, true, None, &mut pool);
            let expected_full = DenseBitset::full_with_pool(len, &mut pool);
            assert_eq!(bs_with_null, expected_full);
            pool.recycle(expected_full);
            pool.recycle(bs_with_null);

            // Negated on all-1 value buffer: no slot is valid false, so result must be empty.
            let mut neg = DenseBitset::new();
            neg.or_negated_boolean_array_with_pool(&sliced, None, &mut pool);
            assert!(neg.is_empty());
            pool.recycle(neg);
        }
    }

    // 2. Non-nullable BooleanArray (`nulls() == None`) across word boundaries + OR into non-empty.
    for len in [1usize, 5, 63, 64, 65, 130] {
        let base = BooleanBuffer::collect_bool(len + 70, |i| i % 4 == 1);
        let full_non_null = BooleanArray::new(base, None);
        assert!(full_non_null.nulls().is_none());

        for offset in [0usize, 3, 65] {
            let sliced = full_non_null.slice(offset, len);
            assert!(sliced.nulls().is_none());

            for nulls_match in [false, true] {
                let mut acc = DenseBitset::from_indices([0u32]);
                acc.or_boolean_array_with_pool(&sliced, nulls_match, None, &mut pool);
                let expected: Vec<u32> = (0..len)
                    .filter(|&i| i == 0 || sliced.value(i))
                    .map(|i| i as u32)
                    .collect();
                assert_eq!(
                    acc.iter().collect::<Vec<_>>(),
                    expected,
                    "non-null OR mismatch len={len}, offset={offset}, nulls_match={nulls_match}"
                );
                pool.recycle(acc);
            }

            // Negated non-nullable array: `!v & u64::MAX` relies on `tail` to strip bits >= len.
            let mut neg_acc = DenseBitset::new();
            neg_acc.or_negated_boolean_array_with_pool(&sliced, None, &mut pool);
            let expected_neg: Vec<u32> = (0..len)
                .filter(|&i| !sliced.value(i))
                .map(|i| i as u32)
                .collect();
            assert_eq!(
                neg_acc.iter().collect::<Vec<_>>(),
                expected_neg,
                "non-null negated mismatch len={len}, offset={offset}"
            );
            pool.recycle(neg_acc);
        }
    }

    // 3. Selective low-row mask over oversized batch allocates at most `mask.words().len()` words
    //    and stays eligible for pool recycling.
    let mut cap_pool = BitsetBufferPool::default();
    let big_len = (MAX_POOLED_BUFFER_WORDS + 16) * 64;
    let big_arr = BooleanArray::new(BooleanBuffer::new_set(big_len), None);
    let low_mask = DenseBitset::from_indices([0, 7]);
    assert_eq!(low_mask.word_len(), 1);

    let bs_bool = DenseBitset::from_boolean_array(&big_arr, false, Some(&low_mask), &mut cap_pool);
    assert_eq!(bs_bool, low_mask);
    assert_eq!(bs_bool.word_len(), 1);
    cap_pool.recycle(bs_bool);
    assert_eq!(cap_pool.free_len(), 1);

    let bs_val =
        DenseBitset::from_validity_buffers(big_len, None, None, Some(&low_mask), &mut cap_pool);
    assert_eq!(bs_val, low_mask);
    assert_eq!(bs_val.word_len(), 1);
    cap_pool.recycle(bs_val);
    assert_eq!(cap_pool.free_len(), 1);
}

/// Scenario: Recycle more than `MAX_POOLED_BUFFERS` small bitsets and oversized bitsets exceeding
/// `MAX_POOLED_BUFFER_WORDS`, and run pooled `clone_with_pool`, `and_with_pool`, and
/// `sub_with_pool`.
/// Guarantees: `BitsetBufferPool` caps retained buffer count (`<= MAX_POOLED_BUFFERS`) and drops
/// oversized buffers (`> MAX_POOLED_BUFFER_WORDS` words), while pooled set operations produce
/// exact results and zero-allocate on empty inputs.
#[test]
fn test_bitset_buffer_pool_enforces_buffer_and_word_caps() {
    let mut pool = BitsetBufferPool::default();

    // Oversized buffer (> MAX_POOLED_BUFFER_WORDS = > 65,536 bits) must be dropped instead of retained.
    let huge = DenseBitset::from_indices([(MAX_POOLED_BUFFER_WORDS as u32) * 64 + 100]);
    pool.recycle(huge);
    assert_eq!(pool.free_len(), 0);

    // Recycling more than MAX_POOLED_BUFFERS normal buffers caps retained count.
    for i in 0..(MAX_POOLED_BUFFERS as u32 + 44) {
        let bs = DenseBitset::from_indices([i % 64]);
        pool.recycle(bs);
    }
    assert_eq!(pool.free_len(), MAX_POOLED_BUFFERS);

    // Pooled clone, intersection, and difference match unpooled equivalents.
    let a = DenseBitset::from_indices([1, 3, 5, 65, 130]);
    let b = DenseBitset::from_indices([3, 5, 7, 130]);
    let cloned = a.clone_with_pool(&mut pool);
    assert_eq!(cloned, a);
    let cloned_empty = DenseBitset::new().clone_with_pool(&mut pool);
    assert_eq!(cloned_empty.word_len(), 0);
    let inter = a.and_with_pool(&b, &mut pool);
    assert_eq!(inter, DenseBitset::from_indices([3, 5, 130]));
    let disjoint = a.and_with_pool(&DenseBitset::from_indices([2, 4]), &mut pool);
    assert_eq!(disjoint.word_len(), 0);
    let diff = a.sub_with_pool(&b, &mut pool);
    assert_eq!(diff, DenseBitset::from_indices([1, 65]));
    let diff_empty = a.sub_with_pool(&a, &mut pool);
    assert_eq!(diff_empty.word_len(), 0);
    pool.recycle(cloned);
    pool.recycle(inter);
    pool.recycle(diff);
    assert_eq!(pool.free_len(), MAX_POOLED_BUFFERS);

    // Zero-copy Arrow BooleanBuffer handoff & reclamation back into BitsetBufferPool.
    let mut reclaim_pool = BitsetBufferPool::default();
    let bs = DenseBitset::full_with_pool(130, &mut reclaim_pool);
    let bool_buf = bs.into_boolean_buffer(130);
    let orig_ptr = bool_buf.values().as_ptr();
    let selection = BooleanArray::new(bool_buf, None);
    let (reclaimed_buf, _) = selection.into_parts();
    reclaim_pool.recycle_boolean_buffer(reclaimed_buf);
    assert_eq!(reclaim_pool.free_len(), 1);

    // Reusing the reclaimed buffer keeps the exact same underlying Arrow allocation pointer.
    let reused = DenseBitset::full_with_pool(130, &mut reclaim_pool);
    assert_eq!(reclaim_pool.free_len(), 0);
    let reused_buf = reused.into_boolean_buffer(130);
    assert_eq!(reused_buf.values().as_ptr(), orig_ptr);

    // Shared BooleanBuffer cannot be reclaimed while another Arc reference is live.
    let shared_clone = reused_buf.clone();
    reclaim_pool.recycle_boolean_buffer(reused_buf);
    assert_eq!(reclaim_pool.free_len(), 0);
    reclaim_pool.recycle_boolean_buffer(shared_clone);
    assert_eq!(reclaim_pool.free_len(), 1);

    // Oversized BooleanBuffer exceeding MAX_POOLED_BUFFER_WORDS is not retained in the pool.
    let huge_rows = (MAX_POOLED_BUFFER_WORDS + 16) * 64;
    let huge_buf =
        DenseBitset::full_with_pool(huge_rows, &mut reclaim_pool).into_boolean_buffer(huge_rows);
    reclaim_pool.recycle_boolean_buffer(huge_buf);
    assert_eq!(reclaim_pool.free_len(), 1);
}
