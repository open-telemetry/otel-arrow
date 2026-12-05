// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Arrow SIMD compute kernel (`arrow_ord::cmp`) and validity-bitmap helpers
//! for columnar OTAP policy evaluation.

// Crate-internal columnar kernels are exercised by unit tests until downstream engine modules
// wire them up.
#![allow(dead_code)]

use ahash::AHashMap;
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, FixedSizeBinaryArray, Float64Array, Int32Array,
    Int64Array, StringArray, UInt8Array,
};
use arrow_buffer::NullBuffer;
use arrow_ord::cmp;
use arrow_schema::DataType;
use otel_arrow_dfe_pdata::arrays::{ByteArrayAccessor, MaybeDictArrayAccessor};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::common::AnyValueArrays;

use crate::bitset::{BitsetBufferPool, DenseBitset};
use crate::model::{NumericValue, Predicate, ScalarValue, eq_i64_f64};
use crate::otap_ops::{
    CborPathResult, StrColAccessor, byte_dict_len, byte_dict_valid_entry, byte_slice_at,
    extract_cbor_path_status,
};

/// Per-dictionary-entry memo table that uses a dense `Vec` when `dict_len <= candidate_rows`
/// and a sparse `AHashMap` when `dict_len > candidate_rows` (e.g., sliced batches from the OTAP
/// splitter that retain the original large dictionary).
enum DictMemo<V: Copy> {
    Dense(Vec<Option<V>>),
    Sparse(AHashMap<usize, V>),
}

impl<V: Copy> DictMemo<V> {
    fn new(dict_len: usize, candidate_rows: usize) -> Self {
        if dict_len <= candidate_rows {
            Self::Dense(vec![None; dict_len])
        } else {
            Self::Sparse(AHashMap::new())
        }
    }

    #[inline]
    fn get(&self, key: usize) -> Option<V> {
        match self {
            Self::Dense(v) => v.get(key).copied().flatten(),
            Self::Sparse(m) => m.get(&key).copied(),
        }
    }

    #[inline]
    fn insert(&mut self, key: usize, val: V) {
        match self {
            Self::Dense(v) => {
                if let Some(slot) = v.get_mut(key) {
                    *slot = Some(val);
                }
            }
            Self::Sparse(m) => {
                let _ = m.insert(key, val);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum CborBodyState {
    Present,
    Absent,
    Error,
}

#[inline]
fn classify_cbor_body(raw: &[u8]) -> CborBodyState {
    match extract_cbor_path_status(raw, &[]) {
        Ok(CborPathResult::Present(_)) => CborBodyState::Present,
        Ok(CborPathResult::Absent | CborPathResult::PresentEmpty) => CborBodyState::Absent,
        Err(_) => CborBodyState::Error,
    }
}

/// Maximum number of exact string-equality predicates on a plain `StringArray` where
/// per-predicate `arrow_ord::cmp::eq` beats `AHashMap` lookup.
pub(crate) const SMALL_PLAIN_STR_EQ_THRESHOLD: usize = 2;

/// Maximum number of exact string-equality predicates on a dictionary-encoded string array where
/// `arrow_ord::cmp::eq` beats `DictStrEvalCache`.
pub(crate) const SMALL_DICT_STR_EQ_THRESHOLD: usize = 1;

/// Maximum number of exact `TraceId`/`SpanId` equality predicates evaluated via `arrow_ord::cmp::eq`
/// before falling back to `AHashMap` lookup over non-zero rows.
pub(crate) const SMALL_ID_EQ_THRESHOLD: usize = 4;

/// Minimum attribute table row count before enabling full-column SIMD value kernels under
/// low key selectivity.
pub(crate) const MIN_COLUMNAR_ATTR_ROWS: usize = 64;

/// Denominator for DataFusion's 20% selectivity threshold (`key_matches * 5 > num_attr_rows`):
/// when more than 20% of attribute rows match the watched key, full-column SIMD kernels + bitwise
/// AND beat sparse row-by-row value scanning.
pub(crate) const ATTR_SELECTIVITY_DENOMINATOR: usize = 5;

/// Exact integer comparison equivalent to evaluating a [`Predicate`] against an `i64` column,
/// preserving exact 64-bit precision above `2^53` and IEEE-754 `NaN` / `-0.0` semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Int64CmpOp {
    AllFalse,
    AllTrue,
    Eq(i64),
    Gt(i64),
    GtEq(i64),
    Lt(i64),
    LtEq(i64),
}

impl Int64CmpOp {
    /// Reduces a scalar equality or numeric range [`Predicate`] to an exact `i64` comparison.
    #[must_use]
    pub(crate) fn from_predicate(pred: &Predicate) -> Self {
        // 2^63 is exact in f64 and strictly greater than i64::MAX (2^63 - 1).
        const TWO_POW_63: f64 = 9_223_372_036_854_775_808.0_f64;
        // -2^63 is exact in f64 and equals i64::MIN.
        const NEG_TWO_POW_63: f64 = -9_223_372_036_854_775_808.0_f64;

        match *pred {
            Predicate::Equals(ScalarValue::Int(t)) => Self::Eq(t),
            Predicate::Equals(ScalarValue::Double(d)) => {
                if d.is_nan() || !d.is_finite() || !(NEG_TWO_POW_63..TWO_POW_63).contains(&d) {
                    return Self::AllFalse;
                }
                let trunc = d.trunc();
                if d == trunc {
                    Self::Eq(trunc as i64)
                } else {
                    Self::AllFalse
                }
            }
            Predicate::Gt(NumericValue::Int(t)) => Self::Gt(t),
            Predicate::Gte(NumericValue::Int(t)) => Self::GtEq(t),
            Predicate::Lt(NumericValue::Int(t)) => Self::Lt(t),
            Predicate::Lte(NumericValue::Int(t)) => Self::LtEq(t),
            Predicate::Gt(NumericValue::Double(d)) => {
                if d.is_nan() || d >= TWO_POW_63 {
                    Self::AllFalse
                } else if d < NEG_TWO_POW_63 {
                    Self::AllTrue
                } else {
                    Self::Gt(d.floor() as i64)
                }
            }
            Predicate::Gte(NumericValue::Double(d)) => {
                if d.is_nan() || d >= TWO_POW_63 {
                    Self::AllFalse
                } else if d < NEG_TWO_POW_63 {
                    Self::AllTrue
                } else {
                    Self::GtEq(d.ceil() as i64)
                }
            }
            Predicate::Lt(NumericValue::Double(d)) => {
                if d.is_nan() || d < NEG_TWO_POW_63 {
                    Self::AllFalse
                } else if d >= TWO_POW_63 {
                    Self::AllTrue
                } else {
                    Self::Lt(d.ceil() as i64)
                }
            }
            Predicate::Lte(NumericValue::Double(d)) => {
                if d.is_nan() || d < NEG_TWO_POW_63 {
                    Self::AllFalse
                } else if d >= TWO_POW_63 {
                    Self::AllTrue
                } else {
                    Self::LtEq(d.floor() as i64)
                }
            }
            _ => Self::AllFalse,
        }
    }

    /// Returns `true` if `0i64` satisfies this comparison.
    #[inline]
    #[must_use]
    pub(crate) const fn matches_zero(self) -> bool {
        match self {
            Self::AllFalse => false,
            Self::AllTrue => true,
            Self::Eq(t) => 0 == t,
            Self::Gt(t) => 0 > t,
            Self::GtEq(t) => 0 >= t,
            Self::Lt(t) => 0 < t,
            Self::LtEq(t) => 0 <= t,
        }
    }

    /// Evaluates this integer comparison on a single `i64` value.
    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn eval_scalar(self, v: i64) -> bool {
        match self {
            Self::AllFalse => false,
            Self::AllTrue => true,
            Self::Eq(t) => v == t,
            Self::Gt(t) => v > t,
            Self::GtEq(t) => v >= t,
            Self::Lt(t) => v < t,
            Self::LtEq(t) => v <= t,
        }
    }

    /// Narrows this `i64` comparison into an exact `i32` comparison.
    #[must_use]
    pub(crate) const fn narrow_to_i32(self) -> Int32CmpOp {
        const MIN: i64 = i32::MIN as i64;
        const MAX: i64 = i32::MAX as i64;

        match self {
            Self::AllFalse => Int32CmpOp::AllFalse,
            Self::AllTrue => Int32CmpOp::AllTrue,
            Self::Eq(t) => {
                if t < MIN || t > MAX {
                    Int32CmpOp::AllFalse
                } else {
                    Int32CmpOp::Eq(t as i32)
                }
            }
            Self::Gt(t) => {
                if t < MIN {
                    Int32CmpOp::AllTrue
                } else if t >= MAX {
                    Int32CmpOp::AllFalse
                } else {
                    Int32CmpOp::Gt(t as i32)
                }
            }
            Self::GtEq(t) => {
                if t <= MIN {
                    Int32CmpOp::AllTrue
                } else if t > MAX {
                    Int32CmpOp::AllFalse
                } else {
                    Int32CmpOp::GtEq(t as i32)
                }
            }
            Self::Lt(t) => {
                if t <= MIN {
                    Int32CmpOp::AllFalse
                } else if t > MAX {
                    Int32CmpOp::AllTrue
                } else {
                    Int32CmpOp::Lt(t as i32)
                }
            }
            Self::LtEq(t) => {
                if t < MIN {
                    Int32CmpOp::AllFalse
                } else if t >= MAX {
                    Int32CmpOp::AllTrue
                } else {
                    Int32CmpOp::LtEq(t as i32)
                }
            }
        }
    }
}

/// Exact integer comparison equivalent to evaluating a [`Predicate`] against an `i32` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Int32CmpOp {
    AllFalse,
    AllTrue,
    Eq(i32),
    Gt(i32),
    GtEq(i32),
    Lt(i32),
    LtEq(i32),
}

impl Int32CmpOp {
    /// Returns `true` if `0i32` satisfies this comparison.
    #[inline]
    #[must_use]
    pub(crate) const fn matches_zero(self) -> bool {
        match self {
            Self::AllFalse => false,
            Self::AllTrue => true,
            Self::Eq(t) => 0 == t,
            Self::Gt(t) => 0 > t,
            Self::GtEq(t) => 0 >= t,
            Self::Lt(t) => 0 < t,
            Self::LtEq(t) => 0 <= t,
        }
    }

    #[cfg(test)]
    #[inline]
    #[must_use]
    pub(crate) const fn eval_scalar(self, v: i32) -> bool {
        match self {
            Self::AllFalse => false,
            Self::AllTrue => true,
            Self::Eq(t) => v == t,
            Self::Gt(t) => v > t,
            Self::GtEq(t) => v >= t,
            Self::Lt(t) => v < t,
            Self::LtEq(t) => v <= t,
        }
    }
}

/// Executes an `Int64CmpOp` against an `Int64` (or `Dict<U8|U16, Int64>`) Arrow array via SIMD
/// `arrow_ord::cmp`.
fn run_i64_cmp_kernel(col: &dyn Array, op: Int64CmpOp) -> Option<BooleanArray> {
    match op {
        Int64CmpOp::Eq(t) => cmp::eq(&col, &Int64Array::new_scalar(t)).ok(),
        Int64CmpOp::Gt(t) => cmp::gt(&col, &Int64Array::new_scalar(t)).ok(),
        Int64CmpOp::GtEq(t) => cmp::gt_eq(&col, &Int64Array::new_scalar(t)).ok(),
        Int64CmpOp::Lt(t) => cmp::lt(&col, &Int64Array::new_scalar(t)).ok(),
        Int64CmpOp::LtEq(t) => cmp::lt_eq(&col, &Int64Array::new_scalar(t)).ok(),
        Int64CmpOp::AllFalse | Int64CmpOp::AllTrue => None,
    }
}

/// Executes an `Int32CmpOp` against an `Int32` (or `Dict<U8|U16, Int32>`) Arrow array via SIMD
/// `arrow_ord::cmp`.
fn run_i32_cmp_kernel(col: &dyn Array, op: Int32CmpOp) -> Option<BooleanArray> {
    match op {
        Int32CmpOp::Eq(t) => cmp::eq(&col, &Int32Array::new_scalar(t)).ok(),
        Int32CmpOp::Gt(t) => cmp::gt(&col, &Int32Array::new_scalar(t)).ok(),
        Int32CmpOp::GtEq(t) => cmp::gt_eq(&col, &Int32Array::new_scalar(t)).ok(),
        Int32CmpOp::Lt(t) => cmp::lt(&col, &Int32Array::new_scalar(t)).ok(),
        Int32CmpOp::LtEq(t) => cmp::lt_eq(&col, &Int32Array::new_scalar(t)).ok(),
        Int32CmpOp::AllFalse | Int32CmpOp::AllTrue => None,
    }
}

/// Borrows the underlying Arrow [`Array`] from a `pdata` [`MaybeDictArrayAccessor`].
#[inline]
#[must_use]
pub(crate) fn maybe_dict_as_array<'a, V: Array + 'static>(
    acc: &MaybeDictArrayAccessor<'a, V>,
) -> &'a dyn Array {
    match acc {
        MaybeDictArrayAccessor::Native(a) => *a,
        MaybeDictArrayAccessor::Dictionary8(d) => d.inner(),
        MaybeDictArrayAccessor::Dictionary16(d) => d.inner(),
    }
}

/// Borrows the underlying Arrow [`Array`] from a `pdata` [`ByteArrayAccessor`].
#[inline]
#[must_use]
pub(crate) fn byte_accessor_as_array<'a>(acc: &ByteArrayAccessor<'a>) -> &'a dyn Array {
    match acc {
        ByteArrayAccessor::Binary(m) => maybe_dict_as_array(m),
        ByteArrayAccessor::FixedSizeBinary(m) => maybe_dict_as_array(m),
    }
}

/// Evaluates an IEEE-754 numeric equality or range predicate against a single `f64` value
/// (`NaN` always returns `false`, `-0.0 == +0.0` returns `true`, `> 2^53` `i64` precision exact).
#[inline]
#[must_use]
pub(crate) fn eval_f64_pred(pred: &Predicate, v: f64) -> bool {
    if v.is_nan() {
        return false;
    }
    match pred {
        Predicate::Equals(ScalarValue::Double(d)) => !d.is_nan() && v == *d,
        Predicate::Equals(ScalarValue::Int(i)) => eq_i64_f64(*i, v),
        Predicate::Gt(nv) | Predicate::Gte(nv) | Predicate::Lt(nv) | Predicate::Lte(nv) => {
            pred.matches_ordering(nv.cmp_candidate_f64(v))
        }
        _ => false,
    }
}

/// Returns `true` if `pred` can match an integer or floating-point value.
#[inline]
#[must_use]
pub(crate) fn is_numeric_pred(pred: &Predicate) -> bool {
    matches!(
        pred,
        Predicate::Equals(ScalarValue::Int(_) | ScalarValue::Double(_))
            | Predicate::Gt(_)
            | Predicate::Gte(_)
            | Predicate::Lt(_)
            | Predicate::Lte(_)
    )
}

/// Evaluates an `Int64` `AnyValue` predicate over rows selected by `type_mask`, respecting OTAP
/// `default_values_optional` (omitted or null slots encode `0`), and ORs results into `out`.
pub(crate) fn eval_anyval_int_pred_into(
    int_col: Option<&dyn Array>,
    pred: &Predicate,
    type_mask: &DenseBitset,
    pool: &mut BitsetBufferPool,
    out: &mut DenseBitset,
) {
    if type_mask.is_empty() {
        return;
    }
    let op = Int64CmpOp::from_predicate(pred);
    match op {
        Int64CmpOp::AllFalse => {}
        Int64CmpOp::AllTrue => out.or_assign_with_pool(type_mask, pool),
        _ => {
            let default_matches = op.matches_zero();
            let Some(col) = int_col else {
                if default_matches {
                    out.or_assign_with_pool(type_mask, pool);
                }
                return;
            };
            if let Some(cmp_arr) = run_i64_cmp_kernel(col, op) {
                out.or_boolean_array_with_pool(&cmp_arr, default_matches, Some(type_mask), pool);
            }
        }
    }
}

/// Evaluates a `Float64Array` `AnyValue` predicate in 64-row chunks (skipping zero `type_mask`
/// words in O(1)), enforcing exact IEEE-754 `NaN`/`-0.0` and `> 2^53` `i64` semantics (unlike
/// `arrow_ord::cmp`'s `f64::total_cmp`), and respecting `default_values_optional` (`0.0`).
pub(crate) fn eval_anyval_double_pred_into(
    double_col: Option<&Float64Array>,
    pred: &Predicate,
    type_mask: &DenseBitset,
    pool: &mut BitsetBufferPool,
    out: &mut DenseBitset,
) {
    if type_mask.is_empty() || !is_numeric_pred(pred) {
        return;
    }
    let default_matches = eval_f64_pred(pred, 0.0);
    let Some(da) = double_col else {
        if default_matches {
            out.or_assign_with_pool(type_mask, pool);
        }
        return;
    };
    let len = da.len();
    if len == 0 {
        return;
    }
    let vals = da.values();
    let num_words = len.div_ceil(64);
    let max_words = num_words.min(type_mask.word_len());
    if max_words == 0 {
        return;
    }
    let null_chunks = da.nulls().map(|n| n.inner().bit_chunks());
    let mut null_iter = null_chunks.as_ref().map(|c| c.iter_padded());
    let rem = len & 63;
    let last_word_idx = num_words - 1;
    let last_mask = if rem == 0 {
        u64::MAX
    } else {
        (1u64 << rem) - 1
    };

    for wi in 0..max_words {
        let n = null_iter
            .as_mut()
            .map_or(u64::MAX, |it| it.next().unwrap_or(0));
        let m = type_mask.word_at(wi);
        if m == 0 {
            continue;
        }
        let base = wi * 64;
        let end = (base + 64).min(len);
        let mut v_word = 0u64;
        for (bi, &v) in vals[base..end].iter().enumerate() {
            v_word |= u64::from(eval_f64_pred(pred, v)) << bi;
        }
        let tail = if wi == last_word_idx {
            last_mask
        } else {
            u64::MAX
        };
        let w = if default_matches {
            (v_word | !n) & tail & m
        } else {
            v_word & n & tail & m
        };
        if w != 0 {
            out.or_word_with_pool(wi, w, max_words, pool);
        }
    }
}

/// Evaluates a `Bool` equality predicate directly from the Arrow [`BooleanArray`] bitmap.
/// Null boolean slots do not match (no default value per `extract_anyval`).
pub(crate) fn eval_anyval_bool_pred_into(
    bool_col: Option<&BooleanArray>,
    target: bool,
    type_mask: &DenseBitset,
    pool: &mut BitsetBufferPool,
    out: &mut DenseBitset,
) {
    if type_mask.is_empty() {
        return;
    }
    let Some(ba) = bool_col else {
        return;
    };
    if target {
        out.or_boolean_array_with_pool(ba, false, Some(type_mask), pool);
    } else {
        out.or_negated_boolean_array_with_pool(ba, Some(type_mask), pool);
    }
}

/// Evaluates a `Bytes` equality predicate via `arrow_ord::cmp::eq`, respecting
/// `default_values_optional` (`&[]`) and both `Binary` and `FixedSizeBinary` (native or dict).
pub(crate) fn eval_anyval_bytes_eq_into(
    bytes_col: Option<&dyn Array>,
    target: &[u8],
    type_mask: &DenseBitset,
    pool: &mut BitsetBufferPool,
    out: &mut DenseBitset,
) {
    if type_mask.is_empty() {
        return;
    }
    let default_matches = target.is_empty();
    let Some(col) = bytes_col else {
        if default_matches {
            out.or_assign_with_pool(type_mask, pool);
        }
        return;
    };
    debug_assert!(type_mask.iter().all(|i| (i as usize) < col.len()));
    let leaf_dt = match col.data_type() {
        DataType::Dictionary(_, v) => v.as_ref(),
        other => other,
    };
    match leaf_dt {
        DataType::Binary => {
            if let Ok(cmp_arr) = cmp::eq(&col, &BinaryArray::new_scalar(target)) {
                out.or_boolean_array_with_pool(&cmp_arr, default_matches, Some(type_mask), pool);
            }
        }
        DataType::FixedSizeBinary(dims) => {
            let dims_usize = usize::try_from(*dims).ok();
            if dims_usize == Some(0) {
                if default_matches && !col.is_empty() {
                    out.or_assign_with_pool(type_mask, pool);
                }
            } else if dims_usize == Some(target.len()) {
                if let Ok(cmp_arr) = cmp::eq(&col, &FixedSizeBinaryArray::new_scalar(target)) {
                    out.or_boolean_array_with_pool(
                        &cmp_arr,
                        default_matches,
                        Some(type_mask),
                        pool,
                    );
                }
            } else if default_matches && let Some(logical_nulls) = col.logical_nulls() {
                // Only null slots encode the default `&[]` when dims != 0.
                let valid = DenseBitset::from_validity_buffers(
                    col.len(),
                    Some(&logical_nulls),
                    None,
                    Some(type_mask),
                    pool,
                );
                let nulls_in_mask = type_mask.sub_with_pool(&valid, pool);
                pool.recycle(valid);
                out.or_assign_with_pool(&nulls_in_mask, pool);
                pool.recycle(nulls_in_mask);
            }
        }
        _ => {}
    }
}

/// Evaluates an exact `Str` equality predicate on an `AnyValue` `str` column via
/// `arrow_ord::cmp::eq`, respecting `default_values_optional` (`""`).
pub(crate) fn eval_anyval_str_eq_into(
    str_col: Option<&dyn Array>,
    target: &str,
    type_mask: &DenseBitset,
    pool: &mut BitsetBufferPool,
    out: &mut DenseBitset,
) {
    if type_mask.is_empty() {
        return;
    }
    let default_matches = target.is_empty();
    let Some(col) = str_col else {
        if default_matches {
            out.or_assign_with_pool(type_mask, pool);
        }
        return;
    };
    if let Ok(cmp_arr) = cmp::eq(&col, &StringArray::new_scalar(target)) {
        out.or_boolean_array_with_pool(&cmp_arr, default_matches, Some(type_mask), pool);
    }
}

/// Computes a row mask where `attr_type == vtype` intersected with `base_mask` using SIMD `cmp::eq`.
#[must_use]
pub(crate) fn eval_anyval_type_mask(
    attr_type: &UInt8Array,
    vtype: AttributeValueType,
    base_mask: Option<&DenseBitset>,
    pool: &mut BitsetBufferPool,
) -> DenseBitset {
    if attr_type.is_empty() || base_mask.is_some_and(DenseBitset::is_empty) {
        return DenseBitset::new();
    }
    let Ok(cmp_arr) = cmp::eq(attr_type, &UInt8Array::new_scalar(vtype as u8)) else {
        return DenseBitset::new();
    };
    DenseBitset::from_boolean_array(&cmp_arr, false, base_mask, pool)
}

/// Computes the exact `Predicate::Exists` bitmask for a `logs.body` `StructArray` (`AnyValue`)
/// in a single 64-row word-wise pass over `attr_type` (skipping zero `base_mask` words in O(1)).
///
/// Because [`AnyValueArrays`] does not carry the parent `StructArray` null buffer, callers reading
/// from a nullable `logs.body` `StructArray` must already exclude null parent struct rows via
/// `base_mask`.
///
/// Mirrors `policy.md` ("exists", "Add", "Redact", "Runtime Errors"): `Int`/`Double`/`Bytes`
/// exist (via `default_values_optional`), `Str` exists iff non-empty (empty `""` on `Body` is
/// treated as absent), `Bool` exists iff `attr_bool` is valid, `Map`/`Slice` exist iff `attr_ser`
/// decodes as a typed CBOR value (not CBOR `null`), and `Empty`/invalid/null rows do not exist.
/// When `cbor_error_rows` is `Some`, rows whose `attr_ser` payload fails CBOR validation are
/// recorded separately so negated `Exists` matchers do not treat read errors as missing bodies.
#[must_use]
pub(crate) fn eval_anyval_body_exists_mask(
    arrays: &AnyValueArrays<'_>,
    base_mask: Option<&DenseBitset>,
    pool: &mut BitsetBufferPool,
    mut cbor_error_rows: Option<&mut DenseBitset>,
) -> DenseBitset {
    let len = arrays.attr_type.len();
    if len == 0 || base_mask.is_some_and(DenseBitset::is_empty) {
        return DenseBitset::new();
    }
    let row_words = len.div_ceil(64);
    let max_words = match base_mask {
        Some(m) => row_words.min(m.word_len()),
        None => row_words,
    };
    if max_words == 0 {
        return DenseBitset::new();
    }
    let types = arrays.attr_type.values();
    let type_nulls = arrays.attr_type.nulls();
    let str_acc = arrays
        .attr_str
        .as_ref()
        .map(StrColAccessor::from_maybe_dict);
    let ser_dict_len = arrays.attr_ser.as_ref().and_then(byte_dict_len);
    let mut ser_memo: Option<DictMemo<CborBodyState>> = None;
    let mut out = DenseBitset::new();

    for wi in 0..max_words {
        let base_word = base_mask.map_or(u64::MAX, |m| m.word_at(wi));
        if base_word == 0 {
            continue;
        }
        let start = wi << 6;
        let end = (start + 64).min(len);
        let mut word = 0u64;
        let mut err_word = 0u64;
        for (bit_idx, row) in (start..end).enumerate() {
            if (base_word & (1u64 << bit_idx)) == 0 {
                continue;
            }
            if type_nulls.is_some_and(|n| !n.is_valid(row)) {
                continue;
            }
            let present = match AttributeValueType::try_from(types[row]) {
                Ok(
                    AttributeValueType::Int
                    | AttributeValueType::Double
                    | AttributeValueType::Bytes,
                ) => true,
                Ok(AttributeValueType::Str) => str_acc
                    .as_ref()
                    .and_then(|acc| acc.str_at(row))
                    .is_some_and(|s| !s.is_empty()),
                Ok(AttributeValueType::Bool) => arrays.attr_bool.is_some_and(|ba| ba.is_valid(row)),
                Ok(AttributeValueType::Map | AttributeValueType::Slice) => {
                    let state = match (&arrays.attr_ser, ser_dict_len) {
                        (Some(ser), Some(dict_len)) => {
                            if let Some((dict_idx, raw)) = byte_dict_valid_entry(ser, row) {
                                let memo = ser_memo.get_or_insert_with(|| {
                                    let candidates =
                                        base_mask.map_or(len, |m| m.count_ones_prefix(len));
                                    DictMemo::new(dict_len, candidates)
                                });
                                if let Some(cached) = memo.get(dict_idx) {
                                    cached
                                } else {
                                    let computed = classify_cbor_body(raw);
                                    memo.insert(dict_idx, computed);
                                    computed
                                }
                            } else {
                                CborBodyState::Absent
                            }
                        }
                        (Some(ser), None) => byte_slice_at(ser, row)
                            .map_or(CborBodyState::Absent, classify_cbor_body),
                        (None, _) => CborBodyState::Absent,
                    };
                    match state {
                        CborBodyState::Present => true,
                        CborBodyState::Absent => false,
                        CborBodyState::Error => {
                            err_word |= 1u64 << bit_idx;
                            false
                        }
                    }
                }
                Ok(AttributeValueType::Empty) | Err(_) => false,
            };
            if present {
                word |= 1u64 << bit_idx;
            }
        }
        if word != 0 {
            out.or_word_with_pool(wi, word, max_words, pool);
        }
        if err_word != 0
            && let Some(err_bs) = cbor_error_rows.as_deref_mut()
        {
            err_bs.or_word_with_pool(wi, err_word, max_words, pool);
        }
    }
    out
}

/// Computes the exact `Predicate::Exists` bitmask for a root string column (`StringArray` or
/// `DictionaryArray<UInt8|UInt16, StringArray>`), using O(N/64) validity buffers when possible
/// and falling back to SIMD `cmp::neq("", ...)` when `skip_empty` is `true` and empty strings may
/// be present.
#[must_use]
pub(crate) fn eval_str_exists_bitmap(
    col: &ArrayRef,
    parent_validity: Option<&NullBuffer>,
    num_rows: usize,
    active_rows: Option<&DenseBitset>,
    skip_empty: bool,
    pool: &mut BitsetBufferPool,
) -> DenseBitset {
    debug_assert_eq!(col.len(), num_rows);
    if num_rows == 0 || active_rows.is_some_and(DenseBitset::is_empty) {
        return DenseBitset::new();
    }
    if col.as_any().downcast_ref::<StringArray>().is_some() {
        if !skip_empty {
            return DenseBitset::from_validity_buffers(
                num_rows,
                col.nulls(),
                parent_validity,
                active_rows,
                pool,
            );
        }
        let Ok(non_empty) = cmp::neq(col, &StringArray::new_scalar("")) else {
            return DenseBitset::new();
        };
        if let Some(pnulls) = parent_validity {
            let parent_bs =
                DenseBitset::from_validity_buffers(num_rows, None, Some(pnulls), active_rows, pool);
            let out = DenseBitset::from_boolean_array(&non_empty, false, Some(&parent_bs), pool);
            pool.recycle(parent_bs);
            return out;
        }
        return DenseBitset::from_boolean_array(&non_empty, false, active_rows, pool);
    }

    let Some(acc) = StrColAccessor::try_from_dict_array(col) else {
        return DenseBitset::new();
    };
    let Some(values) = acc.dict_values() else {
        return DenseBitset::new();
    };

    if !skip_empty {
        if values.null_count() == 0 {
            return DenseBitset::from_validity_buffers(
                num_rows,
                col.nulls(),
                parent_validity,
                active_rows,
                pool,
            );
        }
        let logical = col.logical_nulls();
        return DenseBitset::from_validity_buffers(
            num_rows,
            logical.as_ref(),
            parent_validity,
            active_rows,
            pool,
        );
    }

    // Sliced batches (e.g., from the OTAP splitter) keep the full original dictionary values array.
    // When fewer candidate rows exist than dictionary entries, inspect referenced keys directly
    // instead of scanning the entire dictionary.
    let candidate_rows = match active_rows {
        Some(act) => act.count_ones_prefix(num_rows),
        None => num_rows,
    };
    if candidate_rows < values.len() {
        let mut out = DenseBitset::new();
        let row_words = num_rows.div_ceil(64);
        match active_rows {
            Some(act) => {
                let max_words = row_words.min(act.word_len());
                for row_u32 in act.iter().take_while(|&r| (r as usize) < num_rows) {
                    let row = row_u32 as usize;
                    if parent_validity.is_none_or(|p| p.is_valid(row))
                        && acc.str_at(row).is_some_and(|s| !s.is_empty())
                    {
                        out.insert_with_pool(row_u32, max_words, pool);
                    }
                }
            }
            None => {
                for row in 0..num_rows {
                    if parent_validity.is_none_or(|p| p.is_valid(row))
                        && acc.str_at(row).is_some_and(|s| !s.is_empty())
                    {
                        out.insert_with_pool(row as u32, row_words, pool);
                    }
                }
            }
        }
        return out;
    }

    // When the dictionary is small relative to candidate rows, check whether any dictionary entry
    // is null or `""`. Under OTAP `default_values_optional`, `""` is omitted/null rather than
    // stored in the dict, so this O(dict_len) check unlocks an O(N/64) validity-bitmap fast path.
    let has_null_or_empty =
        values.null_count() > 0 || (0..values.len()).any(|i| values.value(i).is_empty());
    if !has_null_or_empty {
        return DenseBitset::from_validity_buffers(
            num_rows,
            col.nulls(),
            parent_validity,
            active_rows,
            pool,
        );
    }

    let Ok(non_empty) = cmp::neq(col, &StringArray::new_scalar("")) else {
        return DenseBitset::new();
    };
    if let Some(pnulls) = parent_validity {
        let parent_bs =
            DenseBitset::from_validity_buffers(num_rows, None, Some(pnulls), active_rows, pool);
        let out = DenseBitset::from_boolean_array(&non_empty, false, Some(&parent_bs), pool);
        pool.recycle(parent_bs);
        return out;
    }
    DenseBitset::from_boolean_array(&non_empty, false, active_rows, pool)
}

/// Evaluates `LogRecordField::SeverityNumber` predicates (`Exists`, `Equals`, `Gt/Gte/Lt/Lte`)
/// columnarly via `arrow_ord::cmp`, treating `0` (`SEVERITY_NUMBER_UNSPECIFIED`)
/// as absent per OTel policy spec.
pub(crate) fn eval_severity_number_columnar(
    col: &ArrayRef,
    exists_pred: Option<usize>,
    scalar_and_range_preds: &[(usize, Predicate)],
    active_rows: Option<&DenseBitset>,
    pool: &mut BitsetBufferPool,
    pred_bitmaps: &mut [DenseBitset],
) {
    if col.is_empty() || active_rows.is_some_and(DenseBitset::is_empty) {
        return;
    }
    let leaf_dt = match col.data_type() {
        DataType::Dictionary(k, v) if matches!(k.as_ref(), DataType::UInt8 | DataType::UInt16) => {
            v.as_ref()
        }
        other => other,
    };
    let is_i32 = match leaf_dt {
        DataType::Int32 => true,
        DataType::Int64 => false,
        _ => return,
    };

    let op_needs_non_zero = |p: &Predicate| {
        let op64 = Int64CmpOp::from_predicate(p);
        if is_i32 {
            let op32 = op64.narrow_to_i32();
            !matches!(op32, Int32CmpOp::Eq(0)) && op32.matches_zero()
        } else {
            !matches!(op64, Int64CmpOp::Eq(0)) && op64.matches_zero()
        }
    };
    let needs_non_zero = exists_pred.is_some()
        || scalar_and_range_preds
            .iter()
            .any(|(_, p)| op_needs_non_zero(p));

    let non_zero = if needs_non_zero {
        let nz_res = if is_i32 {
            cmp::neq(col, &Int32Array::new_scalar(0))
        } else {
            cmp::neq(col, &Int64Array::new_scalar(0))
        };
        let Ok(nz_arr) = nz_res else {
            return;
        };
        let nz = DenseBitset::from_boolean_array(&nz_arr, false, active_rows, pool);
        if nz.is_empty() {
            pool.recycle(nz);
            return;
        }
        if let Some(pid) = exists_pred {
            pred_bitmaps[pid].or_assign_with_pool(&nz, pool);
        }
        Some(nz)
    } else {
        None
    };

    for (pid, pred) in scalar_and_range_preds {
        let op64 = Int64CmpOp::from_predicate(pred);
        let (is_noop, is_all_true, matches_zero, cmp_arr) = if is_i32 {
            let op32 = op64.narrow_to_i32();
            match op32 {
                Int32CmpOp::AllFalse | Int32CmpOp::Eq(0) => (true, false, false, None),
                Int32CmpOp::AllTrue => (false, true, true, None),
                _ => (
                    false,
                    false,
                    op32.matches_zero(),
                    run_i32_cmp_kernel(col.as_ref(), op32),
                ),
            }
        } else {
            match op64 {
                Int64CmpOp::AllFalse | Int64CmpOp::Eq(0) => (true, false, false, None),
                Int64CmpOp::AllTrue => (false, true, true, None),
                _ => (
                    false,
                    false,
                    op64.matches_zero(),
                    run_i64_cmp_kernel(col.as_ref(), op64),
                ),
            }
        };
        if is_noop {
            continue;
        }
        if is_all_true {
            if let Some(nz) = &non_zero {
                pred_bitmaps[*pid].or_assign_with_pool(nz, pool);
            }
        } else if let Some(arr) = cmp_arr {
            let mask = if matches_zero {
                non_zero.as_ref()
            } else {
                active_rows
            };
            pred_bitmaps[*pid].or_boolean_array_with_pool(&arr, false, mask, pool);
        }
    }
    if let Some(nz) = non_zero {
        pool.recycle(nz);
    }
}

/// Evaluates `TraceId` (`N = 16`) or `SpanId` (`N = 8`) predicates using SIMD `cmp::neq([0; N])`
/// for presence filtering, SIMD `cmp::eq` for small exact-match sets, and `ByteArrayAccessor`
/// scanning over non-zero rows for large exact-match sets or hex regex/glob/contains predicates.
///
/// Per `policy.md` ("Identifier Fields"), absent or all-zero IDs evaluate `Exists` to `false`
/// and evaluate string predicates against `""` (`empty_id_preds`).
pub(crate) fn eval_fixed_id_columnar<const N: usize>(
    col: &ArrayRef,
    exists_pred: Option<usize>,
    equals_map: &AHashMap<[u8; N], usize>,
    empty_id_preds: &[usize],
    has_string_preds: bool,
    active_rows: Option<&DenseBitset>,
    row_words: usize,
    pool: &mut BitsetBufferPool,
    pred_bitmaps: &mut [DenseBitset],
    mut eval_hex: impl FnMut(&str, &mut dyn FnMut(usize)),
) {
    const {
        assert!(N > 0 && N <= 16, "fixed ID length must be in 1..=16 bytes");
    }
    if col.is_empty() || active_rows.is_some_and(DenseBitset::is_empty) {
        return;
    }
    let leaf_dt = match col.data_type() {
        DataType::Dictionary(k, v) if matches!(k.as_ref(), DataType::UInt8 | DataType::UInt16) => {
            v.as_ref()
        }
        other => other,
    };
    if *leaf_dt != DataType::FixedSizeBinary(N as i32) {
        // Unrecognized column type behaves as absent for every active row.
        if !empty_id_preds.is_empty() {
            if let Some(act) = active_rows {
                for &pid in empty_id_preds {
                    pred_bitmaps[pid].or_assign_with_pool(act, pool);
                }
            } else {
                let absent = DenseBitset::full_with_pool(col.len(), pool);
                for &pid in empty_id_preds {
                    pred_bitmaps[pid].or_assign_with_pool(&absent, pool);
                }
                pool.recycle(absent);
            }
        }
        return;
    }
    let Ok(byte_acc) = ByteArrayAccessor::try_new(col) else {
        return;
    };
    let zero_id = [0u8; N];
    let Ok(nz_arr) = cmp::neq(col, &FixedSizeBinaryArray::new_scalar(zero_id)) else {
        return;
    };
    let non_zero = DenseBitset::from_boolean_array(&nz_arr, false, active_rows, pool);

    if !empty_id_preds.is_empty() {
        let absent = match active_rows {
            Some(act) => act.sub_with_pool(&non_zero, pool),
            None => {
                let mut full = DenseBitset::full_with_pool(col.len(), pool);
                full.sub_assign(&non_zero);
                full
            }
        };
        if !absent.is_empty() {
            for &pid in empty_id_preds {
                pred_bitmaps[pid].or_assign_with_pool(&absent, pool);
            }
        }
        pool.recycle(absent);
    }

    if non_zero.is_empty() {
        pool.recycle(non_zero);
        return;
    }

    if let Some(pid) = exists_pred {
        pred_bitmaps[pid].or_assign_with_pool(&non_zero, pool);
    }

    if !has_string_preds && equals_map.len() <= SMALL_ID_EQ_THRESHOLD {
        for (id_bytes, &pid) in equals_map {
            if *id_bytes == zero_id {
                continue;
            }
            if let Ok(eq_arr) = cmp::eq(col, &FixedSizeBinaryArray::new_scalar(*id_bytes)) {
                pred_bitmaps[pid].or_boolean_array_with_pool(&eq_arr, false, Some(&non_zero), pool);
            }
        }
        pool.recycle(non_zero);
        return;
    }

    let mut hex_buf = [0u8; 32];
    let hex_slice = &mut hex_buf[..N * 2];
    let mut matched_pids: Vec<usize> = Vec::new();
    let mut dict_memo: Option<DictMemo<(usize, usize)>> =
        byte_dict_len(&byte_acc).map(|dict_len| DictMemo::new(dict_len, non_zero.len() as usize));
    let mut prev_native_id: Option<[u8; N]> = None;

    for row_u32 in non_zero.iter() {
        let row = row_u32 as usize;
        let pid_slice = if let Some(memo) = dict_memo.as_mut() {
            let Some((dict_idx, bytes)) = byte_dict_valid_entry(&byte_acc, row) else {
                continue;
            };
            let (start, count) = if let Some(cached) = memo.get(dict_idx) {
                cached
            } else {
                let Ok(id_bytes) = <[u8; N]>::try_from(bytes) else {
                    continue;
                };
                let start = matched_pids.len();
                if let Some(&pid) = equals_map.get(&id_bytes) {
                    matched_pids.push(pid);
                }
                if has_string_preds
                    && hex::encode_to_slice(id_bytes, hex_slice).is_ok()
                    && let Ok(hex_str) = std::str::from_utf8(hex_slice)
                {
                    eval_hex(hex_str, &mut |pid| matched_pids.push(pid));
                }
                let range = (start, matched_pids.len() - start);
                memo.insert(dict_idx, range);
                range
            };
            &matched_pids[start..start + count]
        } else {
            let Some(bytes) = byte_slice_at(&byte_acc, row) else {
                continue;
            };
            let Ok(id_bytes) = <[u8; N]>::try_from(bytes) else {
                continue;
            };
            if prev_native_id != Some(id_bytes) {
                matched_pids.clear();
                if let Some(&pid) = equals_map.get(&id_bytes) {
                    matched_pids.push(pid);
                }
                if has_string_preds
                    && hex::encode_to_slice(id_bytes, hex_slice).is_ok()
                    && let Ok(hex_str) = std::str::from_utf8(hex_slice)
                {
                    eval_hex(hex_str, &mut |pid| matched_pids.push(pid));
                }
                prev_native_id = Some(id_bytes);
            }
            matched_pids.as_slice()
        };
        for &pid in pid_slice {
            pred_bitmaps[pid].insert_with_pool(row_u32, row_words, pool);
        }
    }
    pool.recycle(non_zero);
}
