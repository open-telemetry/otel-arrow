// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Composable columnar projection and validated mutation for OTAP `NumberDataPoints`.
//!
//! Designed to be shared across native metric processors, OPL query-engine
//! expressions (`series_id()`), and WASM plugins so Arrow schema handling,
//! dictionary decoding, `xxh3_128` series hashing, `Arc::clone` buffer sharing,
//! and `IdBitmapPool` child-table cascading live in one reusable module.

use std::ops::BitOr;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray, StructArray,
    TimestampNanosecondArray, UInt16Array,
};
use arrow::buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit, UInt16Type, UInt32Type};
use arrow::error::ArrowError;
use xxhash_rust::xxh3::xxh3_128;

use super::attr_hash::{AttrHash, AttrHasher, mix_series_hash};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    MaybeDictArrayAccessor, NullableArrayAccessor, get_required_array,
};
use otel_arrow_dfe_pdata::error::Error as PdataError;
use otel_arrow_dfe_pdata::otap::filter::{ChildBatchFilterIdHelper, IdBitmap, IdBitmapPool};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::{UTC_TIME_ZONE, consts};

const MAX_DENSE_METRIC_ID: usize = 65_536;

/// Bitmask of typed fields to project from matching `NumberDataPoints` rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NumberPointFields(u8);

impl NumberPointFields {
    /// No projected fields (only `row_indices`).
    pub const EMPTY: Self = Self(0);
    /// Project 128-bit host-computed `xxh3_128` series identity (`series_hash_lo`/`hi`).
    pub const SERIES_HASH: Self = Self(1 << 0);
    /// Project `time_unix_nano` timestamps.
    pub const TIME_UNIX_NANO: Self = Self(1 << 1);
    /// Project `start_time_unix_nano` timestamps.
    pub const START_TIME_UNIX_NANO: Self = Self(1 << 2);
    /// Project numeric values as `(value_kind, value_bits)` (`0=i64`, `1=f64`).
    pub const VALUE: Self = Self(1 << 3);

    /// Return `true` when all bits in `other` are set.
    #[inline]
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl BitOr for NumberPointFields {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Projected typed column slices for matching `NumberDataPoints` rows.
///
/// Populated fields have length equal to `row_indices.len()`; unrequested fields
/// remain empty vectors.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NumberPointSlice {
    /// Original row indices inside the `NumberDataPoints` record batch.
    pub row_indices: Vec<u32>,
    /// Low 64 bits of each row's 128-bit `xxh3_128` series identity.
    pub series_hash_lo: Vec<u64>,
    /// High 64 bits of each row's 128-bit `xxh3_128` series identity.
    pub series_hash_hi: Vec<u64>,
    /// Observation timestamps (`time_unix_nano`).
    pub time_unix_nano: Vec<i64>,
    /// Start timestamps (`start_time_unix_nano`, `0` when absent or null).
    pub start_time_unix_nano: Vec<i64>,
    /// Numeric value tag (`0` = `i64`, `1` = IEEE-754 `f64`).
    pub value_kind: Vec<u8>,
    /// Bit-exact payload (`i64 as u64` when kind=0, `f64::to_bits()` when kind=1).
    pub value_bits: Vec<u64>,
}

/// Validated columnar mutation plan applied atomically to `NumberDataPoints`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NumberPointMutation {
    /// Target row indices inside `NumberDataPoints`.
    pub row_indices: Vec<u32>,
    /// Optional keep mask aligned with `row_indices` (`false` drops the row and
    /// cascades cleanup to child attributes/exemplars and empty parent metrics).
    pub keep: Option<Vec<bool>>,
    /// Optional replacement `start_time_unix_nano` timestamps aligned with `row_indices`.
    pub start_time_unix_nano: Option<Vec<i64>>,
    /// Optional per-entry mask restricting which `start_time_unix_nano` entries apply
    /// (used when only some chunks supply start times). `None` applies all entries.
    pub start_time_mask: Option<Vec<bool>>,
    /// Optional replacement value kind tags (`0=i64`, `1=f64`) aligned with `row_indices`.
    pub value_kind: Option<Vec<u8>>,
    /// Optional replacement bit-exact values aligned with `row_indices`.
    pub value_bits: Option<Vec<u64>>,
    /// Optional per-entry mask restricting which `(value_kind, value_bits)` entries apply
    /// (used when only some chunks supply value updates). `None` applies all entries.
    pub value_mask: Option<Vec<bool>>,
}

/// Reusable scratch buffers for [`project_number_points_with_masks`].
#[derive(Debug, Default)]
pub struct NumberPointScratch {
    res_attr_hasher: AttrHasher,
    dp_attr_hasher: AttrHasher,
    eligible_slots: Vec<Option<(AttrHash, u128)>>,
    populated_ids: Vec<u16>,
}

impl NumberPointScratch {
    fn clear_slots(&mut self) {
        for id in self.populated_ids.drain(..) {
            self.eligible_slots[id as usize] = None;
        }
    }
}

fn is_plain_field(f: &Field) -> bool {
    // Missing encoding metadata means the batch may be transport-encoded (e.g.,
    // from the Go OTAP exporter), matching `pdata::schema::is_id_plain_encoded`.
    f.metadata()
        .get(consts::metadata::COLUMN_ENCODING)
        .is_some_and(|v| v == consts::metadata::encodings::PLAIN)
}

/// Return `true` when all present payload ID/parent-ID columns (including
/// `resource.id` and `scope.id` on metric root batches) are already
/// plain-encoded (requiring no transport decoding).
#[must_use]
pub fn all_number_point_ids_plain(records: &OtapArrowRecords) -> bool {
    for &pt in records.allowed_payload_types() {
        let Some(rb) = records.get(pt) else {
            continue;
        };
        let schema = rb.schema_ref();
        for name in [consts::ID, consts::PARENT_ID] {
            if let Ok(idx) = schema.index_of(name)
                && !is_plain_field(schema.field(idx))
            {
                return false;
            }
        }
        if matches!(
            pt,
            ArrowPayloadType::UnivariateMetrics | ArrowPayloadType::MultivariateMetrics
        ) {
            for struct_name in [consts::RESOURCE, consts::SCOPE] {
                if let Ok(idx) = schema.index_of(struct_name)
                    && let DataType::Struct(fields) = schema.field(idx).data_type()
                    && let Some(id_f) = fields.iter().find(|f| f.name() == consts::ID)
                    && !is_plain_field(id_f)
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Decode transport-optimized IDs only when any metric/number-datapoint batch
/// still uses delta or quasi-delta encoding.
pub fn ensure_plain_number_point_ids(records: &mut OtapArrowRecords) -> Result<(), PdataError> {
    if !all_number_point_ids_plain(records) {
        records.decode_transport_optimized_ids()?;
    }
    Ok(())
}

/// Project `NumberDataPoints` rows matching optional pre-evaluated metric and
/// datapoint boolean masks into typed columnar slices.
pub fn project_number_points_with_masks(
    records: &mut OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
    fields: NumberPointFields,
    scratch: &mut NumberPointScratch,
) -> Result<NumberPointSlice, PdataError> {
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(NumberPointSlice::default());
    };
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(NumberPointSlice::default());
    };
    if let Some(m) = metric_mask
        && m.len() != metrics_rb.num_rows()
    {
        return Err(PdataError::ColumnLengthMismatch {
            source: ArrowError::InvalidArgumentError(format!(
                "metric_mask length {} does not match UnivariateMetrics rows {}",
                m.len(),
                metrics_rb.num_rows()
            )),
        });
    }
    if let Some(m) = dp_mask
        && m.len() != dp_rb.num_rows()
    {
        return Err(PdataError::ColumnLengthMismatch {
            source: ArrowError::InvalidArgumentError(format!(
                "dp_mask length {} does not match NumberDataPoints rows {}",
                m.len(),
                dp_rb.num_rows()
            )),
        });
    }
    if metric_mask.is_some_and(|m| m.true_count() == 0)
        || dp_mask.is_some_and(|m| m.true_count() == 0)
    {
        return Ok(NumberPointSlice::default());
    }

    ensure_plain_number_point_ids(records)?;

    let metrics_rb = records
        .get(ArrowPayloadType::UnivariateMetrics)
        .expect("checked above");
    let dp_rb = records
        .get(ArrowPayloadType::NumberDataPoints)
        .expect("checked above");

    let want_hash = fields.contains(NumberPointFields::SERIES_HASH);
    let want_time = fields.contains(NumberPointFields::TIME_UNIX_NANO);
    let want_start = fields.contains(NumberPointFields::START_TIME_UNIX_NANO);
    let want_value = fields.contains(NumberPointFields::VALUE);

    scratch.clear_slots();
    if want_hash {
        scratch
            .res_attr_hasher
            .populate::<UInt16Type>(records.get(ArrowPayloadType::ResourceAttrs))?;
    }

    let m_ids = get_required_array(metrics_rb, consts::ID)?
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::ID.into(),
            actual: DataType::Null,
            expect: DataType::UInt16,
        })?;
    let m_names = want_hash
        .then(|| {
            get_required_array(metrics_rb, consts::NAME)
                .and_then(MaybeDictArrayAccessor::<StringArray>::try_new)
        })
        .transpose()?;
    let res_struct = want_hash
        .then(|| {
            metrics_rb
                .column_by_name(consts::RESOURCE)
                .and_then(|c| c.as_any().downcast_ref::<StructArray>())
        })
        .flatten();
    let res_ids = res_struct
        .and_then(|s| s.column_by_name(consts::ID))
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());

    for row in 0..metrics_rb.num_rows() {
        let metric_ok = metric_mask.is_none_or(|m| m.is_valid(row) && m.value(row));
        if !metric_ok || !m_ids.is_valid(row) {
            continue;
        }
        let metric_id = m_ids.value(row);
        let idx = metric_id as usize;
        if idx >= MAX_DENSE_METRIC_ID {
            continue;
        }
        let (res_hash, name_hash) = if want_hash {
            let rh = if res_struct.is_none_or(|s| s.is_valid(row))
                && let Some(r_ids) = res_ids
                && r_ids.is_valid(row)
            {
                scratch.res_attr_hasher.get(u32::from(r_ids.value(row)))
            } else {
                [0, 0]
            };
            let name = m_names.as_ref().and_then(|n| n.str_at(row)).unwrap_or("");
            (rh, xxh3_128(name.as_bytes()))
        } else {
            ([0, 0], 0)
        };
        if idx >= scratch.eligible_slots.len() {
            let next_len = (idx + 1).next_power_of_two().min(MAX_DENSE_METRIC_ID);
            scratch.eligible_slots.resize(next_len, None);
        }
        scratch.eligible_slots[idx] = Some((res_hash, name_hash));
        scratch.populated_ids.push(metric_id);
    }

    if scratch.populated_ids.is_empty() {
        return Ok(NumberPointSlice::default());
    }

    if want_hash {
        scratch
            .dp_attr_hasher
            .populate::<UInt32Type>(records.get(ArrowPayloadType::NumberDpAttrs))?;
    }

    let num_rows = dp_rb.num_rows();
    let parent_ids = get_required_array(dp_rb, consts::PARENT_ID)?
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::PARENT_ID.into(),
            actual: DataType::Null,
            expect: DataType::UInt16,
        })?;
    let dp_ids = want_hash
        .then(|| UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs))
        .transpose()?
        .flatten();
    let time_col = want_time
        .then(|| {
            get_required_array(dp_rb, consts::TIME_UNIX_NANO)?
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
                    name: consts::TIME_UNIX_NANO.into(),
                    actual: DataType::Null,
                    expect: DataType::Timestamp(TimeUnit::Nanosecond, None),
                })
        })
        .transpose()?;
    let start_col = want_start
        .then(|| {
            dp_rb
                .column_by_name(consts::START_TIME_UNIX_NANO)
                .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>())
        })
        .flatten();
    let int_col = want_value
        .then(|| {
            dp_rb
                .column_by_name(consts::INT_VALUE)
                .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
        })
        .flatten();
    let dbl_col = want_value
        .then(|| {
            dp_rb
                .column_by_name(consts::DOUBLE_VALUE)
                .and_then(|c| c.as_any().downcast_ref::<Float64Array>())
        })
        .flatten();

    let mut row_indices = Vec::with_capacity(num_rows);
    let mut series_hash_lo = Vec::with_capacity(if want_hash { num_rows } else { 0 });
    let mut series_hash_hi = Vec::with_capacity(if want_hash { num_rows } else { 0 });
    let mut time_unix_nano = Vec::with_capacity(if want_time { num_rows } else { 0 });
    let mut start_time_unix_nano = Vec::with_capacity(if want_start { num_rows } else { 0 });
    let mut value_kind = Vec::with_capacity(if want_value { num_rows } else { 0 });
    let mut value_bits = Vec::with_capacity(if want_value { num_rows } else { 0 });

    for row in 0..num_rows {
        if !parent_ids.is_valid(row) {
            continue;
        }
        let pid = parent_ids.value(row) as usize;
        let Some((res_hash, name_hash)) = scratch.eligible_slots.get(pid).copied().flatten() else {
            continue;
        };
        if dp_mask.is_some_and(|m| !m.is_valid(row) || !m.value(row)) {
            continue;
        }
        let val = if want_value {
            if let Some(d) = dbl_col.filter(|c| c.is_valid(row)) {
                Some((1u8, d.value(row).to_bits()))
            } else if let Some(v) = int_col.filter(|c| c.is_valid(row)) {
                Some((0u8, v.value(row) as u64))
            } else {
                // Skip rows with no recorded numeric value (such as OTLP
                // NO_RECORDED_VALUE staleness markers) so operators do not see a
                // fabricated zero value.
                continue;
            }
        } else {
            None
        };

        row_indices.push(row as u32);
        if want_hash {
            let dp_hash = dp_ids
                .as_ref()
                .and_then(|c| c.value_at(row))
                .map_or([0, 0], |id| scratch.dp_attr_hasher.get(id));
            let (lo, hi) = mix_series_hash(res_hash, name_hash, dp_hash);
            series_hash_lo.push(lo);
            series_hash_hi.push(hi);
        }
        if want_time {
            let t = time_col
                .filter(|c| c.is_valid(row))
                .map_or(0, |c| c.value(row));
            time_unix_nano.push(t);
        }
        if want_start {
            let s = start_col
                .filter(|c| c.is_valid(row))
                .map_or(0, |c| c.value(row));
            start_time_unix_nano.push(s);
        }
        if let Some((kind, bits)) = val {
            value_kind.push(kind);
            value_bits.push(bits);
        }
    }

    Ok(NumberPointSlice {
        row_indices,
        series_hash_lo,
        series_hash_hi,
        time_unix_nano,
        start_time_unix_nano,
        value_kind,
        value_bits,
    })
}

/// Apply a validated [`NumberPointMutation`] plan atomically to `NumberDataPoints`.
///
/// Shares untouched columns via `Arc::clone`, preserves Arrow timestamp timezones,
/// and cascades row drops to child attributes/exemplars and empty parent metrics
/// via `bitmap_pool`.
/// How `value_bits` in [`NumberPointMutation`] are applied to target rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValueApplyMode {
    /// Overwrite existing values with values computed inside the operator.
    #[default]
    Replace,
    /// Subtract operator-supplied baselines from existing values using an indexed loop.
    SubtractBaseline,
    /// Subtract operator-supplied baselines using Arrow compute kernels when dense,
    /// falling back to the indexed loop when sparse.
    SubtractBaselineArrow,
}

/// Apply a validated mutation plan using [`ValueApplyMode::Replace`].
pub fn mutate_number_points(
    records: OtapArrowRecords,
    plan: &NumberPointMutation,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords, String> {
    mutate_number_points_with_mode(records, plan, ValueApplyMode::Replace, bitmap_pool)
}

/// Apply a validated mutation plan with the chosen [`ValueApplyMode`].
pub fn mutate_number_points_with_mode(
    mut records: OtapArrowRecords,
    plan: &NumberPointMutation,
    mode: ValueApplyMode,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords, String> {
    let n_edits = plan.row_indices.len();
    if n_edits == 0 {
        return Ok(records);
    }
    if let Some(ref k) = plan.keep
        && k.len() != n_edits
    {
        return Err("mismatched keep mask length in NumberPointMutation".into());
    }
    if let Some(ref s) = plan.start_time_unix_nano
        && s.len() != n_edits
    {
        return Err("mismatched start_time_unix_nano length in NumberPointMutation".into());
    }
    if let Some(ref m) = plan.start_time_mask
        && m.len() != n_edits
    {
        return Err("mismatched start_time_mask length in NumberPointMutation".into());
    }
    if plan.value_kind.is_some() != plan.value_bits.is_some() {
        return Err("value_kind and value_bits must both be present or absent".into());
    }
    if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits)
        && (vk.len() != n_edits || vb.len() != n_edits)
    {
        return Err("mismatched value array lengths in NumberPointMutation".into());
    }
    if let Some(ref m) = plan.value_mask
        && m.len() != n_edits
    {
        return Err("mismatched value_mask length in NumberPointMutation".into());
    }

    let any_dropped = plan.keep.as_ref().is_some_and(|k| k.contains(&false));
    if any_dropped {
        // Filtering rows out of a delta/quasi-delta encoded batch would corrupt
        // subsequent IDs; decode to plain IDs before slicing or cascading.
        ensure_plain_number_point_ids(&mut records).map_err(|e| e.to_string())?;
    }

    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Err("missing NumberDataPoints table".into());
    };
    let num_rows = dp_rb.num_rows();

    let old_start = dp_rb
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
    let old_int = dp_rb
        .column_by_name(consts::INT_VALUE)
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
    let old_dbl = dp_rb
        .column_by_name(consts::DOUBLE_VALUE)
        .and_then(|c| c.as_any().downcast_ref::<Float64Array>());

    let mut keep_flags = if any_dropped {
        vec![true; num_rows]
    } else {
        Vec::new()
    };

    let is_dense = n_edits == num_rows
        && plan
            .row_indices
            .iter()
            .enumerate()
            .all(|(i, &r)| r as usize == i);

    let mut new_starts = plan.start_time_unix_nano.as_ref().map(|_| {
        let mut v = vec![0i64; num_rows];
        if let Some(sc) = old_start {
            v.copy_from_slice(sc.values());
        }
        v
    });
    // Preserve null validity for untouched rows; dense edits with full coverage
    // or all-valid input avoid allocating a validity bitmap.
    let full_start_coverage = is_dense && plan.start_time_mask.is_none();
    let mut start_valid: Option<Vec<bool>> = if new_starts.is_some() && !full_start_coverage {
        match old_start {
            Some(sc) if sc.null_count() == 0 => None,
            Some(sc) => Some((0..num_rows).map(|r| sc.is_valid(r)).collect()),
            None => Some(vec![false; num_rows]),
        }
    } else {
        None
    };

    let full_value_coverage = is_dense && plan.value_mask.is_none();
    let mut new_ints = plan.value_bits.as_ref().and_then(|_| {
        old_int.map(|c| {
            if full_value_coverage && mode != ValueApplyMode::SubtractBaseline {
                Vec::with_capacity(num_rows)
            } else {
                c.values().to_vec()
            }
        })
    });
    let mut new_dbls = plan.value_bits.as_ref().and_then(|_| {
        old_dbl.map(|c| {
            if full_value_coverage && mode != ValueApplyMode::SubtractBaseline {
                Vec::with_capacity(num_rows)
            } else {
                c.values().to_vec()
            }
        })
    });
    let use_arrow_sub = full_value_coverage && mode == ValueApplyMode::SubtractBaselineArrow;
    if use_arrow_sub {
        // Dense Arrow path collects contiguous baseline buffers and delegates
        // subtraction to `arrow::compute::kernels::numeric::{sub_wrapping, sub}`.
        if let Some(ref mut iv) = new_ints {
            iv.resize(num_rows, 0);
        }
        if let Some(ref mut dv) = new_dbls {
            dv.resize(num_rows, 0.0);
        }
    } else if full_value_coverage && mode == ValueApplyMode::Replace {
        if let Some(ref mut iv) = new_ints {
            iv.resize(num_rows, 0);
        }
        if let Some(ref mut dv) = new_dbls {
            dv.resize(num_rows, 0.0);
        }
    }

    for i in 0..n_edits {
        let row = plan.row_indices[i] as usize;
        if row >= num_rows {
            return Err(format!("row index {row} out of bounds ({num_rows})"));
        }
        if let Some(ref keep) = plan.keep
            && !keep[i]
        {
            if any_dropped {
                keep_flags[row] = false;
            }
            continue;
        }
        if let (Some(dst), Some(src)) = (&mut new_starts, &plan.start_time_unix_nano)
            && plan.start_time_mask.as_ref().is_none_or(|m| m[i])
        {
            dst[row] = src[i];
            if let Some(ref mut valid) = start_valid {
                valid[row] = true;
            }
        }
        if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits)
            && plan.value_mask.as_ref().is_none_or(|m| m[i])
        {
            match vk[i] {
                0 => {
                    if !old_int.is_some_and(|c| c.is_valid(row)) {
                        return Err(format!(
                            "value_kind 0 (int) does not match row {row} value column"
                        ));
                    }
                    if let Some(ref mut iv) = new_ints {
                        let v = vb[i] as i64;
                        iv[row] = if use_arrow_sub || mode == ValueApplyMode::Replace {
                            v
                        } else {
                            iv[row].wrapping_sub(v)
                        };
                    }
                }
                1 => {
                    if !old_dbl.is_some_and(|c| c.is_valid(row)) {
                        return Err(format!(
                            "value_kind 1 (double) does not match row {row} value column"
                        ));
                    }
                    if let Some(ref mut dv) = new_dbls {
                        let v = f64::from_bits(vb[i]);
                        dv[row] = if use_arrow_sub || mode == ValueApplyMode::Replace {
                            v
                        } else {
                            dv[row] - v
                        };
                    }
                }
                other => {
                    return Err(format!("invalid value_kind {other} (expected 0 or 1)"));
                }
            }
        }
    }

    let mut arrow_int_sub: Option<ArrayRef> = None;
    let mut arrow_dbl_sub: Option<ArrayRef> = None;
    if use_arrow_sub {
        if let (Some(bases), Some(src)) = (new_ints.take(), old_int) {
            let base_arr = Int64Array::new(ScalarBuffer::from(bases), None);
            arrow_int_sub = Some(
                arrow::compute::kernels::numeric::sub_wrapping(src, &base_arr)
                    .map_err(|e| e.to_string())?,
            );
        }
        if let (Some(bases), Some(src)) = (new_dbls.take(), old_dbl) {
            let base_arr = Float64Array::new(ScalarBuffer::from(bases), None);
            arrow_dbl_sub = Some(
                arrow::compute::kernels::numeric::sub(src, &base_arr).map_err(|e| e.to_string())?,
            );
        }
    }

    let kept_count = if any_dropped {
        keep_flags.iter().filter(|&&k| k).count()
    } else {
        num_rows
    };

    if kept_count == 0 {
        let _ = records.remove(ArrowPayloadType::NumberDataPoints);
        let _ = records.remove(ArrowPayloadType::NumberDpAttrs);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplars);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplarAttrs);
        prune_empty_metrics(&mut records, bitmap_pool)?;
        return Ok(records);
    }

    let keep_filter = any_dropped.then(|| BooleanArray::new(BooleanBuffer::from(keep_flags), None));
    let start_tz: Option<Arc<str>> = match old_start {
        Some(c) => c.timezone().map(Arc::<str>::from),
        None => Some(Arc::from(UTC_TIME_ZONE)),
    };

    let start_arr: Option<ArrayRef> = match new_starts {
        Some(vals) => {
            let nulls = start_valid
                .filter(|v| v.iter().any(|&b| !b))
                .map(|v| NullBuffer::new(BooleanBuffer::from(v)));
            let full = TimestampNanosecondArray::new(ScalarBuffer::from(vals), nulls)
                .with_timezone_opt(start_tz.clone());
            if let Some(ref filter) = keep_filter {
                Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
            } else {
                Some(Arc::new(full))
            }
        }
        None => None,
    };

    let int_arr: Option<ArrayRef> = if let Some(full) = arrow_int_sub {
        if let Some(ref filter) = keep_filter {
            Some(arrow::compute::filter(full.as_ref(), filter).map_err(|e| e.to_string())?)
        } else {
            Some(full)
        }
    } else {
        match (new_ints, old_int) {
            (Some(vals), Some(src)) => {
                let full = Int64Array::new(ScalarBuffer::from(vals), src.nulls().cloned());
                if let Some(ref filter) = keep_filter {
                    Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
                } else {
                    Some(Arc::new(full))
                }
            }
            _ => None,
        }
    };

    let dbl_arr: Option<ArrayRef> = if let Some(full) = arrow_dbl_sub {
        if let Some(ref filter) = keep_filter {
            Some(arrow::compute::filter(full.as_ref(), filter).map_err(|e| e.to_string())?)
        } else {
            Some(full)
        }
    } else {
        match (new_dbls, old_dbl) {
            (Some(vals), Some(src)) => {
                let full = Float64Array::new(ScalarBuffer::from(vals), src.nulls().cloned());
                if let Some(ref filter) = keep_filter {
                    Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
                } else {
                    Some(Arc::new(full))
                }
            }
            _ => None,
        }
    };

    let schema = dp_rb.schema_ref();
    let has_start_col = schema.index_of(consts::START_TIME_UNIX_NANO).is_ok();
    let extra_start = usize::from(!has_start_col && start_arr.is_some());
    let mut fields: Vec<Arc<Field>> = Vec::with_capacity(schema.fields().len() + extra_start);
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len() + extra_start);

    for (idx, field) in schema.fields().iter().enumerate() {
        let name = field.name().as_str();
        if name == consts::START_TIME_UNIX_NANO
            && let Some(ref a) = start_arr
        {
            fields.push(Arc::clone(field));
            cols.push(Arc::clone(a));
        } else if name == consts::INT_VALUE
            && let Some(ref a) = int_arr
        {
            fields.push(Arc::clone(field));
            cols.push(Arc::clone(a));
        } else if name == consts::DOUBLE_VALUE
            && let Some(ref a) = dbl_arr
        {
            fields.push(Arc::clone(field));
            cols.push(Arc::clone(a));
        } else {
            fields.push(Arc::clone(field));
            let col = dp_rb.column(idx);
            if let Some(ref filter) = keep_filter {
                cols.push(arrow::compute::filter(col.as_ref(), filter).map_err(|e| e.to_string())?);
            } else {
                cols.push(Arc::clone(col));
            }
        }
    }
    if !has_start_col && let Some(a) = start_arr {
        fields.push(Arc::new(Field::new(
            consts::START_TIME_UNIX_NANO,
            DataType::Timestamp(TimeUnit::Nanosecond, start_tz),
            true,
        )));
        cols.push(a);
    }

    let new_dp_rb = RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
        cols,
    )
    .map_err(|e| e.to_string())?;
    records
        .set(ArrowPayloadType::NumberDataPoints, new_dp_rb)
        .map_err(|e| e.to_string())?;

    if any_dropped {
        filter_number_children(&mut records, bitmap_pool)?;
        prune_empty_metrics(&mut records, bitmap_pool)?;
    }

    Ok(records)
}

fn filter_number_children(
    records: &mut OtapArrowRecords,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), String> {
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(());
    };
    let Some(dp_ids) = UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs)
        .map_err(|e| e.to_string())?
    else {
        return Ok(());
    };

    let mut dp_bitmap = bitmap_pool.acquire();
    dp_bitmap.populate(dp_ids.iter().flatten());

    filter_child_by_parent_u32(records, ArrowPayloadType::NumberDpAttrs, &dp_bitmap)?;
    filter_child_by_parent_u32(records, ArrowPayloadType::NumberDpExemplars, &dp_bitmap)?;
    bitmap_pool.release(dp_bitmap);

    if let Some(ex_rb) = records.get(ArrowPayloadType::NumberDpExemplars)
        && let Some(ex_ids) =
            UInt32Type::get_id_col_from_parent(ex_rb, ArrowPayloadType::NumberDpExemplarAttrs)
                .map_err(|e| e.to_string())?
    {
        let mut ex_bitmap = bitmap_pool.acquire();
        ex_bitmap.populate(ex_ids.iter().flatten());
        filter_child_by_parent_u32(records, ArrowPayloadType::NumberDpExemplarAttrs, &ex_bitmap)?;
        bitmap_pool.release(ex_bitmap);
    } else {
        let _ = records.remove(ArrowPayloadType::NumberDpExemplarAttrs);
    }
    Ok(())
}

fn filter_child_by_parent_u32(
    records: &mut OtapArrowRecords,
    pt: ArrowPayloadType,
    parent_bitmap: &IdBitmap,
) -> Result<(), String> {
    let Some(rb) = records.get(pt) else {
        return Ok(());
    };
    if rb.num_rows() == 0 {
        return Ok(());
    }
    let Some(pid_col) = rb.column_by_name(consts::PARENT_ID) else {
        return Ok(());
    };
    // Reuse `ChildBatchFilterIdHelper` so both plain `UInt32` and dictionary-encoded
    // `parent_id` columns (the default from `otlp_to_otap`) are filtered accurately.
    let filter =
        UInt32Type::build_selection_vec(pid_col, parent_bitmap).map_err(|e| e.to_string())?;
    let kept = filter.true_count();
    if kept == rb.num_rows() {
        return Ok(());
    }
    if kept == 0 {
        let _ = records.remove(pt);
        return Ok(());
    }
    let filtered = arrow::compute::filter_record_batch(rb, &filter).map_err(|e| e.to_string())?;
    records.set(pt, filtered).map_err(|e| e.to_string())
}

fn prune_empty_metrics(
    records: &mut OtapArrowRecords,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), String> {
    let Some(m_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(());
    };
    let mut live_metrics = bitmap_pool.acquire();
    for pt in [
        ArrowPayloadType::NumberDataPoints,
        ArrowPayloadType::SummaryDataPoints,
        ArrowPayloadType::HistogramDataPoints,
        ArrowPayloadType::ExpHistogramDataPoints,
    ] {
        if let Some(rb) = records.get(pt)
            && let Some(pid_col) = rb.column_by_name(consts::PARENT_ID)
            && let Ok(pids) = MaybeDictArrayAccessor::<UInt16Array>::try_new(pid_col)
        {
            for i in 0..pids.len() {
                if let Some(pid) = pids.value_at(i) {
                    live_metrics.insert(u32::from(pid));
                }
            }
        }
    }

    let Some(m_ids) = m_rb
        .column_by_name(consts::ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
    else {
        bitmap_pool.release(live_metrics);
        return Ok(());
    };
    let mut keep = Vec::with_capacity(m_rb.num_rows());
    let mut any_drop = false;
    let mut any_keep = false;
    for i in 0..m_ids.len() {
        let k = m_ids.is_valid(i) && live_metrics.contains(u32::from(m_ids.value(i)));
        keep.push(k);
        any_keep |= k;
        any_drop |= !k;
    }
    bitmap_pool.release(live_metrics);
    if !any_drop {
        return Ok(());
    }
    if !any_keep {
        let _ = records.remove(ArrowPayloadType::UnivariateMetrics);
        let _ = records.remove(ArrowPayloadType::MetricAttrs);
        let _ = records.remove(ArrowPayloadType::ResourceAttrs);
        let _ = records.remove(ArrowPayloadType::ScopeAttrs);
        return Ok(());
    }
    let filter = BooleanArray::new(BooleanBuffer::from(keep), None);
    let filtered = arrow::compute::filter_record_batch(m_rb, &filter).map_err(|e| e.to_string())?;
    records
        .set(ArrowPayloadType::UnivariateMetrics, filtered)
        .map_err(|e| e.to_string())?;
    for pt in [
        ArrowPayloadType::MetricAttrs,
        ArrowPayloadType::ScopeAttrs,
        ArrowPayloadType::ResourceAttrs,
    ] {
        filter_child_by_parent_u16(records, pt, bitmap_pool)?;
    }
    Ok(())
}

fn filter_child_by_parent_u16(
    records: &mut OtapArrowRecords,
    pt: ArrowPayloadType,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), String> {
    let Some(m_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        let _ = records.remove(pt);
        return Ok(());
    };
    let Some(rb) = records.get(pt) else {
        return Ok(());
    };
    if rb.num_rows() == 0 {
        return Ok(());
    }
    let Some(parent_ids) =
        UInt16Type::get_id_col_from_parent(m_rb, pt).map_err(|e| e.to_string())?
    else {
        let _ = records.remove(pt);
        return Ok(());
    };
    let Some(pid_col) = rb.column_by_name(consts::PARENT_ID) else {
        return Ok(());
    };
    let mut bitmap = bitmap_pool.acquire();
    bitmap.populate(parent_ids.iter().flatten().map(u32::from));
    let filter = UInt16Type::build_selection_vec(pid_col, &bitmap);
    bitmap_pool.release(bitmap);
    let filter = filter.map_err(|e| e.to_string())?;
    let kept = filter.true_count();
    if kept == rb.num_rows() {
        return Ok(());
    }
    if kept == 0 {
        let _ = records.remove(pt);
        return Ok(());
    }
    let filtered = arrow::compute::filter_record_batch(rb, &filter).map_err(|e| e.to_string())?;
    records.set(pt, filtered).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, InstrumentationScope, KeyValue,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Metric, MetricsData, NumberDataPoint, ResourceMetrics,
        ScopeMetrics, Sum,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;

    fn make_two_dp_batch() -> OtapArrowRecords {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new("svc", AnyValue::new_string("api"))])
                .finish(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("http_requests_total")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(1_000u64)
                                    .attributes(vec![
                                        KeyValue::new("a", AnyValue::new_string("1")),
                                        KeyValue::new("b", AnyValue::new_string("2")),
                                    ])
                                    .value_int(10)
                                    .finish(),
                                NumberDataPoint::build()
                                    .start_time_unix_nano(0u64)
                                    .time_unix_nano(2_000u64)
                                    .attributes(vec![
                                        KeyValue::new("b", AnyValue::new_string("2")),
                                        KeyValue::new("a", AnyValue::new_string("1")),
                                    ])
                                    .value_int(25)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Metrics(md))
    }

    /// Scenario: Two datapoints for the same series carry identical attributes in opposite order,
    /// followed by projecting with a mismatched `dp_mask` length.
    /// Guarantees: `project_number_points_with_masks` computes order-independent 128-bit series
    /// hashes, omits unrequested fields, and returns an error on mask length mismatch.
    #[test]
    fn project_series_hash_is_attribute_order_independent_and_validates_masks() {
        let mut records = make_two_dp_batch();
        let mut scratch = NumberPointScratch::default();

        let fields = NumberPointFields::SERIES_HASH
            | NumberPointFields::TIME_UNIX_NANO
            | NumberPointFields::VALUE;
        let slice =
            project_number_points_with_masks(&mut records, None, None, fields, &mut scratch)
                .expect("project all");
        assert_eq!(slice.row_indices, vec![0, 1]);
        assert_eq!(slice.series_hash_lo[0], slice.series_hash_lo[1]);
        assert_eq!(slice.series_hash_hi[0], slice.series_hash_hi[1]);
        assert_eq!(slice.value_bits, vec![10, 25]);
        assert!(slice.start_time_unix_nano.is_empty());

        // Mismatched mask length returns an error instead of panicking.
        let bad_mask = BooleanArray::from(vec![true]);
        assert!(
            project_number_points_with_masks(
                &mut records,
                None,
                Some(&bad_mask),
                fields,
                &mut scratch,
            )
            .is_err()
        );
    }

    /// Scenario: A two-point batch drops row 0 while updating `start_time_unix_nano` and `int_value`
    /// on row 1.
    /// Guarantees: `mutate_number_points` updates the kept row in place and cascades removal of
    /// dropped row 0's child `NumberDpAttrs`.
    #[test]
    fn mutate_updates_in_place_and_cascades_drops_to_child_attrs() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain ids");
        let mut pool = IdBitmapPool::new();

        // Drop row 0 and update row 1 start_time + value.
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![false, true]),
            start_time_unix_nano: Some(vec![0, 1_000]),
            value_kind: Some(vec![0, 0]),
            value_bits: Some(vec![0, 15]),
            ..Default::default()
        };
        let out = mutate_number_points(records, &plan, &mut pool).expect("mutate");

        let dp_rb = out
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("NumberDataPoints kept");
        assert_eq!(dp_rb.num_rows(), 1);
        let starts = dp_rb
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .expect("start_time")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("timestamp");
        let ints = dp_rb
            .column_by_name(consts::INT_VALUE)
            .expect("int_value")
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int64");
        assert_eq!(starts.value(0), 1_000);
        assert_eq!(ints.value(0), 15);

        // Child attrs for dropped datapoint 0 were cascaded out (only 2 attrs for row 1 remain).
        let attrs_rb = out
            .get(ArrowPayloadType::NumberDpAttrs)
            .expect("remaining dp attrs");
        assert_eq!(attrs_rb.num_rows(), 2);
    }

    /// Scenario: A mutation drops every row in a `NumberDataPoints` batch.
    /// Guarantees: `mutate_number_points` removes `NumberDataPoints`, `NumberDpAttrs`,
    /// `UnivariateMetrics`, and `ResourceAttrs`.
    #[test]
    fn mutate_dropping_all_points_prunes_empty_metrics_and_children() {
        let records = make_two_dp_batch();
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![false, false]),
            ..Default::default()
        };
        let out = mutate_number_points(records, &plan, &mut pool).expect("mutate");
        assert!(out.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert!(out.get(ArrowPayloadType::NumberDpAttrs).is_none());
        assert!(out.get(ArrowPayloadType::UnivariateMetrics).is_none());
        assert!(out.get(ArrowPayloadType::ResourceAttrs).is_none());
    }

    /// Scenario: A transport-encoded metrics batch arrives without `COLUMN_ENCODING` field metadata
    /// (matching Go OTAP exporter output).
    /// Guarantees: `all_number_point_ids_plain` treats missing metadata as encoded and
    /// `project_number_points_with_masks` decodes delta IDs before reading or dropping rows.
    #[test]
    fn metadata_free_transport_batch_is_decoded_before_projection() {
        fn strip_field(f: &Field) -> Arc<Field> {
            let mut meta = f.metadata().clone();
            let _ = meta.remove(consts::metadata::COLUMN_ENCODING);
            let dt = match f.data_type() {
                DataType::Struct(children) => {
                    DataType::Struct(children.iter().map(|c| strip_field(c)).collect())
                }
                other => other.clone(),
            };
            Arc::new(Field::new(f.name(), dt, f.is_nullable()).with_metadata(meta))
        }

        let mut plain = make_two_dp_batch();
        let mut scratch = NumberPointScratch::default();
        let fields = NumberPointFields::SERIES_HASH | NumberPointFields::VALUE;
        let expected =
            project_number_points_with_masks(&mut plain, None, None, fields, &mut scratch)
                .expect("project plain");

        let mut encoded = make_two_dp_batch();
        encoded.encode_transport_optimized().expect("encode");
        for pt in encoded.allowed_payload_types().to_vec() {
            if let Some(rb) = encoded.get(pt) {
                let new_fields: Vec<Arc<Field>> = rb
                    .schema_ref()
                    .fields()
                    .iter()
                    .map(|f| strip_field(f))
                    .collect();
                let new_schema = Arc::new(Schema::new_with_metadata(
                    new_fields,
                    rb.schema_ref().metadata().clone(),
                ));
                let cols: Vec<ArrayRef> = rb
                    .columns()
                    .iter()
                    .enumerate()
                    .map(|(i, col)| {
                        if let DataType::Struct(children) = new_schema.field(i).data_type()
                            && let Some(sa) = col.as_any().downcast_ref::<StructArray>()
                        {
                            let (_, child_cols, nulls) = sa.clone().into_parts();
                            Arc::new(
                                StructArray::try_new(children.clone(), child_cols, nulls)
                                    .expect("rebuilt struct"),
                            ) as ArrayRef
                        } else {
                            Arc::clone(col)
                        }
                    })
                    .collect();
                let stripped = RecordBatch::try_new(new_schema, cols).expect("stripped batch");
                encoded.set(pt, stripped).expect("set stripped");
            }
        }

        assert!(
            !all_number_point_ids_plain(&encoded),
            "missing COLUMN_ENCODING metadata must not be treated as PLAIN"
        );
        let actual =
            project_number_points_with_masks(&mut encoded, None, None, fields, &mut scratch)
                .expect("project decoded");
        assert!(all_number_point_ids_plain(&encoded));
        assert_eq!(actual, expected);
    }

    /// Scenario: A sparse mutation updates `start_time_unix_nano` on one row while another
    /// unselected row has a null start time backed by nonzero raw bytes (and also when the
    /// column is initially absent).
    /// Guarantees: Unselected null start times remain null and only explicitly updated rows
    /// become valid.
    #[test]
    fn mutate_preserves_start_time_null_validity_for_unselected_rows() {
        let mut records = make_two_dp_batch();
        let dp_rb = records
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("NumberDataPoints")
            .clone();
        let schema = dp_rb.schema();
        let start_idx = schema
            .index_of(consts::START_TIME_UNIX_NANO)
            .expect("start_time column");

        // Replace start_time with two null entries whose backing buffer has nonzero bytes.
        let tz = dp_rb
            .column(start_idx)
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .and_then(|c| c.timezone().map(Arc::<str>::from));
        let null_starts = TimestampNanosecondArray::new(
            ScalarBuffer::from(vec![999_999i64, 888_888i64]),
            Some(NullBuffer::new(BooleanBuffer::from(vec![false, false]))),
        )
        .with_timezone_opt(tz);
        let mut cols = dp_rb.columns().to_vec();
        cols[start_idx] = Arc::new(null_starts);
        let with_nulls = RecordBatch::try_new(schema.clone(), cols).expect("batch with nulls");
        records
            .set(ArrowPayloadType::NumberDataPoints, with_nulls)
            .expect("set batch");

        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![1],
            start_time_unix_nano: Some(vec![1_234]),
            ..Default::default()
        };
        let out = mutate_number_points(records, &plan, &mut pool).expect("mutate");
        let out_dp = out
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("NumberDataPoints");
        let out_starts = out_dp
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .expect("start_time")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("timestamp");
        assert!(out_starts.is_null(0), "unselected null row must stay null");
        assert!(out_starts.is_valid(1), "updated row must become valid");
        assert_eq!(out_starts.value(1), 1_234);

        // Also verify when start_time_unix_nano is initially absent from the schema.
        let mut absent = make_two_dp_batch();
        let mut fields_no_start: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
        let _ = fields_no_start.remove(start_idx);
        let mut cols_no_start = dp_rb.columns().to_vec();
        let _ = cols_no_start.remove(start_idx);
        let rb_no_start = RecordBatch::try_new(
            Arc::new(Schema::new_with_metadata(
                fields_no_start,
                schema.metadata().clone(),
            )),
            cols_no_start,
        )
        .expect("batch without start_time");
        absent
            .set(ArrowPayloadType::NumberDataPoints, rb_no_start)
            .expect("set absent");
        let out_absent = mutate_number_points(absent, &plan, &mut pool).expect("mutate absent");
        let absent_starts = out_absent
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("NumberDataPoints")
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .expect("start_time added")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("timestamp");
        assert!(
            absent_starts.is_null(0),
            "unselected row must be null when column was initially absent"
        );
        assert!(absent_starts.is_valid(1));
        assert_eq!(absent_starts.value(1), 1_234);
        assert_eq!(absent_starts.timezone(), Some(UTC_TIME_ZONE));
    }

    /// Scenario: A mutation supplies `value_kind = 1` (double) for rows that only hold valid
    /// `int_value` entries across all `ValueApplyMode` variants.
    /// Guarantees: `mutate_number_points_with_mode` returns an error instead of silently zeroing
    /// or skipping subtraction.
    #[test]
    fn mutate_rejects_mismatched_value_kind_for_row_column() {
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            value_kind: Some(vec![1, 1]),
            value_bits: Some(vec![1.0f64.to_bits(), 2.0f64.to_bits()]),
            ..Default::default()
        };
        for mode in [
            ValueApplyMode::Replace,
            ValueApplyMode::SubtractBaseline,
            ValueApplyMode::SubtractBaselineArrow,
        ] {
            let err = mutate_number_points_with_mode(make_two_dp_batch(), &plan, mode, &mut pool)
                .expect_err("mismatched value_kind must error");
            assert!(
                err.contains("does not match row"),
                "unexpected error for mode={mode:?}: {err}"
            );
        }
    }

    /// Scenario: A batch with two resources/scopes and metric metadata drops all points of one
    /// metric (leaving a sibling Histogram metric live) and separately drops all points of a
    /// metric-only batch.
    /// Guarantees: `prune_empty_metrics` keeps the live Histogram metric and cascades pruning to
    /// orphaned `MetricAttrs`, `ScopeAttrs`, and `ResourceAttrs`.
    #[test]
    fn prune_empty_metrics_cascades_metric_scope_and_resource_attrs() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{
            Histogram, HistogramDataPoint,
        };

        let md = MetricsData::new(vec![
            ResourceMetrics::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("svc", AnyValue::new_string("dropped"))])
                    .finish(),
                vec![ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("s_drop")
                        .attributes(vec![KeyValue::new("sc", AnyValue::new_string("d"))])
                        .finish(),
                    vec![
                        Metric::build()
                            .name("drop_sum")
                            .metadata(vec![KeyValue::new("mk", AnyValue::new_string("drop"))])
                            .data_sum(Sum::new(
                                AggregationTemporality::Cumulative,
                                true,
                                vec![
                                    NumberDataPoint::build()
                                        .time_unix_nano(1_000u64)
                                        .value_int(5)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                    ],
                )],
            ),
            ResourceMetrics::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("svc", AnyValue::new_string("kept"))])
                    .finish(),
                vec![ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("s_keep")
                        .attributes(vec![KeyValue::new("sc", AnyValue::new_string("k"))])
                        .finish(),
                    vec![
                        Metric::build()
                            .name("keep_hist")
                            .metadata(vec![KeyValue::new("mk", AnyValue::new_string("keep"))])
                            .data_histogram(Histogram::new(
                                AggregationTemporality::Cumulative,
                                vec![
                                    HistogramDataPoint::build()
                                        .time_unix_nano(1_000u64)
                                        .count(1u64)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                    ],
                )],
            ),
        ]);
        let batch = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        let out = mutate_number_points(batch, &plan, &mut pool).expect("partial prune");
        assert!(out.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert_eq!(
            out.get(ArrowPayloadType::UnivariateMetrics)
                .expect("hist metric kept")
                .num_rows(),
            1
        );
        assert_eq!(
            out.get(ArrowPayloadType::MetricAttrs)
                .expect("kept MetricAttrs")
                .num_rows(),
            1
        );
        assert_eq!(
            out.get(ArrowPayloadType::ScopeAttrs)
                .expect("kept ScopeAttrs")
                .num_rows(),
            1
        );
        assert_eq!(
            out.get(ArrowPayloadType::ResourceAttrs)
                .expect("kept ResourceAttrs")
                .num_rows(),
            1
        );

        // Full drop with MetricAttrs removes MetricAttrs as well.
        let md_all = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("only_sum")
                        .metadata(vec![KeyValue::new("mk", AnyValue::new_string("only"))])
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .value_int(1)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let all_batch = otlp_to_otap(&OtlpProtoMessage::Metrics(md_all));
        let out_all = mutate_number_points(all_batch, &plan, &mut pool).expect("full prune");
        assert!(out_all.get(ArrowPayloadType::UnivariateMetrics).is_none());
        assert!(out_all.get(ArrowPayloadType::MetricAttrs).is_none());
    }

    /// Scenario: A `NumberDataPoints` batch contains one row with a valid integer value and one
    /// row with null numeric values (matching an OTLP `NO_RECORDED_VALUE` staleness marker).
    /// Guarantees: `project_number_points_with_masks` skips the null-value row instead of
    /// projecting a fabricated `int = 0`.
    #[test]
    fn project_skips_rows_without_recorded_numeric_value() {
        let mut records = make_two_dp_batch();
        let dp_rb = records
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("dp")
            .clone();
        let schema = dp_rb.schema();
        let int_idx = schema.index_of(consts::INT_VALUE).expect("int_value");
        let nullable_ints = Int64Array::from(vec![None, Some(25)]);
        let mut cols = dp_rb.columns().to_vec();
        cols[int_idx] = Arc::new(nullable_ints);
        let updated = RecordBatch::try_new(schema, cols).expect("updated dp");
        records
            .set(ArrowPayloadType::NumberDataPoints, updated)
            .expect("set dp");

        let mut scratch = NumberPointScratch::default();
        let slice = project_number_points_with_masks(
            &mut records,
            None,
            None,
            NumberPointFields::SERIES_HASH | NumberPointFields::VALUE,
            &mut scratch,
        )
        .expect("project");
        assert_eq!(slice.row_indices, vec![1]);
        assert_eq!(slice.value_kind, vec![0]);
        assert_eq!(slice.value_bits, vec![25]);
    }

    /// Scenario: Two datapoints each carry a `NumberDpExemplars` entry with `NumberDpExemplarAttrs`,
    /// and a mutation drops row 0 (partial exemplar cascade) and then drops the remaining exemplar-
    /// bearing datapoint while keeping a plain datapoint.
    /// Guarantees: `filter_number_children` cascades removal to dropped `NumberDpExemplars` and
    /// `NumberDpExemplarAttrs`, removing `NumberDpExemplarAttrs` completely when no exemplars survive.
    #[test]
    fn mutate_cascades_drops_to_exemplars_and_exemplar_attrs() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::Exemplar;

        let make_ex = |tag: &str, v: i64| {
            Exemplar::build()
                .time_unix_nano(1_000u64)
                .value_int(v)
                .filtered_attributes(vec![KeyValue::new("ex", AnyValue::new_string(tag))])
                .finish()
        };
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("m_ex")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .value_int(10)
                                    .exemplars(vec![make_ex("e0", 1)])
                                    .finish(),
                                NumberDataPoint::build()
                                    .time_unix_nano(2_000u64)
                                    .value_int(20)
                                    .exemplars(vec![make_ex("e1", 2)])
                                    .finish(),
                                NumberDataPoint::build()
                                    .time_unix_nano(3_000u64)
                                    .value_int(30)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let batch = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut pool = IdBitmapPool::new();

        // Drop row 0: only row 1's exemplar and exemplar attr survive.
        let plan_partial = NumberPointMutation {
            row_indices: vec![0, 1, 2],
            keep: Some(vec![false, true, true]),
            ..Default::default()
        };
        let out_partial =
            mutate_number_points(batch.clone(), &plan_partial, &mut pool).expect("partial");
        assert_eq!(
            out_partial
                .get(ArrowPayloadType::NumberDpExemplars)
                .expect("1 exemplar kept")
                .num_rows(),
            1
        );
        assert_eq!(
            out_partial
                .get(ArrowPayloadType::NumberDpExemplarAttrs)
                .expect("1 exemplar attr kept")
                .num_rows(),
            1
        );

        // Drop rows 0 and 1 (both exemplar-bearing points): exemplar tables are removed completely.
        let plan_drop_all_ex = NumberPointMutation {
            row_indices: vec![0, 1, 2],
            keep: Some(vec![false, false, true]),
            ..Default::default()
        };
        let out_no_ex =
            mutate_number_points(batch, &plan_drop_all_ex, &mut pool).expect("drop all exemplars");
        assert_eq!(
            out_no_ex
                .get(ArrowPayloadType::NumberDataPoints)
                .expect("row 2 kept")
                .num_rows(),
            1
        );
        assert!(out_no_ex.get(ArrowPayloadType::NumberDpExemplars).is_none());
        assert!(
            out_no_ex
                .get(ArrowPayloadType::NumberDpExemplarAttrs)
                .is_none()
        );
    }
}
