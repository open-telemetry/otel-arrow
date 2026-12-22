// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Batch enrichment: read resource attributes, look up records, and write the
//! selected record fields back as resource attributes.
//!
//! The batch is changed at most once, at the very end, by replacing the
//! resource attributes record batch. An error, or a batch where nothing is
//! written, leaves the batch untouched.

use super::config::{ConflictPolicy, Plan};
use super::metrics::EnrichStats;
use arrow::array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float64Array, Int64Array, RecordBatch, StringArray,
    StructArray, UInt8Array, UInt16Array,
};
use arrow::datatypes::{DataType, UInt16Type};
use datafusion::logical_expr::ColumnarValue;
use otel_arrow_dfe_engine::capability::metadata::{EnrichmentValue, KeyScalar, Scalar};
use otel_arrow_dfe_engine::shared::capability::metadata::metadata_lookup::MetadataLookup;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    ByteArrayAccessor, Int64ArrayAccessor, NullableArrayAccessor, StringArrayAccessor,
};
use otel_arrow_dfe_pdata::error::{Error, Result};
use otel_arrow_dfe_pdata::otap::transform::upsert_attributes::{
    AttributeUpsert, EMPTY_U16_ATTRS_RECORD_BATCH, upsert_attributes,
};
use otel_arrow_dfe_pdata::otap::transform::{
    materialize_parent_id_for_attributes, remove_delta_encoding_from_column,
};
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;
use std::collections::HashMap;
use std::sync::Arc;

fn bad_batch(reason: &str) -> Error {
    Error::UnexpectedRecordBatchState {
        reason: format!("resource_enricher: {reason}"),
    }
}

/// One write to apply: `value` for resource `resource_id`. `update` is true
/// when the destination attribute already exists on that resource.
struct PendingWrite<'s> {
    resource_id: u16,
    value: &'s Scalar,
    update: bool,
}

/// Enriches the resources in `records` and returns the batch's counts.
pub(super) fn enrich(
    records: &mut OtapArrowRecords,
    plan: &Plan,
    lookup: &dyn MetadataLookup,
) -> Result<EnrichStats> {
    let mut stats = EnrichStats::default();
    let Some(root) = records.get(records.root_payload_type()) else {
        return Ok(stats);
    };
    let resource_ids = distinct_resource_ids(root)?;
    if resource_ids.is_empty() {
        return Ok(stats);
    }
    let attrs = records
        .get(ArrowPayloadType::ResourceAttrs)
        .map(materialize_parent_id_for_attributes::<u16>)
        .transpose()?;
    let scan = Scan::new(plan, &resource_ids, attrs.as_ref())?;

    let snapshot = lookup.snapshot();
    let mut pending: Vec<Vec<PendingWrite<'_>>> = plan.writes.iter().map(|_| Vec::new()).collect();
    let mut key = Vec::with_capacity(super::config::MAX_SOURCES_PER_RULE);
    for (slot, &resource_id) in resource_ids.iter().enumerate() {
        let Some(rule) = plan
            .rules
            .iter()
            .find(|rule| rule.iter().all(|&s| scan.value(slot, s).is_some()))
        else {
            stats.no_rule += 1;
            continue;
        };
        key.clear();
        for &s in rule {
            if let Some(value) = scan.value(slot, s) {
                key.push((plan.source_names[s].as_str(), value));
            }
        }
        let Some(record) = lookup.lookup(&snapshot, &key) else {
            stats.miss += 1;
            continue;
        };
        stats.hit += 1;

        for (w, write) in plan.writes.iter().enumerate() {
            // v1 writes scalars only; arrays and absent fields are skipped.
            let Some(EnrichmentValue::Scalar(value)) = record.get(&write.from) else {
                continue;
            };
            let exists = scan.has_destination(slot, w);
            match (exists, plan.conflict_policy) {
                (false, _) => stats.written += 1,
                (true, ConflictPolicy::KeepExisting) => {
                    stats.kept += 1;
                    continue;
                }
                (true, ConflictPolicy::Overwrite) => stats.overwritten += 1,
            }
            pending[w].push(PendingWrite {
                resource_id,
                value,
                update: exists,
            });
        }
    }

    if stats.changes_batch() {
        let base = attrs.as_ref().unwrap_or(&EMPTY_U16_ATTRS_RECORD_BATCH);
        let new_attrs = apply_writes(base, plan, &pending)?;
        records.set(ArrowPayloadType::ResourceAttrs, new_attrs)?;
    }
    Ok(stats)
}

/// Returns the distinct, non-null resource IDs of the root batch, decoding
/// delta-encoded IDs.
fn distinct_resource_ids(root: &RecordBatch) -> Result<Vec<u16>> {
    let Some(resource) = root.column_by_name(consts::RESOURCE) else {
        return Ok(Vec::new());
    };
    let resource = resource
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| bad_batch("resource column is not a struct"))?;
    let Some(ids) = resource.column_by_name(consts::ID) else {
        return Ok(Vec::new());
    };
    let ids = ids
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| bad_batch("resource.id column is not UInt16"))?;

    let decoded;
    let ids = if resource_id_is_delta_encoded(root) {
        decoded = remove_delta_encoding_from_column(ids);
        &decoded
    } else {
        ids
    };
    let mut distinct: Vec<u16> = (0..ids.len())
        .filter(|&row| resource.is_valid(row) && ids.is_valid(row))
        .map(|row| ids.value(row))
        .collect();
    distinct.sort_unstable();
    distinct.dedup();
    Ok(distinct)
}

/// Same rule as the transport-encoding code in `pdata`: a missing encoding
/// tag means the column is encoded (the Go exporter never adds the tag).
fn resource_id_is_delta_encoded(root: &RecordBatch) -> bool {
    let schema = root.schema();
    let Ok(resource) = schema.field_with_name(consts::RESOURCE) else {
        return false;
    };
    let DataType::Struct(fields) = resource.data_type() else {
        return false;
    };
    let Some((_, id)) = fields.find(consts::ID) else {
        return false;
    };
    id.metadata()
        .get(consts::metadata::COLUMN_ENCODING)
        .is_none_or(|encoding| encoding != consts::metadata::encodings::PLAIN)
}

/// Typed value columns of a resource attributes batch.
struct AttrValues<'b> {
    types: &'b UInt8Array,
    str: Option<StringArrayAccessor<'b>>,
    int: Option<Int64ArrayAccessor<'b>>,
    bool: Option<&'b BooleanArray>,
    bytes: Option<ByteArrayAccessor<'b>>,
}

impl<'b> AttrValues<'b> {
    fn new(attrs: &'b RecordBatch) -> Result<Self> {
        let types = attrs
            .column_by_name(consts::ATTRIBUTE_TYPE)
            .and_then(|c| c.as_any().downcast_ref::<UInt8Array>())
            .ok_or_else(|| bad_batch("resource attributes type column missing or not UInt8"))?;
        Ok(Self {
            types,
            str: attrs
                .column_by_name(consts::ATTRIBUTE_STR)
                .map(StringArrayAccessor::try_new)
                .transpose()?,
            int: attrs
                .column_by_name(consts::ATTRIBUTE_INT)
                .map(Int64ArrayAccessor::try_new)
                .transpose()?,
            bool: attrs
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .and_then(|c| c.as_any().downcast_ref::<BooleanArray>()),
            bytes: attrs
                .column_by_name(consts::ATTRIBUTE_BYTES)
                .map(ByteArrayAccessor::try_new)
                .transpose()?,
        })
    }

    /// The value at `row` as a key value, or `None` if its type cannot be a
    /// key (double, array, map, empty). Missing or null string, int, and
    /// bytes cells mean the type's default value, as in the OTLP decoder.
    fn key_scalar(&self, row: usize) -> Option<KeyScalar<'b>> {
        if self.types.is_null(row) {
            return None;
        }
        match AttributeValueType::try_from(self.types.value(row)).ok()? {
            AttributeValueType::Str => Some(KeyScalar::Str(
                self.str.as_ref().and_then(|a| a.str_at(row)).unwrap_or(""),
            )),
            AttributeValueType::Int => Some(KeyScalar::Int(
                self.int.as_ref().and_then(|a| a.value_at(row)).unwrap_or(0),
            )),
            AttributeValueType::Bool => self
                .bool
                .filter(|a| a.is_valid(row))
                .map(|a| KeyScalar::Bool(a.value(row))),
            AttributeValueType::Bytes => Some(KeyScalar::Bytes(
                self.bytes
                    .as_ref()
                    .and_then(|a| a.slice_at(row))
                    .unwrap_or(&[]),
            )),
            AttributeValueType::Double
            | AttributeValueType::Slice
            | AttributeValueType::Map
            | AttributeValueType::Empty => None,
        }
    }
}

/// What the resource attributes say about each resource, from one pass over
/// the batch.
struct Scan<'b> {
    n_sources: usize,
    n_writes: usize,
    /// `[slot * n_sources + source]`: the source's value on the resource.
    values: Vec<Option<KeyScalar<'b>>>,
    /// `[slot * n_writes + write]`: whether the destination already exists.
    destinations: Vec<bool>,
}

impl<'b> Scan<'b> {
    fn new(plan: &Plan, resource_ids: &[u16], attrs: Option<&'b RecordBatch>) -> Result<Self> {
        let n_sources = plan.source_names.len();
        let n_writes = plan.writes.len();
        let mut scan = Self {
            n_sources,
            n_writes,
            values: vec![None; resource_ids.len() * n_sources],
            destinations: vec![false; resource_ids.len() * n_writes],
        };
        let Some(attrs) = attrs else {
            return Ok(scan);
        };
        let slots: HashMap<u16, usize> = resource_ids
            .iter()
            .enumerate()
            .map(|(slot, &id)| (id, slot))
            .collect();
        let parent_ids = parent_id_column(attrs)?;
        let keys = key_column(attrs)?;
        let values = AttrValues::new(attrs)?;

        for row in 0..attrs.num_rows() {
            if parent_ids.is_null(row) {
                continue;
            }
            let Some(&slot) = slots.get(&parent_ids.value(row)) else {
                continue;
            };
            let Some(name_slot) = keys.str_at(row).and_then(|k| plan.name_slots.get(k)) else {
                continue;
            };
            if let Some(w) = name_slot.write {
                scan.destinations[slot * n_writes + w] = true;
            }
            if let Some(s) = name_slot.source {
                scan.values[slot * n_sources + s] = values.key_scalar(row);
            }
        }
        Ok(scan)
    }

    fn value(&self, slot: usize, source: usize) -> Option<KeyScalar<'b>> {
        self.values[slot * self.n_sources + source]
    }

    fn has_destination(&self, slot: usize, write: usize) -> bool {
        self.destinations[slot * self.n_writes + write]
    }
}

fn parent_id_column(attrs: &RecordBatch) -> Result<&UInt16Array> {
    attrs
        .column_by_name(consts::PARENT_ID)
        .and_then(|c| c.as_any().downcast_ref::<UInt16Array>())
        .ok_or_else(|| bad_batch("resource attributes parent_id column missing or not UInt16"))
}

fn key_column(attrs: &RecordBatch) -> Result<StringArrayAccessor<'_>> {
    let column = attrs
        .column_by_name(consts::ATTRIBUTE_KEY)
        .ok_or_else(|| bad_batch("resource attributes key column missing"))?;
    StringArrayAccessor::try_new(column)
}

/// Value type of a [`Scalar`], used to split one destination's writes into
/// one upsert per Arrow value type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Str,
    Int,
    Double,
    Bool,
    Bytes,
}

impl Kind {
    const ALL: [Kind; 5] = [Kind::Str, Kind::Int, Kind::Double, Kind::Bool, Kind::Bytes];

    const fn of(value: &Scalar) -> Self {
        match value {
            Scalar::Str(_) => Kind::Str,
            Scalar::Int(_) => Kind::Int,
            Scalar::Double(_) => Kind::Double,
            Scalar::Bool(_) => Kind::Bool,
            Scalar::Bytes(_) => Kind::Bytes,
        }
    }

    /// Builds the value array. Every value must be of this kind.
    fn build(self, values: &[&Scalar]) -> ArrayRef {
        let iter = values.iter();
        match self {
            Kind::Str => Arc::new(StringArray::from_iter_values(iter.filter_map(
                |v| match v {
                    Scalar::Str(s) => Some(s.as_str()),
                    _ => None,
                },
            ))),
            Kind::Int => Arc::new(Int64Array::from_iter_values(iter.filter_map(|v| match v {
                Scalar::Int(i) => Some(*i),
                _ => None,
            }))),
            Kind::Double => Arc::new(Float64Array::from_iter_values(iter.filter_map(
                |v| match v {
                    Scalar::Double(d) => Some(*d),
                    _ => None,
                },
            ))),
            Kind::Bool => Arc::new(BooleanArray::from_iter(iter.filter_map(|v| match v {
                Scalar::Bool(b) => Some(Some(*b)),
                _ => None,
            }))),
            Kind::Bytes => Arc::new(BinaryArray::from_iter_values(iter.filter_map(
                |v| match v {
                    Scalar::Bytes(b) => Some(b.as_slice()),
                    _ => None,
                },
            ))),
        }
    }
}

/// Applies all pending writes to `base` in one `upsert_attributes` call.
///
/// `upsert_attributes` wants, per upsert, a mask of existing rows to update,
/// the parent IDs of those rows in row order followed by the parent IDs to
/// insert, and the values in the same order. One destination can get values
/// of several types; each type becomes its own upsert with disjoint rows.
fn apply_writes(
    base: &RecordBatch,
    plan: &Plan,
    pending: &[Vec<PendingWrite<'_>>],
) -> Result<RecordBatch> {
    let n_rows = base.num_rows();
    let parent_ids = parent_id_column(base)?;
    let keys = key_column(base)?;

    // Existing rows per destination, for destinations with updates.
    let has_updates: Vec<bool> = pending
        .iter()
        .map(|writes| writes.iter().any(|p| p.update))
        .collect();
    let mut dest_rows: Vec<Vec<usize>> = pending.iter().map(|_| Vec::new()).collect();
    if has_updates.iter().any(|&u| u) {
        for row in 0..n_rows {
            if parent_ids.is_null(row) {
                continue;
            }
            let Some(w) = keys
                .str_at(row)
                .and_then(|k| plan.name_slots.get(k))
                .and_then(|slot| slot.write)
            else {
                continue;
            };
            if has_updates[w] {
                dest_rows[w].push(row);
            }
        }
    }

    let mut upserts = Vec::new();
    for (w, writes) in pending.iter().enumerate() {
        if writes.is_empty() {
            continue;
        }
        let updates: HashMap<u16, &Scalar> = writes
            .iter()
            .filter(|p| p.update)
            .map(|p| (p.resource_id, p.value))
            .collect();
        for kind in Kind::ALL {
            let mut mask = vec![false; n_rows];
            let mut ids: Vec<u16> = Vec::new();
            let mut values: Vec<&Scalar> = Vec::new();
            for &row in &dest_rows[w] {
                let id = parent_ids.value(row);
                if let Some(&value) = updates.get(&id).filter(|v| Kind::of(v) == kind) {
                    mask[row] = true;
                    ids.push(id);
                    values.push(value);
                }
            }
            for p in writes
                .iter()
                .filter(|p| !p.update && Kind::of(p.value) == kind)
            {
                ids.push(p.resource_id);
                values.push(p.value);
            }
            if ids.is_empty() {
                continue;
            }
            upserts.push(AttributeUpsert::<UInt16Type> {
                attrs_key: plan.writes[w].to.as_str(),
                existing_key_mask: BooleanArray::from(mask),
                new_values: ColumnarValue::Array(kind.build(&values)),
                upsert_parent_ids: UInt16Array::from(ids),
            });
        }
    }
    upsert_attributes(base, &upserts)
}
