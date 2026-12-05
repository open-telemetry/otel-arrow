// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use ahash::AHashMap;
use arrow_array::types::{UInt8Type, UInt16Type};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, DictionaryArray, FixedSizeBinaryArray,
    Float64Array, Int32Array, Int64Array, StringArray, StructArray, UInt8Array, UInt16Array,
};
use arrow_buffer::NullBuffer;
use arrow_schema::{DataType, Field};
use otel_arrow_dfe_pdata::arrays::{ByteArrayAccessor, MaybeDictArrayAccessor};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::common::AnyValueArrays;
use otel_arrow_dfe_pdata::schema::consts;

use crate::bitset::{BitsetBufferPool, DenseBitset};
use crate::columnar::{
    Int64CmpOp, byte_accessor_as_array, eval_anyval_body_exists_mask, eval_anyval_bool_pred_into,
    eval_anyval_bytes_eq_into, eval_anyval_double_pred_into, eval_anyval_int_pred_into,
    eval_anyval_str_eq_into, eval_anyval_type_mask, eval_f64_pred, eval_fixed_id_columnar,
    eval_severity_number_columnar, eval_str_exists_bitmap, is_numeric_pred, maybe_dict_as_array,
};
use crate::model::{NumericValue, Predicate, ScalarValue};
use crate::otap_ops::ExtractedValue;

use super::helpers::encode_cbor;

/// Scenario: Exhaustively reduce scalar equality and numeric range predicates (int and float thresholds, including `NaN`, `+/-Inf`, `+/-0.0`, fractional values, `+/-2^53 +/- 1`, and `+/-2^63`) into `Int64CmpOp` and `Int32CmpOp`, and evaluate `eval_f64_pred` and `is_numeric_pred`.
/// Guarantees: Integer kernel reductions match `cmp_i64_with_f64` / `eq_i64_f64` bit-for-bit on every boundary value, `matches_zero()` agrees with `eval_scalar(0)`, and `eval_f64_pred` enforces IEEE-754 `NaN`/`-0.0` and `> 2^53` precision.
#[test]
fn test_int_cmp_op_reduction_exact_parity_with_cmp_i64_with_f64() {
    let i64_candidates: &[i64] = &[
        i64::MIN,
        i64::MIN + 1,
        i64::from(i32::MIN) - 1,
        i64::from(i32::MIN),
        i64::from(i32::MIN) + 1,
        -100,
        -6,
        -5,
        -1,
        0,
        1,
        5,
        6,
        100,
        i64::from(i32::MAX) - 1,
        i64::from(i32::MAX),
        i64::from(i32::MAX) + 1,
        (1i64 << 53) - 1,
        1i64 << 53,
        (1i64 << 53) + 1,
        -(1i64 << 53) - 1,
        -(1i64 << 53),
        i64::MAX - 1024,
        i64::MAX - 1023,
        i64::MAX - 1,
        i64::MAX,
    ];
    let i32_candidates: &[i32] = &[
        i32::MIN,
        i32::MIN + 1,
        -6,
        -5,
        -1,
        0,
        1,
        5,
        6,
        i32::MAX - 1,
        i32::MAX,
    ];
    let f64_thresholds: &[f64] = &[
        f64::NAN,
        f64::NEG_INFINITY,
        f64::INFINITY,
        -1e30,
        1e30,
        -9_223_372_036_854_775_808.0_f64, // -2^63 == i64::MIN
        9_223_372_036_854_775_808.0_f64,  // +2^63 == i64::MAX + 1
        9_223_372_036_854_774_784.0_f64,  // 2^63 - 1024
        -((1i64 << 53) as f64),
        (1i64 << 53) as f64,
        f64::from(i32::MIN) - 1.0,
        f64::from(i32::MIN),
        f64::from(i32::MAX),
        f64::from(i32::MAX) + 1.0,
        -5.5,
        -5.0,
        -0.5,
        -0.0,
        0.0,
        0.5,
        5.0,
        5.5,
    ];
    let i64_thresholds: &[i64] = &[
        i64::MIN,
        i64::from(i32::MIN) - 1,
        i64::from(i32::MIN),
        -5,
        0,
        5,
        i64::from(i32::MAX),
        i64::from(i32::MAX) + 1,
        (1i64 << 53) + 1,
        i64::MAX,
    ];

    let mut preds: Vec<Predicate> = Vec::new();
    for &t in i64_thresholds {
        preds.push(Predicate::Equals(ScalarValue::Int(t)));
        preds.push(Predicate::Gt(NumericValue::Int(t)));
        preds.push(Predicate::Gte(NumericValue::Int(t)));
        preds.push(Predicate::Lt(NumericValue::Int(t)));
        preds.push(Predicate::Lte(NumericValue::Int(t)));
    }
    for &d in f64_thresholds {
        preds.push(Predicate::Equals(ScalarValue::Double(d)));
        preds.push(Predicate::Gt(NumericValue::Double(d)));
        preds.push(Predicate::Gte(NumericValue::Double(d)));
        preds.push(Predicate::Lt(NumericValue::Double(d)));
        preds.push(Predicate::Lte(NumericValue::Double(d)));
    }
    preds.push(Predicate::Exists);
    preds.push(Predicate::Equals(ScalarValue::Bool(true)));

    for pred in &preds {
        let op64 = Int64CmpOp::from_predicate(pred);
        let op32 = op64.narrow_to_i32();
        assert_eq!(op64.matches_zero(), op64.eval_scalar(0), "pred={pred:?}");
        assert_eq!(op32.matches_zero(), op32.eval_scalar(0), "pred={pred:?}");

        for &v in i64_candidates {
            let expected = match pred {
                Predicate::Equals(target) => ExtractedValue::Int(v).equals_scalar(target),
                Predicate::Gt(nv) | Predicate::Gte(nv) | Predicate::Lt(nv) | Predicate::Lte(nv) => {
                    pred.matches_ordering(nv.cmp_candidate_i64(v))
                }
                _ => false,
            };
            assert_eq!(
                op64.eval_scalar(v),
                expected,
                "i64 mismatch for pred={pred:?}, op64={op64:?}, v={v}"
            );
        }
        for &v in i32_candidates {
            assert_eq!(
                op32.eval_scalar(v),
                op64.eval_scalar(i64::from(v)),
                "i32 narrow mismatch for pred={pred:?}, op32={op32:?}, v={v}"
            );
        }
    }

    // Verify is_numeric_pred and eval_f64_pred (IEEE-754 NaN, -0.0 == +0.0, > 2^53 i64 precision).
    assert!(is_numeric_pred(&Predicate::Equals(ScalarValue::Int(1))));
    assert!(is_numeric_pred(&Predicate::Equals(ScalarValue::Double(
        1.0
    ))));
    assert!(is_numeric_pred(&Predicate::Gt(NumericValue::Int(0))));
    assert!(!is_numeric_pred(&Predicate::Exists));
    assert!(!is_numeric_pred(&Predicate::Equals(ScalarValue::Bool(
        true
    ))));

    assert!(!eval_f64_pred(
        &Predicate::Equals(ScalarValue::Double(f64::NAN)),
        f64::NAN
    ));
    assert!(!eval_f64_pred(
        &Predicate::Gt(NumericValue::Double(0.0)),
        f64::NAN
    ));
    assert!(eval_f64_pred(
        &Predicate::Equals(ScalarValue::Double(0.0)),
        -0.0
    ));
    assert!(!eval_f64_pred(
        &Predicate::Lt(NumericValue::Double(0.0)),
        -0.0
    ));
    assert!(!eval_f64_pred(
        &Predicate::Gt(NumericValue::Double(-0.0)),
        0.0
    ));
    assert!(eval_f64_pred(&Predicate::Equals(ScalarValue::Int(0)), -0.0));
    let two_53 = (1i64 << 53) as f64;
    assert!(!eval_f64_pred(
        &Predicate::Equals(ScalarValue::Int((1i64 << 53) + 1)),
        two_53
    ));
    assert!(eval_f64_pred(
        &Predicate::Lt(NumericValue::Int((1i64 << 53) + 1)),
        two_53
    ));
}

/// Scenario: Evaluate `eval_severity_number_columnar` across `Int32`, `Int64`, `Dict<U8, Int32>`, `Dict<U16, Int32>`, `Dict<U16, Int64>` (including null dictionary values), `active_rows` masks, all-zero/null columns, and unrecognized types.
/// Guarantees: `0` and null (both key and dictionary-value null) stay absent across `Exists`, `Eq(0)`, `Lt`, `Gte`, `AllTrue` (`< +Inf`), and `AllFalse` (`NaN`), and `active_rows` restricts output bits cleanly.
#[test]
fn test_eval_severity_number_columnar_all_encodings_and_masks() {
    let mut pool = BitsetBufferPool::default();

    // Rows: 0=0(absent), 1=null(absent), 2=5, 3=17, 4=21, 5=null-dict-or-null(absent)
    let sev_cols: Vec<ArrayRef> = vec![
        Arc::new(Int32Array::from(vec![
            Some(0),
            None,
            Some(5),
            Some(17),
            Some(21),
            None,
        ])),
        Arc::new(Int64Array::from(vec![
            Some(0),
            None,
            Some(5),
            Some(17),
            Some(21),
            None,
        ])),
        Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![Some(0), None, Some(1), Some(2), Some(3), Some(4)]),
                Arc::new(Int32Array::from(vec![
                    Some(0),
                    Some(5),
                    Some(17),
                    Some(21),
                    None,
                ])),
            )
            .unwrap(),
        ),
        Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![Some(0), None, Some(1), Some(2), Some(3), Some(4)]),
                Arc::new(Int32Array::from(vec![
                    Some(0),
                    Some(5),
                    Some(17),
                    Some(21),
                    None,
                ])),
            )
            .unwrap(),
        ),
        Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![Some(0), None, Some(1), Some(2), Some(3), Some(4)]),
                Arc::new(Int64Array::from(vec![
                    Some(0),
                    Some(5),
                    Some(17),
                    Some(21),
                    None,
                ])),
            )
            .unwrap(),
        ),
    ];

    let preds = [
        (1usize, Predicate::Lt(NumericValue::Int(17))),
        (2, Predicate::Equals(ScalarValue::Int(0))),
        (3, Predicate::Gte(NumericValue::Double(16.5))),
        (4, Predicate::Lt(NumericValue::Double(f64::INFINITY))),
        (5, Predicate::Gt(NumericValue::Double(f64::NAN))),
    ];

    for (idx, col) in sev_cols.iter().enumerate() {
        let mut bitmaps = vec![DenseBitset::new(); 6];
        eval_severity_number_columnar(col, Some(0), &preds, None, &mut pool, &mut bitmaps);
        assert_eq!(
            bitmaps[0],
            DenseBitset::from_indices([2, 3, 4]),
            "Exists mismatch for variant {idx}"
        );
        assert_eq!(
            bitmaps[1],
            DenseBitset::from_indices([2]),
            "Lt(17) must exclude 0/null for variant {idx}"
        );
        assert!(
            bitmaps[2].is_empty(),
            "Eq(0) must be empty for variant {idx}"
        );
        assert_eq!(
            bitmaps[3],
            DenseBitset::from_indices([3, 4]),
            "Gte(16.5) mismatch for variant {idx}"
        );
        assert_eq!(
            bitmaps[4],
            DenseBitset::from_indices([2, 3, 4]),
            "AllTrue (< +Inf) must match non-zero rows for variant {idx}"
        );
        assert!(bitmaps[5].is_empty(), "NaN must be empty for variant {idx}");
        pool.recycle_vec(&mut bitmaps);
    }

    // Active row mask restricts evaluation (row 3 masked out).
    let active = DenseBitset::from_indices([0, 2, 4]);
    let mut masked_bitmaps = vec![DenseBitset::new(); 6];
    eval_severity_number_columnar(
        &sev_cols[0],
        Some(0),
        &preds,
        Some(&active),
        &mut pool,
        &mut masked_bitmaps,
    );
    assert_eq!(masked_bitmaps[0], DenseBitset::from_indices([2, 4]));
    assert_eq!(masked_bitmaps[1], DenseBitset::from_indices([2]));
    assert_eq!(masked_bitmaps[3], DenseBitset::from_indices([4]));
    pool.recycle_vec(&mut masked_bitmaps);

    // Without Exists or matches_zero predicates (non_zero skipped), Gt(10) still matches 3 & 4.
    let mut no_nz_bitmaps = vec![DenseBitset::new(); 1];
    eval_severity_number_columnar(
        &sev_cols[0],
        None,
        &[(0, Predicate::Gt(NumericValue::Int(10)))],
        None,
        &mut pool,
        &mut no_nz_bitmaps,
    );
    assert_eq!(no_nz_bitmaps[0], DenseBitset::from_indices([3, 4]));
    pool.recycle_vec(&mut no_nz_bitmaps);

    // All-zero/null column triggers early return cleanly; unrecognized column type is a no-op.
    let all_absent: ArrayRef = Arc::new(Int32Array::from(vec![Some(0), None, Some(0)]));
    let mut empty_bitmaps = vec![DenseBitset::new(); 2];
    eval_severity_number_columnar(
        &all_absent,
        Some(0),
        &[(1, Predicate::Lt(NumericValue::Int(10)))],
        None,
        &mut pool,
        &mut empty_bitmaps,
    );
    assert!(empty_bitmaps[0].is_empty());
    assert!(empty_bitmaps[1].is_empty());

    let wrong_type: ArrayRef = Arc::new(StringArray::from(vec!["17"]));
    eval_severity_number_columnar(
        &wrong_type,
        Some(0),
        &[(1, Predicate::Gt(NumericValue::Int(0)))],
        None,
        &mut pool,
        &mut empty_bitmaps,
    );
    assert!(empty_bitmaps[0].is_empty());
    assert!(empty_bitmaps[1].is_empty());
}

/// Scenario: Evaluate `eval_fixed_id_columnar` for `TraceId` (`N = 16`) and `SpanId` (`N = 8`) across native `FixedSizeBinary`, `Dict<U8|U16, FixedSizeBinary>` with null dictionary values, small-N `cmp::eq` fast path, large-N `AHashMap` + hex callback path, `empty_id_preds`, `active_rows` masks, and unrecognized column types.
/// Guarantees: All-zero IDs, null keys, and null dictionary values are treated as absent (`Exists` false, `empty_id_preds` true), small-N and large-N paths produce identical matches, hex string callbacks fire only on non-zero rows, and wrong-width/wrong-type columns treat active rows as absent.
#[test]
fn test_eval_fixed_id_columnar_trace_and_span_paths() {
    let mut pool = BitsetBufferPool::default();

    // Dict<U8, FixedSizeBinary(16)> with all-zero (dict 0), null dict value (dict 1), and 5 non-zero IDs.
    let tid_vals = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        [
            Some([0u8; 16]),
            None,
            Some([0x11; 16]),
            Some([0x22; 16]),
            Some([0x33; 16]),
            Some([0x44; 16]),
            Some([0x55; 16]),
        ]
        .into_iter(),
        16,
    )
    .unwrap();
    // Rows: 0=all-zero, 1=null-key, 2=null-dict-val, 3=0x11, 4=0x22, 5=0x55
    let tid_dict: ArrayRef = Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), None, Some(1), Some(2), Some(3), Some(6)]),
            Arc::new(tid_vals),
        )
        .unwrap(),
    );

    // 1. Small-N fast path (<= SMALL_ID_EQ_THRESHOLD, has_string_preds = false), including zero_id in equals_map.
    let mut small_eq: AHashMap<[u8; 16], usize> = AHashMap::new();
    let _ = small_eq.insert([0u8; 16], 2);
    let _ = small_eq.insert([0x11; 16], 3);
    let _ = small_eq.insert([0x55; 16], 4);
    let mut bitmaps = vec![DenseBitset::new(); 5];
    eval_fixed_id_columnar::<16>(
        &tid_dict,
        Some(0),
        &small_eq,
        &[1],
        false,
        None,
        1,
        &mut pool,
        &mut bitmaps,
        |_, _| unreachable!("small-N path should not invoke hex callback"),
    );
    assert_eq!(bitmaps[0], DenseBitset::from_indices([3, 4, 5])); // Exists
    assert_eq!(bitmaps[1], DenseBitset::from_indices([0, 1, 2])); // empty_id_preds (zero, null key, null dict val)
    assert!(bitmaps[2].is_empty()); // all-zero literal never matches as non-zero ID
    assert_eq!(bitmaps[3], DenseBitset::from_indices([3])); // 0x11
    assert_eq!(bitmaps[4], DenseBitset::from_indices([5])); // 0x55
    pool.recycle_vec(&mut bitmaps);

    // 2. Large-N AHashMap (> 4 targets) + hex callback path on same column with active_rows mask.
    let mut large_eq: AHashMap<[u8; 16], usize> = AHashMap::new();
    for b in 1u8..=5 {
        let _ = large_eq.insert([b * 0x11; 16], usize::from(b) + 1); // pids 2..=6
    }
    let active = DenseBitset::from_indices([0, 2, 3, 4]); // rows 1 and 5 masked out
    let mut bitmaps_large = vec![DenseBitset::new(); 8];
    eval_fixed_id_columnar::<16>(
        &tid_dict,
        Some(0),
        &large_eq,
        &[1],
        true,
        Some(&active),
        1,
        &mut pool,
        &mut bitmaps_large,
        |hex_str, emit| {
            if hex_str.starts_with("2222") {
                emit(7);
            }
        },
    );
    assert_eq!(bitmaps_large[0], DenseBitset::from_indices([3, 4])); // Exists within active
    assert_eq!(bitmaps_large[1], DenseBitset::from_indices([0, 2])); // Absent within active
    assert_eq!(bitmaps_large[2], DenseBitset::from_indices([3])); // 0x11
    assert_eq!(bitmaps_large[3], DenseBitset::from_indices([4])); // 0x22
    assert!(bitmaps_large[6].is_empty()); // 0x55 was row 5 (masked out)
    assert_eq!(bitmaps_large[7], DenseBitset::from_indices([4])); // hex starts_with("2222")
    pool.recycle_vec(&mut bitmaps_large);

    // 3. SpanId (N = 8) native FixedSizeBinary + Dict<U16, FixedSizeBinary>.
    let sid_native: ArrayRef = Arc::new(
        FixedSizeBinaryArray::try_from_sparse_iter_with_size(
            [Some([0u8; 8]), None, Some([0xaa; 8]), Some([0xbb; 8])].into_iter(),
            8,
        )
        .unwrap(),
    );
    let sid_dict16: ArrayRef = Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![Some(0), None, Some(1), Some(2)]),
            Arc::new(
                FixedSizeBinaryArray::try_from_iter([[0u8; 8], [0xaa; 8], [0xbb; 8]].into_iter())
                    .unwrap(),
            ),
        )
        .unwrap(),
    );
    let mut sid_eq: AHashMap<[u8; 8], usize> = AHashMap::new();
    let _ = sid_eq.insert([0xbb; 8], 2);
    for col in [&sid_native, &sid_dict16] {
        let mut s_bitmaps = vec![DenseBitset::new(); 4];
        eval_fixed_id_columnar::<8>(
            col,
            Some(0),
            &sid_eq,
            &[1],
            true,
            None,
            1,
            &mut pool,
            &mut s_bitmaps,
            |hex_str, emit| {
                if hex_str.starts_with("aaaa") {
                    emit(3);
                }
            },
        );
        assert_eq!(s_bitmaps[0], DenseBitset::from_indices([2, 3]));
        assert_eq!(s_bitmaps[1], DenseBitset::from_indices([0, 1]));
        assert_eq!(s_bitmaps[2], DenseBitset::from_indices([3]));
        assert_eq!(s_bitmaps[3], DenseBitset::from_indices([2]));
        pool.recycle_vec(&mut s_bitmaps);
    }

    // 4. Unrecognized column type (or wrong FixedSizeBinary width) treats every active row as absent.
    let wrong_col: ArrayRef = Arc::new(StringArray::from(vec!["not-binary", "still-not", "x"]));
    let mut wrong_bitmaps = vec![DenseBitset::new(); 2];
    eval_fixed_id_columnar::<16>(
        &wrong_col,
        Some(0),
        &small_eq,
        &[1],
        false,
        None,
        1,
        &mut pool,
        &mut wrong_bitmaps,
        |_, _| {},
    );
    assert!(wrong_bitmaps[0].is_empty());
    assert_eq!(wrong_bitmaps[1], DenseBitset::from_indices([0, 1, 2]));
    pool.recycle_vec(&mut wrong_bitmaps);

    let act_wrong = DenseBitset::from_indices([0, 2]);
    let mut wrong_masked = vec![DenseBitset::new(); 2];
    eval_fixed_id_columnar::<8>(
        &tid_dict, // width 16 != 8
        Some(0),
        &sid_eq,
        &[1],
        false,
        Some(&act_wrong),
        1,
        &mut pool,
        &mut wrong_masked,
        |_, _| {},
    );
    assert!(wrong_masked[0].is_empty());
    assert_eq!(wrong_masked[1], DenseBitset::from_indices([0, 2]));
    pool.recycle_vec(&mut wrong_masked);

    // 5. Memoization: repeated dictionary trace IDs invoke eval_hex once per referenced entry
    //    (both dense dict_len <= non_zero and sparse dict_len > non_zero), and consecutive
    //    duplicate native trace IDs also reuse the previous hex evaluation.
    let rep_keys =
        UInt8Array::from_iter((0..100).map(|i| if i % 2 == 0 { Some(2) } else { Some(3) }));
    let rep_dict: ArrayRef = Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            rep_keys,
            Arc::new(
                FixedSizeBinaryArray::try_from_iter(
                    [[0u8; 16], [0x99; 16], [0x11; 16], [0x22; 16]].into_iter(),
                )
                .unwrap(),
            ),
        )
        .unwrap(),
    );
    let mut hex_calls = 0usize;
    let mut rep_bitmaps = vec![DenseBitset::new(); 3];
    let mut rep_eq: AHashMap<[u8; 16], usize> = AHashMap::new();
    let _ = rep_eq.insert([0x11; 16], 1);
    eval_fixed_id_columnar::<16>(
        &rep_dict,
        Some(0),
        &rep_eq,
        &[],
        true,
        None,
        2,
        &mut pool,
        &mut rep_bitmaps,
        |hex_str, emit| {
            hex_calls += 1;
            if hex_str.starts_with("2222") {
                emit(2);
            }
        },
    );
    assert_eq!(hex_calls, 2);
    assert_eq!(rep_bitmaps[0].len(), 100);
    assert_eq!(rep_bitmaps[1].len(), 50);
    assert_eq!(rep_bitmaps[2].len(), 50);
    pool.recycle_vec(&mut rep_bitmaps);

    // Sparse dict (dict_len = 16 > non_zero = 4) with repeated keys.
    let sparse_vals = FixedSizeBinaryArray::try_from_iter((0u8..16).map(|b| [b + 1; 16])).unwrap();
    let sparse_dict: ArrayRef = Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![Some(0), Some(5), Some(0), Some(5)]),
            Arc::new(sparse_vals),
        )
        .unwrap(),
    );
    let mut sparse_calls = 0usize;
    let mut sparse_bitmaps = vec![DenseBitset::new(); 1];
    eval_fixed_id_columnar::<16>(
        &sparse_dict,
        None,
        &AHashMap::new(),
        &[],
        true,
        None,
        1,
        &mut pool,
        &mut sparse_bitmaps,
        |hex_str, emit| {
            sparse_calls += 1;
            if hex_str.starts_with("0606") {
                emit(0);
            }
        },
    );
    assert_eq!(sparse_calls, 2);
    assert_eq!(sparse_bitmaps[0], DenseBitset::from_indices([1, 3]));
    pool.recycle_vec(&mut sparse_bitmaps);

    // Consecutive duplicate native IDs invoke eval_hex once per run.
    let native_runs: ArrayRef = Arc::new(
        FixedSizeBinaryArray::try_from_iter(
            [[0xaa; 8], [0xaa; 8], [0xaa; 8], [0xbb; 8], [0xbb; 8]].into_iter(),
        )
        .unwrap(),
    );
    let mut native_calls = 0usize;
    let mut native_bitmaps = vec![DenseBitset::new(); 1];
    eval_fixed_id_columnar::<8>(
        &native_runs,
        None,
        &AHashMap::new(),
        &[],
        true,
        None,
        1,
        &mut pool,
        &mut native_bitmaps,
        |hex_str, emit| {
            native_calls += 1;
            if hex_str.starts_with("aaaa") {
                emit(0);
            }
        },
    );
    assert_eq!(native_calls, 2);
    assert_eq!(native_bitmaps[0], DenseBitset::from_indices([0, 1, 2]));
    pool.recycle_vec(&mut native_bitmaps);
}

/// Scenario: Evaluate `eval_str_exists_bitmap` across plain `StringArray`, clean `Dict<U8|U16, StringArray>` (O(N/64) fast path), dirty dictionaries with `""` and null dictionary values, parent `StructArray` nulls, `active_rows` masks, and unsupported column types.
/// Guarantees: Both `skip_empty = true` and `skip_empty = false` enforce exact null-key, null-dict-value, parent-null, and empty-string semantics across all string encodings.
#[test]
fn test_eval_str_exists_bitmap_all_paths() {
    let mut pool = BitsetBufferPool::default();
    let parent_nulls = NullBuffer::from(vec![true, false, true, true]);

    // 1. Plain StringArray: ["", None, "a", "b"]
    let plain: ArrayRef = Arc::new(StringArray::from(vec![
        Some(""),
        None,
        Some("a"),
        Some("b"),
    ]));
    let bs = eval_str_exists_bitmap(&plain, None, 4, None, false, &mut pool);
    assert_eq!(bs, DenseBitset::from_indices([0, 2, 3]));
    pool.recycle(bs);

    let bs = eval_str_exists_bitmap(&plain, None, 4, None, true, &mut pool);
    assert_eq!(bs, DenseBitset::from_indices([2, 3]));
    pool.recycle(bs);

    let bs = eval_str_exists_bitmap(&plain, Some(&parent_nulls), 4, None, true, &mut pool);
    assert_eq!(bs, DenseBitset::from_indices([2, 3]));
    pool.recycle(bs);

    // 2. Clean Dict<U8, StringArray> (no "" and no null dict values -> O(N/64) validity fast path).
    let clean_dict8: ArrayRef = Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), Some(0), Some(1), None]),
            Arc::new(StringArray::from(vec!["auth", "billing"])),
        )
        .unwrap(),
    );
    let bs = eval_str_exists_bitmap(&clean_dict8, Some(&parent_nulls), 4, None, true, &mut pool);
    assert_eq!(bs, DenseBitset::from_indices([0, 2])); // row 1 masked by parent null, row 3 null key
    pool.recycle(bs);

    let active = DenseBitset::from_indices([2, 3]);
    let bs = eval_str_exists_bitmap(
        &clean_dict8,
        Some(&parent_nulls),
        4,
        Some(&active),
        false,
        &mut pool,
    );
    assert_eq!(bs, DenseBitset::from_indices([2]));
    pool.recycle(bs);

    // 3. Dirty Dict<U8, StringArray> and Dict<U16, StringArray> with "" and null dictionary value.
    //    Rows: 0="", 1=null-dict-val, 2="ok", 3=null-key
    let dirty_vals: ArrayRef = Arc::new(StringArray::from(vec![Some(""), None, Some("ok")]));
    let dirty_dict8: ArrayRef = Arc::new(
        DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), Some(1), Some(2), None]),
            dirty_vals.clone(),
        )
        .unwrap(),
    );
    let dirty_dict16: ArrayRef = Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![Some(0), Some(1), Some(2), None]),
            dirty_vals,
        )
        .unwrap(),
    );
    for col in [&dirty_dict8, &dirty_dict16] {
        let keep_empty = eval_str_exists_bitmap(col, None, 4, None, false, &mut pool);
        assert_eq!(keep_empty, DenseBitset::from_indices([0, 2]));
        pool.recycle(keep_empty);

        let skip_empty = eval_str_exists_bitmap(col, None, 4, None, true, &mut pool);
        assert_eq!(skip_empty, DenseBitset::from_indices([2]));
        pool.recycle(skip_empty);

        let parent_mask = NullBuffer::from(vec![true, true, false, true]);
        let skip_with_parent =
            eval_str_exists_bitmap(col, Some(&parent_mask), 4, None, true, &mut pool);
        assert!(skip_with_parent.is_empty());
        pool.recycle(skip_with_parent);
    }

    // 4. Sliced large dictionary (candidate_rows < dict_len, matching OTAP splitter output):
    //    8,192-entry dict with "" at index 0, None at index 1, and non-empty strings elsewhere.
    let large_vals = StringArray::from_iter((0..8_192).map(|i| match i {
        0 => Some(String::new()),
        1 => None,
        _ => Some(format!("v{i}")),
    }));
    let base_keys = UInt16Array::from(vec![
        Some(2),
        Some(3),
        Some(0), // slice row 0: ""
        Some(1), // slice row 1: null dict val
        None,    // slice row 2: null key
        Some(42),
        Some(100), // slice row 4: masked by parent null below
        Some(8_191),
    ]);
    let full_large =
        DictionaryArray::<UInt16Type>::try_new(base_keys, Arc::new(large_vals)).unwrap();
    let sliced_large: ArrayRef = Arc::new(full_large.slice(2, 6));
    let bs = eval_str_exists_bitmap(&sliced_large, None, 6, None, true, &mut pool);
    assert_eq!(bs, DenseBitset::from_indices([3, 4, 5]));
    pool.recycle(bs);

    let slice_parent = NullBuffer::from(vec![true, true, true, true, false, true]);
    let slice_active = DenseBitset::from_indices([0, 3, 4, 5, 99]); // stray bit 99 ignored
    let bs = eval_str_exists_bitmap(
        &sliced_large,
        Some(&slice_parent),
        6,
        Some(&slice_active),
        true,
        &mut pool,
    );
    assert_eq!(bs, DenseBitset::from_indices([3, 5]));
    pool.recycle(bs);

    // 5. Unsupported column type returns empty bitset.
    let non_str: ArrayRef = Arc::new(Int32Array::from(vec![1, 2, 3, 4]));
    let bs = eval_str_exists_bitmap(&non_str, None, 4, None, true, &mut pool);
    assert!(bs.is_empty());
}

/// Scenario: Evaluate all `AnyValue` columnar kernels (`eval_anyval_type_mask`, `eval_anyval_int_pred_into`, `eval_anyval_double_pred_into`, `eval_anyval_bool_pred_into`, `eval_anyval_bytes_eq_into`, `eval_anyval_str_eq_into`, `eval_anyval_body_exists_mask`) plus `maybe_dict_as_array` and `byte_accessor_as_array`, including sliced `Float64Array`, multi-word (> 64 rows) sparse masks, `default_values_optional`, `FixedSizeBinary`, and CBOR `Body` existence.
/// Guarantees: Omitted/null default values (`0`, `0.0`, `""`, `&[]`), IEEE-754 `NaN`/`-0.0`, sliced array offsets, multi-word null iterator alignment across zero mask words, dictionary encodings, and `Body` `Exists` semantics (empty string/null bool/CBOR null absent; Int/Double/Bytes defaults present) all hold exactly.
#[test]
fn test_anyval_columnar_kernels_and_body_exists() {
    let mut pool = BitsetBufferPool::default();

    // 1. maybe_dict_as_array & byte_accessor_as_array across native and dict encodings.
    let raw_i64: ArrayRef = Arc::new(Int64Array::from(vec![Some(10), None]));
    let acc_i64 = MaybeDictArrayAccessor::<Int64Array>::try_new(&raw_i64).unwrap();
    assert_eq!(maybe_dict_as_array(&acc_i64).len(), 2);

    let dict16_bin: ArrayRef = Arc::new(
        DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![Some(0), None]),
            Arc::new(BinaryArray::from_vec(vec![&[0xde, 0xad][..]])),
        )
        .unwrap(),
    );
    let b_acc = ByteArrayAccessor::try_new(&dict16_bin).unwrap();
    assert_eq!(byte_accessor_as_array(&b_acc).len(), 2);

    // 2. eval_anyval_int_pred_into: native, dict, omitted column (default 0), AllTrue, AllFalse.
    let int_mask = DenseBitset::from_indices([0, 1, 2]);
    let int_col = Int64Array::from(vec![Some(5), None, Some(-3), Some(5)]); // row 3 outside mask
    let mut out = DenseBitset::new();
    eval_anyval_int_pred_into(
        Some(&int_col),
        &Predicate::Equals(ScalarValue::Int(0)),
        &int_mask,
        &mut pool,
        &mut out,
    );
    assert_eq!(out, DenseBitset::from_indices([1])); // null -> default 0
    pool.recycle(out);

    let mut out_omitted = DenseBitset::new();
    eval_anyval_int_pred_into(
        None,
        &Predicate::Lte(NumericValue::Int(0)),
        &int_mask,
        &mut pool,
        &mut out_omitted,
    );
    assert_eq!(out_omitted, int_mask); // omitted column -> default 0 matches <= 0
    pool.recycle(out_omitted);

    let mut out_all_true = DenseBitset::new();
    eval_anyval_int_pred_into(
        Some(&int_col),
        &Predicate::Lt(NumericValue::Double(f64::INFINITY)),
        &int_mask,
        &mut pool,
        &mut out_all_true,
    );
    assert_eq!(out_all_true, int_mask);
    pool.recycle(out_all_true);

    let mut out_all_false = DenseBitset::new();
    eval_anyval_int_pred_into(
        Some(&int_col),
        &Predicate::Gt(NumericValue::Double(f64::NAN)),
        &int_mask,
        &mut pool,
        &mut out_all_false,
    );
    assert!(out_all_false.is_empty());

    // Dict<UInt16, Int64> with null key and null dictionary value: both default to 0.
    let int_dict = DictionaryArray::<UInt16Type>::try_new(
        UInt16Array::from(vec![Some(0), None, Some(1)]),
        Arc::new(Int64Array::from(vec![Some(7), None])),
    )
    .unwrap();
    let mut out_int_dict_zero = DenseBitset::new();
    eval_anyval_int_pred_into(
        Some(&int_dict),
        &Predicate::Equals(ScalarValue::Int(0)),
        &int_mask,
        &mut pool,
        &mut out_int_dict_zero,
    );
    assert_eq!(out_int_dict_zero, DenseBitset::from_indices([1, 2]));
    pool.recycle(out_int_dict_zero);

    let mut out_int_dict_gt = DenseBitset::new();
    eval_anyval_int_pred_into(
        Some(&int_dict),
        &Predicate::Gt(NumericValue::Int(5)),
        &int_mask,
        &mut pool,
        &mut out_int_dict_gt,
    );
    assert_eq!(out_int_dict_gt, DenseBitset::from_indices([0]));
    pool.recycle(out_int_dict_gt);

    // 3. eval_anyval_double_pred_into: sliced Float64Array + multi-word (> 64) sparse zero word.
    let base_f64 = Float64Array::from(vec![
        Some(100.0),
        Some(200.0),
        Some(1.0),
        Some(f64::NAN),
        None,
        Some(5.0),
        Some(-0.0),
    ]);
    let sliced_f64 = base_f64.slice(2, 5);
    let slice_mask = DenseBitset::full_with_pool(5, &mut pool);
    let mut out_gt = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&sliced_f64),
        &Predicate::Gt(NumericValue::Double(0.5)),
        &slice_mask,
        &mut pool,
        &mut out_gt,
    );
    assert_eq!(out_gt, DenseBitset::from_indices([0, 3]));
    pool.recycle(out_gt);

    let mut out_eq0 = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&sliced_f64),
        &Predicate::Equals(ScalarValue::Double(0.0)),
        &slice_mask,
        &mut pool,
        &mut out_eq0,
    );
    assert_eq!(out_eq0, DenseBitset::from_indices([2, 4])); // null -> 0.0 and -0.0 == 0.0
    pool.recycle(out_eq0);

    // Falsifies f64::total_cmp: -0.0 < +0.0 and +0.0 > -0.0 must both be false under IEEE-754.
    let mut out_lt_pos0 = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&sliced_f64),
        &Predicate::Lt(NumericValue::Double(0.0)),
        &slice_mask,
        &mut pool,
        &mut out_lt_pos0,
    );
    assert!(out_lt_pos0.is_empty());

    let mut out_gt_neg0 = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&sliced_f64),
        &Predicate::Gt(NumericValue::Double(-0.0)),
        &slice_mask,
        &mut pool,
        &mut out_gt_neg0,
    );
    assert_eq!(out_gt_neg0, DenseBitset::from_indices([0, 3])); // 1.0 and 5.0 only; null(0.0) and -0.0 excluded
    pool.recycle(out_gt_neg0);
    pool.recycle(slice_mask);

    // Multi-word (> 64 rows) where word 0 is empty in type_mask, verifying null_iter stays aligned at word 1.
    let multi_f64 = Float64Array::from_iter((0..130).map(|i| match i {
        70 => None,      // null -> default 0.0
        71 => Some(9.5), // valid > 1.0
        72 => Some(f64::NAN),
        _ => Some(-1.0),
    }));
    let sparse_word1_mask = DenseBitset::from_indices([70, 71, 72, 73]);
    let mut out_multi_zero = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&multi_f64),
        &Predicate::Equals(ScalarValue::Int(0)),
        &sparse_word1_mask,
        &mut pool,
        &mut out_multi_zero,
    );
    assert_eq!(out_multi_zero, DenseBitset::from_indices([70]));
    pool.recycle(out_multi_zero);

    let mut out_multi_gt = DenseBitset::new();
    eval_anyval_double_pred_into(
        Some(&multi_f64),
        &Predicate::Gt(NumericValue::Int(1)),
        &sparse_word1_mask,
        &mut pool,
        &mut out_multi_gt,
    );
    assert_eq!(out_multi_gt, DenseBitset::from_indices([71]));
    pool.recycle(out_multi_gt);

    // Omitted double column matches 0.0.
    let mut out_double_none = DenseBitset::new();
    eval_anyval_double_pred_into(
        None,
        &Predicate::Equals(ScalarValue::Double(-0.0)),
        &int_mask,
        &mut pool,
        &mut out_double_none,
    );
    assert_eq!(out_double_none, int_mask);
    pool.recycle(out_double_none);

    // 4. eval_anyval_bool_pred_into: true, false, null never matches, omitted column never matches.
    let bool_col = BooleanArray::from(vec![Some(true), Some(false), None]);
    let mut out_true = DenseBitset::new();
    eval_anyval_bool_pred_into(Some(&bool_col), true, &int_mask, &mut pool, &mut out_true);
    assert_eq!(out_true, DenseBitset::from_indices([0]));
    pool.recycle(out_true);

    let mut out_false = DenseBitset::new();
    eval_anyval_bool_pred_into(Some(&bool_col), false, &int_mask, &mut pool, &mut out_false);
    assert_eq!(out_false, DenseBitset::from_indices([1]));
    pool.recycle(out_false);

    let mut out_bool_none = DenseBitset::new();
    eval_anyval_bool_pred_into(None, false, &int_mask, &mut pool, &mut out_bool_none);
    assert!(out_bool_none.is_empty());

    // 5. eval_anyval_bytes_eq_into: Binary, Dict<U16, Binary>, FixedSizeBinary(4), Dict<U8, FixedSizeBinary(4)> with null dict val, and None column.
    let fsb_direct = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        [
            Some([0xde, 0xad, 0xbe, 0xef]),
            Some([0x01, 0x02, 0x03, 0x04]),
            None,
            Some([0xde, 0xad, 0xbe, 0xef]),
        ]
        .into_iter(),
        4,
    )
    .unwrap();
    let fsb_mask = DenseBitset::full_with_pool(4, &mut pool);
    let mut out_fsb_eq = DenseBitset::new();
    eval_anyval_bytes_eq_into(
        Some(&fsb_direct),
        &[0xde, 0xad, 0xbe, 0xef],
        &fsb_mask,
        &mut pool,
        &mut out_fsb_eq,
    );
    assert_eq!(out_fsb_eq, DenseBitset::from_indices([0, 3]));
    pool.recycle(out_fsb_eq);

    let mut out_fsb_empty = DenseBitset::new();
    eval_anyval_bytes_eq_into(
        Some(&fsb_direct),
        &[],
        &fsb_mask,
        &mut pool,
        &mut out_fsb_empty,
    );
    assert_eq!(out_fsb_empty, DenseBitset::from_indices([2]));
    pool.recycle(out_fsb_empty);

    // Non-empty target with wrong width matches nothing.
    let mut out_fsb_wrong_width = DenseBitset::new();
    eval_anyval_bytes_eq_into(
        Some(&fsb_direct),
        &[0xde, 0xad],
        &fsb_mask,
        &mut pool,
        &mut out_fsb_wrong_width,
    );
    assert!(out_fsb_wrong_width.is_empty());
    pool.recycle(fsb_mask);

    // Dict<U8, FixedSizeBinary(4)> with a null dictionary value: both key null and value null default to &[]!
    let fsb_dict_vals = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        [Some([0xaa, 0xbb, 0xcc, 0xdd]), None].into_iter(),
        4,
    )
    .unwrap();
    let fsb_dict = DictionaryArray::<UInt8Type>::try_new(
        UInt8Array::from(vec![Some(0), Some(1), None]),
        Arc::new(fsb_dict_vals),
    )
    .unwrap();
    let mut out_fsb_dict_empty = DenseBitset::new();
    eval_anyval_bytes_eq_into(
        Some(&fsb_dict),
        &[],
        &int_mask,
        &mut pool,
        &mut out_fsb_dict_empty,
    );
    assert_eq!(out_fsb_dict_empty, DenseBitset::from_indices([1, 2]));
    pool.recycle(out_fsb_dict_empty);

    // Dict<U16, Binary> equality + default &[] on null.
    let mut out_bin_dict = DenseBitset::new();
    let mask_2 = DenseBitset::full_with_pool(2, &mut pool);
    eval_anyval_bytes_eq_into(
        Some(byte_accessor_as_array(&b_acc)),
        &[0xde, 0xad],
        &mask_2,
        &mut pool,
        &mut out_bin_dict,
    );
    assert_eq!(out_bin_dict, DenseBitset::from_indices([0]));
    pool.recycle(out_bin_dict);

    let mut out_bin_omitted = DenseBitset::new();
    eval_anyval_bytes_eq_into(None, &[], &mask_2, &mut pool, &mut out_bin_omitted);
    assert_eq!(out_bin_omitted, mask_2);
    pool.recycle(out_bin_omitted);
    pool.recycle(mask_2);

    // FixedSizeBinary(0) (native & dictionary-encoded): must not panic on empty target &[],
    // matching every row in type_mask for &[] and matching nothing for non-empty target.
    let fsb0_native = FixedSizeBinaryArray::try_from_sparse_iter_with_size(
        [Some(&[][..]), None, Some(&[][..])].into_iter(),
        0,
    )
    .unwrap();
    let fsb0_dict = DictionaryArray::<UInt8Type>::try_new(
        UInt8Array::from(vec![Some(0), None, Some(1)]),
        Arc::new(
            FixedSizeBinaryArray::try_from_sparse_iter_with_size(
                [Some(&[][..]), None].into_iter(),
                0,
            )
            .unwrap(),
        ),
    )
    .unwrap();
    for fsb0_col in [&fsb0_native as &dyn Array, &fsb0_dict] {
        let mut out_fsb0_empty = DenseBitset::new();
        eval_anyval_bytes_eq_into(
            Some(fsb0_col),
            &[],
            &int_mask,
            &mut pool,
            &mut out_fsb0_empty,
        );
        assert_eq!(out_fsb0_empty, int_mask);
        pool.recycle(out_fsb0_empty);

        let mut out_fsb0_nonempty = DenseBitset::new();
        eval_anyval_bytes_eq_into(
            Some(fsb0_col),
            &[1],
            &int_mask,
            &mut pool,
            &mut out_fsb0_nonempty,
        );
        assert!(out_fsb0_nonempty.is_empty());
    }

    // 6. eval_anyval_str_eq_into: plain/dict string equality + default "" on null key, null dict val, or omitted column.
    let str_dict = DictionaryArray::<UInt8Type>::try_new(
        UInt8Array::from(vec![Some(0), None, Some(1), Some(2)]),
        Arc::new(StringArray::from(vec![Some("hello"), Some(""), None])),
    )
    .unwrap();
    let mask_4 = DenseBitset::full_with_pool(4, &mut pool);
    let mut out_str_hello = DenseBitset::new();
    eval_anyval_str_eq_into(
        Some(&str_dict),
        "hello",
        &mask_4,
        &mut pool,
        &mut out_str_hello,
    );
    assert_eq!(out_str_hello, DenseBitset::from_indices([0]));
    pool.recycle(out_str_hello);

    let mut out_str_empty = DenseBitset::new();
    eval_anyval_str_eq_into(Some(&str_dict), "", &mask_4, &mut pool, &mut out_str_empty);
    assert_eq!(out_str_empty, DenseBitset::from_indices([1, 2, 3])); // row 1 null key, row 2 "", row 3 null dict val
    pool.recycle(out_str_empty);
    pool.recycle(mask_4);

    let mut out_str_omitted = DenseBitset::new();
    eval_anyval_str_eq_into(None, "", &int_mask, &mut pool, &mut out_str_omitted);
    assert_eq!(out_str_omitted, int_mask);
    pool.recycle(out_str_omitted);

    // 7. eval_anyval_type_mask & eval_anyval_body_exists_mask across > 64 rows covering all variants.
    let valid_map = encode_cbor(&ciborium::Value::Map(vec![(
        ciborium::Value::Text("k".into()),
        ciborium::Value::Integer(1.into()),
    )]));
    let valid_slice = encode_cbor(&ciborium::Value::Array(vec![ciborium::Value::Integer(
        2.into(),
    )]));
    let cbor_null = [0xf6u8];
    let cbor_corrupt = [0xffu8];
    let cbor_trailing = [0xa0u8, 0x00];

    // 70 rows:
    //  0: Int (null slot -> default exists)
    //  1: Double (null slot -> default exists)
    //  2: Bytes (null slot -> default exists)
    //  3: Str ("hi" -> exists)
    //  4: Str ("" -> absent for Body Exists)
    //  5: Str (null -> default "" -> absent for Body Exists)
    //  6: Bool (false -> exists)
    //  7: Bool (null -> absent)
    //  8: Map (valid CBOR -> exists)
    //  9: Slice (valid CBOR -> exists)
    // 10: Map (CBOR null 0xf6 -> absent)
    // 11: Map (corrupt CBOR -> absent)
    // 12: Map (trailing garbage -> absent)
    // 13: Empty -> absent
    // 14: Invalid discriminant (255) -> absent
    // 15: Null attr_type -> absent
    // 16..67: Empty -> absent
    // 68: Str ("word1" -> exists in word 1)
    // 69: Int (exists, but masked out by base_mask)
    let n = 70usize;
    let mut t_vec = vec![Some(AttributeValueType::Empty as u8); n];
    let mut s_vec = vec![None::<&str>; n];
    let mut b_vec = vec![None::<bool>; n];
    let mut ser_vec = vec![None::<&[u8]>; n];

    t_vec[0] = Some(AttributeValueType::Int as u8);
    t_vec[1] = Some(AttributeValueType::Double as u8);
    t_vec[2] = Some(AttributeValueType::Bytes as u8);
    t_vec[3] = Some(AttributeValueType::Str as u8);
    s_vec[3] = Some("hi");
    t_vec[4] = Some(AttributeValueType::Str as u8);
    s_vec[4] = Some("");
    t_vec[5] = Some(AttributeValueType::Str as u8);
    t_vec[6] = Some(AttributeValueType::Bool as u8);
    b_vec[6] = Some(false);
    t_vec[7] = Some(AttributeValueType::Bool as u8);
    t_vec[8] = Some(AttributeValueType::Map as u8);
    ser_vec[8] = Some(valid_map.as_slice());
    t_vec[9] = Some(AttributeValueType::Slice as u8);
    ser_vec[9] = Some(valid_slice.as_slice());
    t_vec[10] = Some(AttributeValueType::Map as u8);
    ser_vec[10] = Some(cbor_null.as_slice());
    t_vec[11] = Some(AttributeValueType::Map as u8);
    ser_vec[11] = Some(cbor_corrupt.as_slice());
    t_vec[12] = Some(AttributeValueType::Map as u8);
    ser_vec[12] = Some(cbor_trailing.as_slice());
    t_vec[14] = Some(255);
    t_vec[15] = None;
    t_vec[68] = Some(AttributeValueType::Str as u8);
    s_vec[68] = Some("word1");
    t_vec[69] = Some(AttributeValueType::Int as u8);

    let type_arr = UInt8Array::from(t_vec);
    let body_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true)),
            Arc::new(Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true)),
        ]
        .into(),
        vec![
            Arc::new(type_arr.clone()),
            Arc::new(StringArray::from(s_vec)),
            Arc::new(BooleanArray::from(b_vec)),
            Arc::new(BinaryArray::from_opt_vec(ser_vec)),
        ],
        None,
    );
    let any_arrays = AnyValueArrays::try_from(&body_struct).unwrap();

    // eval_anyval_type_mask with and without base_mask
    let str_type_mask = eval_anyval_type_mask(&type_arr, AttributeValueType::Str, None, &mut pool);
    assert_eq!(str_type_mask, DenseBitset::from_indices([3, 4, 5, 68]));
    pool.recycle(str_type_mask);

    let base_mask = DenseBitset::from_indices(0u32..69); // excludes row 69
    let int_type_mask = eval_anyval_type_mask(
        &type_arr,
        AttributeValueType::Int,
        Some(&base_mask),
        &mut pool,
    );
    assert_eq!(int_type_mask, DenseBitset::from_indices([0]));
    pool.recycle(int_type_mask);

    // eval_anyval_body_exists_mask with base_mask excluding row 69; corrupt (11) and trailing-byte
    // (12) CBOR rows are captured in cbor_errors while valid CBOR null (10) is not.
    let mut cbor_errors = DenseBitset::new();
    let exists_mask = eval_anyval_body_exists_mask(
        &any_arrays,
        Some(&base_mask),
        &mut pool,
        Some(&mut cbor_errors),
    );
    assert_eq!(
        exists_mask,
        DenseBitset::from_indices([0, 1, 2, 3, 6, 8, 9, 68])
    );
    assert_eq!(cbor_errors, DenseBitset::from_indices([11, 12]));
    pool.recycle(exists_mask);
    pool.recycle(cbor_errors);

    // Dictionary-encoded body.ser memoization (dense and sparse) preserves Present, Absent,
    // and CborReadError states across repeated rows referencing the same dictionary entry.
    let ser_dict_vals = BinaryArray::from_opt_vec(vec![
        Some(valid_map.as_slice()),
        Some(cbor_null.as_slice()),
        Some(cbor_corrupt.as_slice()),
        None,
    ]);
    let ser_dict = DictionaryArray::<UInt8Type>::try_new(
        UInt8Array::from(vec![
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(0),
            Some(2),
            None,
        ]),
        Arc::new(ser_dict_vals),
    )
    .unwrap();
    let ser_dict_types = UInt8Array::from(vec![AttributeValueType::Map as u8; 7]);
    let ser_dict_struct = StructArray::new(
        vec![
            Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
            Arc::new(Field::new(
                consts::ATTRIBUTE_SER,
                ser_dict.data_type().clone(),
                true,
            )),
        ]
        .into(),
        vec![Arc::new(ser_dict_types), Arc::new(ser_dict)],
        None,
    );
    let ser_dict_arrays = AnyValueArrays::try_from(&ser_dict_struct).unwrap();
    let mut dict_cbor_errors = DenseBitset::new();
    let dict_exists = eval_anyval_body_exists_mask(
        &ser_dict_arrays,
        None,
        &mut pool,
        Some(&mut dict_cbor_errors),
    );
    assert_eq!(dict_exists, DenseBitset::from_indices([0, 4]));
    assert_eq!(dict_cbor_errors, DenseBitset::from_indices([2, 5]));
    pool.recycle(dict_exists);
    pool.recycle(dict_cbor_errors);

    // Sparse base_mask (3 candidate rows < dict_len = 4) exercises DictMemo::Sparse including a
    // cache hit on CborBodyState::Error across rows 2 and 5 (both referencing dict entry 2).
    let sparse_base = DenseBitset::from_indices([0, 2, 5]);
    let mut sparse_cbor_errors = DenseBitset::new();
    let sparse_exists = eval_anyval_body_exists_mask(
        &ser_dict_arrays,
        Some(&sparse_base),
        &mut pool,
        Some(&mut sparse_cbor_errors),
    );
    assert_eq!(sparse_exists, DenseBitset::from_indices([0]));
    assert_eq!(sparse_cbor_errors, DenseBitset::from_indices([2, 5]));
    pool.recycle(sparse_exists);
    pool.recycle(sparse_cbor_errors);
}
