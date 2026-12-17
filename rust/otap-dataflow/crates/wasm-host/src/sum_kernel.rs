// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Host-side columnar kernels for cumulative monotonic `Sum` start-time adjustment.
//!
//! Keeps attribute and metric string hashing on the host so zero strings cross the
//! WASM boundary, and applies returned keep/edit arrays directly to `NumberDataPoints`
//! while sharing unchanged columns via `Arc::clone` and filtering child tables with
//! `IdBitmapPool`.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    StructArray, TimestampNanosecondArray, UInt8Array, UInt16Array, UInt32Array,
};
use arrow::buffer::{BooleanBuffer, ScalarBuffer};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit, UInt16Type, UInt32Type};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    MaybeDictArrayAccessor, NullableArrayAccessor, get_required_array,
};
use otel_arrow_dfe_pdata::error::Error as PdataError;
use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;
use xxhash_rust::xxh3::xxh3_128;

use crate::attr_hash::{AttrHash, AttrHasher};
use crate::bindings::otel::otap_dataflow_plugin::otel_kernels::{
    CumulativeSumEdits, CumulativeSumView,
};

const METRIC_TYPE_SUM: u8 = 2;
const TEMPORALITY_CUMULATIVE: i32 = 2;
const MAX_DENSE_METRIC_ID: usize = 65_536;

/// Reusable host scratch state for `extract_cumulative_sum_points`.
#[derive(Debug, Default)]
pub(crate) struct SumKernelScratch {
    res_attr_hasher: AttrHasher,
    dp_attr_hasher: AttrHasher,
    eligible_slots: Vec<Option<(AttrHash, u128)>>,
    populated_ids: Vec<u16>,
}

impl SumKernelScratch {
    fn clear_slots(&mut self) {
        for id in self.populated_ids.drain(..) {
            self.eligible_slots[id as usize] = None;
        }
    }
}

fn empty_view() -> CumulativeSumView {
    CumulativeSumView {
        row_indices: Vec::new(),
        series_hash_lo: Vec::new(),
        series_hash_hi: Vec::new(),
        time_unix_nano: Vec::new(),
        value_kind: Vec::new(),
        value_bits: Vec::new(),
    }
}

/// Mix resource, metric name, and datapoint attribute hashes into one 128-bit series key.
#[inline]
fn mix_series_hash(res: AttrHash, metric_name_hash: u128, dp: AttrHash) -> (u64, u64) {
    let mut buf = [0u8; 48];
    buf[0..8].copy_from_slice(&res[0].to_le_bytes());
    buf[8..16].copy_from_slice(&res[1].to_le_bytes());
    buf[16..32].copy_from_slice(&metric_name_hash.to_le_bytes());
    buf[32..40].copy_from_slice(&dp[0].to_le_bytes());
    buf[40..48].copy_from_slice(&dp[1].to_le_bytes());
    let h = xxh3_128(&buf);
    (h as u64, (h >> 64) as u64)
}

fn is_plain_field(f: &Field) -> bool {
    f.metadata()
        .get(consts::metadata::COLUMN_ENCODING)
        .is_none_or(|v| v == consts::metadata::encodings::PLAIN)
}

fn all_ids_already_plain(records: &OtapArrowRecords) -> bool {
    for pt in [
        ArrowPayloadType::UnivariateMetrics,
        ArrowPayloadType::ResourceAttrs,
        ArrowPayloadType::NumberDataPoints,
        ArrowPayloadType::NumberDpAttrs,
        ArrowPayloadType::NumberDpExemplars,
        ArrowPayloadType::NumberDpExemplarAttrs,
    ] {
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
        if pt == ArrowPayloadType::UnivariateMetrics
            && let Ok(idx) = schema.index_of(consts::RESOURCE)
            && let DataType::Struct(fields) = schema.field(idx).data_type()
            && let Some(id_f) = fields.iter().find(|f| f.name() == consts::ID)
            && !is_plain_field(id_f)
        {
            return false;
        }
    }
    true
}

/// Extract eligible cumulative monotonic `Sum` points lacking a distinct `start_time_unix_nano`.
pub(crate) fn extract_cumulative_sum_points(
    records: &mut OtapArrowRecords,
    scratch: &mut SumKernelScratch,
) -> Result<CumulativeSumView, PdataError> {
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(empty_view());
    };
    if metrics_rb.num_rows() == 0 {
        return Ok(empty_view());
    }
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(empty_view());
    };
    if dp_rb.num_rows() == 0 {
        return Ok(empty_view());
    }

    // Fast pre-check: any cumulative monotonic Sum metrics at all?
    let m_types_arr = get_required_array(metrics_rb, consts::METRIC_TYPE)?;
    let m_types = m_types_arr
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::METRIC_TYPE.into(),
            actual: m_types_arr.data_type().clone(),
            expect: DataType::UInt8,
        })?;
    let temp = metrics_rb
        .column_by_name(consts::AGGREGATION_TEMPORALITY)
        .map(MaybeDictArrayAccessor::<Int32Array>::try_new)
        .transpose()?;
    let is_monotonic = metrics_rb
        .column_by_name(consts::IS_MONOTONIC)
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());

    let mut any_eligible = false;
    for row in 0..metrics_rb.num_rows() {
        if m_types.is_valid(row)
            && m_types.value(row) == METRIC_TYPE_SUM
            && temp
                .as_ref()
                .and_then(|t| t.value_at(row))
                .is_some_and(|t| t == TEMPORALITY_CUMULATIVE)
            && is_monotonic.is_some_and(|m| m.is_valid(row) && m.value(row))
        {
            any_eligible = true;
            break;
        }
    }
    if !any_eligible {
        return Ok(empty_view());
    }

    // Fast passthrough check: if every row in NumberDataPoints already has a distinct
    // non-zero start_time_unix_nano != time_unix_nano, skip ID decoding and hashing completely.
    let time_col = get_required_array(dp_rb, consts::TIME_UNIX_NANO)?
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::TIME_UNIX_NANO.into(),
            actual: dp_rb
                .column_by_name(consts::TIME_UNIX_NANO)
                .map_or(DataType::Null, |c| c.data_type().clone()),
            expect: DataType::Timestamp(TimeUnit::Nanosecond, None),
        })?;
    let start_col = dp_rb
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
    if let Some(sc) = start_col {
        let mut any_needs_start = false;
        for row in 0..dp_rb.num_rows() {
            let t = if time_col.is_valid(row) {
                time_col.value(row)
            } else {
                0
            };
            let s = if sc.is_valid(row) { sc.value(row) } else { 0 };
            if s == 0 || s == t {
                any_needs_start = true;
                break;
            }
        }
        if !any_needs_start {
            return Ok(empty_view());
        }
    }

    if !all_ids_already_plain(records) {
        records.decode_transport_optimized_ids()?;
    }

    let metrics_rb = records
        .get(ArrowPayloadType::UnivariateMetrics)
        .expect("checked above");
    let dp_rb = records
        .get(ArrowPayloadType::NumberDataPoints)
        .expect("checked above");

    scratch.clear_slots();
    scratch
        .res_attr_hasher
        .populate::<UInt16Type>(records.get(ArrowPayloadType::ResourceAttrs))?;

    let m_ids = get_required_array(metrics_rb, consts::ID)?
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::ID.into(),
            actual: DataType::Null,
            expect: DataType::UInt16,
        })?;
    let m_types = get_required_array(metrics_rb, consts::METRIC_TYPE)?
        .as_any()
        .downcast_ref::<UInt8Array>()
        .expect("checked above");
    let temp = metrics_rb
        .column_by_name(consts::AGGREGATION_TEMPORALITY)
        .map(MaybeDictArrayAccessor::<Int32Array>::try_new)
        .transpose()?;
    let is_monotonic = metrics_rb
        .column_by_name(consts::IS_MONOTONIC)
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());
    let m_names = MaybeDictArrayAccessor::<StringArray>::try_new(get_required_array(
        metrics_rb,
        consts::NAME,
    )?)?;
    let res_struct = metrics_rb
        .column_by_name(consts::RESOURCE)
        .and_then(|c| c.as_any().downcast_ref::<StructArray>());
    let res_ids = res_struct
        .and_then(|s| s.column_by_name(consts::ID))
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());

    for row in 0..metrics_rb.num_rows() {
        let eligible = m_types.is_valid(row)
            && m_types.value(row) == METRIC_TYPE_SUM
            && temp
                .as_ref()
                .and_then(|t| t.value_at(row))
                .is_some_and(|t| t == TEMPORALITY_CUMULATIVE)
            && is_monotonic.is_some_and(|m| m.is_valid(row) && m.value(row));
        if !eligible || !m_ids.is_valid(row) {
            continue;
        }
        let metric_id = m_ids.value(row);
        let idx = metric_id as usize;
        if idx >= MAX_DENSE_METRIC_ID {
            continue;
        }
        let res_hash = if res_struct.is_none_or(|s| s.is_valid(row))
            && let Some(r_ids) = res_ids
            && r_ids.is_valid(row)
        {
            scratch.res_attr_hasher.get(u32::from(r_ids.value(row)))
        } else {
            [0, 0]
        };
        let name = m_names.str_at(row).unwrap_or("");
        let name_hash = xxh3_128(name.as_bytes());
        if idx >= scratch.eligible_slots.len() {
            let next_len = (idx + 1).next_power_of_two().min(MAX_DENSE_METRIC_ID);
            scratch.eligible_slots.resize(next_len, None);
        }
        scratch.eligible_slots[idx] = Some((res_hash, name_hash));
        scratch.populated_ids.push(metric_id);
    }

    scratch
        .dp_attr_hasher
        .populate::<UInt32Type>(records.get(ArrowPayloadType::NumberDpAttrs))?;

    let num_rows = dp_rb.num_rows();
    let parent_ids = get_required_array(dp_rb, consts::PARENT_ID)?
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::PARENT_ID.into(),
            actual: DataType::Null,
            expect: DataType::UInt16,
        })?;
    let dp_ids = dp_rb
        .column_by_name(consts::ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt32Array>());
    let time_col = get_required_array(dp_rb, consts::TIME_UNIX_NANO)?
        .as_any()
        .downcast_ref::<TimestampNanosecondArray>()
        .expect("checked above");
    let start_col = dp_rb
        .column_by_name(consts::START_TIME_UNIX_NANO)
        .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>());
    let int_col = dp_rb
        .column_by_name(consts::INT_VALUE)
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>());
    let dbl_col = dp_rb
        .column_by_name(consts::DOUBLE_VALUE)
        .and_then(|c| c.as_any().downcast_ref::<Float64Array>());

    let mut row_indices = Vec::with_capacity(num_rows);
    let mut series_hash_lo = Vec::with_capacity(num_rows);
    let mut series_hash_hi = Vec::with_capacity(num_rows);
    let mut time_unix_nano = Vec::with_capacity(num_rows);
    let mut value_kind = Vec::with_capacity(num_rows);
    let mut value_bits = Vec::with_capacity(num_rows);

    for row in 0..num_rows {
        if !parent_ids.is_valid(row) {
            continue;
        }
        let pid = parent_ids.value(row) as usize;
        let Some((res_hash, name_hash)) = scratch.eligible_slots.get(pid).copied().flatten() else {
            continue;
        };
        let t = if time_col.is_valid(row) {
            time_col.value(row)
        } else {
            0
        };
        let s = start_col
            .filter(|c| c.is_valid(row))
            .map_or(0, |c| c.value(row));
        if s != 0 && s != t {
            continue;
        }
        let dp_hash = dp_ids
            .filter(|c| c.is_valid(row))
            .map_or([0, 0], |c| scratch.dp_attr_hasher.get(c.value(row)));
        let (lo, hi) = mix_series_hash(res_hash, name_hash, dp_hash);

        let (kind, bits) = if let Some(d) = dbl_col.filter(|c| c.is_valid(row)) {
            (1u8, d.value(row).to_bits())
        } else {
            let v = int_col
                .filter(|c| c.is_valid(row))
                .map_or(0i64, |c| c.value(row));
            (0u8, v as u64)
        };

        row_indices.push(row as u32);
        series_hash_lo.push(lo);
        series_hash_hi.push(hi);
        time_unix_nano.push(t);
        value_kind.push(kind);
        value_bits.push(bits);
    }

    Ok(CumulativeSumView {
        row_indices,
        series_hash_lo,
        series_hash_hi,
        time_unix_nano,
        value_kind,
        value_bits,
    })
}

/// Apply guest-computed keep/drop mask and updated start times and values to `NumberDataPoints`.
pub(crate) fn apply_cumulative_sum_edits(
    mut records: OtapArrowRecords,
    edits: &CumulativeSumEdits,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords, String> {
    let n_edits = edits.row_indices.len();
    if n_edits == 0 {
        return Ok(records);
    }
    if edits.keep_mask.len() != n_edits
        || edits.start_time_unix_nano.len() != n_edits
        || edits.value_bits.len() != n_edits
    {
        return Err("mismatched cumulative-sum-edits array lengths".into());
    }
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Err("missing NumberDataPoints table".into());
    };
    let num_rows = dp_rb.num_rows();
    let any_dropped = edits.keep_mask.contains(&0);

    // Build replacement start_time_unix_nano, int_value, and double_value vectors.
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
    let mut new_starts = vec![0i64; num_rows];
    if let Some(sc) = old_start {
        new_starts.copy_from_slice(sc.values());
    }
    let mut new_ints = old_int.map(|c| c.values().to_vec());
    let mut new_dbls = old_dbl.map(|c| c.values().to_vec());

    for i in 0..n_edits {
        let row = edits.row_indices[i] as usize;
        if row >= num_rows {
            return Err(format!("row index {row} out of bounds ({num_rows})"));
        }
        if edits.keep_mask[i] == 0 {
            if any_dropped {
                keep_flags[row] = false;
            }
            continue;
        }
        new_starts[row] = edits.start_time_unix_nano[i];
        let is_double = old_dbl.is_some_and(|c| c.is_valid(row));
        if is_double {
            if let Some(ref mut d) = new_dbls {
                d[row] = f64::from_bits(edits.value_bits[i]);
            }
        } else if let Some(ref mut iv) = new_ints {
            iv[row] = edits.value_bits[i] as i64;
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

    let start_tz = old_start.and_then(|c| c.timezone().map(Arc::<str>::from));
    let start_arr: ArrayRef = if let Some(ref filter) = keep_filter {
        let full = TimestampNanosecondArray::new(ScalarBuffer::from(new_starts), None)
            .with_timezone_opt(start_tz.clone());
        arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?
    } else {
        Arc::new(
            TimestampNanosecondArray::new(ScalarBuffer::from(new_starts), None)
                .with_timezone_opt(start_tz.clone()),
        )
    };

    let int_arr: Option<ArrayRef> = match (new_ints, old_int) {
        (Some(vals), Some(src)) => {
            let full = Int64Array::new(ScalarBuffer::from(vals), src.nulls().cloned());
            if let Some(ref filter) = keep_filter {
                Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
            } else {
                Some(Arc::new(full))
            }
        }
        _ => None,
    };

    let dbl_arr: Option<ArrayRef> = match (new_dbls, old_dbl) {
        (Some(vals), Some(src)) => {
            let full = Float64Array::new(ScalarBuffer::from(vals), src.nulls().cloned());
            if let Some(ref filter) = keep_filter {
                Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
            } else {
                Some(Arc::new(full))
            }
        }
        _ => None,
    };

    // Rebuild NumberDataPoints sharing unchanged columns via Arc::clone in steady state.
    let schema = dp_rb.schema_ref();
    let has_start_col = schema.index_of(consts::START_TIME_UNIX_NANO).is_ok();
    let mut fields: Vec<Arc<Field>> =
        Vec::with_capacity(schema.fields().len() + usize::from(!has_start_col));
    let mut cols: Vec<ArrayRef> =
        Vec::with_capacity(schema.fields().len() + usize::from(!has_start_col));

    for (idx, field) in schema.fields().iter().enumerate() {
        let name = field.name().as_str();
        if name == consts::START_TIME_UNIX_NANO {
            fields.push(Arc::clone(field));
            cols.push(Arc::clone(&start_arr));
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
    if !has_start_col {
        fields.push(Arc::new(Field::new(
            consts::START_TIME_UNIX_NANO,
            DataType::Timestamp(TimeUnit::Nanosecond, start_tz),
            true,
        )));
        cols.push(start_arr);
    }

    let new_dp_rb =
        RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).map_err(|e| e.to_string())?;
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
    let Some(dp_ids) = dp_rb
        .column_by_name(consts::ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt32Array>())
    else {
        return Ok(());
    };

    let mut dp_bitmap = bitmap_pool.acquire();
    for i in 0..dp_ids.len() {
        if dp_ids.is_valid(i) {
            dp_bitmap.insert(dp_ids.value(i));
        }
    }

    filter_child_by_parent_u32(records, ArrowPayloadType::NumberDpAttrs, &dp_bitmap)?;
    filter_child_by_parent_u32(records, ArrowPayloadType::NumberDpExemplars, &dp_bitmap)?;
    bitmap_pool.release(dp_bitmap);

    if let Some(ex_rb) = records.get(ArrowPayloadType::NumberDpExemplars)
        && let Some(ex_ids) = ex_rb
            .column_by_name(consts::ID)
            .and_then(|c| c.as_any().downcast_ref::<UInt32Array>())
    {
        let mut ex_bitmap = bitmap_pool.acquire();
        for i in 0..ex_ids.len() {
            if ex_ids.is_valid(i) {
                ex_bitmap.insert(ex_ids.value(i));
            }
        }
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
    parent_bitmap: &otel_arrow_dfe_pdata::otap::filter::IdBitmap,
) -> Result<(), String> {
    let Some(rb) = records.get(pt) else {
        return Ok(());
    };
    if rb.num_rows() == 0 {
        return Ok(());
    }
    let Some(pids) = rb
        .column_by_name(consts::PARENT_ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt32Array>())
    else {
        return Ok(());
    };
    let mut keep = Vec::with_capacity(rb.num_rows());
    let mut any_drop = false;
    let mut any_keep = false;
    for i in 0..pids.len() {
        let k = pids.is_valid(i) && parent_bitmap.contains(pids.value(i));
        keep.push(k);
        any_keep |= k;
        any_drop |= !k;
    }
    if !any_drop {
        return Ok(());
    }
    if !any_keep {
        let _ = records.remove(pt);
        return Ok(());
    }
    let filter = BooleanArray::new(BooleanBuffer::from(keep), None);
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
            && let Some(pids) = rb
                .column_by_name(consts::PARENT_ID)
                .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
        {
            for i in 0..pids.len() {
                if pids.is_valid(i) {
                    live_metrics.insert(u32::from(pids.value(i)));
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
        let _ = records.remove(ArrowPayloadType::ResourceAttrs);
        let _ = records.remove(ArrowPayloadType::ScopeAttrs);
        return Ok(());
    }
    let filter = BooleanArray::new(BooleanBuffer::from(keep), None);
    let filtered = arrow::compute::filter_record_batch(m_rb, &filter).map_err(|e| e.to_string())?;
    records
        .set(ArrowPayloadType::UnivariateMetrics, filtered)
        .map_err(|e| e.to_string())
}
