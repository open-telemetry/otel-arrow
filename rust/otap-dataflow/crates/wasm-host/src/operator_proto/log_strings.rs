// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Host-side log string prefiltering, selection, and atomic zero-overlap
//! rewriting for the RFC #5243 prototype.
//!
//! Adapted from the selection and zero-overlap buffer invariants in
//! `AaronRM/otel-arrow#4` (`log_values.rs`).

use std::ops::Range;
use std::sync::Arc;

use arrow::array::{Array, ArrayData, ArrayRef, AsArray, RecordBatch, StringBuilder, StructArray};
use arrow::buffer::{Buffer, NullBuffer};
use arrow::datatypes::{DataType, Field, Fields, Schema, UInt8Type};
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::StringArrayAccessor;
use otel_arrow_dfe_pdata::otap::transform::transport_optimize::remove_transport_optimized_encodings;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;
use regex::RegexSet;

use super::string_bindings::exports::otel::otap_dataflow_operator::string_edit_operator::{
    Replacement, SelectedValue, ValueEdit, ValueTarget,
};

/// One selected string value's origin inside the current `OtapArrowRecords`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ValueLocation {
    pub(crate) target: ValueTarget,
    pub(crate) row: usize,
    pub(crate) byte_len: usize,
}

/// Selected log strings ready to cross into a synchronous string-edit operator.
#[derive(Debug, Default)]
pub(crate) struct LogSelection {
    pub(crate) values: Vec<SelectedValue>,
    pub(crate) locations: Vec<ValueLocation>,
    /// UTF-8 byte boundary bitmap per selected value is checked directly against `values[i].text`.
    pub(crate) byte_count: usize,
}

const TARGETS: [ValueTarget; 2] = [ValueTarget::Body, ValueTarget::RecordAttribute];

fn target_payload(target: ValueTarget) -> Option<ArrowPayloadType> {
    match target {
        ValueTarget::Body => None,
        ValueTarget::RecordAttribute => Some(ArrowPayloadType::LogAttrs),
    }
}

/// Select non-empty string values in `body` and `LogAttrs` matching `prefilter`.
pub(crate) fn select_log_strings(
    otap_batch: &OtapArrowRecords,
    prefilter: &RegexSet,
    targets: &[ValueTarget],
) -> Result<LogSelection, String> {
    if !matches!(otap_batch, OtapArrowRecords::Logs(_)) {
        return Err("string-edit operator only supports Logs batches".into());
    }

    let mut sel = LogSelection::default();
    let str_tag = AttributeValueType::Str as u8;

    for &target in &TARGETS {
        if !targets.contains(&target) {
            continue;
        }
        let Some((len, struct_nulls, types, keys, strings)) = extract_columns(otap_batch, target)?
        else {
            continue;
        };
        for row in 0..len {
            if struct_nulls.is_some_and(|n| !n.is_valid(row)) {
                continue;
            }
            if !types.is_valid(row) || types.value(row) != str_tag {
                continue;
            }
            let Some(text) = strings.str_at(row) else {
                continue;
            };
            if text.is_empty() || !prefilter.is_match(text) {
                continue;
            }
            let key = keys.as_ref().and_then(|k| k.str_at(row)).map(str::to_owned);
            let id = sel.values.len() as u64;
            sel.byte_count = sel
                .byte_count
                .saturating_add(text.len())
                .saturating_add(key.as_deref().map_or(0, str::len));
            sel.locations.push(ValueLocation {
                target,
                row,
                byte_len: text.len(),
            });
            sel.values.push(SelectedValue {
                id,
                target,
                key,
                text: text.to_owned(),
            });
        }
    }

    Ok(sel)
}

#[allow(clippy::type_complexity)]
fn extract_columns(
    otap_batch: &OtapArrowRecords,
    target: ValueTarget,
) -> Result<
    Option<(
        usize,
        Option<&NullBuffer>,
        &arrow::array::PrimitiveArray<UInt8Type>,
        Option<StringArrayAccessor<'_>>,
        StringArrayAccessor<'_>,
    )>,
    String,
> {
    let (len, struct_nulls, types, keys, str_col) = match target_payload(target) {
        None => {
            let Some(body) = otap_batch
                .root_record_batch()
                .and_then(|r| r.column_by_name(consts::BODY))
            else {
                return Ok(None);
            };
            let body = body
                .as_struct_opt()
                .ok_or_else(|| "logs body column is not a struct".to_string())?;
            let Some(str_col) = body.column_by_name(consts::ATTRIBUTE_STR) else {
                return Ok(None);
            };
            (
                body.len(),
                body.nulls(),
                body.column_by_name(consts::ATTRIBUTE_TYPE),
                None,
                str_col,
            )
        }
        Some(pt) => {
            let Some(rb) = otap_batch.get(pt) else {
                return Ok(None);
            };
            let Some(str_col) = rb.column_by_name(consts::ATTRIBUTE_STR) else {
                return Ok(None);
            };
            let keys = rb
                .column_by_name(consts::ATTRIBUTE_KEY)
                .ok_or_else(|| "log attributes batch missing key column".to_string())?;
            (
                rb.num_rows(),
                None,
                rb.column_by_name(consts::ATTRIBUTE_TYPE),
                Some(keys),
                str_col,
            )
        }
    };

    let types = types
        .and_then(|c| c.as_primitive_opt::<UInt8Type>())
        .ok_or_else(|| "missing or invalid attribute type column".to_string())?;
    let strings = StringArrayAccessor::try_new(str_col)
        .map_err(|_| "unsupported string column encoding".to_string())?;
    let keys = keys
        .map(StringArrayAccessor::try_new)
        .transpose()
        .map_err(|_| "unsupported attribute key column encoding".to_string())?;
    Ok(Some((len, struct_nulls, types, keys, strings)))
}

/// Validate sorted, non-overlapping UTF-8 byte-range edits without echoing
/// secret text, keys, or replacement content in error messages.
pub(crate) fn validate_edits(sel: &LogSelection, edits: &[ValueEdit]) -> Result<(), String> {
    let mut prev: Option<(u64, u32)> = None;
    for edit in edits {
        let idx = usize::try_from(edit.id).map_err(|_| "edit id out of range".to_string())?;
        let loc = sel
            .locations
            .get(idx)
            .ok_or_else(|| format!("edit references unknown value id {}", edit.id))?;
        let text = &sel.values[idx].text;
        let start = edit.start as usize;
        let end = edit.end as usize;
        if start >= end || end > loc.byte_len {
            return Err(format!(
                "edit range [{}, {}) out of bounds for value id {}",
                edit.start, edit.end, edit.id
            ));
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return Err(format!(
                "edit range [{}, {}) splits UTF-8 character for value id {}",
                edit.start, edit.end, edit.id
            ));
        }
        if let Replacement::Mask(byte) = edit.replacement
            && !(0x20..=0x7E).contains(&byte)
        {
            return Err(format!("mask byte 0x{byte:02x} is not printable ASCII"));
        }
        if let Some((prev_id, prev_end)) = prev
            && (edit.id < prev_id || (edit.id == prev_id && edit.start < prev_end))
        {
            return Err(format!(
                "edits must be sorted and non-overlapping at value id {}",
                edit.id
            ));
        }
        prev = Some((edit.id, edit.end));
    }
    Ok(())
}

/// Apply validated `edits` atomically to `otap_batch` and verify that no buffer
/// in the returned batch overlaps the original string storage of edited columns.
pub(crate) fn apply_log_edits(
    mut otap_batch: OtapArrowRecords,
    sel: &LogSelection,
    edits: &[ValueEdit],
) -> Result<OtapArrowRecords, String> {
    if edits.is_empty() {
        return Ok(otap_batch);
    }

    let mut sensitive = Vec::new();
    // Hold old columns alive until after `batch_overlaps` so their address
    // ranges cannot be reused by the allocator before the overlap check runs.
    let mut kept_old: Vec<ArrayRef> = Vec::new();

    for &target in &TARGETS {
        let target_edits: Vec<(usize, &ValueEdit)> = edits
            .iter()
            .filter_map(|e| {
                let loc = sel.locations[e.id as usize];
                (loc.target == target).then_some((loc.row, e))
            })
            .collect();
        if target_edits.is_empty() {
            continue;
        }
        let old_col = match target_payload(target) {
            None => rewrite_bodies(&mut otap_batch, &target_edits, &mut sensitive)?,
            Some(pt) => rewrite_attributes(&mut otap_batch, pt, &target_edits, &mut sensitive)?,
        };
        kept_old.push(old_col);
    }

    if batch_overlaps(&otap_batch, &sensitive) {
        return Err("rewritten batch still overlaps original string buffer".into());
    }
    drop(kept_old);
    Ok(otap_batch)
}

fn rewrite_bodies(
    otap_batch: &mut OtapArrowRecords,
    edits: &[(usize, &ValueEdit)],
    sensitive: &mut Vec<Range<usize>>,
) -> Result<ArrayRef, String> {
    let root_type = otap_batch.root_payload_type();
    let root = otap_batch
        .root_record_batch()
        .ok_or_else(|| "missing root logs batch".to_string())?
        .clone();
    let body_idx = root
        .schema()
        .index_of(consts::BODY)
        .map_err(|e| e.to_string())?;
    let body = root
        .column(body_idx)
        .as_struct_opt()
        .ok_or_else(|| "logs body column is not a struct".to_string())?
        .clone();
    let (str_idx, str_field) = body
        .fields()
        .find(consts::ATTRIBUTE_STR)
        .map(|(i, f)| (i, f.clone()))
        .ok_or_else(|| "body struct missing str column".to_string())?;
    let old_str = body.column(str_idx).clone();
    string_value_ranges(&old_str.to_data(), sensitive);
    let new_str = rebuild_string_column(&old_str, edits)?;

    let mut body_fields: Vec<Arc<Field>> = body.fields().iter().cloned().collect();
    body_fields[str_idx] = Arc::new(
        str_field
            .as_ref()
            .clone()
            .with_data_type(new_str.data_type().clone())
            .with_nullable(str_field.is_nullable() || new_str.null_count() > 0),
    );
    let (_, mut body_cols, body_nulls) = body.into_parts();
    body_cols[str_idx] = new_str;
    let new_body = StructArray::try_new(Fields::from(body_fields), body_cols, body_nulls)
        .map_err(|e| e.to_string())?;
    let new_root = replace_column(&root, body_idx, Arc::new(new_body))?;
    otap_batch
        .set(root_type, new_root)
        .map_err(|e| e.to_string())?;
    Ok(old_str)
}

fn rewrite_attributes(
    otap_batch: &mut OtapArrowRecords,
    pt: ArrowPayloadType,
    edits: &[(usize, &ValueEdit)],
    sensitive: &mut Vec<Range<usize>>,
) -> Result<ArrayRef, String> {
    let batch = otap_batch
        .get(pt)
        .ok_or_else(|| "missing attribute batch".to_string())?;
    let batch = remove_transport_optimized_encodings(pt, batch).map_err(|e| e.to_string())?;
    let str_idx = batch
        .schema()
        .index_of(consts::ATTRIBUTE_STR)
        .map_err(|e| e.to_string())?;
    let old_str = batch.column(str_idx).clone();
    string_value_ranges(&old_str.to_data(), sensitive);
    let new_str = rebuild_string_column(&old_str, edits)?;
    let new_batch = replace_column(&batch, str_idx, new_str)?;
    drop(batch);
    otap_batch.set(pt, new_batch).map_err(|e| e.to_string())?;
    Ok(old_str)
}

fn replace_column(batch: &RecordBatch, index: usize, col: ArrayRef) -> Result<RecordBatch, String> {
    let schema = batch.schema();
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let is_nullable = fields[index].is_nullable() || col.null_count() > 0;
    fields[index] = Arc::new(
        fields[index]
            .as_ref()
            .clone()
            .with_data_type(col.data_type().clone())
            .with_nullable(is_nullable),
    );
    let mut cols = batch.columns().to_vec();
    cols[index] = col;
    RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(fields, schema.metadata().clone())),
        cols,
    )
    .map_err(|e| e.to_string())
}

const MAX_STRING_COL_BYTES: usize = i32::MAX as usize;

fn rebuild_string_column(
    old_col: &ArrayRef,
    edits: &[(usize, &ValueEdit)],
) -> Result<ArrayRef, String> {
    rebuild_string_column_with_limit(old_col, edits, MAX_STRING_COL_BYTES)
}

fn rebuild_string_column_with_limit(
    old_col: &ArrayRef,
    edits: &[(usize, &ValueEdit)],
    max_bytes: usize,
) -> Result<ArrayRef, String> {
    let strings = StringArrayAccessor::try_new(old_col)
        .map_err(|_| "unsupported string column encoding".to_string())?;
    let len = old_col.len();
    let mut builder = StringBuilder::with_capacity(len, len.saturating_mul(16));
    let mut scratch = String::new();
    let mut next_edit = 0;
    let mut total_bytes: usize = 0;

    for row in 0..len {
        let Some(text) = strings.str_at(row) else {
            builder.append_null();
            continue;
        };
        let first = next_edit;
        while next_edit < edits.len() && edits[next_edit].0 == row {
            next_edit += 1;
        }
        if first == next_edit {
            total_bytes = total_bytes
                .checked_add(text.len())
                .filter(|&n| n <= max_bytes)
                .ok_or_else(|| "rewritten string column exceeds byte limit".to_string())?;
            builder.append_value(text);
            continue;
        }
        scratch.clear();
        let mut pos = 0;
        for &(_, edit) in &edits[first..next_edit] {
            let start = edit.start as usize;
            let end = edit.end as usize;
            scratch.push_str(&text[pos..start]);
            match &edit.replacement {
                Replacement::Mask(byte) => {
                    scratch.extend(std::iter::repeat_n(*byte as char, end - start));
                }
                Replacement::Text(s) => scratch.push_str(s),
            }
            pos = end;
        }
        scratch.push_str(&text[pos..]);
        total_bytes = total_bytes
            .checked_add(scratch.len())
            .filter(|&n| n <= max_bytes)
            .ok_or_else(|| "rewritten string column exceeds byte limit".to_string())?;
        builder.append_value(&scratch);
    }

    Ok(Arc::new(builder.finish()))
}

fn string_value_ranges(data: &ArrayData, out: &mut Vec<Range<usize>>) {
    match data.data_type() {
        DataType::Utf8 | DataType::LargeUtf8 => {
            if let Some(values) = data.buffers().get(1) {
                push_buffer_range(values, out);
            }
        }
        DataType::Dictionary(_, _) => {
            for child in data.child_data() {
                string_value_ranges(child, out);
            }
        }
        _ => {}
    }
}

fn push_buffer_range(buffer: &Buffer, out: &mut Vec<Range<usize>>) {
    if !buffer.is_empty() {
        let start = buffer.as_ptr() as usize;
        out.push(start..start + buffer.len());
    }
}

fn batch_overlaps(otap_batch: &OtapArrowRecords, sensitive: &[Range<usize>]) -> bool {
    if sensitive.is_empty() {
        return false;
    }
    otap_batch
        .allowed_payload_types()
        .iter()
        .filter_map(|pt| otap_batch.get(*pt))
        .flat_map(|rb| rb.columns().iter())
        .any(|col| array_overlaps(&col.to_data(), sensitive))
}

fn array_overlaps(data: &ArrayData, sensitive: &[Range<usize>]) -> bool {
    let mut ranges = Vec::new();
    for buf in data.buffers() {
        push_buffer_range(buf, &mut ranges);
    }
    if let Some(nulls) = data.nulls() {
        push_buffer_range(nulls.buffer(), &mut ranges);
    }
    ranges.iter().any(|r| {
        sensitive
            .iter()
            .any(|old| r.start < old.end && old.start < r.end)
    }) || data
        .child_data()
        .iter()
        .any(|child| array_overlaps(child, sensitive))
}
