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

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::{DictionaryArray, StringArray, UInt8Array, UInt16Array};
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::UInt16Type;
    use otel_arrow_dfe_pdata::otap::Logs;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{
        AnyValue, InstrumentationScope, KeyValue,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{
        LogRecord, LogsData, ResourceLogs, ScopeLogs,
    };
    use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::MetricsData;
    use otel_arrow_dfe_pdata::proto::opentelemetry::resource::v1::Resource;
    use otel_arrow_dfe_pdata::testing::round_trip::otlp_to_otap;

    fn make_logs(entries: &[(&str, Option<(&str, AnyValue)>)]) -> OtapArrowRecords {
        let records: Vec<_> = entries
            .iter()
            .map(|(body, attr)| {
                let mut b = LogRecord::build().body(AnyValue::new_string(*body));
                if let Some((k, v)) = attr {
                    b = b.attributes(vec![KeyValue::new(*k, v.clone())]);
                }
                b.finish()
            })
            .collect();
        let ld = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![ScopeLogs::new(InstrumentationScope::default(), records)],
        )]);
        otlp_to_otap(&OtlpProtoMessage::Logs(ld))
    }

    fn make_selection(texts: &[(&str, Option<&str>)]) -> LogSelection {
        let mut sel = LogSelection::default();
        for (idx, (text, key)) in texts.iter().enumerate() {
            sel.locations.push(ValueLocation {
                target: if key.is_some() {
                    ValueTarget::RecordAttribute
                } else {
                    ValueTarget::Body
                },
                row: idx,
                byte_len: text.len(),
            });
            sel.values.push(SelectedValue {
                id: idx as u64,
                target: if key.is_some() {
                    ValueTarget::RecordAttribute
                } else {
                    ValueTarget::Body
                },
                key: key.map(str::to_owned),
                text: (*text).to_owned(),
            });
        }
        sel
    }

    /// Scenario: Untrusted guests emit invalid edits (unknown IDs, empty/inverted/out-of-bounds
    /// ranges, mid-UTF-8 offsets, non-printable mask bytes, unsorted IDs, and overlapping ranges)
    /// as well as valid touching edits and boundary mask bytes (`0x20`, `0x7E`).
    /// Guarantees: Every invalid edit is rejected without echoing secret text, keys, or
    /// replacement values, while valid touching edits and printable boundary masks succeed.
    #[test]
    fn validate_edits_rejects_invalid_inputs_without_echoing_secrets() {
        let secret = "SUPER_SECRET_caf\u{00e9}_9999";
        let secret_key = "x_secret_header";
        let secret_repl = "LEAKED_REPL_TOKEN";
        let sel = make_selection(&[(secret, Some(secret_key)), ("second_value", None)]);
        // In `secret`, `\u{00e9}` occupies bytes 16..18 (so byte 17 is mid-character).
        let mid_utf8 = "SUPER_SECRET_caf".len() as u32 + 1;

        let bad_cases: Vec<Vec<ValueEdit>> = vec![
            // Unknown value ID.
            vec![ValueEdit {
                id: 99,
                start: 0,
                end: 1,
                replacement: Replacement::Text(secret_repl.into()),
            }],
            // Empty range.
            vec![ValueEdit {
                id: 0,
                start: 2,
                end: 2,
                replacement: Replacement::Text(secret_repl.into()),
            }],
            // Inverted range.
            vec![ValueEdit {
                id: 0,
                start: 5,
                end: 2,
                replacement: Replacement::Text(secret_repl.into()),
            }],
            // End past byte_len.
            vec![ValueEdit {
                id: 0,
                start: 0,
                end: secret.len() as u32 + 1,
                replacement: Replacement::Text(secret_repl.into()),
            }],
            // Mid-UTF-8 start.
            vec![ValueEdit {
                id: 0,
                start: mid_utf8,
                end: mid_utf8 + 1,
                replacement: Replacement::Mask(b'*'),
            }],
            // Mid-UTF-8 end.
            vec![ValueEdit {
                id: 0,
                start: mid_utf8 - 1,
                end: mid_utf8,
                replacement: Replacement::Mask(b'*'),
            }],
            // Non-printable mask bytes.
            vec![ValueEdit {
                id: 0,
                start: 0,
                end: 1,
                replacement: Replacement::Mask(0x00),
            }],
            vec![ValueEdit {
                id: 0,
                start: 0,
                end: 1,
                replacement: Replacement::Mask(0x1F),
            }],
            vec![ValueEdit {
                id: 0,
                start: 0,
                end: 1,
                replacement: Replacement::Mask(0x7F),
            }],
            vec![ValueEdit {
                id: 0,
                start: 0,
                end: 1,
                replacement: Replacement::Mask(0x80),
            }],
            // Unsorted IDs.
            vec![
                ValueEdit {
                    id: 1,
                    start: 0,
                    end: 2,
                    replacement: Replacement::Mask(b'*'),
                },
                ValueEdit {
                    id: 0,
                    start: 0,
                    end: 2,
                    replacement: Replacement::Mask(b'*'),
                },
            ],
            // Overlapping ranges on the same value.
            vec![
                ValueEdit {
                    id: 0,
                    start: 0,
                    end: 4,
                    replacement: Replacement::Mask(b'*'),
                },
                ValueEdit {
                    id: 0,
                    start: 3,
                    end: 6,
                    replacement: Replacement::Mask(b'*'),
                },
            ],
        ];

        for edits in bad_cases {
            let err = validate_edits(&sel, &edits).expect_err("expected edit rejection");
            assert!(!err.contains(secret), "error leaked secret text: {err}");
            assert!(!err.contains(secret_key), "error leaked key: {err}");
            assert!(
                !err.contains(secret_repl),
                "error leaked replacement: {err}"
            );
        }

        // Valid touching edits and printable boundary mask bytes (0x20, 0x7E) pass.
        let ok_edits = vec![
            ValueEdit {
                id: 0,
                start: 0,
                end: 5,
                replacement: Replacement::Mask(0x20),
            },
            ValueEdit {
                id: 0,
                start: 5,
                end: 10,
                replacement: Replacement::Mask(0x7E),
            },
        ];
        validate_edits(&sel, &ok_edits).expect("valid touching edits pass");
    }

    /// Scenario: `select_log_strings` runs on a non-Logs batch, with target subsets, non-string
    /// attributes, and a log batch whose `body` `StructArray` marks row 0 null despite valid
    /// child buffer bytes.
    /// Guarantees: Non-Logs batches return an error, target filters restrict selection to the
    /// configured target, non-string values are skipped, and null `body` struct rows are not
    /// leaked into the selection.
    #[test]
    fn select_log_strings_filters_targets_non_strings_and_null_body_structs() {
        let prefilter = RegexSet::new([r"secret"]).expect("regex");
        let metrics = otlp_to_otap(&OtlpProtoMessage::Metrics(MetricsData::new(vec![])));
        assert!(select_log_strings(&metrics, &prefilter, &TARGETS).is_err());

        let batch = make_logs(&[
            (
                "secret_body",
                Some(("s_attr", AnyValue::new_string("secret_attr"))),
            ),
            ("plain_body", Some(("i_attr", AnyValue::new_int(42)))),
        ]);

        let body_only = select_log_strings(&batch, &prefilter, &[ValueTarget::Body]).expect("body");
        assert_eq!(body_only.values.len(), 1);
        assert_eq!(body_only.values[0].target, ValueTarget::Body);

        let attr_only =
            select_log_strings(&batch, &prefilter, &[ValueTarget::RecordAttribute]).expect("attr");
        assert_eq!(attr_only.values.len(), 1);
        assert_eq!(attr_only.values[0].target, ValueTarget::RecordAttribute);

        let empty_targets = select_log_strings(&batch, &prefilter, &[]).expect("empty");
        assert!(empty_targets.values.is_empty());

        // Construct a Logs batch whose `body` StructArray has a null row 0 with valid child bytes.
        let body_fields = Fields::from(vec![
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]);
        let body_struct = StructArray::try_new(
            body_fields.clone(),
            vec![
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from(vec![
                    "secret_null_row",
                    "secret_live_row",
                ])),
            ],
            Some(NullBuffer::from(vec![false, true])),
        )
        .expect("struct");
        let root_schema = Arc::new(Schema::new(vec![
            Field::new(consts::ID, DataType::UInt16, true),
            Field::new(consts::BODY, DataType::Struct(body_fields), true),
        ]));
        let root_rb = RecordBatch::try_new(
            root_schema,
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1u16])),
                Arc::new(body_struct),
            ],
        )
        .expect("root");
        let mut logs = OtapArrowRecords::Logs(Logs::default());
        logs.set(ArrowPayloadType::Logs, root_rb).expect("set logs");

        let sel = select_log_strings(&logs, &prefilter, &[ValueTarget::Body]).expect("select");
        assert_eq!(sel.values.len(), 1);
        assert_eq!(sel.values[0].text, "secret_live_row");
        assert_eq!(sel.locations[0].row, 1);
    }

    /// Scenario: `batch_overlaps` inspects both an unedited batch sharing original plain or
    /// dictionary string storage and a freshly rewritten batch, and `rebuild_string_column_with_limit`
    /// runs on a dictionary column containing a null value and against a tight output byte cap.
    /// Guarantees: `batch_overlaps` detects overlapping buffers (`true`) and clears rewritten
    /// columns (`false`), dictionary nulls rebuild safely, and exceeding the byte cap returns `Err`.
    #[test]
    fn overlap_detection_and_rebuild_limits_work_for_plain_and_dict_columns() {
        let batch = make_logs(&[(
            "secret_token",
            Some(("k", AnyValue::new_string("secret_v"))),
        )]);
        let prefilter = RegexSet::new([r"secret"]).expect("regex");
        let sel = select_log_strings(&batch, &prefilter, &TARGETS).expect("select");
        assert_eq!(sel.values.len(), 2);

        // Recording original sensitive ranges against the unedited batch must report overlap.
        let mut sensitive = Vec::new();
        let attrs = batch.get(ArrowPayloadType::LogAttrs).expect("LogAttrs");
        let old_attr_str = attrs.column_by_name(consts::ATTRIBUTE_STR).expect("str");
        string_value_ranges(&old_attr_str.to_data(), &mut sensitive);
        assert!(batch_overlaps(&batch, &sensitive));

        // Applying edits replaces the string storage so `batch_overlaps` returns false.
        let edits: Vec<ValueEdit> = sel
            .values
            .iter()
            .map(|v| ValueEdit {
                id: v.id,
                start: 0,
                end: 6,
                replacement: Replacement::Mask(b'*'),
            })
            .collect();
        let rewritten = apply_log_edits(batch, &sel, &edits).expect("apply");
        assert!(!batch_overlaps(&rewritten, &sensitive));

        // Dictionary with a null value in its dictionary values array rebuilds and enforces limit.
        let dict_vals = Arc::new(StringArray::from(vec![Some("abc"), None]));
        let dict_keys = UInt16Array::from(vec![0u16, 1u16]);
        let dict_col: ArrayRef =
            Arc::new(DictionaryArray::<UInt16Type>::try_new(dict_keys, dict_vals).expect("dict"));
        let edit = ValueEdit {
            id: 0,
            start: 0,
            end: 3,
            replacement: Replacement::Text("12345".into()),
        };
        let rebuilt =
            rebuild_string_column_with_limit(&dict_col, &[(0, &edit)], 16).expect("within limit");
        let rebuilt_str = rebuilt.as_string::<i32>();
        assert_eq!(rebuilt_str.value(0), "12345");
        assert!(rebuilt_str.is_null(1));

        let err = rebuild_string_column_with_limit(&dict_col, &[(0, &edit)], 4)
            .expect_err("must reject exceeding byte cap");
        assert!(err.contains("exceeds byte limit"));
    }
}
