// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Composable OTel-semantic columnar host kernels for `NumberDataPoints`.
//!
//! Keeps Arrow tables, dictionary decoding, and attribute string hashing in
//! host memory so plugins in any WASM language can read projected typed slices
//! and apply OTel-valid mutation plans without per-processor host kernels or
//! OTLP serialization.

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
    AggregationTemporality, MetricType, NumberPointFields, NumberPointFilter, NumberPointMutation,
    NumberPointSlice,
};

const MAX_DENSE_METRIC_ID: usize = 65_536;

/// Reusable host scratch state for `read_number_points`.
#[derive(Debug, Default)]
pub(crate) struct ColumnarKernelScratch {
    res_attr_hasher: AttrHasher,
    dp_attr_hasher: AttrHasher,
    /// Dense table indexed by `metric_id`: `Some((res_hash, metric_name_hash))` when eligible.
    eligible_slots: Vec<Option<(AttrHash, u128)>>,
    populated_ids: Vec<u16>,
}

impl ColumnarKernelScratch {
    fn clear_slots(&mut self) {
        for id in self.populated_ids.drain(..) {
            self.eligible_slots[id as usize] = None;
        }
    }
}

fn empty_slice() -> NumberPointSlice {
    NumberPointSlice {
        row_indices: Vec::new(),
        series_hash_lo: Vec::new(),
        series_hash_hi: Vec::new(),
        time_unix_nano: Vec::new(),
        start_time_unix_nano: Vec::new(),
        value_kind: Vec::new(),
        value_bits: Vec::new(),
    }
}

const fn metric_type_code(mt: MetricType) -> u8 {
    match mt {
        MetricType::Gauge => 1,
        MetricType::Sum => 2,
        MetricType::Histogram => 3,
        MetricType::ExponentialHistogram => 4,
        MetricType::Summary => 5,
    }
}

const fn temporality_code(t: AggregationTemporality) -> i32 {
    match t {
        AggregationTemporality::Unspecified => 0,
        AggregationTemporality::Delta => 1,
        AggregationTemporality::Cumulative => 2,
    }
}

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

#[inline]
fn metric_row_matches(
    row: usize,
    filter: NumberPointFilter,
    m_types: &UInt8Array,
    temp: Option<&MaybeDictArrayAccessor<'_, Int32Array>>,
    is_monotonic: Option<&BooleanArray>,
) -> bool {
    if let Some(want_type) = filter.metric_type
        && (!m_types.is_valid(row) || m_types.value(row) != metric_type_code(want_type))
    {
        return false;
    }
    if let Some(want_temp) = filter.temporality {
        let code = temporality_code(want_temp);
        if temp.and_then(|t| t.value_at(row)) != Some(code) {
            return false;
        }
    }
    if let Some(want_mono) = filter.is_monotonic {
        let actual = is_monotonic.is_some_and(|m| m.is_valid(row) && m.value(row));
        if actual != want_mono {
            return false;
        }
    }
    true
}

/// Fast zero-allocation host pre-check for declarative interest filtering.
///
/// Returns `false` when the batch cannot possibly match `filter`, allowing the
/// host to forward passthrough batches without entering the WASM guest.
pub(crate) fn has_matching_number_points(
    records: &OtapArrowRecords,
    filter: NumberPointFilter,
) -> bool {
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return false;
    };
    if metrics_rb.num_rows() == 0 {
        return false;
    }
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return false;
    };
    if dp_rb.num_rows() == 0 {
        return false;
    }

    let Some(m_types) = metrics_rb
        .column_by_name(consts::METRIC_TYPE)
        .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
    else {
        return true;
    };
    let temp = metrics_rb
        .column_by_name(consts::AGGREGATION_TEMPORALITY)
        .and_then(|c| MaybeDictArrayAccessor::<Int32Array>::try_new(c).ok());
    let is_monotonic = metrics_rb
        .column_by_name(consts::IS_MONOTONIC)
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());

    let mut any_metric = false;
    for row in 0..metrics_rb.num_rows() {
        if metric_row_matches(row, filter, m_types, temp.as_ref(), is_monotonic) {
            any_metric = true;
            break;
        }
    }
    if !any_metric {
        return false;
    }

    if filter.missing_start_time {
        let Some(time_col) = dp_rb
            .column_by_name(consts::TIME_UNIX_NANO)
            .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>())
        else {
            return true;
        };
        if let Some(start_col) = dp_rb
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .and_then(|c| c.as_any().downcast_ref::<TimestampNanosecondArray>())
        {
            if time_col.null_count() == 0 && start_col.null_count() == 0 {
                // Fast tight slice scan with zero per-row validity bitmap checks.
                let times = time_col.values();
                let starts = start_col.values();
                return times
                    .iter()
                    .zip(starts.iter())
                    .any(|(&t, &s)| s == 0 || s == t);
            }
            for row in 0..dp_rb.num_rows() {
                let t = if time_col.is_valid(row) {
                    time_col.value(row)
                } else {
                    0
                };
                let s = if start_col.is_valid(row) {
                    start_col.value(row)
                } else {
                    0
                };
                if s == 0 || s == t {
                    return true;
                }
            }
            return false;
        }
    }

    true
}

/// Project matching `NumberDataPoints` rows into typed column slices.
pub(crate) fn read_number_points(
    records: &mut OtapArrowRecords,
    filter: NumberPointFilter,
    fields: NumberPointFields,
    scratch: &mut ColumnarKernelScratch,
) -> Result<NumberPointSlice, PdataError> {
    if !has_matching_number_points(records, filter) {
        return Ok(empty_slice());
    }

    if !all_ids_already_plain(records) {
        records.decode_transport_optimized_ids()?;
    }

    let metrics_rb = records
        .get(ArrowPayloadType::UnivariateMetrics)
        .expect("checked above");
    let m_types = get_required_array(metrics_rb, consts::METRIC_TYPE)?
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
            name: consts::METRIC_TYPE.into(),
            actual: DataType::Null,
            expect: DataType::UInt8,
        })?;
    let temp = metrics_rb
        .column_by_name(consts::AGGREGATION_TEMPORALITY)
        .map(MaybeDictArrayAccessor::<Int32Array>::try_new)
        .transpose()?;
    let is_monotonic = metrics_rb
        .column_by_name(consts::IS_MONOTONIC)
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>());

    project_number_points(
        records,
        fields,
        scratch,
        |row| metric_row_matches(row, filter, m_types, temp.as_ref(), is_monotonic),
        |_row, t, s| !filter.missing_start_time || s == 0 || s == t,
        filter.missing_start_time,
    )
}

/// Decode transport-optimized IDs only when any batch still uses delta/quasi-delta encoding.
pub(crate) fn ensure_plain_ids(records: &mut OtapArrowRecords) -> Result<(), PdataError> {
    if !all_ids_already_plain(records) {
        records.decode_transport_optimized_ids()?;
    }
    Ok(())
}

/// Project `NumberDataPoints` rows matching pre-evaluated metric and datapoint
/// boolean masks (used by OPL-backed selections and OPL WASM operators).
pub(crate) fn read_number_points_with_masks(
    records: &mut OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
    fields: NumberPointFields,
    scratch: &mut ColumnarKernelScratch,
) -> Result<NumberPointSlice, PdataError> {
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(empty_slice());
    };
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(empty_slice());
    };
    if let Some(m) = metric_mask
        && m.len() != metrics_rb.num_rows()
    {
        return Err(PdataError::ColumnLengthMismatch {
            source: arrow::error::ArrowError::InvalidArgumentError(format!(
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
            source: arrow::error::ArrowError::InvalidArgumentError(format!(
                "dp_mask length {} does not match NumberDataPoints rows {}",
                m.len(),
                dp_rb.num_rows()
            )),
        });
    }
    if metric_mask.is_some_and(|m| m.true_count() == 0)
        || dp_mask.is_some_and(|m| m.true_count() == 0)
    {
        return Ok(empty_slice());
    }

    ensure_plain_ids(records)?;

    project_number_points(
        records,
        fields,
        scratch,
        |row| metric_mask.is_none_or(|m| m.is_valid(row) && m.value(row)),
        |row, _t, _s| dp_mask.is_none_or(|m| m.is_valid(row) && m.value(row)),
        false,
    )
}

fn project_number_points<Fm, Fd>(
    records: &OtapArrowRecords,
    fields: NumberPointFields,
    scratch: &mut ColumnarKernelScratch,
    metric_matches: Fm,
    dp_matches: Fd,
    need_timestamps_for_filter: bool,
) -> Result<NumberPointSlice, PdataError>
where
    Fm: Fn(usize) -> bool,
    Fd: Fn(usize, i64, i64) -> bool,
{
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(empty_slice());
    };
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(empty_slice());
    };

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
        if !metric_matches(row) || !m_ids.is_valid(row) {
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
        return Ok(empty_slice());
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
        .then(|| {
            dp_rb
                .column_by_name(consts::ID)
                .and_then(|c| c.as_any().downcast_ref::<UInt32Array>())
        })
        .flatten();
    let time_col = (want_time || need_timestamps_for_filter)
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
    let start_col = (want_start || need_timestamps_for_filter)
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
        let t = time_col
            .filter(|c| c.is_valid(row))
            .map_or(0, |c| c.value(row));
        let s = start_col
            .filter(|c| c.is_valid(row))
            .map_or(0, |c| c.value(row));
        if !dp_matches(row, t, s) {
            continue;
        }

        row_indices.push(row as u32);
        if want_hash {
            let dp_hash = dp_ids
                .filter(|c| c.is_valid(row))
                .map_or([0, 0], |c| scratch.dp_attr_hasher.get(c.value(row)));
            let (lo, hi) = mix_series_hash(res_hash, name_hash, dp_hash);
            series_hash_lo.push(lo);
            series_hash_hi.push(hi);
        }
        if want_time {
            time_unix_nano.push(t);
        }
        if want_start {
            start_time_unix_nano.push(s);
        }
        if want_value {
            let (kind, bits) = if let Some(d) = dbl_col.filter(|c| c.is_valid(row)) {
                (1u8, d.value(row).to_bits())
            } else {
                let v = int_col
                    .filter(|c| c.is_valid(row))
                    .map_or(0i64, |c| c.value(row));
                (0u8, v as u64)
            };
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

/// Apply a composable OTel-semantic mutation plan to `NumberDataPoints`.
pub(crate) fn mutate_number_points(
    mut records: OtapArrowRecords,
    plan: &NumberPointMutation,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<OtapArrowRecords, String> {
    let n_edits = plan.row_indices.len();
    if n_edits == 0 {
        return Ok(records);
    }
    if let Some(ref k) = plan.keep
        && k.len() != n_edits
    {
        return Err("mismatched keep mask length in number-point-mutation".into());
    }
    if let Some(ref s) = plan.start_time_unix_nano
        && s.len() != n_edits
    {
        return Err("mismatched start_time_unix_nano length in number-point-mutation".into());
    }
    if plan.value_kind.is_some() != plan.value_bits.is_some() {
        return Err("value_kind and value_bits must both be present or absent".into());
    }
    if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits)
        && (vk.len() != n_edits || vb.len() != n_edits)
    {
        return Err("mismatched value array lengths in number-point-mutation".into());
    }

    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Err("missing NumberDataPoints table".into());
    };
    let num_rows = dp_rb.num_rows();
    let any_dropped = plan.keep.as_ref().is_some_and(|k| k.contains(&false));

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

    let mut new_starts = plan.start_time_unix_nano.as_ref().map(|_| {
        let mut v = vec![0i64; num_rows];
        if let Some(sc) = old_start {
            v.copy_from_slice(sc.values());
        }
        v
    });
    let mut new_ints = plan
        .value_bits
        .as_ref()
        .and_then(|_| old_int.map(|c| c.values().to_vec()));
    let mut new_dbls = plan
        .value_bits
        .as_ref()
        .and_then(|_| old_dbl.map(|c| c.values().to_vec()));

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
        if let (Some(dst), Some(src)) = (&mut new_starts, &plan.start_time_unix_nano) {
            dst[row] = src[i];
        }
        if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits) {
            match vk[i] {
                0 => {
                    if let Some(ref mut iv) = new_ints {
                        iv[row] = vb[i] as i64;
                    }
                }
                1 => {
                    if let Some(ref mut dv) = new_dbls {
                        dv[row] = f64::from_bits(vb[i]);
                    }
                }
                other => {
                    return Err(format!("invalid value_kind {other} (expected 0 or 1)"));
                }
            }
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

    let start_arr: Option<ArrayRef> = match new_starts {
        Some(vals) => {
            let full = TimestampNanosecondArray::new(ScalarBuffer::from(vals), None)
                .with_timezone_opt(start_tz.clone());
            if let Some(ref filter) = keep_filter {
                Some(arrow::compute::filter(&full, filter).map_err(|e| e.to_string())?)
            } else {
                Some(Arc::new(full))
            }
        }
        None => None,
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
