// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Composable columnar selection, projection, and validated mutation for OTAP
//! `NumberDataPoints`.
//!
//! Separates logical selection over existing Arrow buffers
//! (`select_number_points`, `NumberPointSelection`) from physical
//! materialization into contiguous flat `Vec` buffers (`NumberPointSlice`,
//! `project_number_points_with_masks`), and enforces OTAP parent-child and
//! value-column validity invariants by construction in `mutate_number_points`.

use std::ops::BitOr;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, BooleanArray, FixedSizeBinaryArray, FixedSizeBinaryBuilder, Float64Array,
    Int64Array, RecordBatch, StructArray, TimestampNanosecondArray, UInt16Array, UInt32Array,
};
use arrow::buffer::{BooleanBuffer, NullBuffer, ScalarBuffer};
use arrow::datatypes::{DataType, Field, Schema, UInt16Type, UInt32Type};

use crate::OtapArrowRecords;
use crate::arrays::{
    NullableArrayAccessor, get_f64_array_opt, get_i64_array_opt,
    get_timestamp_nanosecond_array_opt, get_u16_array, get_u16_array_opt, get_u32_array_opt,
};
use crate::error::Error as PdataError;
use crate::otap::attr_hash::{AttrHasher, MetricIdentityHasher, mix_series_hash};
use crate::otap::filter::{ChildBatchFilterIdHelper, IdBitmap, IdBitmapPool};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::proto::opentelemetry::metrics::v1::DataPointFlags;
use crate::schema::{UTC_TIME_ZONE, consts, timestamp_nanosecond_type};

const MAX_DENSE_METRIC_ID: usize = 65_536;
const NO_RECORDED_VALUE_MASK: u32 = DataPointFlags::NoRecordedValueMask as u32;

/// Bitmask of typed fields to materialize from selected `NumberDataPoints` rows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NumberPointFields(u8);

impl NumberPointFields {
    /// No materialized fields (only `row_indices`).
    pub const EMPTY: Self = Self(0);
    /// Materialize 128-bit host-computed `xxh3_128` series identity (`series_hash_lo`/`hi`).
    pub const SERIES_HASH: Self = Self(1 << 0);
    /// Materialize `time_unix_nano` timestamps.
    pub const TIME_UNIX_NANO: Self = Self(1 << 1);
    /// Materialize `start_time_unix_nano` timestamps.
    pub const START_TIME_UNIX_NANO: Self = Self(1 << 2);
    /// Materialize numeric values as `(value_kind, value_bits)` (`0=i64`, `1=f64`).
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

/// Materialized typed column slices for selected `NumberDataPoints` rows.
///
/// Populated fields (and their corresponding `*_valid` masks) have length equal
/// to `row_indices.len()`; unrequested fields remain empty vectors.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NumberPointSlice {
    /// Original row indices inside the `NumberDataPoints` record batch.
    pub row_indices: Vec<u32>,
    /// Low 64 bits of each row's 128-bit `xxh3_128` series identity.
    pub series_hash_lo: Vec<u64>,
    /// High 64 bits of each row's 128-bit `xxh3_128` series identity.
    pub series_hash_hi: Vec<u64>,
    /// Observation timestamps (`time_unix_nano`; `0` placeholder when absent or null).
    pub time_unix_nano: Vec<i64>,
    /// Validity mask aligned with `time_unix_nano` (`false` when absent or null).
    pub time_unix_nano_valid: Vec<bool>,
    /// Start timestamps (`start_time_unix_nano`; `0` placeholder when absent or null).
    pub start_time_unix_nano: Vec<i64>,
    /// Validity mask aligned with `start_time_unix_nano` (`false` when absent or null).
    pub start_time_unix_nano_valid: Vec<bool>,
    /// Numeric value tag (`0` = `i64`, `1` = IEEE-754 `f64`; `0` placeholder when invalid).
    pub value_kind: Vec<u8>,
    /// Bit-exact payload (`i64 as u64` when kind=0, `f64::to_bits()` when kind=1; `0` when invalid).
    pub value_bits: Vec<u64>,
    /// Validity mask aligned with `value_kind`/`value_bits` (`false` when both
    /// `int_value` and `double_value` are absent or null).
    pub value_valid: Vec<bool>,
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
    /// Optional validity mask aligned with `start_time_unix_nano`. When `None`,
    /// every entry is treated as valid; when `Some`, `false` sets the row to null.
    pub start_time_unix_nano_valid: Option<Vec<bool>>,
    /// Optional replacement value kind tags (`0=i64`, `1=f64`) aligned with `row_indices`.
    pub value_kind: Option<Vec<u8>>,
    /// Optional replacement bit-exact values aligned with `row_indices`.
    pub value_bits: Option<Vec<u64>>,
    /// Optional validity mask aligned with `value_kind`/`value_bits`. When `None`,
    /// every entry is treated as valid; when `Some`, `false` sets both `int_value`
    /// and `double_value` to null at that row.
    pub value_valid: Option<Vec<bool>>,
}

/// Reusable scratch buffers for [`select_number_points`],
/// [`NumberPointSelection::compute_series_hashes`], and
/// [`NumberPointSelection::materialize`].
#[derive(Debug, Default)]
pub struct NumberPointScratch {
    metric_hasher: MetricIdentityHasher,
    dp_attr_hasher: AttrHasher,
    eligible_slots: Vec<bool>,
    populated_ids: Vec<u16>,
}

impl NumberPointScratch {
    fn clear_slots(&mut self) {
        for id in self.populated_ids.drain(..) {
            self.eligible_slots[id as usize] = false;
        }
    }
}

/// Logical selection over `NumberDataPoints` combining optional metric-level and
/// datapoint-level masks without copying Arrow column buffers.
///
/// Native consumers can operate directly on [`Self::selection_mask`] and the
/// borrowed Arrow arrays, or compute an aligned 16-byte Arrow series-ID column
/// via [`Self::compute_series_hashes`]. Callers that need contiguous flat
/// buffers (such as WASM guests) can materialize a [`NumberPointSlice`] via
/// [`Self::materialize`].
#[derive(Debug)]
pub struct NumberPointSelection<'a> {
    records: &'a OtapArrowRecords,
    dp_batch: Option<&'a RecordBatch>,
    metric_mask: Option<BooleanArray>,
    selection_mask: BooleanArray,
    selected_count: usize,
}

impl<'a> NumberPointSelection<'a> {
    fn empty(records: &'a OtapArrowRecords, dp_batch: Option<&'a RecordBatch>) -> Self {
        let len = dp_batch.map_or(0, RecordBatch::num_rows);
        Self {
            records,
            dp_batch,
            metric_mask: None,
            selection_mask: BooleanArray::from(BooleanBuffer::new_unset(len)),
            selected_count: 0,
        }
    }

    /// Return `true` when zero `NumberDataPoints` rows are selected.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.selected_count == 0
    }

    /// Return the number of selected `NumberDataPoints` rows.
    #[inline]
    #[must_use]
    pub const fn selected_count(&self) -> usize {
        self.selected_count
    }

    /// Borrow the underlying [`OtapArrowRecords`] batch store.
    ///
    /// Useful when a selection was created via [`select_number_points`], which
    /// holds a mutable borrow of the caller's batch while the selection is live.
    #[inline]
    #[must_use]
    pub const fn records(&self) -> &'a OtapArrowRecords {
        self.records
    }

    /// Borrow the underlying `NumberDataPoints` [`RecordBatch`], if present.
    #[inline]
    #[must_use]
    pub const fn dp_batch(&self) -> Option<&'a RecordBatch> {
        self.dp_batch
    }

    /// Borrow the resolved boolean selection mask aligned with `NumberDataPoints` rows.
    #[inline]
    #[must_use]
    pub const fn selection_mask(&self) -> &BooleanArray {
        &self.selection_mask
    }

    /// Iterate over selected row indices inside `NumberDataPoints` without allocating.
    #[inline]
    pub fn selected_row_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.selection_mask.values().set_indices()
    }

    /// Borrow the `parent_id` column directly from `NumberDataPoints`.
    pub fn parent_ids(&self) -> Result<Option<&'a UInt16Array>, PdataError> {
        self.dp_batch
            .map(|rb| get_u16_array_opt(rb, consts::PARENT_ID))
            .transpose()
            .map(Option::flatten)
    }

    /// Borrow the `time_unix_nano` column directly from `NumberDataPoints`.
    pub fn time_unix_nano(&self) -> Result<Option<&'a TimestampNanosecondArray>, PdataError> {
        self.dp_batch
            .map(|rb| get_timestamp_nanosecond_array_opt(rb, consts::TIME_UNIX_NANO))
            .transpose()
            .map(Option::flatten)
    }

    /// Borrow the `start_time_unix_nano` column directly from `NumberDataPoints`.
    pub fn start_time_unix_nano(&self) -> Result<Option<&'a TimestampNanosecondArray>, PdataError> {
        self.dp_batch
            .map(|rb| get_timestamp_nanosecond_array_opt(rb, consts::START_TIME_UNIX_NANO))
            .transpose()
            .map(Option::flatten)
    }

    /// Borrow the `int_value` column directly from `NumberDataPoints`.
    pub fn int_value(&self) -> Result<Option<&'a Int64Array>, PdataError> {
        self.dp_batch
            .map(|rb| get_i64_array_opt(rb, consts::INT_VALUE))
            .transpose()
            .map(Option::flatten)
    }

    /// Borrow the `double_value` column directly from `NumberDataPoints`.
    pub fn double_value(&self) -> Result<Option<&'a Float64Array>, PdataError> {
        self.dp_batch
            .map(|rb| get_f64_array_opt(rb, consts::DOUBLE_VALUE))
            .transpose()
            .map(Option::flatten)
    }

    /// Borrow the `flags` column directly from `NumberDataPoints`.
    // TODO(bwplotka): expose flags projection/mutation in NumberPointSlice and
    // NumberPointMutation once RFC #5243 settles the ABI.
    pub fn flags(&self) -> Result<Option<&'a UInt32Array>, PdataError> {
        self.dp_batch
            .map(|rb| get_u32_array_opt(rb, consts::FLAGS))
            .transpose()
            .map(Option::flatten)
    }

    /// Compute an aligned 16-byte Arrow [`FixedSizeBinaryArray`] of 128-bit
    /// series identity hashes (little-endian `[lo, hi]`) matching
    /// `NumberDataPoints` row count. Unselected rows are `null`.
    pub fn compute_series_hashes(
        &self,
        scratch: &mut NumberPointScratch,
    ) -> Result<FixedSizeBinaryArray, PdataError> {
        let Some(dp_rb) = self.dp_batch else {
            return Ok(FixedSizeBinaryBuilder::with_capacity(0, 16).finish());
        };
        let num_rows = dp_rb.num_rows();
        let mut builder = FixedSizeBinaryBuilder::with_capacity(num_rows, 16);
        if self.selected_count == 0 {
            for _ in 0..num_rows {
                builder.append_null();
            }
            return Ok(builder.finish());
        }

        scratch
            .metric_hasher
            .populate(self.records, self.metric_mask.as_ref())?;
        scratch
            .dp_attr_hasher
            .populate::<UInt32Type>(self.records.get(ArrowPayloadType::NumberDpAttrs))?;

        let parent_ids = get_u16_array(dp_rb, consts::PARENT_ID)?;
        let dp_ids = UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs)?;

        let mut bytes = [0u8; 16];
        for row in 0..num_rows {
            if !self.selection_mask.value(row) {
                builder.append_null();
                continue;
            }
            let Some(metric_hash) = scratch.metric_hasher.get(parent_ids.value(row)) else {
                builder.append_null();
                continue;
            };
            let dp_hash = dp_ids
                .as_ref()
                .and_then(|c| c.value_at(row))
                .map_or([0, 0], |id| scratch.dp_attr_hasher.get(id));
            let (lo, hi) = mix_series_hash(metric_hash, dp_hash);
            bytes[0..8].copy_from_slice(&lo.to_le_bytes());
            bytes[8..16].copy_from_slice(&hi.to_le_bytes());
            builder.append_value(bytes).map_err(|source| {
                PdataError::UnexpectedRecordBatchState {
                    reason: format!("failed to append 16-byte series hash: {source}"),
                }
            })?;
        }

        Ok(builder.finish())
    }

    /// Materialize the requested subset of columns for selected rows into flat
    /// [`NumberPointSlice`] vectors.
    pub fn materialize(
        &self,
        fields: NumberPointFields,
        scratch: &mut NumberPointScratch,
    ) -> Result<NumberPointSlice, PdataError> {
        let Some(dp_rb) = self.dp_batch else {
            return Ok(NumberPointSlice::default());
        };
        if self.selected_count == 0 {
            return Ok(NumberPointSlice::default());
        }

        let want_hash = fields.contains(NumberPointFields::SERIES_HASH);
        let want_time = fields.contains(NumberPointFields::TIME_UNIX_NANO);
        let want_start = fields.contains(NumberPointFields::START_TIME_UNIX_NANO);
        let want_value = fields.contains(NumberPointFields::VALUE);

        let parent_ids = want_hash
            .then(|| get_u16_array(dp_rb, consts::PARENT_ID))
            .transpose()?;
        let dp_ids = want_hash
            .then(|| UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs))
            .transpose()?
            .flatten();
        if want_hash {
            scratch
                .metric_hasher
                .populate(self.records, self.metric_mask.as_ref())?;
            scratch
                .dp_attr_hasher
                .populate::<UInt32Type>(self.records.get(ArrowPayloadType::NumberDpAttrs))?;
        }

        let time_col = if want_time {
            self.time_unix_nano()?
        } else {
            None
        };
        let start_col = if want_start {
            self.start_time_unix_nano()?
        } else {
            None
        };
        let int_col = if want_value { self.int_value()? } else { None };
        let dbl_col = if want_value {
            self.double_value()?
        } else {
            None
        };

        let n = self.selected_count;
        let mut row_indices = Vec::with_capacity(n);
        let mut series_hash_lo = Vec::with_capacity(if want_hash { n } else { 0 });
        let mut series_hash_hi = Vec::with_capacity(if want_hash { n } else { 0 });
        let mut time_unix_nano = Vec::with_capacity(if want_time { n } else { 0 });
        let mut time_unix_nano_valid = Vec::with_capacity(if want_time { n } else { 0 });
        let mut start_time_unix_nano = Vec::with_capacity(if want_start { n } else { 0 });
        let mut start_time_unix_nano_valid = Vec::with_capacity(if want_start { n } else { 0 });
        let mut value_kind = Vec::with_capacity(if want_value { n } else { 0 });
        let mut value_bits = Vec::with_capacity(if want_value { n } else { 0 });
        let mut value_valid = Vec::with_capacity(if want_value { n } else { 0 });

        for row in self.selected_row_indices() {
            row_indices.push(row as u32);
            if let Some(parent_ids) = parent_ids {
                let pid = parent_ids.value(row);
                let metric_hash = scratch.metric_hasher.get(pid).unwrap_or([0, 0]);
                let dp_hash = dp_ids
                    .as_ref()
                    .and_then(|c| c.value_at(row))
                    .map_or([0, 0], |id| scratch.dp_attr_hasher.get(id));
                let (lo, hi) = mix_series_hash(metric_hash, dp_hash);
                series_hash_lo.push(lo);
                series_hash_hi.push(hi);
            }
            if want_time {
                let t = time_col.filter(|c| c.is_valid(row)).map(|c| c.value(row));
                time_unix_nano_valid.push(t.is_some());
                time_unix_nano.push(t.unwrap_or(0));
            }
            if want_start {
                let s = start_col.filter(|c| c.is_valid(row)).map(|c| c.value(row));
                start_time_unix_nano_valid.push(s.is_some());
                start_time_unix_nano.push(s.unwrap_or(0));
            }
            if want_value {
                let (valid, kind, bits) = if let Some(d) = dbl_col.filter(|c| c.is_valid(row)) {
                    (true, 1u8, d.value(row).to_bits())
                } else if let Some(v) = int_col.filter(|c| c.is_valid(row)) {
                    (true, 0u8, v.value(row) as u64)
                } else {
                    (false, 0u8, 0u64)
                };
                value_valid.push(valid);
                value_kind.push(kind);
                value_bits.push(bits);
            }
        }

        Ok(NumberPointSlice {
            row_indices,
            series_hash_lo,
            series_hash_hi,
            time_unix_nano,
            time_unix_nano_valid,
            start_time_unix_nano,
            start_time_unix_nano_valid,
            value_kind,
            value_bits,
            value_valid,
        })
    }
}

// Require an explicit PLAIN marker to match `schema::is_id_plain_encoded` and
// `transport_optimize::is_column_encoded`; Go OTAP producers emit encoded IDs
// without `COLUMN_ENCODING` metadata.
fn is_plain_field(f: &Field) -> bool {
    f.metadata()
        .get(consts::metadata::COLUMN_ENCODING)
        .is_some_and(|v| v == consts::metadata::encodings::PLAIN)
}

/// Return `true` when all metric and number-datapoint ID/parent-ID columns are
/// already plain-encoded (requiring no transport decoding).
#[must_use]
pub fn all_number_point_ids_plain(records: &OtapArrowRecords) -> bool {
    for pt in [
        ArrowPayloadType::UnivariateMetrics,
        ArrowPayloadType::ResourceAttrs,
        ArrowPayloadType::ScopeAttrs,
        ArrowPayloadType::MetricAttrs,
        ArrowPayloadType::NumberDataPoints,
        ArrowPayloadType::NumberDpAttrs,
        ArrowPayloadType::NumberDpExemplars,
        ArrowPayloadType::NumberDpExemplarAttrs,
        ArrowPayloadType::SummaryDataPoints,
        ArrowPayloadType::HistogramDataPoints,
        ArrowPayloadType::ExpHistogramDataPoints,
    ] {
        let Some(rb) = records.get(pt) else {
            continue;
        };
        // Empty batches carry no encoded IDs, and `materialize_parent_ids_by_columns`
        // returns early on 0-row exemplar batches without stamping `PLAIN` metadata.
        if rb.num_rows() == 0 {
            continue;
        }
        let schema = rb.schema_ref();
        for name in [consts::ID, consts::PARENT_ID] {
            if let Ok(idx) = schema.index_of(name)
                && !is_plain_field(schema.field(idx))
            {
                return false;
            }
        }
        if pt == ArrowPayloadType::UnivariateMetrics {
            for struct_col in [consts::RESOURCE, consts::SCOPE] {
                if let Ok(idx) = schema.index_of(struct_col)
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

fn validate_selection_masks(
    records: &OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
) -> Result<(), PdataError> {
    if let (Some(metrics_rb), Some(m)) = (
        records.get(ArrowPayloadType::UnivariateMetrics),
        metric_mask,
    ) && m.len() != metrics_rb.num_rows()
    {
        return Err(PdataError::Format {
            error: format!(
                "metric_mask length {} does not match UnivariateMetrics rows {}",
                m.len(),
                metrics_rb.num_rows()
            ),
        });
    }
    if let (Some(dp_rb), Some(m)) = (records.get(ArrowPayloadType::NumberDataPoints), dp_mask)
        && m.len() != dp_rb.num_rows()
    {
        return Err(PdataError::Format {
            error: format!(
                "dp_mask length {} does not match NumberDataPoints rows {}",
                m.len(),
                dp_rb.num_rows()
            ),
        });
    }
    Ok(())
}

/// Build a zero-copy logical [`NumberPointSelection`] over `records`, decoding
/// transport-optimized IDs lazily when needed.
pub fn select_number_points<'a>(
    records: &'a mut OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
    scratch: &mut NumberPointScratch,
) -> Result<NumberPointSelection<'a>, PdataError> {
    validate_selection_masks(records, metric_mask, dp_mask)?;
    let has_both = records
        .get(ArrowPayloadType::UnivariateMetrics)
        .is_some_and(|rb| rb.num_rows() > 0)
        && records
            .get(ArrowPayloadType::NumberDataPoints)
            .is_some_and(|rb| rb.num_rows() > 0);
    let trivially_empty = !has_both
        || metric_mask.is_some_and(|m| m.true_count() == 0)
        || dp_mask.is_some_and(|m| m.true_count() == 0);
    if !trivially_empty {
        ensure_plain_number_point_ids(records)?;
    }
    select_number_points_plain(&*records, metric_mask, dp_mask, scratch)
}

/// Build a zero-copy logical [`NumberPointSelection`] over an already-plain
/// immutable [`OtapArrowRecords`].
///
/// Fails closed if any metric or number-datapoint ID column still uses
/// transport-optimized encoding; call [`ensure_plain_number_point_ids`] or
/// [`select_number_points`] first when working with unnormalized batches.
pub fn select_number_points_plain<'a>(
    records: &'a OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
    scratch: &mut NumberPointScratch,
) -> Result<NumberPointSelection<'a>, PdataError> {
    validate_selection_masks(records, metric_mask, dp_mask)?;

    let dp_rb = records.get(ArrowPayloadType::NumberDataPoints);
    let Some(metrics_rb) = records.get(ArrowPayloadType::UnivariateMetrics) else {
        return Ok(NumberPointSelection::empty(records, dp_rb));
    };
    let Some(dp_rb) = dp_rb else {
        return Ok(NumberPointSelection::empty(records, None));
    };
    if metrics_rb.num_rows() == 0
        || dp_rb.num_rows() == 0
        || metric_mask.is_some_and(|m| m.true_count() == 0)
        || dp_mask.is_some_and(|m| m.true_count() == 0)
    {
        return Ok(NumberPointSelection::empty(records, Some(dp_rb)));
    }
    if !all_number_point_ids_plain(records) {
        return Err(PdataError::UnexpectedRecordBatchState {
            reason: "metric or datapoint IDs are transport-encoded; call ensure_plain_number_point_ids first".into(),
        });
    }

    scratch.clear_slots();
    let m_ids = get_u16_array(metrics_rb, consts::ID)?;
    for row in 0..metrics_rb.num_rows() {
        let metric_ok = metric_mask.is_none_or(|m| m.is_valid(row) && m.value(row));
        if !metric_ok || !m_ids.is_valid(row) {
            continue;
        }
        let metric_id = m_ids.value(row);
        let idx = metric_id as usize;
        if idx >= scratch.eligible_slots.len() {
            let next_len = (idx + 1).next_power_of_two().min(MAX_DENSE_METRIC_ID);
            scratch.eligible_slots.resize(next_len, false);
        }
        scratch.eligible_slots[idx] = true;
        scratch.populated_ids.push(metric_id);
    }
    if scratch.populated_ids.is_empty() {
        return Ok(NumberPointSelection::empty(records, Some(dp_rb)));
    }

    let parent_ids = get_u16_array(dp_rb, consts::PARENT_ID)?;
    let num_rows = dp_rb.num_rows();
    let eligible = scratch.eligible_slots.as_slice();
    let selection_buf = BooleanBuffer::collect_bool(num_rows, |row| {
        parent_ids.is_valid(row)
            && eligible
                .get(parent_ids.value(row) as usize)
                .copied()
                .unwrap_or(false)
            && dp_mask.is_none_or(|m| m.is_valid(row) && m.value(row))
    });
    let selection_mask = BooleanArray::new(selection_buf, None);
    let selected_count = selection_mask.true_count();

    Ok(NumberPointSelection {
        records,
        dp_batch: Some(dp_rb),
        metric_mask: metric_mask.cloned(),
        selection_mask,
        selected_count,
    })
}

/// Project `NumberDataPoints` rows matching optional pre-evaluated metric and
/// datapoint boolean masks into materialized typed columnar slices.
///
/// Convenience wrapper over [`select_number_points`] followed by
/// [`NumberPointSelection::materialize`].
pub fn project_number_points_with_masks(
    records: &mut OtapArrowRecords,
    metric_mask: Option<&BooleanArray>,
    dp_mask: Option<&BooleanArray>,
    fields: NumberPointFields,
    scratch: &mut NumberPointScratch,
) -> Result<NumberPointSlice, PdataError> {
    let selection = select_number_points(records, metric_mask, dp_mask, scratch)?;
    selection.materialize(fields, scratch)
}

fn opt_null_buffer(valid: Vec<bool>) -> Option<NullBuffer> {
    if valid.iter().all(|&v| v) {
        None
    } else {
        Some(NullBuffer::from(valid))
    }
}

fn filter_or_arc(
    arr: ArrayRef,
    keep_filter: Option<&BooleanArray>,
) -> Result<ArrayRef, PdataError> {
    if let Some(filter) = keep_filter {
        arrow::compute::filter(arr.as_ref(), filter)
            .map_err(|source| PdataError::ColumnLengthMismatch { source })
    } else {
        Ok(arr)
    }
}

/// Apply a validated [`NumberPointMutation`] plan atomically to `NumberDataPoints`.
///
/// Validates the full plan (lengths, pairings, batch presence, column types,
/// row bounds, and value kinds) before decoding or mutating `records`, so on
/// validation errors `records` remains untouched for caller nack/passthrough.
/// Shares untouched columns via `Arc::clone`, preserves Arrow schema metadata,
/// timestamp timezones, untouched row nullness, and `int_value`/`double_value`
/// oneof validity, and cascades row drops to child attributes/exemplars and
/// empty parent metrics (including `MetricAttrs`, `ResourceAttrs`, and
/// `ScopeAttrs`) via `bitmap_pool`.
pub fn mutate_number_points(
    records: &mut OtapArrowRecords,
    plan: &NumberPointMutation,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), PdataError> {
    let n_edits = plan.row_indices.len();
    if let Some(ref k) = plan.keep
        && k.len() != n_edits
    {
        return Err(PdataError::Format {
            error: "mismatched keep mask length in NumberPointMutation".into(),
        });
    }
    if let Some(ref s) = plan.start_time_unix_nano
        && s.len() != n_edits
    {
        return Err(PdataError::Format {
            error: "mismatched start_time_unix_nano length in NumberPointMutation".into(),
        });
    }
    if let Some(ref sv) = plan.start_time_unix_nano_valid {
        if plan.start_time_unix_nano.is_none() {
            return Err(PdataError::Format {
                error: "start_time_unix_nano_valid requires start_time_unix_nano".into(),
            });
        }
        if sv.len() != n_edits {
            return Err(PdataError::Format {
                error: "mismatched start_time_unix_nano_valid length in NumberPointMutation".into(),
            });
        }
    }
    if plan.value_kind.is_some() != plan.value_bits.is_some() {
        return Err(PdataError::Format {
            error: "value_kind and value_bits must both be present or absent".into(),
        });
    }
    if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits)
        && (vk.len() != n_edits || vb.len() != n_edits)
    {
        return Err(PdataError::Format {
            error: "mismatched value array lengths in NumberPointMutation".into(),
        });
    }
    if let Some(ref vv) = plan.value_valid {
        if plan.value_bits.is_none() {
            return Err(PdataError::Format {
                error: "value_valid requires value_kind and value_bits".into(),
            });
        }
        if vv.len() != n_edits {
            return Err(PdataError::Format {
                error: "mismatched value_valid length in NumberPointMutation".into(),
            });
        }
    }
    if n_edits == 0 {
        return Ok(());
    }

    let any_dropped = plan.keep.as_ref().is_some_and(|k| k.contains(&false));

    // Validate batch presence, column types, row bounds, and value kinds against
    // an immutable borrow before decoding IDs or mutating `records`.
    let (num_rows, start_tz, keep_flags, new_starts, new_ints, new_dbls, new_flags) = {
        let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
            return Err(PdataError::RecordBatchNotFound {
                payload_type: ArrowPayloadType::NumberDataPoints,
            });
        };
        let num_rows = dp_rb.num_rows();

        let old_start = get_timestamp_nanosecond_array_opt(dp_rb, consts::START_TIME_UNIX_NANO)?;
        let old_int = get_i64_array_opt(dp_rb, consts::INT_VALUE)?;
        let old_dbl = get_f64_array_opt(dp_rb, consts::DOUBLE_VALUE)?;
        let old_flags = get_u32_array_opt(dp_rb, consts::FLAGS)?;
        // Preserve an existing column timezone; default newly synthesized
        // `start_time_unix_nano` columns to UTC per OTAP spec section 5.5.2.
        let start_tz = match old_start {
            Some(c) => c.timezone().map(Arc::<str>::from),
            None => Some(Arc::<str>::from(UTC_TIME_ZONE)),
        };

        let mut keep_flags = if any_dropped {
            vec![true; num_rows]
        } else {
            Vec::new()
        };

        let mut seen_rows = if n_edits > 1 {
            vec![0u64; num_rows.div_ceil(64)]
        } else {
            Vec::new()
        };

        let mut new_starts: Option<(Vec<i64>, Vec<bool>)> =
            plan.start_time_unix_nano.as_ref().and_then(|_| {
                old_start.map(|sc| {
                    let vals = sc.values().to_vec();
                    let valid = (0..num_rows).map(|r| sc.is_valid(r)).collect();
                    (vals, valid)
                })
            });
        let mut new_ints: Option<(Vec<i64>, Vec<bool>)> = plan.value_bits.as_ref().and_then(|_| {
            old_int.map(|c| {
                let vals = c.values().to_vec();
                let valid = (0..num_rows).map(|r| c.is_valid(r)).collect();
                (vals, valid)
            })
        });
        let mut new_dbls: Option<(Vec<f64>, Vec<bool>)> = plan.value_bits.as_ref().and_then(|_| {
            old_dbl.map(|c| {
                let vals = c.values().to_vec();
                let valid = (0..num_rows).map(|r| c.is_valid(r)).collect();
                (vals, valid)
            })
        });
        let mut new_flags: Option<(Vec<u32>, Vec<bool>)> = None;

        for i in 0..n_edits {
            let row = plan.row_indices[i] as usize;
            if row >= num_rows {
                return Err(PdataError::Format {
                    error: format!("row index {row} out of bounds ({num_rows})"),
                });
            }
            if !seen_rows.is_empty() {
                let (word, bit) = (row / 64, 1u64 << (row % 64));
                if (seen_rows[word] & bit) != 0 {
                    return Err(PdataError::Format {
                        error: format!("duplicate row index {row} in NumberPointMutation"),
                    });
                }
                seen_rows[word] |= bit;
            }
            if let Some(ref keep) = plan.keep
                && !keep[i]
            {
                if any_dropped {
                    keep_flags[row] = false;
                }
                continue;
            }
            if let Some(src) = &plan.start_time_unix_nano {
                let is_valid = plan
                    .start_time_unix_nano_valid
                    .as_ref()
                    .is_none_or(|v| v[i]);
                if is_valid {
                    let (vals, valid) = new_starts
                        .get_or_insert_with(|| (vec![0i64; num_rows], vec![false; num_rows]));
                    valid[row] = true;
                    vals[row] = src[i];
                } else if let Some((vals, valid)) = &mut new_starts {
                    valid[row] = false;
                    vals[row] = 0;
                }
            }
            if let (Some(vk), Some(vb)) = (&plan.value_kind, &plan.value_bits) {
                let is_valid = plan.value_valid.as_ref().is_none_or(|v| v[i]);
                if !is_valid {
                    if let Some((int_vals, int_valid)) = &mut new_ints {
                        int_vals[row] = 0;
                        int_valid[row] = false;
                    }
                    if let Some((dbl_vals, dbl_valid)) = &mut new_dbls {
                        dbl_vals[row] = 0.0;
                        dbl_valid[row] = false;
                    }
                } else {
                    match vk[i] {
                        0 => {
                            let (vals, valid) = new_ints.get_or_insert_with(|| {
                                (vec![0i64; num_rows], vec![false; num_rows])
                            });
                            vals[row] = vb[i] as i64;
                            valid[row] = true;
                            if let Some((dbl_vals, dbl_valid)) = &mut new_dbls {
                                dbl_vals[row] = 0.0;
                                dbl_valid[row] = false;
                            }
                        }
                        1 => {
                            let (vals, valid) = new_dbls.get_or_insert_with(|| {
                                (vec![0.0f64; num_rows], vec![false; num_rows])
                            });
                            vals[row] = f64::from_bits(vb[i]);
                            valid[row] = true;
                            if let Some((int_vals, int_valid)) = &mut new_ints {
                                int_vals[row] = 0;
                                int_valid[row] = false;
                            }
                        }
                        other => {
                            return Err(PdataError::Format {
                                error: format!("invalid value_kind {other} (expected 0 or 1)"),
                            });
                        }
                    }
                    // Clear `NO_RECORDED_VALUE` lazily when writing a concrete value so a
                    // mutated point never carries both a value and a staleness flag.
                    if let Some(fc) = old_flags
                        && fc.is_valid(row)
                        && (fc.value(row) & NO_RECORDED_VALUE_MASK) != 0
                    {
                        let (vals, _) = new_flags.get_or_insert_with(|| {
                            (
                                fc.values().to_vec(),
                                (0..num_rows).map(|r| fc.is_valid(r)).collect(),
                            )
                        });
                        vals[row] &= !NO_RECORDED_VALUE_MASK;
                    }
                }
            }
        }

        (
            num_rows, start_tz, keep_flags, new_starts, new_ints, new_dbls, new_flags,
        )
    };

    if any_dropped {
        // Filtering rows out of a delta/quasi-delta encoded batch would corrupt
        // subsequent IDs; decode to plain IDs before slicing or cascading.
        // Decoding only rewrites ID/parent_id columns in place without reordering rows.
        ensure_plain_number_point_ids(records)?;
    }

    let kept_count = if any_dropped {
        keep_flags.iter().filter(|&&k| k).count()
    } else {
        num_rows
    };

    if kept_count == 0 {
        let mut dropped_metrics = bitmap_pool.acquire();
        let has_dropped = records
            .get(ArrowPayloadType::NumberDataPoints)
            .is_some_and(|rb| collect_dropped_metric_ids(rb, None, &mut dropped_metrics));
        let _ = records.remove(ArrowPayloadType::NumberDataPoints);
        let _ = records.remove(ArrowPayloadType::NumberDpAttrs);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplars);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplarAttrs);
        let res = if has_dropped {
            prune_empty_metrics(records, &dropped_metrics, bitmap_pool)
        } else {
            Ok(())
        };
        bitmap_pool.release(dropped_metrics);
        return res;
    }

    let keep_filter = any_dropped.then(|| BooleanArray::new(BooleanBuffer::from(keep_flags), None));

    let start_arr: Option<ArrayRef> = match new_starts {
        Some((vals, valid)) => {
            let full =
                TimestampNanosecondArray::new(ScalarBuffer::from(vals), opt_null_buffer(valid))
                    .with_timezone_opt(start_tz);
            Some(filter_or_arc(Arc::new(full), keep_filter.as_ref())?)
        }
        None => None,
    };

    let int_arr: Option<ArrayRef> = match new_ints {
        Some((vals, valid)) => {
            let full = Int64Array::new(ScalarBuffer::from(vals), opt_null_buffer(valid));
            Some(filter_or_arc(Arc::new(full), keep_filter.as_ref())?)
        }
        None => None,
    };

    let dbl_arr: Option<ArrayRef> = match new_dbls {
        Some((vals, valid)) => {
            let full = Float64Array::new(ScalarBuffer::from(vals), opt_null_buffer(valid));
            Some(filter_or_arc(Arc::new(full), keep_filter.as_ref())?)
        }
        None => None,
    };

    let flags_arr: Option<ArrayRef> = match new_flags {
        Some((vals, valid)) => {
            let full = UInt32Array::new(ScalarBuffer::from(vals), opt_null_buffer(valid));
            Some(filter_or_arc(Arc::new(full), keep_filter.as_ref())?)
        }
        None => None,
    };

    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Err(PdataError::RecordBatchNotFound {
            payload_type: ArrowPayloadType::NumberDataPoints,
        });
    };
    let schema = dp_rb.schema_ref();
    let has_start_col = schema.index_of(consts::START_TIME_UNIX_NANO).is_ok();
    let has_int_col = schema.index_of(consts::INT_VALUE).is_ok();
    let has_dbl_col = schema.index_of(consts::DOUBLE_VALUE).is_ok();
    let extra_cols = usize::from(!has_start_col && start_arr.is_some())
        + usize::from(!has_int_col && int_arr.is_some())
        + usize::from(!has_dbl_col && dbl_arr.is_some());
    let mut fields: Vec<Arc<Field>> = Vec::with_capacity(schema.fields().len() + extra_cols);
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len() + extra_cols);

    for (idx, field) in schema.fields().iter().enumerate() {
        let name = field.name().as_str();
        let replacement = match name {
            consts::START_TIME_UNIX_NANO => start_arr.as_ref(),
            consts::INT_VALUE => int_arr.as_ref(),
            consts::DOUBLE_VALUE => dbl_arr.as_ref(),
            consts::FLAGS => flags_arr.as_ref(),
            _ => None,
        };
        if let Some(arr) = replacement {
            // Preserve nullable schema metadata if the updated column introduces nulls.
            let field = if arr.null_count() > 0 && !field.is_nullable() {
                Arc::new(field.as_ref().clone().with_nullable(true))
            } else {
                Arc::clone(field)
            };
            fields.push(field);
            cols.push(Arc::clone(arr));
        } else {
            fields.push(Arc::clone(field));
            cols.push(filter_or_arc(
                Arc::clone(dp_rb.column(idx)),
                keep_filter.as_ref(),
            )?);
        }
    }
    if !has_start_col && let Some(a) = start_arr {
        fields.push(Arc::new(Field::new(
            consts::START_TIME_UNIX_NANO,
            timestamp_nanosecond_type(),
            true,
        )));
        cols.push(a);
    }
    if !has_int_col && let Some(a) = int_arr {
        fields.push(Arc::new(Field::new(
            consts::INT_VALUE,
            DataType::Int64,
            true,
        )));
        cols.push(a);
    }
    if !has_dbl_col && let Some(a) = dbl_arr {
        fields.push(Arc::new(Field::new(
            consts::DOUBLE_VALUE,
            DataType::Float64,
            true,
        )));
        cols.push(a);
    }

    let new_schema = Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone()));
    let new_dp_rb = RecordBatch::try_new(new_schema, cols).map_err(|source| {
        PdataError::UnexpectedRecordBatchState {
            reason: format!("failed to construct mutated NumberDataPoints batch: {source}"),
        }
    })?;
    if !any_dropped {
        records.set(ArrowPayloadType::NumberDataPoints, new_dp_rb)?;
        return Ok(());
    }

    let mut dropped_metrics = bitmap_pool.acquire();
    let has_dropped = records
        .get(ArrowPayloadType::NumberDataPoints)
        .is_some_and(|rb| {
            collect_dropped_metric_ids(rb, keep_filter.as_ref(), &mut dropped_metrics)
        });
    let res = records
        .set(ArrowPayloadType::NumberDataPoints, new_dp_rb)
        .and_then(|()| filter_number_children(records, bitmap_pool))
        .and_then(|()| {
            if has_dropped {
                prune_empty_metrics(records, &dropped_metrics, bitmap_pool)
            } else {
                Ok(())
            }
        });
    bitmap_pool.release(dropped_metrics);
    res
}

fn collect_dropped_metric_ids(
    dp_rb: &RecordBatch,
    keep_filter: Option<&BooleanArray>,
    out: &mut IdBitmap,
) -> bool {
    let Some(pids) = dp_rb
        .column_by_name(consts::PARENT_ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
    else {
        return false;
    };
    let mut any = false;
    for row in 0..pids.len() {
        let dropped = keep_filter.is_none_or(|f| !f.value(row));
        if dropped && pids.is_valid(row) {
            out.insert(u32::from(pids.value(row)));
            any = true;
        }
    }
    any
}

fn filter_child_in_place<T: ChildBatchFilterIdHelper>(
    records: &mut OtapArrowRecords,
    pt: ArrowPayloadType,
    parent_bitmap: &IdBitmap,
) -> Result<(), PdataError> {
    let Some(rb) = records.get(pt) else {
        return Ok(());
    };
    if rb.num_rows() == 0 {
        return Ok(());
    }
    let Some(pid_col) = rb.column_by_name(consts::PARENT_ID) else {
        return Ok(());
    };
    // Reuse `ChildBatchFilterIdHelper` so both plain and dictionary-encoded
    // `parent_id` columns (the default from `otlp_to_otap`) are filtered accurately.
    let filter = T::build_selection_vec(pid_col, parent_bitmap)?;
    let kept = filter.true_count();
    if kept == rb.num_rows() {
        return Ok(());
    }
    if kept == 0 {
        let _ = records.remove(pt);
        return Ok(());
    }
    let filtered = arrow::compute::filter_record_batch(rb, &filter)
        .map_err(|source| PdataError::ColumnLengthMismatch { source })?;
    records.set(pt, filtered)
}

fn filter_number_children(
    records: &mut OtapArrowRecords,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), PdataError> {
    let Some(dp_rb) = records.get(ArrowPayloadType::NumberDataPoints) else {
        return Ok(());
    };
    let Some(dp_ids) = UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs)?
    else {
        let _ = records.remove(ArrowPayloadType::NumberDpAttrs);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplars);
        let _ = records.remove(ArrowPayloadType::NumberDpExemplarAttrs);
        return Ok(());
    };

    let mut dp_bitmap = bitmap_pool.acquire();
    dp_bitmap.populate(dp_ids.iter().flatten());

    let dp_res =
        filter_child_in_place::<UInt32Type>(records, ArrowPayloadType::NumberDpAttrs, &dp_bitmap)
            .and_then(|()| {
                filter_child_in_place::<UInt32Type>(
                    records,
                    ArrowPayloadType::NumberDpExemplars,
                    &dp_bitmap,
                )
            });
    bitmap_pool.release(dp_bitmap);
    dp_res?;

    if let Some(ex_rb) = records.get(ArrowPayloadType::NumberDpExemplars)
        && let Some(ex_ids) =
            UInt32Type::get_id_col_from_parent(ex_rb, ArrowPayloadType::NumberDpExemplarAttrs)?
    {
        let mut ex_bitmap = bitmap_pool.acquire();
        ex_bitmap.populate(ex_ids.iter().flatten());
        let ex_res = filter_child_in_place::<UInt32Type>(
            records,
            ArrowPayloadType::NumberDpExemplarAttrs,
            &ex_bitmap,
        );
        bitmap_pool.release(ex_bitmap);
        ex_res?;
    } else {
        let _ = records.remove(ArrowPayloadType::NumberDpExemplarAttrs);
    }
    Ok(())
}

fn prune_empty_metrics(
    records: &mut OtapArrowRecords,
    dropped_metrics: &IdBitmap,
    bitmap_pool: &mut IdBitmapPool,
) -> Result<(), PdataError> {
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
        // Only prune metrics that actually lost `NumberDataPoints` rows and now
        // have no surviving datapoints, preserving pre-existing empty metrics.
        let dropped_and_empty = m_ids.is_valid(i) && {
            let id = u32::from(m_ids.value(i));
            dropped_metrics.contains(id) && !live_metrics.contains(id)
        };
        let k = !dropped_and_empty;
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
    let filtered = arrow::compute::filter_record_batch(m_rb, &filter)
        .map_err(|source| PdataError::ColumnLengthMismatch { source })?;
    let surviving_metrics = filtered.clone();
    records.set(ArrowPayloadType::UnivariateMetrics, filtered)?;

    // Cascade pruning from surviving `UnivariateMetrics` rows to metric, resource,
    // and scope attribute tables so no orphaned child rows remain.
    for child_pt in [
        ArrowPayloadType::MetricAttrs,
        ArrowPayloadType::ResourceAttrs,
        ArrowPayloadType::ScopeAttrs,
    ] {
        if records.get(child_pt).is_none() {
            continue;
        }
        let mut bitmap = bitmap_pool.acquire();
        let res = populate_surviving_parent_ids(&surviving_metrics, child_pt, &mut bitmap)
            .and_then(|has_id_col| {
                if has_id_col {
                    filter_child_in_place::<UInt16Type>(records, child_pt, &bitmap)
                } else {
                    let _ = records.remove(child_pt);
                    Ok(())
                }
            });
        bitmap_pool.release(bitmap);
        res?;
    }
    Ok(())
}

/// Populate `bitmap` with non-null parent IDs from `parent_rb` for `child_pt`.
///
/// For `ResourceAttrs` and `ScopeAttrs`, masks child `id` entries with the outer
/// `StructArray` null buffer so null struct rows cannot keep stale IDs alive.
/// Returns `Ok(false)` when the parent ID column (or enclosing struct) is absent.
fn populate_surviving_parent_ids(
    parent_rb: &RecordBatch,
    child_pt: ArrowPayloadType,
    bitmap: &mut IdBitmap,
) -> Result<bool, PdataError> {
    match child_pt {
        ArrowPayloadType::ResourceAttrs | ArrowPayloadType::ScopeAttrs => {
            let struct_name = if child_pt == ArrowPayloadType::ResourceAttrs {
                consts::RESOURCE
            } else {
                consts::SCOPE
            };
            let Some(struct_arr) = parent_rb
                .column_by_name(struct_name)
                .and_then(|c| c.as_any().downcast_ref::<StructArray>())
            else {
                return Ok(false);
            };
            let Some(id_col) = struct_arr.column_by_name(consts::ID) else {
                return Ok(false);
            };
            let id_arr = id_col
                .as_any()
                .downcast_ref::<UInt16Array>()
                .ok_or_else(|| PdataError::ColumnDataTypeMismatch {
                    name: consts::ID.into(),
                    actual: id_col.data_type().clone(),
                    expect: DataType::UInt16,
                })?;
            for row in 0..id_arr.len() {
                if struct_arr.is_valid(row) && id_arr.is_valid(row) {
                    bitmap.insert(u32::from(id_arr.value(row)));
                }
            }
            Ok(true)
        }
        _ => {
            let Some(id_arr) = get_u16_array_opt(parent_rb, consts::ID)? else {
                return Ok(false);
            };
            for row in 0..id_arr.len() {
                if id_arr.is_valid(row) {
                    bitmap.insert(u32::from(id_arr.value(row)));
                }
            }
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::OtlpProtoMessage;
    use crate::proto::opentelemetry::common::v1::{AnyValue, InstrumentationScope, KeyValue};
    use crate::proto::opentelemetry::metrics::v1::{
        AggregationTemporality, Exemplar, Histogram, HistogramDataPoint, Metric, MetricsData,
        NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
    };
    use crate::proto::opentelemetry::resource::v1::Resource;
    use crate::testing::round_trip::otlp_to_otap;
    use arrow::datatypes::{Fields, TimeUnit};
    use std::collections::HashMap;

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

    /// Scenario: A two-point Sum batch with reversed datapoint attribute order is projected
    /// with masks and then probed with a mismatched mask length.
    /// Guarantees: Series hashes are identical across attribute permutations, unrequested
    /// fields stay empty, and mismatched mask lengths return an error.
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

        // Mismatched mask length returns a Format error instead of panicking.
        let bad_mask = BooleanArray::from(vec![true]);
        assert!(matches!(
            project_number_points_with_masks(
                &mut records,
                None,
                Some(&bad_mask),
                fields,
                &mut scratch,
            ),
            Err(PdataError::Format { .. })
        ));
    }

    /// Scenario: Logical selection is created over an OTAP batch with a datapoint mask,
    /// inspected directly via borrowed Arrow arrays and FixedSizeBinaryArray series hashes,
    /// and compared against materialized NumberPointSlice output.
    /// Guarantees: Logical selection avoids materialization while exposing exact Arrow columns,
    /// computes aligned 16-byte series hashes matching materialized (lo, hi) pairs, and
    /// select_number_points_plain fails closed on transport-encoded IDs.
    #[test]
    fn logical_selection_borrows_arrow_columns_and_computes_aligned_series_hashes() {
        let mut records = make_two_dp_batch();
        let mut scratch = NumberPointScratch::default();

        // Transport-encoded batches must fail closed in select_number_points_plain.
        records
            .encode_transport_optimized()
            .expect("transport encode");
        assert!(!all_number_point_ids_plain(&records));
        assert!(matches!(
            select_number_points_plain(&records, None, None, &mut scratch),
            Err(PdataError::UnexpectedRecordBatchState { .. })
        ));

        let dp_mask = BooleanArray::from(vec![false, true]);
        let selection =
            select_number_points(&mut records, None, Some(&dp_mask), &mut scratch).expect("select");
        assert!(!selection.is_empty());
        assert_eq!(selection.selected_count(), 1);
        assert_eq!(
            selection.selected_row_indices().collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(selection.selection_mask().len(), 2);
        assert!(!selection.selection_mask().value(0));
        assert!(selection.selection_mask().value(1));
        assert!(
            selection
                .records()
                .get(ArrowPayloadType::UnivariateMetrics)
                .is_some()
        );

        // Borrowed Arrow column accessors point directly at the underlying batch buffers.
        let int_col = selection.int_value().expect("int").expect("int_value");
        assert_eq!(int_col.value(1), 25);
        let time_col = selection
            .time_unix_nano()
            .expect("time")
            .expect("time_unix_nano");
        assert_eq!(time_col.value(1), 2_000);
        let start_col = selection
            .start_time_unix_nano()
            .expect("start")
            .expect("start_time_unix_nano");
        assert_eq!(start_col.value(1), 0);
        let pid_col = selection.parent_ids().expect("pids").expect("parent_ids");
        assert_eq!(pid_col.value(1), 0);
        assert!(selection.double_value().expect("dbl").is_some());
        assert!(selection.dp_batch().is_some());

        // Aligned FixedSizeBinary(16) series hashes have null for unselected row 0 and
        // match materialized [lo, hi] bytes for selected row 1.
        let hash_arr = selection
            .compute_series_hashes(&mut scratch)
            .expect("series hashes");
        assert_eq!(hash_arr.len(), 2);
        assert!(hash_arr.is_null(0));
        assert!(hash_arr.is_valid(1));

        let slice = selection
            .materialize(
                NumberPointFields::SERIES_HASH
                    | NumberPointFields::TIME_UNIX_NANO
                    | NumberPointFields::START_TIME_UNIX_NANO
                    | NumberPointFields::VALUE,
                &mut scratch,
            )
            .expect("materialize");
        assert_eq!(slice.row_indices, vec![1]);
        assert_eq!(slice.time_unix_nano, vec![2_000]);
        assert_eq!(slice.time_unix_nano_valid, vec![true]);
        assert_eq!(slice.start_time_unix_nano, vec![0]);
        assert_eq!(slice.start_time_unix_nano_valid, vec![true]);
        assert_eq!(slice.value_kind, vec![0]);
        assert_eq!(slice.value_bits, vec![25]);
        assert_eq!(slice.value_valid, vec![true]);
        let mut expected = [0u8; 16];
        expected[0..8].copy_from_slice(&slice.series_hash_lo[0].to_le_bytes());
        expected[8..16].copy_from_slice(&slice.series_hash_hi[0].to_le_bytes());
        assert_eq!(hash_arr.value(1), &expected);

        // Empty selection produces all-null series hash array and empty slice.
        let none_mask = BooleanArray::from(vec![false, false]);
        let empty_sel = select_number_points_plain(&records, None, Some(&none_mask), &mut scratch)
            .expect("empty select");
        assert!(empty_sel.is_empty());
        let empty_hashes = empty_sel
            .compute_series_hashes(&mut scratch)
            .expect("empty hashes");
        assert_eq!(empty_hashes.len(), 2);
        assert_eq!(empty_hashes.null_count(), 2);
        assert!(
            empty_sel
                .materialize(NumberPointFields::SERIES_HASH, &mut scratch)
                .expect("empty mat")
                .row_indices
                .is_empty()
        );
    }

    /// Scenario: A two-point batch drops row 0 while updating row 1's start timestamp and value.
    /// Guarantees: Surviving datapoint columns reflect the updated values and dropped datapoint
    /// child attributes are cascaded out.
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
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");

        let dp_rb = records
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

        // Child attrs for dropped datapoint 0 were cascaded out; surviving attrs belong to row 1.
        let kept_dp_id = UInt32Type::get_id_col_from_parent(dp_rb, ArrowPayloadType::NumberDpAttrs)
            .expect("dp id col")
            .expect("dp id")
            .value_at(0)
            .expect("row 0 id");
        let attrs_rb = records
            .get(ArrowPayloadType::NumberDpAttrs)
            .expect("remaining dp attrs");
        assert_eq!(attrs_rb.num_rows(), 2);
        let attr_pids = crate::arrays::MaybeDictArrayAccessor::<UInt32Array>::try_new(
            attrs_rb.column_by_name(consts::PARENT_ID).expect("pid"),
        )
        .expect("attr pids");
        assert_eq!(attr_pids.value_at(0), Some(kept_dp_id));
        assert_eq!(attr_pids.value_at(1), Some(kept_dp_id));
    }

    /// Scenario: A mutation drops every NumberDataPoint row in a batch.
    /// Guarantees: NumberDataPoints, its child attribute table, empty UnivariateMetrics, and
    /// ResourceAttrs are all removed.
    #[test]
    fn mutate_dropping_all_points_prunes_empty_metrics_and_children() {
        let mut records = make_two_dp_batch();
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![false, false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");
        assert!(records.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert!(records.get(ArrowPayloadType::NumberDpAttrs).is_none());
        assert!(records.get(ArrowPayloadType::UnivariateMetrics).is_none());
        assert!(records.get(ArrowPayloadType::ResourceAttrs).is_none());
    }

    /// Scenario: A multi-resource, multi-scope batch with MetricAttrs, NumberDpExemplars,
    /// NumberDpExemplarAttrs, and a surviving Histogram metric drops all NumberDataPoints
    /// belonging to one metric while keeping the other metric alive.
    /// Guarantees: Dropping a metric's datapoints cascades pruning to NumberDpExemplars,
    /// NumberDpExemplarAttrs, UnivariateMetrics, MetricAttrs, ResourceAttrs, and ScopeAttrs
    /// without leaving orphaned rows or touching the surviving metric's tables.
    #[test]
    fn mutate_partial_metric_prune_cascades_exemplars_and_parent_attr_tables() {
        let md = MetricsData::new(vec![
            ResourceMetrics::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("svc", AnyValue::new_string("dropped"))])
                    .finish(),
                vec![ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("scope-drop")
                        .attributes(vec![KeyValue::new("sk", AnyValue::new_string("drop"))])
                        .finish(),
                    vec![
                        Metric::build()
                            .name("dropped_sum")
                            .metadata(vec![KeyValue::new("mk", AnyValue::new_string("drop"))])
                            .data_sum(Sum::new(
                                AggregationTemporality::Cumulative,
                                true,
                                vec![
                                    NumberDataPoint::build()
                                        .time_unix_nano(1_000u64)
                                        .value_int(5)
                                        .exemplars(vec![
                                            Exemplar::build()
                                                .time_unix_nano(1_000u64)
                                                .value_int(5)
                                                .filtered_attributes(vec![KeyValue::new(
                                                    "ek",
                                                    AnyValue::new_string("drop"),
                                                )])
                                                .finish(),
                                        ])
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
                        .name("scope-keep")
                        .attributes(vec![KeyValue::new("sk", AnyValue::new_string("keep"))])
                        .finish(),
                    vec![
                        Metric::build()
                            .name("kept_hist")
                            .metadata(vec![KeyValue::new("mk", AnyValue::new_string("keep"))])
                            .data_histogram(Histogram::new(
                                AggregationTemporality::Cumulative,
                                vec![
                                    HistogramDataPoint::build()
                                        .time_unix_nano(2_000u64)
                                        .count(1u64)
                                        .sum(1.0)
                                        .finish(),
                                ],
                            ))
                            .finish(),
                    ],
                )],
            ),
        ]);

        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");

        assert!(records.get(ArrowPayloadType::NumberDataPoints).is_none());
        assert!(records.get(ArrowPayloadType::NumberDpExemplars).is_none());
        assert!(
            records
                .get(ArrowPayloadType::NumberDpExemplarAttrs)
                .is_none()
        );
        let surviving_metrics = records
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("kept metric");
        assert_eq!(surviving_metrics.num_rows(), 1);
        let m_names = crate::arrays::StringArrayAccessor::try_new(
            surviving_metrics
                .column_by_name(consts::NAME)
                .expect("name"),
        )
        .expect("name accessor");
        assert_eq!(m_names.str_at(0), Some("kept_hist"));
        assert_eq!(
            records
                .get(ArrowPayloadType::HistogramDataPoints)
                .expect("kept hist dps")
                .num_rows(),
            1
        );
        for (pt, expected_val) in [
            (ArrowPayloadType::ResourceAttrs, "kept"),
            (ArrowPayloadType::ScopeAttrs, "keep"),
            (ArrowPayloadType::MetricAttrs, "keep"),
        ] {
            let rb = records.get(pt).expect("kept attr table");
            assert_eq!(rb.num_rows(), 1);
            let vals = crate::arrays::StringArrayAccessor::try_new(
                rb.column_by_name(consts::ATTRIBUTE_STR).expect("str col"),
            )
            .expect("str accessor");
            assert_eq!(vals.str_at(0), Some(expected_val));
        }
    }

    /// Scenario: A mutation switches row 0 of an int-only NumberDataPoints batch (without
    /// `start_time_unix_nano` or `double_value` columns) to a double value, sets
    /// `start_time_unix_nano` only on row 0, and preserves custom Arrow schema metadata.
    /// Guarantees: The oneof invariant holds (`int_value` null on row 0, `double_value`
    /// synthesized and non-null only on row 0), untouched columns are shared via `Arc::ptr_eq`,
    /// untouched `start_time_unix_nano` nullness and schema metadata are preserved, and invalid
    /// mutation plans return `PdataError`.
    #[test]
    fn mutate_preserves_oneof_validity_metadata_and_validates_plans() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");

        // Attach schema metadata and drop start_time_unix_nano + double_value to verify synthesis.
        let orig_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        let mut meta = HashMap::new();
        let _ = meta.insert("custom_key".to_string(), "custom_val".to_string());
        let mut kept_fields = Vec::new();
        let mut kept_cols = Vec::new();
        for (i, f) in orig_dp.schema().fields().iter().enumerate() {
            if f.name() != consts::START_TIME_UNIX_NANO && f.name() != consts::DOUBLE_VALUE {
                kept_fields.push(Arc::clone(f));
                kept_cols.push(Arc::clone(orig_dp.column(i)));
            }
        }
        let dp_with_meta = RecordBatch::try_new(
            Arc::new(Schema::new_with_metadata(kept_fields, meta)),
            kept_cols,
        )
        .expect("meta batch");
        assert!(dp_with_meta.column_by_name(consts::DOUBLE_VALUE).is_none());
        let orig_time_col = Arc::clone(
            dp_with_meta
                .column_by_name(consts::TIME_UNIX_NANO)
                .expect("time"),
        );
        let orig_pid_col = Arc::clone(dp_with_meta.column_by_name(consts::PARENT_ID).expect("pid"));
        records
            .set(ArrowPayloadType::NumberDataPoints, dp_with_meta)
            .expect("set");

        let mut pool = IdBitmapPool::new();
        // Mutate row 0 from int -> double (3.25) and leave row 1 untouched.
        let plan = NumberPointMutation {
            row_indices: vec![0],
            keep: None,
            start_time_unix_nano: Some(vec![777]),
            value_kind: Some(vec![1]),
            value_bits: Some(vec![3.25f64.to_bits()]),
            ..Default::default()
        };
        let mut out = records.clone();
        mutate_number_points(&mut out, &plan, &mut pool).expect("mutate");
        let dp_rb = out.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        assert!(Arc::ptr_eq(
            &orig_time_col,
            dp_rb.column_by_name(consts::TIME_UNIX_NANO).expect("time"),
        ));
        assert!(Arc::ptr_eq(
            &orig_pid_col,
            dp_rb.column_by_name(consts::PARENT_ID).expect("pid"),
        ));
        assert_eq!(
            dp_rb
                .schema()
                .metadata()
                .get("custom_key")
                .map(String::as_str),
            Some("custom_val")
        );

        let ints = dp_rb
            .column_by_name(consts::INT_VALUE)
            .expect("int")
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let dbls = dp_rb
            .column_by_name(consts::DOUBLE_VALUE)
            .expect("dbl")
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64");
        let starts = dp_rb
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .expect("start")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("ts");

        // Row 0 switched cleanly to double; row 1 kept its int value and null start_time.
        assert_eq!(starts.timezone(), Some(UTC_TIME_ZONE));
        assert!(ints.is_null(0));
        assert!(ints.is_valid(1));
        assert_eq!(ints.value(1), 25);
        assert!(dbls.is_valid(0));
        assert!((dbls.value(0) - 3.25).abs() < f64::EPSILON);
        assert!(dbls.is_null(1));
        assert!(starts.is_valid(0));
        assert_eq!(starts.value(0), 777);
        assert!(starts.is_null(1));

        // Validation error paths return PdataError without mutating `records`.
        let orig = records.clone();
        let bad_keep = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![true, false]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &bad_keep, &mut pool),
            Err(PdataError::Format { .. })
        ));

        let bad_start = NumberPointMutation {
            row_indices: vec![0],
            start_time_unix_nano: Some(vec![1, 2]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &bad_start, &mut pool),
            Err(PdataError::Format { .. })
        ));

        let missing_bits = NumberPointMutation {
            row_indices: vec![0],
            value_kind: Some(vec![0]),
            value_bits: None,
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &missing_bits, &mut pool),
            Err(PdataError::Format { .. })
        ));

        let bad_kind = NumberPointMutation {
            row_indices: vec![0],
            value_kind: Some(vec![9]),
            value_bits: Some(vec![0]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &bad_kind, &mut pool),
            Err(PdataError::Format { .. })
        ));

        let oob = NumberPointMutation {
            row_indices: vec![99],
            keep: Some(vec![false]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &oob, &mut pool),
            Err(PdataError::Format { .. })
        ));
        assert_eq!(records, orig);
    }

    /// Scenario: Two NumberDataPoints share the same resource attributes, metric name, and
    /// datapoint attributes, but belong to different instrumentation scopes or metric units.
    /// Guarantees: Projected series hashes distinguish them rather than colliding on name alone.
    #[test]
    fn project_series_hash_distinguishes_scope_and_unit() {
        let dp = || {
            NumberDataPoint::build()
                .time_unix_nano(1_000u64)
                .attributes(vec![KeyValue::new("k", AnyValue::new_string("v"))])
                .value_int(1)
                .finish()
        };
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new("svc", AnyValue::new_string("api"))])
                .finish(),
            vec![
                ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("scope-a")
                        .version("1.0")
                        .finish(),
                    vec![
                        Metric::build()
                            .name("requests")
                            .unit("1")
                            .data_sum(Sum::new(
                                AggregationTemporality::Cumulative,
                                true,
                                vec![dp()],
                            ))
                            .finish(),
                        Metric::build()
                            .name("requests")
                            .unit("ms")
                            .data_sum(Sum::new(
                                AggregationTemporality::Cumulative,
                                true,
                                vec![dp()],
                            ))
                            .finish(),
                    ],
                ),
                ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("scope-b")
                        .version("1.0")
                        .finish(),
                    vec![
                        Metric::build()
                            .name("requests")
                            .unit("1")
                            .data_sum(Sum::new(
                                AggregationTemporality::Cumulative,
                                true,
                                vec![dp()],
                            ))
                            .finish(),
                    ],
                ),
            ],
        )]);

        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut scratch = NumberPointScratch::default();
        let slice = project_number_points_with_masks(
            &mut records,
            None,
            None,
            NumberPointFields::SERIES_HASH,
            &mut scratch,
        )
        .expect("project");

        assert_eq!(slice.row_indices.len(), 3);
        let s0 = (slice.series_hash_lo[0], slice.series_hash_hi[0]);
        let s1 = (slice.series_hash_lo[1], slice.series_hash_hi[1]);
        let s2 = (slice.series_hash_lo[2], slice.series_hash_hi[2]);
        assert_ne!(
            s0, s1,
            "different units must produce distinct series hashes"
        );
        assert_ne!(
            s0, s2,
            "different scopes must produce distinct series hashes"
        );
        assert_ne!(s1, s2);
    }

    fn strip_encoding_metadata(records: &mut OtapArrowRecords) {
        fn strip_col(field: &Field, col: &ArrayRef) -> (Field, ArrayRef) {
            let mut meta = field.metadata().clone();
            let _ = meta.remove(consts::metadata::COLUMN_ENCODING);
            if let DataType::Struct(children) = field.data_type() {
                let sa = col
                    .as_any()
                    .downcast_ref::<StructArray>()
                    .expect("struct col");
                let (fields, cols): (Vec<Field>, Vec<ArrayRef>) = children
                    .iter()
                    .zip(sa.columns())
                    .map(|(f, c)| strip_col(f, c))
                    .unzip();
                let fields: Fields = fields.into();
                let new_col = Arc::new(
                    StructArray::try_new(fields.clone(), cols, sa.nulls().cloned())
                        .expect("struct array"),
                );
                let new_field =
                    Field::new(field.name(), DataType::Struct(fields), field.is_nullable())
                        .with_metadata(meta);
                (new_field, new_col)
            } else {
                (field.clone().with_metadata(meta), Arc::clone(col))
            }
        }

        for pt in [
            ArrowPayloadType::UnivariateMetrics,
            ArrowPayloadType::ResourceAttrs,
            ArrowPayloadType::ScopeAttrs,
            ArrowPayloadType::MetricAttrs,
            ArrowPayloadType::NumberDataPoints,
            ArrowPayloadType::NumberDpAttrs,
            ArrowPayloadType::NumberDpExemplars,
            ArrowPayloadType::NumberDpExemplarAttrs,
            ArrowPayloadType::SummaryDataPoints,
            ArrowPayloadType::HistogramDataPoints,
            ArrowPayloadType::ExpHistogramDataPoints,
        ] {
            let Some(rb) = records.get(pt).cloned() else {
                continue;
            };
            let (fields, cols): (Vec<Field>, Vec<ArrayRef>) = rb
                .schema()
                .fields()
                .iter()
                .zip(rb.columns())
                .map(|(f, c)| strip_col(f, c))
                .unzip();
            let schema = Arc::new(Schema::new_with_metadata(
                fields,
                rb.schema().metadata().clone(),
            ));
            let stripped = RecordBatch::try_new(schema, cols).expect("strip");
            records.set(pt, stripped).expect("set stripped");
        }
    }

    /// Scenario: A transport-encoded two-metric batch has all `COLUMN_ENCODING` field metadata
    /// stripped to match Go OTAP producer output, then goes through selection and row-drop
    /// mutation.
    /// Guarantees: `all_number_point_ids_plain` returns `false`, `select_number_points_plain`
    /// fails closed, `select_number_points` decodes delta IDs before hashing, and
    /// `mutate_number_points` decodes before dropping rows so surviving child attributes match.
    #[test]
    fn metadata_free_encoded_batch_requires_decode_before_select_and_drop() {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("m0")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .attributes(vec![KeyValue::new(
                                        "k",
                                        AnyValue::new_string("v0"),
                                    )])
                                    .value_int(1)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                    Metric::build()
                        .name("m1")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(2_000u64)
                                    .attributes(vec![KeyValue::new(
                                        "k",
                                        AnyValue::new_string("v1"),
                                    )])
                                    .value_int(2)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);
        let mut plain = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut scratch = NumberPointScratch::default();
        let expected = project_number_points_with_masks(
            &mut plain,
            None,
            None,
            NumberPointFields::SERIES_HASH,
            &mut scratch,
        )
        .expect("plain project");

        let mut encoded = plain.clone();
        encoded
            .encode_transport_optimized()
            .expect("transport encode");
        strip_encoding_metadata(&mut encoded);

        assert!(!all_number_point_ids_plain(&encoded));
        assert!(matches!(
            select_number_points_plain(&encoded, None, None, &mut scratch),
            Err(PdataError::UnexpectedRecordBatchState { .. })
        ));

        // `select_number_points` decodes the metadata-free batch and matches plain hashes.
        let mut for_select = encoded.clone();
        let got = project_number_points_with_masks(
            &mut for_select,
            None,
            None,
            NumberPointFields::SERIES_HASH,
            &mut scratch,
        )
        .expect("decode and project");
        assert!(all_number_point_ids_plain(&for_select));
        assert_eq!(got.series_hash_lo, expected.series_hash_lo);
        assert_eq!(got.series_hash_hi, expected.series_hash_hi);

        // `mutate_number_points` decodes before dropping row 0 so row 1 keeps its attribute `v1`.
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![false, true]),
            ..Default::default()
        };
        mutate_number_points(&mut encoded, &plan, &mut pool).expect("decode and mutate");
        assert_eq!(
            encoded
                .get(ArrowPayloadType::NumberDataPoints)
                .expect("dp")
                .num_rows(),
            1
        );
        let attrs = encoded
            .get(ArrowPayloadType::NumberDpAttrs)
            .expect("surviving dp attrs");
        assert_eq!(attrs.num_rows(), 1);
        let vals = crate::arrays::StringArrayAccessor::try_new(
            attrs
                .column_by_name(consts::ATTRIBUTE_STR)
                .expect("str col"),
        )
        .expect("str accessor");
        assert_eq!(vals.str_at(0), Some("v1"));
        let surviving_metrics = encoded
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("surviving metric");
        assert_eq!(surviving_metrics.num_rows(), 1);
        let metric_names = crate::arrays::StringArrayAccessor::try_new(
            surviving_metrics
                .column_by_name(consts::NAME)
                .expect("name col"),
        )
        .expect("name accessor");
        assert_eq!(metric_names.str_at(0), Some("m1"));
    }

    /// Scenario: A five-row batch mixes valid zero values, negative int64 and non-zero f64
    /// values, null timestamps, and a null numeric oneof, plus an explicit non-UTC offset
    /// timezone (`+00:00`) on `start_time_unix_nano`.
    /// Guarantees: `materialize` distinguishes valid zeroes from nulls via `*_valid` masks and
    /// preserves exact bit patterns for negative `i64` and non-zero `f64`, leaves unrequested
    /// validity vectors empty, `mutate_number_points` clears cells where `*_valid` is `false`
    /// while preserving the existing timezone, and invalid validity/value masks return
    /// `PdataError::Format`.
    #[test]
    fn explicit_validity_distinguishes_zero_from_null_and_clears_on_mutate() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");
        let orig_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        let pid_field = orig_dp
            .schema()
            .field_with_name(consts::PARENT_ID)
            .expect("pid")
            .clone();

        let schema = Arc::new(Schema::new(vec![
            pid_field,
            Field::new(
                consts::TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                true,
            ),
            Field::new(
                consts::START_TIME_UNIX_NANO,
                DataType::Timestamp(TimeUnit::Nanosecond, Some("+00:00".into())),
                true,
            ),
            Field::new(consts::INT_VALUE, DataType::Int64, true),
            Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
        ]));
        let dp_rb = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 0, 0, 0, 0])),
                Arc::new(
                    TimestampNanosecondArray::from(vec![
                        Some(0),
                        None,
                        Some(500),
                        Some(600),
                        Some(700),
                    ])
                    .with_timezone(UTC_TIME_ZONE),
                ),
                Arc::new(
                    TimestampNanosecondArray::from(vec![
                        None,
                        Some(0),
                        Some(100),
                        Some(200),
                        Some(300),
                    ])
                    .with_timezone("+00:00"),
                ),
                Arc::new(Int64Array::from(vec![Some(0), None, None, Some(-42), None])),
                Arc::new(Float64Array::from(vec![
                    None,
                    Some(0.0),
                    None,
                    None,
                    Some(-3.25),
                ])),
            ],
        )
        .expect("dp batch");
        records
            .set(ArrowPayloadType::NumberDataPoints, dp_rb)
            .expect("set dp");

        let mut scratch = NumberPointScratch::default();
        let slice = project_number_points_with_masks(
            &mut records,
            None,
            None,
            NumberPointFields::TIME_UNIX_NANO
                | NumberPointFields::START_TIME_UNIX_NANO
                | NumberPointFields::VALUE,
            &mut scratch,
        )
        .expect("project");
        assert_eq!(slice.time_unix_nano, vec![0, 0, 500, 600, 700]);
        assert_eq!(
            slice.time_unix_nano_valid,
            vec![true, false, true, true, true]
        );
        assert_eq!(slice.start_time_unix_nano, vec![0, 0, 100, 200, 300]);
        assert_eq!(
            slice.start_time_unix_nano_valid,
            vec![false, true, true, true, true]
        );
        assert_eq!(slice.value_kind, vec![0, 1, 0, 0, 1]);
        assert_eq!(
            slice.value_bits,
            vec![0, 0, 0, (-42i64) as u64, (-3.25f64).to_bits()]
        );
        assert_eq!(slice.value_valid, vec![true, true, false, true, true]);

        let time_only = project_number_points_with_masks(
            &mut records,
            None,
            None,
            NumberPointFields::TIME_UNIX_NANO,
            &mut scratch,
        )
        .expect("time only");
        assert!(time_only.start_time_unix_nano_valid.is_empty());
        assert!(time_only.value_valid.is_empty());

        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1, 2],
            keep: None,
            start_time_unix_nano: Some(vec![10, 999, 200]),
            start_time_unix_nano_valid: Some(vec![true, false, true]),
            value_kind: Some(vec![99, 1, 0]),
            value_bits: Some(vec![123, 2.5f64.to_bits(), 42]),
            value_valid: Some(vec![false, true, true]),
        };
        let mut out = records.clone();
        mutate_number_points(&mut out, &plan, &mut pool).expect("mutate");
        let out_dp = out.get(ArrowPayloadType::NumberDataPoints).expect("out dp");
        let starts = out_dp
            .column_by_name(consts::START_TIME_UNIX_NANO)
            .expect("start")
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("ts");
        assert_eq!(starts.timezone(), Some("+00:00"));
        assert_eq!(starts.value(0), 10);
        assert!(starts.is_null(1));
        assert_eq!(starts.value(2), 200);

        let ints = out_dp
            .column_by_name(consts::INT_VALUE)
            .expect("int")
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("i64");
        let dbls = out_dp
            .column_by_name(consts::DOUBLE_VALUE)
            .expect("dbl")
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("f64");
        assert!(ints.is_null(0) && dbls.is_null(0));
        assert!(ints.is_null(1) && (dbls.value(1) - 2.5).abs() < f64::EPSILON);
        assert_eq!(ints.value(2), 42);
        assert!(dbls.is_null(2));

        // Validity masks without value payloads or with mismatched lengths fail validation.
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    start_time_unix_nano_valid: Some(vec![true]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    start_time_unix_nano: Some(vec![1]),
                    start_time_unix_nano_valid: Some(vec![true, false]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    value_valid: Some(vec![true]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    value_kind: Some(vec![0]),
                    value_bits: Some(vec![1]),
                    value_valid: Some(vec![true, false]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    value_kind: None,
                    value_bits: Some(vec![1]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
        assert!(matches!(
            mutate_number_points(
                &mut records,
                &NumberPointMutation {
                    row_indices: vec![0],
                    value_kind: Some(vec![0, 1]),
                    value_bits: Some(vec![1]),
                    ..Default::default()
                },
                &mut pool,
            ),
            Err(PdataError::Format { .. })
        ));
    }

    /// Scenario: `mutate_number_points` receives empty plans (both valid and malformed), a plan
    /// targeting a batch without `NumberDataPoints`, and an out-of-bounds drop on a
    /// transport-encoded batch.
    /// Guarantees: Plan-shape validation runs even when `row_indices` is empty, valid empty plans
    /// are no-ops, missing `NumberDataPoints` returns `RecordBatchNotFound`, and validation
    /// errors leave transport-encoded `records` undecoded and unchanged.
    #[test]
    fn mutate_validates_before_decoding_or_mutating_records() {
        let mut records = make_two_dp_batch();
        records
            .encode_transport_optimized()
            .expect("transport encode");
        strip_encoding_metadata(&mut records);
        let orig = records.clone();
        let mut pool = IdBitmapPool::new();

        // Valid empty plan is a no-op and does not decode.
        mutate_number_points(&mut records, &NumberPointMutation::default(), &mut pool)
            .expect("empty no-op");
        assert_eq!(records, orig);
        assert!(!all_number_point_ids_plain(&records));

        // Malformed empty plans fail validation instead of returning Ok.
        for bad_empty in [
            NumberPointMutation {
                keep: Some(vec![false]),
                ..Default::default()
            },
            NumberPointMutation {
                value_kind: Some(vec![]),
                value_bits: None,
                ..Default::default()
            },
            NumberPointMutation {
                value_valid: Some(vec![]),
                ..Default::default()
            },
        ] {
            assert!(matches!(
                mutate_number_points(&mut records, &bad_empty, &mut pool),
                Err(PdataError::Format { .. })
            ));
        }

        // Out-of-bounds drop does not decode or mutate `records`.
        let oob_drop = NumberPointMutation {
            row_indices: vec![99],
            keep: Some(vec![false]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &oob_drop, &mut pool),
            Err(PdataError::Format { .. })
        ));
        assert_eq!(records, orig);
        assert!(!all_number_point_ids_plain(&records));

        // Missing NumberDataPoints fails with RecordBatchNotFound before decoding.
        let _ = records.remove(ArrowPayloadType::NumberDataPoints);
        let missing_dp_orig = records.clone();
        let drop_row0 = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &drop_row0, &mut pool),
            Err(PdataError::RecordBatchNotFound {
                payload_type: ArrowPayloadType::NumberDataPoints,
            })
        ));
        assert_eq!(records, missing_dp_orig);
        assert!(!all_number_point_ids_plain(&records));
    }

    /// Scenario: `mutate_number_points` receives duplicate `row_indices` and also runs
    /// dropped/invalid `start_time_unix_nano` edits against a batch lacking that column.
    /// Guarantees: Duplicate row indices return `PdataError::Format` leaving `records` untouched,
    /// and absent `start_time_unix_nano` columns are not synthesized when no kept row writes a
    /// valid start timestamp.
    #[test]
    fn mutate_rejects_duplicate_row_indices_and_avoids_all_null_start_synthesis() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");
        let orig_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        let mut kept_fields = Vec::new();
        let mut kept_cols = Vec::new();
        for (i, f) in orig_dp.schema().fields().iter().enumerate() {
            if f.name() != consts::START_TIME_UNIX_NANO {
                kept_fields.push(Arc::clone(f));
                kept_cols.push(Arc::clone(orig_dp.column(i)));
            }
        }
        records
            .set(
                ArrowPayloadType::NumberDataPoints,
                RecordBatch::try_new(Arc::new(Schema::new(kept_fields)), kept_cols).expect("dp"),
            )
            .expect("set dp");

        let mut pool = IdBitmapPool::new();
        let orig = records.clone();
        let dup_plan = NumberPointMutation {
            row_indices: vec![0, 0],
            keep: Some(vec![false, true]),
            value_kind: Some(vec![0, 1]),
            value_bits: Some(vec![0, 3.5f64.to_bits()]),
            ..Default::default()
        };
        assert!(matches!(
            mutate_number_points(&mut records, &dup_plan, &mut pool),
            Err(PdataError::Format { .. })
        ));
        assert_eq!(records, orig);

        // Dropping row 0 and writing invalid start_time on row 1 must not synthesize the column.
        let no_start_plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![false, true]),
            start_time_unix_nano: Some(vec![123, 456]),
            start_time_unix_nano_valid: Some(vec![true, false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &no_start_plan, &mut pool).expect("mutate");
        let out_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        assert_eq!(out_dp.num_rows(), 1);
        assert!(
            out_dp
                .column_by_name(consts::START_TIME_UNIX_NANO)
                .is_none()
        );
    }

    /// Scenario: A transport-encoded batch includes a 0-row `NumberDpExemplars` table without
    /// `PLAIN` metadata, and another transport-encoded batch has a 0-row `NumberDataPoints`
    /// table.
    /// Guarantees: Empty batches are skipped by `all_number_point_ids_plain` so
    /// `select_number_points` succeeds after decoding 0-row exemplars, and 0-row datapoint
    /// batches return an empty selection without decoding or failing closed.
    #[test]
    fn empty_batches_do_not_block_plain_check_or_selection() {
        let mut records = make_two_dp_batch();
        let empty_ex_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt32, false),
            Field::new(consts::ID, DataType::UInt32, true),
            Field::new(consts::TIME_UNIX_NANO, timestamp_nanosecond_type(), false),
        ]));
        let empty_ex = RecordBatch::new_empty(empty_ex_schema);
        records
            .set(ArrowPayloadType::NumberDpExemplars, empty_ex)
            .expect("set empty exemplars");
        records
            .encode_transport_optimized()
            .expect("transport encode");
        strip_encoding_metadata(&mut records);

        let mut scratch = NumberPointScratch::default();
        let sel = select_number_points(&mut records, None, None, &mut scratch)
            .expect("select succeeds with 0-row exemplars");
        assert_eq!(sel.selected_count(), 2);
        assert!(all_number_point_ids_plain(sel.records()));

        // A 0-row NumberDataPoints batch short-circuits before plain-ID validation/decoding.
        let mut empty_dp_records = make_two_dp_batch();
        let empty_dp = RecordBatch::new_empty(
            empty_dp_records
                .get(ArrowPayloadType::NumberDataPoints)
                .expect("dp")
                .schema(),
        );
        empty_dp_records
            .set(ArrowPayloadType::NumberDataPoints, empty_dp)
            .expect("set empty dp");
        empty_dp_records
            .encode_transport_optimized()
            .expect("encode");
        strip_encoding_metadata(&mut empty_dp_records);
        assert!(!all_number_point_ids_plain(&empty_dp_records));

        let plain_empty = select_number_points_plain(&empty_dp_records, None, None, &mut scratch)
            .expect("plain empty select");
        assert!(plain_empty.is_empty());
        let decoded_empty = select_number_points(&mut empty_dp_records, None, None, &mut scratch)
            .expect("lazy empty select");
        assert!(decoded_empty.is_empty());
        assert!(!all_number_point_ids_plain(decoded_empty.records()));
    }

    /// Scenario: A `NumberDataPoints` batch lacks the optional `id` column while `NumberDpAttrs`
    /// is present, and a mutation drops one of the two datapoints.
    /// Guarantees: `filter_number_children` removes orphaned `NumberDpAttrs` instead of leaving
    /// them behind when the parent batch has no `id` column.
    #[test]
    fn mutate_drop_removes_child_tables_when_number_points_lacks_id_column() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");
        assert!(records.get(ArrowPayloadType::NumberDpAttrs).is_some());

        let orig_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        let mut fields = Vec::new();
        let mut cols = Vec::new();
        for (i, f) in orig_dp.schema().fields().iter().enumerate() {
            if f.name() != consts::ID {
                fields.push(Arc::clone(f));
                cols.push(Arc::clone(orig_dp.column(i)));
            }
        }
        records
            .set(
                ArrowPayloadType::NumberDataPoints,
                RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).expect("dp without id"),
            )
            .expect("set dp");

        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");
        assert_eq!(
            records
                .get(ArrowPayloadType::NumberDataPoints)
                .expect("dp")
                .num_rows(),
            1
        );
        assert!(records.get(ArrowPayloadType::NumberDpAttrs).is_none());
    }

    /// Scenario: A batch contains a `Sum` metric with one `NumberDataPoint` alongside an
    /// unrelated pre-existing empty `Histogram` metric (zero datapoints) carrying its own
    /// resource, scope, and metric attributes; the `Sum` datapoint is dropped.
    /// Guarantees: Only the metric whose datapoints were dropped is pruned; the untouched
    /// pre-existing empty metric and its attributes are preserved.
    #[test]
    fn mutate_drop_preserves_unrelated_preexisting_empty_metrics() {
        let md = MetricsData::new(vec![
            ResourceMetrics::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("svc", AnyValue::new_string("dropped"))])
                    .finish(),
                vec![ScopeMetrics::new(
                    InstrumentationScope::build().name("scope-drop").finish(),
                    vec![
                        Metric::build()
                            .name("dropped_sum")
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
                    .attributes(vec![KeyValue::new("svc", AnyValue::new_string("empty"))])
                    .finish(),
                vec![ScopeMetrics::new(
                    InstrumentationScope::build()
                        .name("scope-empty")
                        .attributes(vec![KeyValue::new("sk", AnyValue::new_string("keep"))])
                        .finish(),
                    vec![
                        Metric::build()
                            .name("preexisting_empty_hist")
                            .metadata(vec![KeyValue::new("mk", AnyValue::new_string("keep"))])
                            .data_histogram(Histogram::new(
                                AggregationTemporality::Cumulative,
                                vec![],
                            ))
                            .finish(),
                    ],
                )],
            ),
        ]);

        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");

        assert!(records.get(ArrowPayloadType::NumberDataPoints).is_none());
        let metrics_rb = records
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("empty metric preserved");
        assert_eq!(metrics_rb.num_rows(), 1);
        let names = crate::arrays::StringArrayAccessor::try_new(
            metrics_rb.column_by_name(consts::NAME).expect("name col"),
        )
        .expect("name accessor");
        assert_eq!(names.str_at(0), Some("preexisting_empty_hist"));
        assert_eq!(
            records
                .get(ArrowPayloadType::ResourceAttrs)
                .expect("res attrs")
                .num_rows(),
            1
        );
        assert_eq!(
            records
                .get(ArrowPayloadType::ScopeAttrs)
                .expect("scope attrs")
                .num_rows(),
            1
        );
        assert_eq!(
            records
                .get(ArrowPayloadType::MetricAttrs)
                .expect("metric attrs")
                .num_rows(),
            1
        );
    }

    /// Scenario: Metric 0 has valid `resource`/`scope` structs with ID 0, while Metric 1 has
    /// null `resource`/`scope` structs whose underlying child `id` buffers still contain `0`;
    /// Metric 0's datapoint is dropped.
    /// Guarantees: `prune_empty_metrics` masks child `id` values with the outer `StructArray`
    /// null buffer and removes orphaned `ResourceAttrs` and `ScopeAttrs`, and also removes them
    /// when `resource`/`scope` columns are absent.
    #[test]
    fn mutate_prune_respects_outer_struct_nulls_and_absent_resource_scope() {
        use crate::schema::FieldExt;
        use arrow::array::UInt8Array;

        let id_field = Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding();
        let res_fields: Fields = vec![id_field.clone()].into();
        let scope_fields: Fields = vec![id_field.clone()].into();
        let struct_nulls = NullBuffer::from(vec![true, false]);
        let res_struct = StructArray::try_new(
            res_fields.clone(),
            vec![Arc::new(UInt16Array::from(vec![0u16, 0])) as ArrayRef],
            Some(struct_nulls.clone()),
        )
        .expect("res struct");
        let scope_struct = StructArray::try_new(
            scope_fields.clone(),
            vec![Arc::new(UInt16Array::from(vec![0u16, 0])) as ArrayRef],
            Some(struct_nulls),
        )
        .expect("scope struct");

        let metrics_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
                Field::new(consts::NAME, DataType::Utf8, false),
                Field::new(consts::RESOURCE, DataType::Struct(res_fields), true),
                Field::new(consts::SCOPE, DataType::Struct(scope_fields), true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1])),
                Arc::new(UInt8Array::from(vec![
                    crate::otlp::metrics::MetricType::Sum as u8,
                    crate::otlp::metrics::MetricType::Sum as u8,
                ])),
                Arc::new(arrow::array::StringArray::from(vec!["m0", "m1"])),
                Arc::new(res_struct),
                Arc::new(scope_struct),
            ],
        )
        .expect("metrics rb");

        let dp_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
            ],
        )
        .expect("dp rb");

        let attr_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16])),
                Arc::new(arrow::array::StringArray::from(vec!["k"])),
                Arc::new(UInt8Array::from(vec![
                    crate::otlp::attributes::AttributeValueType::Str as u8,
                ])),
                Arc::new(arrow::array::StringArray::from(vec!["drop"])),
            ],
        )
        .expect("attr rb");

        let mut records = OtapArrowRecords::Metrics(crate::otap::Metrics::default());
        records
            .set(ArrowPayloadType::UnivariateMetrics, metrics_rb)
            .expect("set metrics");
        records
            .set(ArrowPayloadType::NumberDataPoints, dp_rb)
            .expect("set dp");
        records
            .set(ArrowPayloadType::ResourceAttrs, attr_rb.clone())
            .expect("set res attrs");
        records
            .set(ArrowPayloadType::ScopeAttrs, attr_rb.clone())
            .expect("set scope attrs");

        let mut pool = IdBitmapPool::new();
        let drop_m0 = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &drop_m0, &mut pool).expect("mutate");
        assert_eq!(
            records
                .get(ArrowPayloadType::UnivariateMetrics)
                .expect("m1 survives")
                .num_rows(),
            1
        );
        assert!(records.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(records.get(ArrowPayloadType::ScopeAttrs).is_none());

        // Also verify absent resource/scope columns on UnivariateMetrics remove orphaned attr tables.
        let m_no_structs = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::METRIC_TYPE, DataType::UInt8, false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1])),
                Arc::new(UInt8Array::from(vec![
                    crate::otlp::metrics::MetricType::Sum as u8,
                    crate::otlp::metrics::MetricType::Sum as u8,
                ])),
                Arc::new(arrow::array::StringArray::from(vec!["m0", "m1"])),
            ],
        )
        .expect("metrics without structs");
        let dp_rb2 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1])),
                Arc::new(Int64Array::from(vec![Some(1), Some(2)])),
            ],
        )
        .expect("dp2");
        let mut records2 = OtapArrowRecords::Metrics(crate::otap::Metrics::default());
        records2
            .set(ArrowPayloadType::UnivariateMetrics, m_no_structs)
            .expect("set m");
        records2
            .set(ArrowPayloadType::NumberDataPoints, dp_rb2)
            .expect("set dp2");
        records2
            .set(ArrowPayloadType::ResourceAttrs, attr_rb.clone())
            .expect("set res");
        records2
            .set(ArrowPayloadType::ScopeAttrs, attr_rb)
            .expect("set scope");
        mutate_number_points(&mut records2, &drop_m0, &mut pool).expect("mutate2");
        assert!(records2.get(ArrowPayloadType::ResourceAttrs).is_none());
        assert!(records2.get(ArrowPayloadType::ScopeAttrs).is_none());
    }

    /// Scenario: A `NumberDataPoints` batch carries a `flags` column with `NoRecordedValueMask`
    /// set on row 0 (alongside another flag bit) and unset on row 1; row 0 is updated with a
    /// concrete value, then row 1 is updated while `NoRecordedValueMask` is absent.
    /// Guarantees: `NumberPointSelection::flags()` borrows the flags column directly, writing a
    /// value clears `NoRecordedValueMask` while preserving other bits and untouched rows, and
    /// writing to rows without `NoRecordedValueMask` shares the `flags` column via `Arc::ptr_eq`.
    #[test]
    fn flags_accessor_and_lazy_clear_of_no_recorded_value_mask() {
        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");

        let orig_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        let mut fields: Vec<Arc<Field>> = orig_dp.schema().fields().iter().cloned().collect();
        let mut cols: Vec<ArrayRef> = orig_dp.columns().to_vec();
        if let Some(pos) = fields.iter().position(|f| f.name() == consts::FLAGS) {
            cols[pos] = Arc::new(UInt32Array::from(vec![
                Some(NO_RECORDED_VALUE_MASK | 0b10),
                Some(0),
            ]));
        } else {
            fields.push(Arc::new(Field::new(consts::FLAGS, DataType::UInt32, true)));
            cols.push(Arc::new(UInt32Array::from(vec![
                Some(NO_RECORDED_VALUE_MASK | 0b10),
                Some(0),
            ])));
        }
        records
            .set(
                ArrowPayloadType::NumberDataPoints,
                RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).expect("dp with flags"),
            )
            .expect("set dp");

        let mut scratch = NumberPointScratch::default();
        let sel = select_number_points_plain(&records, None, None, &mut scratch).expect("select");
        let flags_col = sel.flags().expect("flags").expect("flags col");
        assert_eq!(flags_col.value(0), NO_RECORDED_VALUE_MASK | 0b10);
        assert_eq!(flags_col.value(1), 0);

        let mut pool = IdBitmapPool::new();
        let write_row0 = NumberPointMutation {
            row_indices: vec![0],
            value_kind: Some(vec![0]),
            value_bits: Some(vec![7]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &write_row0, &mut pool).expect("mutate row 0");
        let flags_after = records
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("dp")
            .column_by_name(consts::FLAGS)
            .expect("flags")
            .clone();
        let flags_u32 = flags_after
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("u32");
        assert_eq!(flags_u32.value(0), 0b10);
        assert_eq!(flags_u32.value(1), 0);

        // Mutating row 1 (which has no NoRecordedValueMask bit) shares the flags Arc without copying.
        let write_row1 = NumberPointMutation {
            row_indices: vec![1],
            value_kind: Some(vec![0]),
            value_bits: Some(vec![99]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &write_row1, &mut pool).expect("mutate row 1");
        let flags_after2 = records
            .get(ArrowPayloadType::NumberDataPoints)
            .expect("dp")
            .column_by_name(consts::FLAGS)
            .expect("flags");
        assert!(Arc::ptr_eq(&flags_after, flags_after2));
    }

    /// Scenario: A two-metric batch is filtered with `metric_mask` alone, combined with
    /// `dp_mask`, nullable masks with `true` underlying bits, reused `NumberPointScratch`,
    /// mismatched `metric_mask`, trivially-empty masks on a transport-encoded batch, and
    /// missing `UnivariateMetrics`/`NumberDataPoints` batches.
    /// Guarantees: `metric_mask` and `dp_mask` intersect accurately while treating nulls as
    /// false, `NumberPointScratch::clear_slots` prevents stale metric IDs from leaking across
    /// calls, aligned `compute_series_hashes` matches materialized hashes and nulls excluded
    /// parents, trivially-empty masks skip decoding, and missing batches return empty
    /// selections with `None` column accessors and `EMPTY` field projection.
    #[test]
    fn metric_mask_nullable_masks_scratch_reuse_and_missing_tables() {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::default(),
            vec![ScopeMetrics::new(
                InstrumentationScope::default(),
                vec![
                    Metric::build()
                        .name("m0")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .value_int(10)
                                    .finish(),
                                NumberDataPoint::build()
                                    .time_unix_nano(2_000u64)
                                    .value_int(20)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                    Metric::build()
                        .name("m1")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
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
        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut scratch = NumberPointScratch::default();

        // Baseline unmasked hashes for all 3 datapoints.
        let all_slice = project_number_points_with_masks(
            &mut records,
            None,
            None,
            NumberPointFields::SERIES_HASH,
            &mut scratch,
        )
        .expect("project all");
        assert_eq!(all_slice.row_indices, vec![0, 1, 2]);

        // Select metric 0, then reuse the same scratch to select only metric 1 (proves clear_slots).
        let only_m0 = BooleanArray::from(vec![true, false]);
        let sel_m0 =
            select_number_points_plain(&records, Some(&only_m0), None, &mut scratch).expect("m0");
        assert_eq!(
            sel_m0.selected_row_indices().collect::<Vec<_>>(),
            vec![0, 1]
        );

        let only_m1 = BooleanArray::from(vec![false, true]);
        let sel_m1 =
            select_number_points_plain(&records, Some(&only_m1), None, &mut scratch).expect("m1");
        assert_eq!(sel_m1.selected_row_indices().collect::<Vec<_>>(), vec![2]);
        let m1_hashes = sel_m1
            .compute_series_hashes(&mut scratch)
            .expect("m1 hashes");
        assert!(m1_hashes.is_null(0) && m1_hashes.is_null(1) && m1_hashes.is_valid(2));
        let m1_slice = sel_m1
            .materialize(NumberPointFields::SERIES_HASH, &mut scratch)
            .expect("m1 mat");
        assert_eq!(m1_slice.row_indices, vec![2]);
        assert_eq!(m1_slice.series_hash_lo[0], all_slice.series_hash_lo[2]);
        assert_eq!(m1_slice.series_hash_hi[0], all_slice.series_hash_hi[2]);
        let mut expected = [0u8; 16];
        expected[0..8].copy_from_slice(&all_slice.series_hash_lo[2].to_le_bytes());
        expected[8..16].copy_from_slice(&all_slice.series_hash_hi[2].to_le_bytes());
        assert_eq!(m1_hashes.value(2), &expected);

        // Nullable masks with underlying true bits under null slots must treat nulls as false.
        let nullable_metric_mask = BooleanArray::new(
            BooleanBuffer::from(vec![true, true]),
            Some(NullBuffer::from(vec![true, false])),
        );
        let nullable_dp_mask = BooleanArray::new(
            BooleanBuffer::from(vec![true, true, true]),
            Some(NullBuffer::from(vec![false, true, true])),
        );
        let combined = select_number_points_plain(
            &records,
            Some(&nullable_metric_mask),
            Some(&nullable_dp_mask),
            &mut scratch,
        )
        .expect("combined nullable");
        assert_eq!(combined.selected_row_indices().collect::<Vec<_>>(), vec![1]);
        let empty_fields = combined
            .materialize(NumberPointFields::EMPTY, &mut scratch)
            .expect("empty fields");
        assert_eq!(empty_fields.row_indices, vec![1]);
        assert!(empty_fields.series_hash_lo.is_empty());
        assert!(empty_fields.time_unix_nano.is_empty());
        assert!(empty_fields.value_bits.is_empty());

        // Mismatched metric_mask length returns Format error.
        let bad_metric_mask = BooleanArray::from(vec![true]);
        assert!(matches!(
            select_number_points_plain(&records, Some(&bad_metric_mask), None, &mut scratch),
            Err(PdataError::Format { .. })
        ));

        // Trivially-empty metric_mask on a transport-encoded batch skips decoding.
        let mut encoded = records.clone();
        encoded.encode_transport_optimized().expect("encode");
        strip_encoding_metadata(&mut encoded);
        let all_false_m = BooleanArray::from(vec![false, false]);
        let trivial = select_number_points(&mut encoded, Some(&all_false_m), None, &mut scratch)
            .expect("trivial");
        assert!(trivial.is_empty());
        assert!(!all_number_point_ids_plain(trivial.records()));

        // Missing UnivariateMetrics and missing NumberDataPoints return empty selections.
        let mut no_metrics = records.clone();
        let _ = no_metrics.remove(ArrowPayloadType::UnivariateMetrics);
        let sel_no_m =
            select_number_points(&mut no_metrics, None, None, &mut scratch).expect("no metrics");
        assert!(sel_no_m.is_empty());
        assert!(sel_no_m.dp_batch().is_some());

        let mut no_dps = records;
        let _ = no_dps.remove(ArrowPayloadType::NumberDataPoints);
        let sel_no_dp = select_number_points(&mut no_dps, None, None, &mut scratch).expect("no dp");
        assert!(sel_no_dp.is_empty());
        assert!(sel_no_dp.dp_batch().is_none());
        assert!(sel_no_dp.parent_ids().expect("pids").is_none());
        assert!(sel_no_dp.time_unix_nano().expect("t").is_none());
        assert!(sel_no_dp.start_time_unix_nano().expect("s").is_none());
        assert!(sel_no_dp.int_value().expect("i").is_none());
        assert!(sel_no_dp.double_value().expect("d").is_none());
        assert!(sel_no_dp.flags().expect("f").is_none());
        assert_eq!(
            sel_no_dp
                .compute_series_hashes(&mut scratch)
                .expect("hashes")
                .len(),
            0
        );
        assert_eq!(
            sel_no_dp
                .materialize(NumberPointFields::SERIES_HASH, &mut scratch)
                .expect("mat"),
            NumberPointSlice::default()
        );
    }

    /// Scenario: A two-point metric with exemplars and exemplar attributes drops row 0 while
    /// keeping row 1; a second batch drops the only exemplar-bearing point while a sibling point
    /// survives; a third drops a metric that shares resource/scope attributes with a survivor.
    /// Guarantees: `filter_number_children` retains only row 1's exemplar and `"ex-keep"`
    /// attribute, removes `NumberDpExemplars`/`NumberDpExemplarAttrs` when surviving points have
    /// no exemplars, and preserves shared `ResourceAttrs`/`ScopeAttrs` via the fast path.
    #[test]
    fn mutate_partial_exemplar_cascade_and_shared_parent_fast_path() {
        let md = MetricsData::new(vec![ResourceMetrics::new(
            Resource::build()
                .attributes(vec![KeyValue::new("svc", AnyValue::new_string("shared"))])
                .finish(),
            vec![ScopeMetrics::new(
                InstrumentationScope::build()
                    .name("shared-scope")
                    .attributes(vec![KeyValue::new("sk", AnyValue::new_string("shared-s"))])
                    .finish(),
                vec![
                    Metric::build()
                        .name("m_ex")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(1_000u64)
                                    .value_int(1)
                                    .exemplars(vec![
                                        Exemplar::build()
                                            .time_unix_nano(1_000u64)
                                            .value_int(1)
                                            .filtered_attributes(vec![KeyValue::new(
                                                "ek",
                                                AnyValue::new_string("ex-drop"),
                                            )])
                                            .finish(),
                                    ])
                                    .finish(),
                                NumberDataPoint::build()
                                    .time_unix_nano(2_000u64)
                                    .value_int(2)
                                    .exemplars(vec![
                                        Exemplar::build()
                                            .time_unix_nano(2_000u64)
                                            .value_int(2)
                                            .filtered_attributes(vec![KeyValue::new(
                                                "ek",
                                                AnyValue::new_string("ex-keep"),
                                            )])
                                            .finish(),
                                    ])
                                    .finish(),
                            ],
                        ))
                        .finish(),
                    Metric::build()
                        .name("m_keep")
                        .data_sum(Sum::new(
                            AggregationTemporality::Cumulative,
                            true,
                            vec![
                                NumberDataPoint::build()
                                    .time_unix_nano(3_000u64)
                                    .value_int(3)
                                    .finish(),
                            ],
                        ))
                        .finish(),
                ],
            )],
        )]);

        let mut records = otlp_to_otap(&OtlpProtoMessage::Metrics(md));
        let mut pool = IdBitmapPool::new();

        // Step 1: drop row 0, keeping row 1 (with "ex-keep") and row 2 (m_keep).
        let drop_row0 = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &drop_row0, &mut pool).expect("drop row 0");
        assert_eq!(
            records
                .get(ArrowPayloadType::NumberDpExemplars)
                .expect("kept exemplar")
                .num_rows(),
            1
        );
        let ex_attrs = records
            .get(ArrowPayloadType::NumberDpExemplarAttrs)
            .expect("kept exemplar attrs");
        assert_eq!(ex_attrs.num_rows(), 1);
        let ex_vals = crate::arrays::StringArrayAccessor::try_new(
            ex_attrs.column_by_name(consts::ATTRIBUTE_STR).expect("str"),
        )
        .expect("str acc");
        assert_eq!(ex_vals.str_at(0), Some("ex-keep"));

        // Step 2: drop the remaining point of m_ex (now row 0); m_keep survives with no exemplars
        // and shares ResourceAttrs/ScopeAttrs (kept == rb.num_rows() fast path).
        mutate_number_points(&mut records, &drop_row0, &mut pool).expect("drop m_ex last row");
        assert!(records.get(ArrowPayloadType::NumberDpExemplars).is_none());
        assert!(
            records
                .get(ArrowPayloadType::NumberDpExemplarAttrs)
                .is_none()
        );
        assert_eq!(
            records
                .get(ArrowPayloadType::UnivariateMetrics)
                .expect("m_keep")
                .num_rows(),
            1
        );
        assert_eq!(
            records
                .get(ArrowPayloadType::ResourceAttrs)
                .expect("shared res attrs")
                .num_rows(),
            1
        );
        assert_eq!(
            records
                .get(ArrowPayloadType::ScopeAttrs)
                .expect("shared scope attrs")
                .num_rows(),
            1
        );
    }

    /// Scenario: An all-plain batch containing `UnivariateMetrics` (`resource.id`, `scope.id`),
    /// `NumberDataPoints`, `SummaryDataPoints`, and `ExpHistogramDataPoints` has `COLUMN_ENCODING`
    /// stripped from one nested or sibling ID column at a time, and then drops its
    /// `NumberDataPoints` row.
    /// Guarantees: `all_number_point_ids_plain` returns `false` for each individually unplain
    /// column (`resource.id`, `scope.id`, and sibling `parent_id`s), and `mutate_number_points`
    /// preserves surviving `SummaryDataPoints`/`ExpHistogramDataPoints` metrics (and succeeds
    /// when `UnivariateMetrics` is absent).
    #[test]
    fn plain_check_nested_and_sibling_columns_and_summary_exp_hist_retention() {
        use crate::otap::OtapBatchStore;
        use crate::record_batch;

        let base: OtapArrowRecords = crate::otap::testing::metrics!(
            (
                UnivariateMetrics,
                ("id", UInt16, vec![0u16, 1, 2]),
                ("resource.id", UInt16, vec![0u16, 1, 2]),
                ("scope.id", UInt16, vec![0u16, 1, 2]),
            ),
            (NumberDataPoints, ("parent_id", UInt16, vec![0u16])),
            (SummaryDataPoints, ("parent_id", UInt16, vec![1u16])),
            (ExpHistogramDataPoints, ("parent_id", UInt16, vec![2u16])),
        )
        .into();
        assert!(all_number_point_ids_plain(&base));

        // Strip PLAIN from one struct subfield or sibling parent_id at a time.
        for (pt, target_col, nested_id) in [
            (ArrowPayloadType::UnivariateMetrics, consts::RESOURCE, true),
            (ArrowPayloadType::UnivariateMetrics, consts::SCOPE, true),
            (ArrowPayloadType::NumberDataPoints, consts::PARENT_ID, false),
            (
                ArrowPayloadType::SummaryDataPoints,
                consts::PARENT_ID,
                false,
            ),
            (
                ArrowPayloadType::ExpHistogramDataPoints,
                consts::PARENT_ID,
                false,
            ),
        ] {
            let mut probe = base.clone();
            let rb = probe.get(pt).expect("pt").clone();
            let (fields, cols): (Vec<Field>, Vec<ArrayRef>) = rb
                .schema()
                .fields()
                .iter()
                .zip(rb.columns())
                .map(|(f, c)| {
                    if f.name() != target_col {
                        return (f.as_ref().clone(), Arc::clone(c));
                    }
                    if nested_id {
                        let sa = c
                            .as_any()
                            .downcast_ref::<StructArray>()
                            .expect("struct col");
                        let child_fields: Fields = sa
                            .fields()
                            .iter()
                            .map(|cf| {
                                let mut m = cf.metadata().clone();
                                if cf.name() == consts::ID {
                                    let _ = m.remove(consts::metadata::COLUMN_ENCODING);
                                }
                                cf.as_ref().clone().with_metadata(m)
                            })
                            .collect::<Vec<_>>()
                            .into();
                        let new_sa = Arc::new(
                            StructArray::try_new(
                                child_fields.clone(),
                                sa.columns().to_vec(),
                                sa.nulls().cloned(),
                            )
                            .expect("sa"),
                        ) as ArrayRef;
                        (
                            Field::new(f.name(), DataType::Struct(child_fields), f.is_nullable())
                                .with_metadata(f.metadata().clone()),
                            new_sa,
                        )
                    } else {
                        let mut m = f.metadata().clone();
                        let _ = m.remove(consts::metadata::COLUMN_ENCODING);
                        (f.as_ref().clone().with_metadata(m), Arc::clone(c))
                    }
                })
                .unzip();
            let stripped = RecordBatch::try_new(
                Arc::new(Schema::new_with_metadata(
                    fields,
                    rb.schema().metadata().clone(),
                )),
                cols,
            )
            .expect("stripped");
            probe.set(pt, stripped).expect("set stripped");
            assert!(
                !all_number_point_ids_plain(&probe),
                "expected non-plain for {pt:?}.{target_col}"
            );
        }

        let mut records = base.clone();
        let mut pool = IdBitmapPool::new();
        let drop_all = NumberPointMutation {
            row_indices: vec![0],
            keep: Some(vec![false]),
            ..Default::default()
        };
        mutate_number_points(&mut records, &drop_all, &mut pool).expect("drop number point");
        assert!(records.get(ArrowPayloadType::NumberDataPoints).is_none());
        let metrics_rb = records
            .get(ArrowPayloadType::UnivariateMetrics)
            .expect("summary and exp_hist survive");
        assert_eq!(metrics_rb.num_rows(), 2);
        let surviving_ids = get_u16_array(metrics_rb, consts::ID).expect("ids");
        assert_eq!(surviving_ids.values().as_ref(), &[1u16, 2u16]);

        // Dropping when UnivariateMetrics is absent still succeeds cleanly.
        let mut orphan_dps = base;
        let _ = orphan_dps.remove(ArrowPayloadType::UnivariateMetrics);
        mutate_number_points(&mut orphan_dps, &drop_all, &mut pool).expect("drop without metrics");
        assert!(orphan_dps.get(ArrowPayloadType::NumberDataPoints).is_none());
    }

    /// Scenario: A double-only `NumberDataPoints` batch (absent `int_value`, non-nullable
    /// `double_value` and `start_time_unix_nano` with `None` timezone) switches row 0 from
    /// double to negative int64, clears row 1's non-null double and start timestamp, and keeps
    /// all rows via `keep: Some([true, true, true])`.
    /// Guarantees: `int_value` is synthesized with exact values/nulls, `double_value` and
    /// `start_time_unix_nano` are promoted from `nullable: false` to `nullable: true` with row
    /// 0/1 cleared and `None` timezone preserved, and untouched `parent_id` shares its `Arc`.
    #[test]
    fn mutate_double_to_int_synthesis_non_nullable_promotion_and_none_tz() {
        use crate::schema::FieldExt;

        let mut records = make_two_dp_batch();
        ensure_plain_number_point_ids(&mut records).expect("plain");

        let pid_arr: ArrayRef = Arc::new(UInt16Array::from(vec![0u16, 0, 0]));
        let dp_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(
                    consts::START_TIME_UNIX_NANO,
                    DataType::Timestamp(TimeUnit::Nanosecond, None),
                    false,
                ),
                Field::new(consts::DOUBLE_VALUE, DataType::Float64, false),
            ])),
            vec![
                Arc::clone(&pid_arr),
                Arc::new(TimestampNanosecondArray::from(vec![100, 200, 300])),
                Arc::new(Float64Array::from(vec![1.5, 2.5, 3.5])),
            ],
        )
        .expect("double-only dp");
        records
            .set(ArrowPayloadType::NumberDataPoints, dp_rb)
            .expect("set dp");

        let mut pool = IdBitmapPool::new();
        let plan = NumberPointMutation {
            row_indices: vec![0, 1],
            keep: Some(vec![true, true]),
            start_time_unix_nano: Some(vec![111, 999]),
            start_time_unix_nano_valid: Some(vec![true, false]),
            value_kind: Some(vec![0, 1]),
            value_bits: Some(vec![(-7i64) as u64, 0]),
            value_valid: Some(vec![true, false]),
        };
        mutate_number_points(&mut records, &plan, &mut pool).expect("mutate");

        let out_dp = records.get(ArrowPayloadType::NumberDataPoints).expect("dp");
        assert!(Arc::ptr_eq(
            &pid_arr,
            out_dp.column_by_name(consts::PARENT_ID).expect("pid"),
        ));

        let start_field = out_dp
            .schema_ref()
            .field_with_name(consts::START_TIME_UNIX_NANO)
            .expect("start field");
        assert!(start_field.is_nullable());
        let starts = get_timestamp_nanosecond_array_opt(out_dp, consts::START_TIME_UNIX_NANO)
            .expect("start col")
            .expect("some start");
        assert_eq!(starts.timezone(), None);
        assert_eq!(starts.value(0), 111);
        assert!(starts.is_null(1));
        assert_eq!(starts.value(2), 300);

        let dbl_field = out_dp
            .schema_ref()
            .field_with_name(consts::DOUBLE_VALUE)
            .expect("dbl field");
        assert!(dbl_field.is_nullable());
        let dbls = get_f64_array_opt(out_dp, consts::DOUBLE_VALUE)
            .expect("dbl col")
            .expect("some dbl");
        assert!(dbls.is_null(0));
        assert!(dbls.is_null(1));
        assert!((dbls.value(2) - 3.5).abs() < f64::EPSILON);

        let ints = get_i64_array_opt(out_dp, consts::INT_VALUE)
            .expect("int col")
            .expect("synthesized int_value");
        assert_eq!(ints.value(0), -7);
        assert!(ints.is_null(1));
        assert!(ints.is_null(2));
    }
}
