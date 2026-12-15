// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Staged native OTAP field updates.

use super::{AttrValue, Candidate, DataError, Parser};
use arrow::{
    array::{
        Array, ArrayRef, BinaryBuilder, BooleanArray, BooleanBuilder, DictionaryArray,
        Float64Array, Float64Builder, Int32Array, Int32Builder, Int64Array, Int64Builder,
        RecordBatch, StringArray, StringBuilder, StructArray, TimestampNanosecondArray,
        TimestampNanosecondBuilder, UInt8Array, UInt8Builder, UInt16Array, UInt16Builder,
    },
    compute::cast,
    datatypes::{ArrowDictionaryKeyType, DataType, Field, Schema, TimeUnit, UInt8Type, UInt16Type},
};
use otel_arrow_dfe_pdata::{
    OtapArrowRecords,
    arrays::{
        ByteArrayAccessor, MaybeDictArrayAccessor, NullableArrayAccessor,
        sanitize::CooperativeBudget,
    },
    error::Result,
    otlp::attributes::AttributeValueType,
    proto::opentelemetry::arrow::v1::ArrowPayloadType,
    schema::{FieldExt, consts},
};
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

#[derive(Default)]
pub(in super::super) struct Counts([u64; 7]);

type StagedCandidate = Candidate<Rc<str>, Rc<[u8]>>;

#[derive(Default)]
struct UpdatedFields {
    body: bool,
    timestamp: bool,
    severity: bool,
    attributes: bool,
}

impl Counts {
    fn record(&mut self, reason: DataError) {
        self.0[reason as usize] += 1;
    }

    pub(in super::super) fn values(self) -> impl Iterator<Item = (DataError, u64)> {
        [
            DataError::Limit,
            DataError::Extraction,
            DataError::Body,
            DataError::Timestamp,
            DataError::Severity,
            DataError::UnsupportedBody,
            DataError::ObservedFallback,
        ]
        .into_iter()
        .zip(self.0)
    }
}

const MAX_U16_ROWS: usize = u16::MAX as usize + 1;

impl Parser {
    pub(in super::super) async fn apply(
        &self,
        batch: OtapArrowRecords,
    ) -> Result<(Vec<OtapArrowRecords>, Counts)> {
        #[cfg(test)]
        let fail_after = self.fail_after;
        #[cfg(not(test))]
        let fail_after = None;
        self.apply_inner(batch, fail_after).await
    }

    async fn apply_inner(
        &self,
        mut batch: OtapArrowRecords,
        fail_after: Option<usize>,
    ) -> Result<(Vec<OtapArrowRecords>, Counts)> {
        let mut counts = Counts::default();
        if !matches!(batch, OtapArrowRecords::Logs(_)) {
            return Ok((vec![batch], counts));
        }
        let Some(root) = batch.root_record_batch() else {
            return Ok((vec![batch], counts));
        };
        let Some(body) = root
            .column_by_name(consts::BODY)
            .and_then(|array| array.as_any().downcast_ref::<StructArray>())
        else {
            counts.0[DataError::UnsupportedBody as usize] = root.num_rows() as u64;
            return Ok((vec![batch], counts));
        };
        let time_type = DataType::Timestamp(TimeUnit::Nanosecond, None);
        let event = column(root, consts::TIME_UNIX_NANO, &time_type)?;
        let observed = column(root, consts::OBSERVED_TIME_UNIX_NANO, &time_type)?;
        let event = event
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("timestamp cast");
        let observed = observed
            .as_any()
            .downcast_ref::<TimestampNanosecondArray>()
            .expect("timestamp cast");
        let mut budget = CooperativeBudget::default();
        let (candidates, counts, updated) = self
            .stage_candidates(body, event, observed, fail_after, &mut budget)
            .await?;
        let mut output = root.clone();
        if updated.body {
            let replacement = update_strings(
                body.column_by_name(consts::ATTRIBUTE_STR),
                candidates.iter().map(|candidate| candidate.body.as_deref()),
                &mut budget,
            )
            .await?;
            let mut fields = body.fields().to_vec();
            let mut columns = body.columns().to_vec();
            upsert(
                &mut fields,
                &mut columns,
                consts::ATTRIBUTE_STR,
                replacement,
            );
            let replacement = StructArray::try_new(fields.into(), columns, body.nulls().cloned())
                .map_err(arrow_error)?;
            output = replace(&output, consts::BODY, Arc::new(replacement))?;
        }
        if updated.timestamp {
            let mut replacement = TimestampNanosecondBuilder::with_capacity(candidates.len());
            for (row, candidate) in candidates.iter().enumerate() {
                budget.consume(1, size_of::<i64>()).await;
                replacement.append_option(
                    candidate
                        .timestamp
                        .map(|value| value as i64)
                        .or_else(|| event.is_valid(row).then(|| event.value(row))),
                );
            }
            output = replace(
                &output,
                consts::TIME_UNIX_NANO,
                Arc::new(replacement.finish()),
            )?;
        }
        if updated.severity {
            let numbers = root
                .column_by_name(consts::SEVERITY_NUMBER)
                .map(MaybeDictArrayAccessor::<Int32Array>::try_new)
                .transpose()?;
            let texts = update_strings(
                root.column_by_name(consts::SEVERITY_TEXT),
                candidates
                    .iter()
                    .map(|candidate| candidate.severity.as_ref().map(|(text, _)| text.as_ref())),
                &mut budget,
            )
            .await?;
            let mut replacement = Int32Builder::with_capacity(candidates.len());
            for (row, candidate) in candidates.iter().enumerate() {
                budget.consume(1, size_of::<i32>()).await;
                replacement.append_option(
                    candidate
                        .severity
                        .as_ref()
                        .map(|(_, number)| i32::from(*number))
                        .or_else(|| numbers.as_ref().and_then(|numbers| numbers.value_at(row))),
                );
            }
            output = replace(
                &output,
                consts::SEVERITY_NUMBER,
                Arc::new(replacement.finish()),
            )?;
            output = replace(&output, consts::SEVERITY_TEXT, texts)?;
        }
        let out_batches = if updated.attributes {
            if needs_split_for_u16_ids(&output, &candidates, &mut budget).await? {
                let existing_res = batch.get(ArrowPayloadType::ResourceAttrs);
                let existing_scope = batch.get(ArrowPayloadType::ScopeAttrs);
                let existing_log_attrs = batch.get(ArrowPayloadType::LogAttrs);
                let num_rows = output.num_rows();
                let mut chunks = Vec::with_capacity(num_rows.div_ceil(MAX_U16_ROWS));
                for start in (0..num_rows).step_by(MAX_U16_ROWS) {
                    let len = (num_rows - start).min(MAX_U16_ROWS);
                    let chunk_logs = output.slice(start, len);
                    let chunk_candidates = &candidates[start..start + len];
                    let (chunk_logs, chunk_log_attrs) = update_log_attributes(
                        &chunk_logs,
                        existing_log_attrs,
                        chunk_candidates,
                        true,
                        &mut budget,
                    )
                    .await?;
                    let chunk_res = filter_parent_attrs_for_chunk(
                        &chunk_logs,
                        consts::RESOURCE,
                        existing_res,
                        &mut budget,
                    )
                    .await?;
                    let chunk_scope = filter_parent_attrs_for_chunk(
                        &chunk_logs,
                        consts::SCOPE,
                        existing_scope,
                        &mut budget,
                    )
                    .await?;
                    let mut chunk_batch = OtapArrowRecords::Logs(Default::default());
                    chunk_batch.set(ArrowPayloadType::Logs, chunk_logs)?;
                    if let Some(ra) = chunk_res {
                        chunk_batch.set(ArrowPayloadType::ResourceAttrs, ra)?;
                    }
                    if let Some(sa) = chunk_scope {
                        chunk_batch.set(ArrowPayloadType::ScopeAttrs, sa)?;
                    }
                    if let Some(la) = chunk_log_attrs {
                        chunk_batch.set(ArrowPayloadType::LogAttrs, la)?;
                    }
                    chunks.push(chunk_batch);
                }
                chunks
            } else {
                let (new_output, new_log_attrs) = update_log_attributes(
                    &output,
                    batch.get(ArrowPayloadType::LogAttrs),
                    &candidates,
                    false,
                    &mut budget,
                )
                .await?;
                output = new_output;
                if let Some(log_attrs) = new_log_attrs {
                    batch.set(ArrowPayloadType::LogAttrs, log_attrs)?;
                }
                batch.set(batch.root_payload_type(), output)?;
                vec![batch]
            }
        } else {
            batch.set(batch.root_payload_type(), output)?;
            vec![batch]
        };
        for candidate in candidates {
            budget.consume(candidate.attributes.len().max(1), 0).await;
            drop(candidate);
        }
        Ok((out_batches, counts))
    }

    async fn stage_candidates(
        &self,
        body: &StructArray,
        event: &TimestampNanosecondArray,
        observed: &TimestampNanosecondArray,
        fail_after: Option<usize>,
        budget: &mut CooperativeBudget,
    ) -> Result<(Vec<StagedCandidate>, Counts, UpdatedFields)> {
        let types = body
            .column_by_name(consts::ATTRIBUTE_TYPE)
            .map(MaybeDictArrayAccessor::<UInt8Array>::try_new)
            .transpose()?;
        let strings = body
            .column_by_name(consts::ATTRIBUTE_STR)
            .map(MaybeDictArrayAccessor::<StringArray>::try_new)
            .transpose()?;
        let mut counts = Counts::default();
        let mut updated = UpdatedFields::default();
        // Use HashSet<Rc<str>> / HashSet<Rc<[u8]>> so lookups probe by borrowed slice without
        // per-row allocations on cache hits.
        let mut staged_strings = HashSet::<Rc<str>>::new();
        let mut intern_str = |value: &str| -> Rc<str> {
            if let Some(shared) = staged_strings.get(value) {
                return Rc::clone(shared);
            }
            let shared: Rc<str> = Rc::from(value);
            let _ = staged_strings.insert(Rc::clone(&shared));
            shared
        };
        let mut staged_bytes = HashSet::<Rc<[u8]>>::new();
        let mut intern_bytes = |value: &[u8]| -> Rc<[u8]> {
            if let Some(shared) = staged_bytes.get(value) {
                return Rc::clone(shared);
            }
            let shared: Rc<[u8]> = Rc::from(value);
            let _ = staged_bytes.insert(Rc::clone(&shared));
            shared
        };
        let mut candidates = Vec::with_capacity(body.len());
        for row in 0..body.len() {
            if fail_after == Some(row) {
                return Err(arrow_error(arrow::error::ArrowError::ComputeError(
                    "injected staging failure".into(),
                )));
            }
            let string = types
                .as_ref()
                .zip(strings.as_ref())
                .filter(|(types, _)| body.is_valid(row) && types.value_at(row) == Some(1))
                .and_then(|(_, strings)| strings.str_at(row));
            budget.consume(1, string.map_or(0, str::len)).await;
            let candidate = match string {
                None => Err(DataError::UnsupportedBody),
                Some(input) => self.parse_with(
                    input,
                    if event.is_valid(row) {
                        event.value(row) as u64
                    } else {
                        0
                    },
                    if observed.is_valid(row) {
                        observed.value(row) as u64
                    } else {
                        0
                    },
                    &mut intern_str,
                    &mut intern_bytes,
                ),
            };
            match candidate {
                Ok(candidate) => {
                    if candidate.fallback {
                        counts.record(DataError::ObservedFallback);
                    }
                    updated.body |= candidate.body.is_some();
                    updated.timestamp |= candidate.timestamp.is_some();
                    updated.severity |= candidate.severity.is_some();
                    updated.attributes |= !candidate.attributes.is_empty();
                    for (key, value) in &candidate.attributes {
                        let val_bytes = match value {
                            AttrValue::Str(s) => s.len(),
                            AttrValue::Map(b) | AttrValue::Slice(b) => b.len(),
                            _ => 0,
                        };
                        budget.consume(1, key.len() + val_bytes).await;
                    }
                    candidates.push(candidate);
                }
                Err(reason) => {
                    counts.record(reason);
                    candidates.push(StagedCandidate::default());
                }
            }
        }
        for shared in staged_strings {
            budget.consume(1, 0).await;
            drop(shared);
        }
        for shared in staged_bytes {
            budget.consume(1, 0).await;
            drop(shared);
        }
        Ok((candidates, counts, updated))
    }
}

async fn update_strings<'a>(
    original: Option<&'a ArrayRef>,
    updates: impl ExactSizeIterator<Item = Option<&'a str>> + Clone,
    budget: &mut CooperativeBudget,
) -> Result<ArrayRef> {
    let strings = original
        .map(MaybeDictArrayAccessor::<StringArray>::try_new)
        .transpose()?;
    if let Some(original) = original {
        if let Some(dictionary) = original
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
        {
            return update_dictionary_strings(dictionary, updates, budget).await;
        }
        if let Some(dictionary) = original
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
        {
            return update_dictionary_strings(dictionary, updates, budget).await;
        }
    }
    let values = updates.enumerate().map(|(row, update)| {
        update.or_else(|| strings.as_ref().and_then(|strings| strings.str_at(row)))
    });
    let mut bytes = 0;
    for value in values.clone() {
        budget.consume(1, value.map_or(0, str::len)).await;
        bytes = checked_string_bytes(bytes, value.map_or(0, str::len))?;
    }
    let mut builder = StringBuilder::with_capacity(values.len(), bytes);
    for value in values {
        budget.consume(1, value.map_or(0, str::len)).await;
        builder.append_option(value);
    }
    Ok(Arc::new(builder.finish()))
}

async fn update_dictionary_strings<'a, Key: ArrowDictionaryKeyType>(
    original: &'a DictionaryArray<Key>,
    updates: impl ExactSizeIterator<Item = Option<&'a str>>,
    budget: &mut CooperativeBudget,
) -> Result<ArrayRef> {
    let original_values = original
        .values()
        .as_any()
        .downcast_ref::<StringArray>()
        .expect("validated string dictionary");
    let mut remapped = vec![None; original_values.len()];
    let mut values = Vec::new();
    let mut indices = HashMap::new();
    let mut bytes = 0;
    let mut intern = |value: &'a str| -> Result<u16> {
        if let Some(&key) = indices.get(value) {
            return Ok(key);
        }
        let key = u16::try_from(values.len())
            .map_err(|_| arrow_error(arrow::error::ArrowError::DictionaryKeyOverflowError))?;
        bytes = checked_string_bytes(bytes, value.len())?;
        values.push(value);
        let _ = indices.insert(value, key);
        Ok(key)
    };
    let mut keys = Vec::with_capacity(updates.len());
    for (row, update) in updates.enumerate() {
        budget.consume(1, update.map_or(0, str::len)).await;
        if let Some(value) = update {
            keys.push(Some(intern(value)?));
            continue;
        }
        let Some(original_key) = original.key(row) else {
            keys.push(None);
            continue;
        };
        if original_values.is_null(original_key) {
            keys.push(None);
        } else if let Some(key) = remapped[original_key] {
            keys.push(Some(key));
        } else {
            let value = original_values.value(original_key);
            budget.consume(0, value.len()).await;
            let key = intern(value)?;
            remapped[original_key] = Some(key);
            keys.push(Some(key));
        }
    }
    for entry in indices {
        budget.consume(1, 0).await;
        let _ = entry;
    }
    let mut builder = StringBuilder::with_capacity(values.len(), bytes);
    for value in values {
        budget.consume(1, value.len()).await;
        builder.append_value(value);
    }
    let values = Arc::new(builder.finish());
    if Key::DATA_TYPE == DataType::UInt8 && values.len() <= usize::from(u8::MAX) + 1 {
        let mut builder = UInt8Builder::with_capacity(keys.len());
        for key in keys {
            budget.consume(1, 1).await;
            builder.append_option(key.map(|key| key as u8));
        }
        Ok(Arc::new(
            DictionaryArray::<UInt8Type>::try_new(builder.finish(), values).map_err(arrow_error)?,
        ))
    } else {
        let mut builder = UInt16Builder::with_capacity(keys.len());
        for key in keys {
            budget.consume(1, 2).await;
            builder.append_option(key);
        }
        Ok(Arc::new(
            DictionaryArray::<UInt16Type>::try_new(builder.finish(), values)
                .map_err(arrow_error)?,
        ))
    }
}

fn checked_string_bytes(bytes: usize, additional: usize) -> Result<usize> {
    bytes
        .checked_add(additional)
        .filter(|&total| total <= i32::MAX as usize)
        .ok_or_else(|| {
            arrow_error(arrow::error::ArrowError::ComputeError(
                "log parser string output exceeds Arrow's i32 offset limit".into(),
            ))
        })
}

fn column(batch: &RecordBatch, name: &str, data_type: &DataType) -> Result<ArrayRef> {
    Ok(match batch.column_by_name(name) {
        Some(array) => cast(array, data_type).map_err(arrow_error)?,
        None => arrow::array::new_null_array(data_type, batch.num_rows()),
    })
}

fn upsert(fields: &mut Vec<Arc<Field>>, columns: &mut Vec<ArrayRef>, name: &str, array: ArrayRef) {
    match fields.iter().position(|field| field.name() == name) {
        Some(index) => {
            fields[index] = Arc::new(
                fields[index]
                    .as_ref()
                    .clone()
                    .with_data_type(array.data_type().clone()),
            );
            columns[index] = array;
        }
        None => {
            fields.push(Arc::new(Field::new(name, array.data_type().clone(), true)));
            columns.push(array);
        }
    }
}

fn replace(batch: &RecordBatch, name: &str, array: ArrayRef) -> Result<RecordBatch> {
    let mut fields = batch.schema().fields().to_vec();
    let mut columns = batch.columns().to_vec();
    upsert(&mut fields, &mut columns, name, array);
    RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(
            fields,
            batch.schema().metadata().clone(),
        )),
        columns,
    )
    .map_err(arrow_error)
}

fn compute_err(msg: impl Into<String>) -> otel_arrow_dfe_pdata::error::Error {
    arrow_error(arrow::error::ArrowError::ComputeError(msg.into()))
}

fn replace_with_field(batch: &RecordBatch, field: Field, array: ArrayRef) -> Result<RecordBatch> {
    let mut fields = batch.schema().fields().to_vec();
    let mut columns = batch.columns().to_vec();
    let field = Arc::new(field);
    if let Some(index) = fields.iter().position(|f| f.name() == field.name()) {
        fields[index] = field;
        columns[index] = array;
    } else {
        fields.push(field);
        columns.push(array);
    }
    let schema = Arc::new(Schema::new_with_metadata(
        fields,
        batch.schema().metadata().clone(),
    ));
    RecordBatch::try_new(schema, columns).map_err(arrow_error)
}

async fn needs_split_for_u16_ids(
    output: &RecordBatch,
    candidates: &[StagedCandidate],
    budget: &mut CooperativeBudget,
) -> Result<bool> {
    if output.num_rows() <= MAX_U16_ROWS {
        return Ok(false);
    }
    let Some(id_col) = output.column_by_name(consts::ID) else {
        return Ok(true);
    };
    let accessor = MaybeDictArrayAccessor::<UInt16Array>::try_new(id_col)?;
    for (row, candidate) in candidates.iter().enumerate() {
        budget.consume(1, size_of::<u16>()).await;
        if !candidate.attributes.is_empty() && accessor.value_at(row).is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn filter_parent_attrs_for_chunk(
    chunk_logs: &RecordBatch,
    struct_col_name: &str,
    attrs: Option<&RecordBatch>,
    budget: &mut CooperativeBudget,
) -> Result<Option<RecordBatch>> {
    let Some(attrs) = attrs.filter(|rb| rb.num_rows() > 0) else {
        return Ok(None);
    };
    let Some(struct_arr) = chunk_logs
        .column_by_name(struct_col_name)
        .and_then(|c| c.as_any().downcast_ref::<StructArray>())
    else {
        return Ok(None);
    };
    let Some(id_col) = struct_arr.column_by_name(consts::ID) else {
        return Ok(None);
    };
    let id_accessor = MaybeDictArrayAccessor::<UInt16Array>::try_new(id_col)?;
    let mut referenced = HashSet::new();
    for row in 0..chunk_logs.num_rows() {
        budget.consume(1, size_of::<u16>()).await;
        if struct_arr.is_valid(row)
            && let Some(id) = id_accessor.value_at(row)
        {
            let _ = referenced.insert(id);
        }
    }
    if referenced.is_empty() {
        return Ok(None);
    }
    let parent_col = attrs
        .column_by_name(consts::PARENT_ID)
        .ok_or_else(|| compute_err(format!("{struct_col_name} attrs missing parent_id column")))?;
    let parent_ids = MaybeDictArrayAccessor::<UInt16Array>::try_new(parent_col)?;
    let mut mask = BooleanBuilder::with_capacity(attrs.num_rows());
    let mut kept = 0usize;
    for row in 0..attrs.num_rows() {
        budget.consume(1, size_of::<u16>()).await;
        let keep = parent_ids
            .value_at(row)
            .is_some_and(|pid| referenced.contains(&pid));
        kept += usize::from(keep);
        mask.append_value(keep);
    }
    if kept == 0 {
        return Ok(None);
    }
    if kept == attrs.num_rows() {
        return Ok(Some(attrs.clone()));
    }
    let filtered =
        arrow::compute::filter_record_batch(attrs, &mask.finish()).map_err(arrow_error)?;
    Ok(Some(filtered))
}

async fn resolve_log_ids(
    output: &RecordBatch,
    candidates: &[StagedCandidate],
    restrict_existing: bool,
    budget: &mut CooperativeBudget,
) -> Result<(RecordBatch, Vec<Option<u16>>, Option<HashMap<u16, u16>>)> {
    let num_rows = output.num_rows();
    let has_extracted = candidates.iter().any(|c| !c.attributes.is_empty());
    let (mut row_ids, needs_fill) = match output.column_by_name(consts::ID) {
        Some(id_col) => {
            let accessor = MaybeDictArrayAccessor::<UInt16Array>::try_new(id_col)?;
            let mut row_ids = Vec::with_capacity(num_rows);
            let mut needs_fill = false;
            for (row, candidate) in candidates.iter().enumerate() {
                budget.consume(1, size_of::<u16>()).await;
                let id = accessor.value_at(row);
                needs_fill |= id.is_none() && !candidate.attributes.is_empty();
                row_ids.push(id);
            }
            (row_ids, needs_fill)
        }
        None => (Vec::new(), has_extracted),
    };
    if !needs_fill {
        let filter_map = if restrict_existing {
            // Restrict existing LogAttrs to parent_ids owned by this split chunk
            // (empty map drops attrs owned by sibling chunks or orphans).
            let mut map = HashMap::new();
            for id in row_ids.iter().copied().flatten() {
                budget.consume(1, size_of::<u16>()).await;
                let _ = map.insert(id, id);
            }
            Some(map)
        } else {
            None
        };
        return Ok((output.clone(), row_ids, filter_map));
    }
    if num_rows > MAX_U16_ROWS {
        return Err(compute_err("log batch exceeds u16 id limit"));
    }
    row_ids.resize(num_rows, None);

    // Reassign monotonic 0..num_rows IDs so downstream root-batch sorting by
    // (resource_id, scope_id, id) preserves original log record order, and remap
    // existing LogAttrs parent_id values accordingly (empty map drops orphans).
    let mut old_to_new = HashMap::new();
    let mut builder = UInt16Builder::with_capacity(num_rows);
    for (row, slot) in row_ids.iter_mut().enumerate() {
        budget.consume(1, size_of::<u16>()).await;
        let new_id = row as u16;
        if let Some(old_id) = *slot {
            let _ = old_to_new.insert(old_id, new_id);
        }
        *slot = Some(new_id);
        builder.append_value(new_id);
    }
    let field = Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding();
    let updated = replace_with_field(output, field, Arc::new(builder.finish()))?;
    Ok((updated, row_ids, Some(old_to_new)))
}

// Plans dictionary (u8/u16) vs native representation for byte/string columns and validates
// Arrow's signed i32 offset limit upfront so column construction never triggers synchronous
// dictionary-to-native replay.
struct ByteColPlan<'a> {
    dict: Option<(HashMap<&'a [u8], u16>, Vec<&'a [u8]>)>,
    dict_bytes: usize,
    total_bytes: usize,
    count: usize,
}

impl<'a> ByteColPlan<'a> {
    fn new() -> Self {
        Self {
            dict: Some((HashMap::new(), Vec::new())),
            dict_bytes: 0,
            total_bytes: 0,
            count: 0,
        }
    }

    fn record(&mut self, value: &'a [u8]) -> Result<()> {
        self.count += 1;
        self.total_bytes = self.total_bytes.saturating_add(value.len());
        let Some((indices, values)) = &mut self.dict else {
            let _ = checked_string_bytes(self.total_bytes, 0)?;
            return Ok(());
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = indices.entry(value) {
            if values.len() > usize::from(u16::MAX) {
                self.dict = None;
                let _ = checked_string_bytes(self.total_bytes, 0)?;
                return Ok(());
            }
            self.dict_bytes = checked_string_bytes(self.dict_bytes, value.len())?;
            let idx = values.len() as u16;
            values.push(value);
            let _ = slot.insert(idx);
        }
        Ok(())
    }
}

struct IntColPlan {
    dict: Option<(HashMap<i64, u16>, Vec<i64>)>,
    count: usize,
}

impl IntColPlan {
    fn new() -> Self {
        Self {
            dict: Some((HashMap::new(), Vec::new())),
            count: 0,
        }
    }

    fn record(&mut self, value: i64) {
        self.count += 1;
        let Some((indices, values)) = &mut self.dict else {
            return;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = indices.entry(value) {
            if values.len() > usize::from(u16::MAX) {
                self.dict = None;
                return;
            }
            let idx = values.len() as u16;
            values.push(value);
            let _ = slot.insert(idx);
        }
    }
}

struct ExistingLogAttrs<'a> {
    num_rows: usize,
    parent_ids: MaybeDictArrayAccessor<'a, UInt16Array>,
    keys: MaybeDictArrayAccessor<'a, StringArray>,
    types: MaybeDictArrayAccessor<'a, UInt8Array>,
    strs: Option<MaybeDictArrayAccessor<'a, StringArray>>,
    ints: Option<MaybeDictArrayAccessor<'a, Int64Array>>,
    doubles: Option<MaybeDictArrayAccessor<'a, Float64Array>>,
    bools: Option<&'a BooleanArray>,
    bytes: Option<ByteArrayAccessor<'a>>,
    sers: Option<ByteArrayAccessor<'a>>,
}

impl<'a> ExistingLogAttrs<'a> {
    fn try_new(existing: &'a RecordBatch) -> Result<Self> {
        let req_col = |name: &str| {
            existing
                .column_by_name(name)
                .ok_or_else(|| compute_err(format!("LogAttrs missing {name} column")))
        };
        Ok(Self {
            num_rows: existing.num_rows(),
            parent_ids: MaybeDictArrayAccessor::<UInt16Array>::try_new(req_col(
                consts::PARENT_ID,
            )?)?,
            keys: MaybeDictArrayAccessor::<StringArray>::try_new(req_col(consts::ATTRIBUTE_KEY)?)?,
            types: MaybeDictArrayAccessor::<UInt8Array>::try_new(req_col(consts::ATTRIBUTE_TYPE)?)?,
            strs: existing
                .column_by_name(consts::ATTRIBUTE_STR)
                .map(MaybeDictArrayAccessor::<StringArray>::try_new)
                .transpose()?,
            ints: existing
                .column_by_name(consts::ATTRIBUTE_INT)
                .map(MaybeDictArrayAccessor::<Int64Array>::try_new)
                .transpose()?,
            doubles: existing
                .column_by_name(consts::ATTRIBUTE_DOUBLE)
                .map(MaybeDictArrayAccessor::<Float64Array>::try_new)
                .transpose()?,
            bools: existing
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .map(|col| {
                    col.as_any()
                        .downcast_ref::<BooleanArray>()
                        .ok_or_else(|| compute_err("LogAttrs bool column has unexpected type"))
                })
                .transpose()?,
            bytes: existing
                .column_by_name(consts::ATTRIBUTE_BYTES)
                .map(ByteArrayAccessor::try_new)
                .transpose()?,
            sers: existing
                .column_by_name(consts::ATTRIBUTE_SER)
                .map(ByteArrayAccessor::try_new)
                .transpose()?,
        })
    }

    fn row_meta(
        &self,
        row: usize,
        remap: Option<&HashMap<u16, u16>>,
    ) -> Result<Option<(u16, &'a str, AttributeValueType)>> {
        let (Some(raw_parent_id), Some(key), Some(raw_type)) = (
            self.parent_ids.value_at(row),
            self.keys.str_at(row),
            self.types.value_at(row),
        ) else {
            return Ok(None);
        };
        let parent_id = match remap {
            Some(remap) => match remap.get(&raw_parent_id) {
                Some(&mapped) => mapped,
                None => return Ok(None),
            },
            None => raw_parent_id,
        };
        let value_type = AttributeValueType::try_from(raw_type)
            .map_err(|_| compute_err(format!("unsupported LogAttrs value type {raw_type}")))?;
        Ok(Some((parent_id, key, value_type)))
    }
}

enum StrColBuilder<'a> {
    Dict8 {
        indices: HashMap<&'a [u8], u16>,
        values: ArrayRef,
        keys: UInt8Builder,
    },
    Dict16 {
        indices: HashMap<&'a [u8], u16>,
        values: ArrayRef,
        keys: UInt16Builder,
    },
    Native(StringBuilder),
}

impl<'a> StrColBuilder<'a> {
    async fn from_plan(
        plan: ByteColPlan<'a>,
        total_rows: usize,
        allow_u8_dict: bool,
        budget: &mut CooperativeBudget,
    ) -> Self {
        let Some((indices, values)) = plan.dict else {
            return Self::Native(StringBuilder::with_capacity(total_rows, plan.total_bytes));
        };
        let mut val_builder = StringBuilder::with_capacity(values.len(), plan.dict_bytes);
        for val in values {
            budget.consume(1, val.len()).await;
            val_builder.append_value(
                std::str::from_utf8(val).expect("planned string column contains valid UTF-8"),
            );
        }
        let values: ArrayRef = Arc::new(val_builder.finish());
        if allow_u8_dict && values.len() <= usize::from(u8::MAX) + 1 {
            Self::Dict8 {
                indices,
                values,
                keys: UInt8Builder::with_capacity(total_rows),
            }
        } else {
            Self::Dict16 {
                indices,
                values,
                keys: UInt16Builder::with_capacity(total_rows),
            }
        }
    }

    fn append_value(&mut self, value: &str) {
        match self {
            Self::Dict8 { indices, keys, .. } => {
                keys.append_value(indices[value.as_bytes()] as u8);
            }
            Self::Dict16 { indices, keys, .. } => {
                keys.append_value(indices[value.as_bytes()]);
            }
            Self::Native(builder) => builder.append_value(value),
        }
    }

    fn append_null(&mut self) {
        match self {
            Self::Dict8 { keys, .. } => keys.append_null(),
            Self::Dict16 { keys, .. } => keys.append_null(),
            Self::Native(builder) => builder.append_null(),
        }
    }

    fn finish(self) -> Result<ArrayRef> {
        match self {
            Self::Dict8 {
                mut keys, values, ..
            } => Ok(Arc::new(
                DictionaryArray::<UInt8Type>::try_new(keys.finish(), values)
                    .map_err(arrow_error)?,
            )),
            Self::Dict16 {
                mut keys, values, ..
            } => Ok(Arc::new(
                DictionaryArray::<UInt16Type>::try_new(keys.finish(), values)
                    .map_err(arrow_error)?,
            )),
            Self::Native(mut builder) => Ok(Arc::new(builder.finish())),
        }
    }
}

enum BinColBuilder<'a> {
    Dict16 {
        indices: HashMap<&'a [u8], u16>,
        values: ArrayRef,
        keys: UInt16Builder,
    },
    Native(BinaryBuilder),
}

impl<'a> BinColBuilder<'a> {
    async fn from_plan(
        plan: ByteColPlan<'a>,
        total_rows: usize,
        budget: &mut CooperativeBudget,
    ) -> Self {
        let Some((indices, values)) = plan.dict else {
            return Self::Native(BinaryBuilder::with_capacity(total_rows, plan.total_bytes));
        };
        let mut val_builder = BinaryBuilder::with_capacity(values.len(), plan.dict_bytes);
        for val in values {
            budget.consume(1, val.len()).await;
            val_builder.append_value(val);
        }
        Self::Dict16 {
            indices,
            values: Arc::new(val_builder.finish()),
            keys: UInt16Builder::with_capacity(total_rows),
        }
    }

    fn append_value(&mut self, value: &[u8]) {
        match self {
            Self::Dict16 { indices, keys, .. } => keys.append_value(indices[value]),
            Self::Native(builder) => builder.append_value(value),
        }
    }

    fn append_null(&mut self) {
        match self {
            Self::Dict16 { keys, .. } => keys.append_null(),
            Self::Native(builder) => builder.append_null(),
        }
    }

    fn finish(self) -> Result<ArrayRef> {
        match self {
            Self::Dict16 {
                mut keys, values, ..
            } => Ok(Arc::new(
                DictionaryArray::<UInt16Type>::try_new(keys.finish(), values)
                    .map_err(arrow_error)?,
            )),
            Self::Native(mut builder) => Ok(Arc::new(builder.finish())),
        }
    }
}

enum IntColBuilder {
    Dict16 {
        indices: HashMap<i64, u16>,
        values: ArrayRef,
        keys: UInt16Builder,
    },
    Native(Int64Builder),
}

impl IntColBuilder {
    async fn from_plan(
        plan: IntColPlan,
        total_rows: usize,
        budget: &mut CooperativeBudget,
    ) -> Self {
        let Some((indices, values)) = plan.dict else {
            return Self::Native(Int64Builder::with_capacity(total_rows));
        };
        let mut val_builder = Int64Builder::with_capacity(values.len());
        for val in values {
            budget.consume(1, size_of::<i64>()).await;
            val_builder.append_value(val);
        }
        Self::Dict16 {
            indices,
            values: Arc::new(val_builder.finish()),
            keys: UInt16Builder::with_capacity(total_rows),
        }
    }

    fn append_value(&mut self, value: i64) {
        match self {
            Self::Dict16 { indices, keys, .. } => keys.append_value(indices[&value]),
            Self::Native(builder) => builder.append_value(value),
        }
    }

    fn append_null(&mut self) {
        match self {
            Self::Dict16 { keys, .. } => keys.append_null(),
            Self::Native(builder) => builder.append_null(),
        }
    }

    fn finish(self) -> Result<ArrayRef> {
        match self {
            Self::Dict16 {
                mut keys, values, ..
            } => Ok(Arc::new(
                DictionaryArray::<UInt16Type>::try_new(keys.finish(), values)
                    .map_err(arrow_error)?,
            )),
            Self::Native(mut builder) => Ok(Arc::new(builder.finish())),
        }
    }
}

enum LogAttrCell<'a> {
    Empty,
    Str(&'a str),
    Int(i64),
    Double(f64),
    Bool(bool),
    Bytes(&'a [u8]),
    Map(&'a [u8]),
    Slice(&'a [u8]),
}

struct CooperativeLogAttrsBuilder<'a> {
    parent_ids: UInt16Builder,
    keys: StrColBuilder<'a>,
    types: UInt8Builder,
    strs: Option<StrColBuilder<'a>>,
    ints: Option<IntColBuilder>,
    doubles: Option<Float64Builder>,
    bools: Option<BooleanBuilder>,
    bytes: Option<BinColBuilder<'a>>,
    sers: Option<BinColBuilder<'a>>,
}

impl<'a> CooperativeLogAttrsBuilder<'a> {
    fn append(&mut self, parent_id: u16, key: &str, cell: LogAttrCell<'_>) {
        let value_type = match cell {
            LogAttrCell::Empty => AttributeValueType::Empty,
            LogAttrCell::Str(_) => AttributeValueType::Str,
            LogAttrCell::Int(_) => AttributeValueType::Int,
            LogAttrCell::Double(_) => AttributeValueType::Double,
            LogAttrCell::Bool(_) => AttributeValueType::Bool,
            LogAttrCell::Bytes(_) => AttributeValueType::Bytes,
            LogAttrCell::Map(_) => AttributeValueType::Map,
            LogAttrCell::Slice(_) => AttributeValueType::Slice,
        };
        self.parent_ids.append_value(parent_id);
        self.keys.append_value(key);
        self.types.append_value(value_type as u8);
        if let Some(c) = &mut self.strs {
            match cell {
                LogAttrCell::Str(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
        if let Some(c) = &mut self.ints {
            match cell {
                LogAttrCell::Int(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
        if let Some(c) = &mut self.doubles {
            match cell {
                LogAttrCell::Double(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
        if let Some(c) = &mut self.bools {
            match cell {
                LogAttrCell::Bool(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
        if let Some(c) = &mut self.bytes {
            match cell {
                LogAttrCell::Bytes(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
        if let Some(c) = &mut self.sers {
            match cell {
                LogAttrCell::Map(v) | LogAttrCell::Slice(v) => c.append_value(v),
                _ => c.append_null(),
            }
        }
    }

    fn finish(mut self) -> Result<RecordBatch> {
        let mut fields = Vec::with_capacity(9);
        let mut columns: Vec<ArrayRef> = Vec::with_capacity(9);
        let parent_id: ArrayRef = Arc::new(self.parent_ids.finish());
        fields.push(
            Field::new(consts::PARENT_ID, parent_id.data_type().clone(), false)
                .with_plain_encoding(),
        );
        columns.push(parent_id);

        let keys = self.keys.finish()?;
        fields.push(Field::new(
            consts::ATTRIBUTE_KEY,
            keys.data_type().clone(),
            false,
        ));
        columns.push(keys);

        let types: ArrayRef = Arc::new(self.types.finish());
        fields.push(Field::new(
            consts::ATTRIBUTE_TYPE,
            types.data_type().clone(),
            false,
        ));
        columns.push(types);

        if let Some(strs) = self.strs {
            let arr = strs.finish()?;
            fields.push(Field::new(
                consts::ATTRIBUTE_STR,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        if let Some(ints) = self.ints {
            let arr = ints.finish()?;
            fields.push(Field::new(
                consts::ATTRIBUTE_INT,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        if let Some(mut doubles) = self.doubles {
            let arr: ArrayRef = Arc::new(doubles.finish());
            fields.push(Field::new(
                consts::ATTRIBUTE_DOUBLE,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        if let Some(mut bools) = self.bools {
            let arr: ArrayRef = Arc::new(bools.finish());
            fields.push(Field::new(
                consts::ATTRIBUTE_BOOL,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        if let Some(bytes) = self.bytes {
            let arr = bytes.finish()?;
            fields.push(Field::new(
                consts::ATTRIBUTE_BYTES,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        if let Some(sers) = self.sers {
            let arr = sers.finish()?;
            fields.push(Field::new(
                consts::ATTRIBUTE_SER,
                arr.data_type().clone(),
                true,
            ));
            columns.push(arr);
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).map_err(arrow_error)
    }
}

async fn update_log_attributes<'a>(
    output: &RecordBatch,
    existing_attrs: Option<&'a RecordBatch>,
    candidates: &'a [StagedCandidate],
    restrict_existing: bool,
    budget: &mut CooperativeBudget,
) -> Result<(RecordBatch, Option<RecordBatch>)> {
    let (updated_output, row_ids, parent_id_remap) =
        resolve_log_ids(output, candidates, restrict_existing, budget).await?;

    let existing = match existing_attrs {
        Some(rb)
            if rb.num_rows() > 0 && !parent_id_remap.as_ref().is_some_and(HashMap::is_empty) =>
        {
            Some(ExistingLogAttrs::try_new(rb)?)
        }
        _ => None,
    };

    let mut overridden: HashSet<(u16, &'a str)> = HashSet::new();
    let mut unpacked_keys: HashSet<(u16, &'a str)> = HashSet::new();
    let mut preserved_existing: HashSet<(u16, &'a str)> = HashSet::new();
    if existing.is_some() {
        let explicit_cap: usize = candidates.iter().map(|c| c.explicit_attrs).sum();
        let unpacked_cap: usize = candidates
            .iter()
            .map(|c| c.attributes.len() - c.explicit_attrs)
            .sum();
        overridden.reserve(explicit_cap);
        unpacked_keys.reserve(unpacked_cap);
        for (row, candidate) in candidates.iter().enumerate() {
            if candidate.attributes.is_empty() {
                continue;
            }
            let parent_id = row_ids[row].expect("assigned parent id");
            for (idx, (key, _)) in candidate.attributes.iter().enumerate() {
                budget.consume(1, 0).await;
                if idx < candidate.explicit_attrs {
                    let _ = overridden.insert((parent_id, key.as_ref()));
                } else {
                    let _ = unpacked_keys.insert((parent_id, key.as_ref()));
                }
            }
        }
    }

    // Pass 1: cooperatively determine surviving row count, collisions, dictionary vs native
    // layouts, and Arrow i32 byte budgets before allocating output column buffers.
    let mut total_rows = 0usize;
    let mut key_plan = ByteColPlan::new();
    let mut str_plan = ByteColPlan::new();
    let mut int_plan = IntColPlan::new();
    let mut double_count = 0usize;
    let mut bool_count = 0usize;
    let mut bytes_plan = ByteColPlan::new();
    let mut ser_plan = ByteColPlan::new();

    if let Some(existing) = &existing {
        for row in 0..existing.num_rows {
            let Some((parent_id, key, value_type)) =
                existing.row_meta(row, parent_id_remap.as_ref())?
            else {
                budget.consume(1, 0).await;
                continue;
            };
            if overridden.contains(&(parent_id, key)) {
                budget.consume(1, 0).await;
                continue;
            }
            if unpacked_keys.contains(&(parent_id, key)) {
                let _ = preserved_existing.insert((parent_id, key));
            }
            total_rows += 1;
            key_plan.record(key.as_bytes())?;
            let val_bytes = match value_type {
                AttributeValueType::Empty => 0,
                AttributeValueType::Str => {
                    let value = existing
                        .strs
                        .as_ref()
                        .and_then(|col| col.str_at(row))
                        .unwrap_or_default();
                    str_plan.record(value.as_bytes())?;
                    value.len()
                }
                AttributeValueType::Int => {
                    int_plan.record(
                        existing
                            .ints
                            .as_ref()
                            .and_then(|col| col.value_at(row))
                            .unwrap_or_default(),
                    );
                    0
                }
                AttributeValueType::Double => {
                    double_count += 1;
                    0
                }
                AttributeValueType::Bool => {
                    if existing.bools.is_some_and(|col| col.is_valid(row)) {
                        bool_count += 1;
                    }
                    0
                }
                AttributeValueType::Bytes => {
                    let value = existing
                        .bytes
                        .as_ref()
                        .and_then(|col| col.slice_at(row))
                        .unwrap_or_default();
                    bytes_plan.record(value)?;
                    value.len()
                }
                AttributeValueType::Map | AttributeValueType::Slice => {
                    if let Some(value) = existing.sers.as_ref().and_then(|col| col.slice_at(row)) {
                        ser_plan.record(value)?;
                        value.len()
                    } else {
                        0
                    }
                }
            };
            budget.consume(1, key.len() + val_bytes).await;
        }
    }

    for (row, candidate) in candidates.iter().enumerate() {
        if candidate.attributes.is_empty() {
            continue;
        }
        let parent_id = row_ids[row].expect("assigned parent id");
        for (idx, (key, value)) in candidate.attributes.iter().enumerate() {
            if idx >= candidate.explicit_attrs
                && preserved_existing.contains(&(parent_id, key.as_ref()))
            {
                budget.consume(1, 0).await;
                continue;
            }
            total_rows += 1;
            key_plan.record(key.as_bytes())?;
            let val_bytes = match value {
                AttrValue::Str(s) => {
                    str_plan.record(s.as_bytes())?;
                    s.len()
                }
                AttrValue::Int(v) => {
                    int_plan.record(*v);
                    0
                }
                AttrValue::Double(_) => {
                    double_count += 1;
                    0
                }
                AttrValue::Bool(_) => {
                    bool_count += 1;
                    0
                }
                AttrValue::Map(b) | AttrValue::Slice(b) => {
                    ser_plan.record(b.as_ref())?;
                    b.len()
                }
            };
            budget.consume(1, key.len() + val_bytes).await;
        }
    }

    if total_rows == 0 {
        return Ok((updated_output, None));
    }

    // Pass 2: build each column directly in its planned representation (dictionary or native)
    // with preallocated capacity and cooperative yielding on every row and byte copy.
    let mut builder = CooperativeLogAttrsBuilder {
        parent_ids: UInt16Builder::with_capacity(total_rows),
        keys: StrColBuilder::from_plan(key_plan, total_rows, true, budget).await,
        types: UInt8Builder::with_capacity(total_rows),
        strs: if str_plan.count > 0 {
            Some(StrColBuilder::from_plan(str_plan, total_rows, false, budget).await)
        } else {
            None
        },
        ints: if int_plan.count > 0 {
            Some(IntColBuilder::from_plan(int_plan, total_rows, budget).await)
        } else {
            None
        },
        doubles: (double_count > 0).then(|| Float64Builder::with_capacity(total_rows)),
        bools: (bool_count > 0).then(|| BooleanBuilder::with_capacity(total_rows)),
        bytes: if bytes_plan.count > 0 {
            Some(BinColBuilder::from_plan(bytes_plan, total_rows, budget).await)
        } else {
            None
        },
        sers: if ser_plan.count > 0 {
            Some(BinColBuilder::from_plan(ser_plan, total_rows, budget).await)
        } else {
            None
        },
    };

    if let Some(existing) = &existing {
        for row in 0..existing.num_rows {
            let Some((parent_id, key, value_type)) =
                existing.row_meta(row, parent_id_remap.as_ref())?
            else {
                budget.consume(1, 0).await;
                continue;
            };
            if overridden.contains(&(parent_id, key)) {
                budget.consume(1, 0).await;
                continue;
            }
            // OTAP omits all-default str, int, double, and bytes columns
            // (`default_values_optional: true`), so missing columns or null
            // slots resolve to each type's default rather than `Empty`.
            let (cell, val_bytes) = match value_type {
                AttributeValueType::Empty => (LogAttrCell::Empty, 0),
                AttributeValueType::Str => {
                    let value = existing
                        .strs
                        .as_ref()
                        .and_then(|col| col.str_at(row))
                        .unwrap_or_default();
                    (LogAttrCell::Str(value), value.len())
                }
                AttributeValueType::Int => (
                    LogAttrCell::Int(
                        existing
                            .ints
                            .as_ref()
                            .and_then(|col| col.value_at(row))
                            .unwrap_or_default(),
                    ),
                    0,
                ),
                AttributeValueType::Double => (
                    LogAttrCell::Double(
                        existing
                            .doubles
                            .as_ref()
                            .and_then(|col| col.value_at(row))
                            .unwrap_or_default(),
                    ),
                    0,
                ),
                AttributeValueType::Bool => (
                    existing
                        .bools
                        .filter(|col| col.is_valid(row))
                        .map_or(LogAttrCell::Empty, |col| LogAttrCell::Bool(col.value(row))),
                    0,
                ),
                AttributeValueType::Bytes => {
                    let value = existing
                        .bytes
                        .as_ref()
                        .and_then(|col| col.slice_at(row))
                        .unwrap_or_default();
                    (LogAttrCell::Bytes(value), value.len())
                }
                AttributeValueType::Map | AttributeValueType::Slice => {
                    if let Some(value) = existing.sers.as_ref().and_then(|col| col.slice_at(row)) {
                        let cell = if matches!(value_type, AttributeValueType::Map) {
                            LogAttrCell::Map(value)
                        } else {
                            LogAttrCell::Slice(value)
                        };
                        (cell, value.len())
                    } else {
                        (LogAttrCell::Empty, 0)
                    }
                }
            };
            builder.append(parent_id, key, cell);
            budget.consume(1, key.len() + val_bytes).await;
        }
    }

    for (row, candidate) in candidates.iter().enumerate() {
        if candidate.attributes.is_empty() {
            continue;
        }
        let parent_id = row_ids[row].expect("assigned parent id");
        for (idx, (key, value)) in candidate.attributes.iter().enumerate() {
            if idx >= candidate.explicit_attrs
                && preserved_existing.contains(&(parent_id, key.as_ref()))
            {
                budget.consume(1, 0).await;
                continue;
            }
            let (cell, val_bytes) = match value {
                AttrValue::Str(s) => (LogAttrCell::Str(s.as_ref()), s.len()),
                AttrValue::Int(v) => (LogAttrCell::Int(*v), 0),
                AttrValue::Double(v) => (LogAttrCell::Double(*v), 0),
                AttrValue::Bool(v) => (LogAttrCell::Bool(*v), 0),
                AttrValue::Map(b) => (LogAttrCell::Map(b.as_ref()), b.len()),
                AttrValue::Slice(b) => (LogAttrCell::Slice(b.as_ref()), b.len()),
            };
            builder.append(parent_id, key.as_ref(), cell);
            budget.consume(1, key.len() + val_bytes).await;
        }
    }

    let attrs_batch = builder.finish()?;
    // Downstream consumers (BatchSorter, OtapLogsView, transport_optimize_encode_attrs)
    // do not require LogAttrs sorted by parent_id, matching upsert_attributes.
    Ok((updated_output, Some(attrs_batch)))
}

fn arrow_error(source: arrow::error::ArrowError) -> otel_arrow_dfe_pdata::error::Error {
    otel_arrow_dfe_pdata::error::Error::WriteRecordBatch { source }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otel_arrow_dfe_pdata::{
        otap::transform::sanitize::sanitize_otap_batch,
        proto::opentelemetry::{common::v1::AnyValue, logs::v1::LogRecord},
        testing::round_trip::to_otap_logs,
    };

    /// Scenario: Many rows reference one valid dictionary body with large mapped strings.
    /// Guarantees: Staging retains one allocation per distinct mapped string, not per row.
    #[tokio::test(flavor = "current_thread")]
    async fn candidate_staging_shares_repeated_strings() {
        let text = "x".repeat(16 * 1024);
        let input = serde_json::json!({"body": text, "sev": text}).to_string();
        let rows = 128;
        let strings = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![0; rows]),
            Arc::new(StringArray::from(vec![input.as_str()])),
        )
        .unwrap();
        let body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1; rows])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    strings.data_type().clone(),
                    true,
                )),
                Arc::new(strings) as ArrayRef,
            ),
        ]);
        let config = serde_json::json!({"format":"json", "body":{"source":"/body"},
            "severity":{"source":"/sev", "mapping":{text.clone():9}}, "on_error":"preserve",
            "limits":{"max_input_bytes":65536,"max_scratch_bytes":1048576,"max_pattern_bytes":100,
                "max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let times = TimestampNanosecondArray::from(vec![0; rows]);
        let (candidates, counts, _) = parser
            .stage_candidates(
                &body,
                &times,
                &times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(counts.0, [0; 7]);
        let mut allocations = HashSet::new();
        for candidate in &candidates {
            let body = candidate.body.as_deref().unwrap();
            let (severity, number) = candidate.severity.as_ref().unwrap();
            assert_eq!(body, text);
            assert_eq!(severity.as_ref(), text);
            assert_eq!(*number, 9);
            let _ = allocations.insert(body.as_ptr());
            let _ = allocations.insert(severity.as_ptr());
        }
        assert_eq!(
            allocations.len(),
            1,
            "staged strings must share their allocation"
        );
    }

    /// Scenario: Shared bodies have distinct timestamps, a missing fallback, and unsupported rows.
    /// Guarantees: Text sharing preserves per-row fallbacks, counters and all-or-nothing mappings.
    #[tokio::test(flavor = "current_thread")]
    async fn candidate_staging_preserves_row_specific_outcomes() {
        let strings = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![Some(0), Some(0), Some(0), Some(0), Some(0), None]),
            Arc::new(StringArray::from(vec![
                r#"{"body":"changed","sev":"INFO"}"#,
            ])),
        )
        .unwrap();
        let body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1, 1, 1, 1, 2, 1])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    strings.data_type().clone(),
                    true,
                )),
                Arc::new(strings) as ArrayRef,
            ),
        ]);
        let config = serde_json::json!({"format":"json", "body":{"source":"/body"},
            "timestamp":{"source":"/ts","format":"rfc3339","on_missing":"observed"},
            "severity":{"source":"/sev","mapping":{"INFO":9}}, "on_error":"preserve",
            "limits":{"max_input_bytes":1024,"max_scratch_bytes":8192,"max_pattern_bytes":100,
                "max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let event = TimestampNanosecondArray::from(vec![11, 0, 0, 0, 0, 0]);
        let observed = TimestampNanosecondArray::from(vec![101, 202, 0, 404, 505, 606]);
        let (candidates, counts, _) = parser
            .stage_candidates(
                &body,
                &event,
                &observed,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(counts.0, [0, 0, 0, 1, 0, 2, 2]);
        assert_eq!(candidates[0].timestamp, None);
        assert_eq!(candidates[1].timestamp, Some(202));
        assert_eq!(candidates[3].timestamp, Some(404));
        for row in [0, 1, 3] {
            let candidate = &candidates[row];
            let text = candidate.body.as_ref().unwrap();
            assert_eq!(text.as_ref(), "changed");
            assert!(Rc::ptr_eq(text, candidates[0].body.as_ref().unwrap()));
            let (severity, number) = candidate.severity.as_ref().unwrap();
            assert_eq!(severity.as_ref(), "INFO");
            assert_eq!(*number, 9);
            assert!(Rc::ptr_eq(
                severity,
                &candidates[0].severity.as_ref().unwrap().0
            ));
        }
        for row in [2, 4, 5] {
            let candidate = &candidates[row];
            assert!(candidate.body.is_none());
            assert!(candidate.timestamp.is_none());
            assert!(candidate.severity.is_none());
        }
    }

    /// Scenario: One valid body changes beside repeated dictionary-backed malformed bodies.
    /// Guarantees: Body values stay shared and logically intact, including after sanitization.
    #[tokio::test(flavor = "current_thread")]
    async fn body_update_preserves_shared_unchanged_values() {
        let large_body = "x".repeat(16 * 1024);
        let repeated_rows = 128;
        let mut keys = vec![0; repeated_rows];
        keys.push(1);
        let dictionary = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(keys),
            Arc::new(StringArray::from(vec![
                large_body.as_str(),
                r#"{"body":"changed"}"#,
            ])),
        )
        .unwrap();
        let mut batch = to_otap_logs(vec![
            LogRecord::build()
                .body(AnyValue::new_string("placeholder"))
                .finish();
            repeated_rows + 1
        ]);
        let root = batch.root_record_batch().unwrap();
        let body = root
            .column_by_name(consts::BODY)
            .unwrap()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();
        let mut fields = body.fields().to_vec();
        let mut columns = body.columns().to_vec();
        upsert(
            &mut fields,
            &mut columns,
            consts::ATTRIBUTE_STR,
            Arc::new(dictionary),
        );
        let body = StructArray::try_new(fields.into(), columns, body.nulls().cloned()).unwrap();
        let root = replace(root, consts::BODY, Arc::new(body)).unwrap();
        batch.set(batch.root_payload_type(), root).unwrap();
        let config = serde_json::json!({"format":"json", "body":{"source":"/body"}, "on_error":"preserve",
            "limits":{"max_input_bytes":16384,"max_scratch_bytes":262144,"max_pattern_bytes":100,
                "max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let (mut outputs, counts) = parser.apply(batch).await.unwrap();
        assert_eq!(outputs.len(), 1);
        let mut output = outputs.pop().unwrap();
        assert_eq!(
            counts.0[DataError::Extraction as usize],
            repeated_rows as u64
        );
        for sanitize in [false, true] {
            if sanitize {
                sanitize_otap_batch(&mut output).unwrap();
            }
            let body = output
                .root_record_batch()
                .unwrap()
                .column_by_name(consts::BODY)
                .unwrap()
                .as_any()
                .downcast_ref::<StructArray>()
                .unwrap();
            let strings = body.column_by_name(consts::ATTRIBUTE_STR).unwrap();
            let dictionary = strings
                .as_any()
                .downcast_ref::<DictionaryArray<UInt16Type>>()
                .expect("unchanged bodies must stay shared with schema-compatible keys");
            let values = dictionary
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(values.len(), 2);
            assert_eq!(
                values.value_data().len(),
                large_body.len() + "changed".len()
            );
            let accessor = MaybeDictArrayAccessor::<StringArray>::try_new(strings).unwrap();
            for row in 0..repeated_rows {
                assert_eq!(accessor.str_at(row), Some(large_body.as_str()));
            }
            assert_eq!(accessor.str_at(repeated_rows), Some("changed"));
        }
    }

    /// Scenario: One severity mapping changes beside a repeated large severity and a null text.
    /// Guarantees: Text sharing, nulls and unchanged numbers survive parsing and sanitization.
    #[tokio::test(flavor = "current_thread")]
    async fn severity_update_preserves_shared_unchanged_values() {
        let large_text = "x".repeat(16 * 1024);
        let repeated_rows = 128;
        let mut logs = vec![
            LogRecord::build()
                .body(AnyValue::new_string("malformed"))
                .severity_number(17)
                .finish();
            repeated_rows
        ];
        logs.push(
            LogRecord::build()
                .body(AnyValue::new_string(r#"{"sev":"INFO"}"#))
                .severity_number(17)
                .finish(),
        );
        logs.push(
            LogRecord::build()
                .body(AnyValue::new_string("malformed"))
                .severity_number(17)
                .finish(),
        );
        let mut keys = vec![Some(0); repeated_rows];
        keys.extend([Some(1), None]);
        let dictionary = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(keys),
            Arc::new(StringArray::from(vec![large_text.as_str(), "old"])),
        )
        .unwrap();
        let mut batch = to_otap_logs(logs);
        let root = replace(
            batch.root_record_batch().unwrap(),
            consts::SEVERITY_TEXT,
            Arc::new(dictionary),
        )
        .unwrap();
        batch.set(batch.root_payload_type(), root).unwrap();
        let config = serde_json::json!({"format":"json", "severity":{"source":"/sev","mapping":{"INFO":9}},
            "on_error":"preserve", "limits":{"max_input_bytes":1024,"max_scratch_bytes":8192,
                "max_pattern_bytes":100,"max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let (mut outputs, counts) = parser.apply(batch).await.unwrap();
        assert_eq!(outputs.len(), 1);
        let mut output = outputs.pop().unwrap();
        assert_eq!(
            counts.0[DataError::Extraction as usize],
            (repeated_rows + 1) as u64
        );
        for sanitize in [false, true] {
            if sanitize {
                sanitize_otap_batch(&mut output).unwrap();
            }
            let root = output.root_record_batch().unwrap();
            let strings = root.column_by_name(consts::SEVERITY_TEXT).unwrap();
            let dictionary = strings
                .as_any()
                .downcast_ref::<DictionaryArray<UInt8Type>>()
                .expect("unchanged severity texts must stay shared");
            let values = dictionary
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(values.len(), 2);
            assert_eq!(values.value_data().len(), large_text.len() + "INFO".len());
            let texts = MaybeDictArrayAccessor::<StringArray>::try_new(strings).unwrap();
            let numbers = column(root, consts::SEVERITY_NUMBER, &DataType::Int32).unwrap();
            let numbers = numbers.as_any().downcast_ref::<Int32Array>().unwrap();
            for row in 0..repeated_rows {
                assert_eq!(texts.str_at(row), Some(large_text.as_str()));
                assert_eq!(numbers.value(row), 17);
            }
            assert_eq!(texts.str_at(repeated_rows), Some("INFO"));
            assert_eq!(numbers.value(repeated_rows), 9);
            assert_eq!(texts.str_at(repeated_rows + 1), None);
            assert_eq!(numbers.value(repeated_rows + 1), 17);
        }
    }

    /// Scenario: Sliced native and dictionary strings contain null keys, null values and empty text.
    /// Guarantees: Updates preserve logical nulls and row order without narrowing dictionary keys.
    #[tokio::test(flavor = "current_thread")]
    async fn string_updates_preserve_nulls_slices_and_key_width() {
        let values = Arc::new(StringArray::from(vec![
            Some("old"),
            None,
            Some("kept"),
            Some(""),
        ]));
        let keys = vec![
            Some(0),
            Some(0),
            None,
            Some(1),
            Some(2),
            Some(0),
            Some(3),
            None,
        ];
        let arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![
                Some("old"),
                Some("old"),
                None,
                None,
                Some("kept"),
                Some("old"),
                Some(""),
                None,
            ])),
            Arc::new(
                DictionaryArray::<UInt8Type>::try_new(
                    UInt8Array::from(keys.clone()),
                    values.clone(),
                )
                .unwrap(),
            ),
            Arc::new(
                DictionaryArray::<UInt16Type>::try_new(
                    UInt16Array::from_iter(keys.into_iter().map(|key| key.map(u16::from))),
                    values,
                )
                .unwrap(),
            ),
        ];
        let updates = [Some("new"), Some("new"), None, None, None, None, None];
        let expected = [
            Some("new"),
            Some("new"),
            None,
            Some("kept"),
            Some("old"),
            Some(""),
            None,
        ];
        for original in arrays {
            let original = original.slice(1, updates.len());
            let output = update_strings(
                Some(&original),
                updates.into_iter(),
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
            assert_eq!(output.data_type(), original.data_type());
            let strings = MaybeDictArrayAccessor::<StringArray>::try_new(&output).unwrap();
            let actual: Vec<_> = (0..output.len()).map(|row| strings.str_at(row)).collect();
            assert_eq!(actual, expected);
        }
        let output = update_strings(
            None,
            [None, Some("new"), None].into_iter(),
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        assert_eq!(
            output.as_any().downcast_ref::<StringArray>().unwrap(),
            &StringArray::from(vec![None, Some("new"), None])
        );
    }

    /// Scenario: Updated dictionary cardinality crosses the supported unsigned key boundaries.
    /// Guarantees: Eight-bit keys promote to sixteen bits; overflow fails without a native fallback.
    #[tokio::test(flavor = "current_thread")]
    async fn string_dictionary_key_boundaries_are_checked() {
        for cardinality in [256, 257, 65536, 65537] {
            let original: ArrayRef = Arc::new(
                DictionaryArray::<UInt8Type>::try_new(
                    UInt8Array::from(vec![0; cardinality]),
                    Arc::new(StringArray::from(vec!["old"])),
                )
                .unwrap(),
            );
            let updates: Vec<_> = (0..cardinality).map(|value| value.to_string()).collect();
            let result = update_strings(
                Some(&original),
                updates.iter().map(|value| Some(value.as_str())),
                &mut CooperativeBudget::default(),
            )
            .await;
            if cardinality == 65537 {
                assert!(matches!(
                    result,
                    Err(otel_arrow_dfe_pdata::error::Error::WriteRecordBatch {
                        source: arrow::error::ArrowError::DictionaryKeyOverflowError,
                    })
                ));
                continue;
            }
            let output = result.unwrap();
            let key_type = if cardinality <= 256 {
                DataType::UInt8
            } else {
                DataType::UInt16
            };
            assert_eq!(
                output.data_type(),
                &DataType::Dictionary(Box::new(key_type), Box::new(DataType::Utf8))
            );
            let strings = MaybeDictArrayAccessor::<StringArray>::try_new(&output).unwrap();
            for (row, expected) in updates.iter().enumerate() {
                assert_eq!(strings.str_at(row), Some(expected.as_str()));
            }
        }
    }

    /// Scenario: Output size calculations meet or exceed Arrow's string-offset and usize limits.
    /// Guarantees: Oversized output is rejected by preflight without allocating a value buffer.
    #[test]
    fn string_output_size_rejects_overflow() {
        let maximum = i32::MAX as usize;
        assert_eq!(checked_string_bytes(0, maximum).unwrap(), maximum);
        assert_eq!(checked_string_bytes(maximum - 1, 1).unwrap(), maximum);
        assert!(checked_string_bytes(maximum, 1).is_err());
        assert!(checked_string_bytes(0, maximum + 1).is_err());
        assert!(checked_string_bytes(usize::MAX, 1).is_err());
    }

    /// Scenario: An internal failure occurs after one record has a valid staged candidate.
    /// Guarantees: No updated batch is returned and the original Arrow buffers remain unchanged.
    #[tokio::test(flavor = "current_thread")]
    async fn internal_failure_does_not_return_partial_batch() {
        let config = serde_json::json!({"format":"json", "body":{"source":"/body"}, "on_error":"preserve",
            "limits":{"max_input_bytes":1024,"max_scratch_bytes":8192,"max_pattern_bytes":100,
                "max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let batch = to_otap_logs(vec![
            LogRecord::build()
                .body(AnyValue::new_string(r#"{"body":"changed"}"#))
                .finish();
            2
        ]);
        let original = batch.clone();
        assert!(parser.apply_inner(batch.clone(), Some(1)).await.is_err());
        assert_eq!(batch, original);
    }

    /// Scenario: Log bodies are bytes or maps and a non-log Arrow payload enters parsing mode.
    /// Guarantees: Unsupported bodies and signals pass through exactly, with counters only for log bodies.
    #[tokio::test(flavor = "current_thread")]
    async fn unsupported_bodies_and_signals_are_unchanged() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{KeyValueList, any_value};
        let config = serde_json::json!({"format":"json", "body":{"source":"/body"}, "on_error":"preserve",
            "limits":{"max_input_bytes":1024,"max_scratch_bytes":8192,"max_pattern_bytes":100,
                "max_compiled_regex_bytes":1024,"max_json_depth":4,"max_entries":10}});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let batch = to_otap_logs(vec![
            LogRecord::build()
                .body(AnyValue {
                    value: Some(any_value::Value::BytesValue(vec![0xff, 0x00])),
                })
                .finish(),
            LogRecord::build()
                .body(AnyValue {
                    value: Some(any_value::Value::KvlistValue(KeyValueList {
                        values: vec![],
                    })),
                })
                .finish(),
        ]);
        let (outputs, counts) = parser.apply(batch.clone()).await.unwrap();
        assert_eq!(outputs, vec![batch]);
        assert_eq!(counts.0[DataError::UnsupportedBody as usize], 2);
        let batch = OtapArrowRecords::Metrics(Default::default());
        let (outputs, counts) = parser.apply(batch.clone()).await.unwrap();
        assert_eq!(outputs, vec![batch]);
        assert_eq!(counts.0, [0; 7]);
    }

    fn rb(cols: Vec<(&str, bool, ArrayRef)>) -> RecordBatch {
        let fields = cols
            .iter()
            .map(|(name, nullable, col)| Field::new(*name, col.data_type().clone(), *nullable))
            .collect::<Vec<_>>();
        let arrays = cols.into_iter().map(|(_, _, col)| col).collect();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).unwrap()
    }

    fn cand(k: &str, v: AttrValue<Rc<str>, Rc<[u8]>>) -> StagedCandidate {
        StagedCandidate {
            attributes: vec![(Rc::from(k), v)],
            explicit_attrs: 1,
            ..StagedCandidate::default()
        }
    }

    /// Scenario: `resolve_log_ids` processes exact u16 boundaries (65536 and 65537 rows), attribute-less chunks, and partial-null IDs.
    /// Guarantees: 65536 rows succeed, 65537 rows requiring ID fill fail in single-chunk resolution, attribute-less chunks skip ID synthesis, and partial-null batches skip remapping when null rows have no attributes.
    #[tokio::test(flavor = "current_thread")]
    async fn resolve_log_ids_enforces_u16_bounds_and_partial_null_paths() {
        let no_id = |rows| {
            rb(vec![(
                "dummy",
                true,
                Arc::new(UInt8Array::from(vec![0u8; rows])),
            )])
        };
        let max_rows = MAX_U16_ROWS;
        let mut candidates: Vec<_> = (0..max_rows).map(|_| StagedCandidate::default()).collect();
        candidates[0] = cand("k", AttrValue::Int(1));
        let (updated, ids, remap) = resolve_log_ids(
            &no_id(max_rows),
            &candidates,
            false,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        assert_eq!(ids.len(), max_rows);
        assert_eq!(ids[max_rows - 1], Some(u16::MAX));
        assert_eq!(remap, Some(HashMap::new()));
        assert!(updated.column_by_name(consts::ID).is_some());

        // Attribute-less chunk with no ID column does not synthesize IDs even at max size.
        let empty_candidates: Vec<_> = (0..max_rows).map(|_| StagedCandidate::default()).collect();
        let (unchanged, ids, remap) = resolve_log_ids(
            &no_id(max_rows),
            &empty_candidates,
            true,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        assert!(unchanged.column_by_name(consts::ID).is_none());
        assert!(ids.is_empty());
        assert_eq!(remap, Some(HashMap::new()));

        let over_rows = max_rows + 1;
        let mut over_candidates: Vec<_> =
            (0..over_rows).map(|_| StagedCandidate::default()).collect();
        over_candidates[over_rows - 1] = cand("k", AttrValue::Int(1));
        assert!(
            resolve_log_ids(
                &no_id(over_rows),
                &over_candidates,
                false,
                &mut CooperativeBudget::default(),
            )
            .await
            .is_err()
        );

        let mut id_vals = vec![Some(0u16); over_rows];
        id_vals[over_rows - 1] = None;
        let over_with_null = rb(vec![(
            consts::ID,
            true,
            Arc::new(UInt16Array::from(id_vals)),
        )]);
        assert!(
            resolve_log_ids(
                &over_with_null,
                &over_candidates,
                false,
                &mut CooperativeBudget::default(),
            )
            .await
            .is_err()
        );

        let partial_null = rb(vec![(
            consts::ID,
            true,
            Arc::new(UInt16Array::from(vec![Some(10), None, Some(20)])),
        )]);
        let (_, ids, remap) = resolve_log_ids(
            &partial_null,
            &[
                cand("a", AttrValue::Bool(true)),
                StagedCandidate::default(),
                cand("b", AttrValue::Int(2)),
            ],
            false,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        assert_eq!(ids, vec![Some(10), None, Some(20)]);
        assert!(remap.is_none());
    }

    /// Scenario: `update_log_attributes` encounters orphaned LogAttrs, dictionary-encoded IDs/columns, null rows, and malformed schemas.
    /// Guarantees: Orphans are dropped on missing or remapped IDs, dict/plain columns copy accurately, null metadata rows skip, and malformed schemas return errors.
    #[tokio::test(flavor = "current_thread")]
    async fn update_log_attributes_drops_orphans_handles_malformed_and_dict_columns() {
        use arrow::array::BinaryArray;

        // 1. Orphan LogAttrs when Logs has no ID column must be dropped rather than attached to 0..N.
        let logs_no_id = rb(vec![(
            "dummy",
            true,
            Arc::new(UInt8Array::from(vec![0u8; 2])),
        )]);
        let orphan_attrs = rb(vec![
            (
                consts::PARENT_ID,
                false,
                Arc::new(UInt16Array::from(vec![0u16, 1])),
            ),
            (
                consts::ATTRIBUTE_KEY,
                false,
                Arc::new(StringArray::from(vec!["leaked", "secret"])),
            ),
            (
                consts::ATTRIBUTE_TYPE,
                false,
                Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8; 2])),
            ),
            (
                consts::ATTRIBUTE_STR,
                true,
                Arc::new(StringArray::from(vec!["v0", "v1"])),
            ),
        ]);
        let (_, result_attrs) = update_log_attributes(
            &logs_no_id,
            Some(&orphan_attrs),
            &[cand("new", AttrValue::Int(1)), StagedCandidate::default()],
            false,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        let result_attrs = result_attrs.unwrap();
        assert_eq!(result_attrs.num_rows(), 1);
        let keys = MaybeDictArrayAccessor::<StringArray>::try_new(
            result_attrs.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
        )
        .unwrap();
        assert_eq!(keys.str_at(0), Some("new"));

        // 2. Remapped partial-null Logs.id with dictionary-encoded columns drops orphan parent_id=99,
        // skips null metadata rows, resolves missing/null Bool/Map/Slice to Empty, and preserves valid rows.
        let dict_log_ids = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), None]),
            Arc::new(UInt16Array::from(vec![5u16])),
        )
        .unwrap();
        let dict_pids = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![
                Some(0),
                Some(1),
                None,
                Some(0),
                Some(0),
                Some(0),
                Some(0),
            ]),
            Arc::new(UInt16Array::from(vec![5u16, 99])),
        )
        .unwrap();
        let dict_types = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![0, 1, 1, 2, 3, 4, 5]),
            Arc::new(UInt8Array::from(vec![
                AttributeValueType::Double as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Bool as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Bytes as u8,
            ])),
        )
        .unwrap();
        let dict_doubles = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), None, None, None, None, None, None]),
            Arc::new(Float64Array::from(vec![2.5f64])),
        )
        .unwrap();
        let existing_mixed = rb(vec![
            (consts::PARENT_ID, true, Arc::new(dict_pids)),
            (
                consts::ATTRIBUTE_KEY,
                true,
                Arc::new(StringArray::from(vec![
                    Some("d"),
                    Some("orphan"),
                    Some("null_pid"),
                    Some("null_bool"),
                    Some("null_map"),
                    Some("null_slice"),
                    Some("raw_bytes"),
                ])),
            ),
            (consts::ATTRIBUTE_TYPE, true, Arc::new(dict_types)),
            (consts::ATTRIBUTE_DOUBLE, true, Arc::new(dict_doubles)),
            (
                consts::ATTRIBUTE_BYTES,
                true,
                Arc::new(BinaryArray::from_opt_vec(vec![
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(b"\x01\x02"),
                ])),
            ),
        ]);
        let (_, merged) = update_log_attributes(
            &rb(vec![(consts::ID, true, Arc::new(dict_log_ids))]),
            Some(&existing_mixed),
            &[
                StagedCandidate::default(),
                cand("added", AttrValue::Str(Rc::from("ok"))),
            ],
            false,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        let merged = merged.unwrap();
        let merged_keys = MaybeDictArrayAccessor::<StringArray>::try_new(
            merged.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
        )
        .unwrap();
        let merged_types = MaybeDictArrayAccessor::<UInt8Array>::try_new(
            merged.column_by_name(consts::ATTRIBUTE_TYPE).unwrap(),
        )
        .unwrap();
        let by_key: HashMap<_, _> = (0..merged.num_rows())
            .map(|r| {
                (
                    merged_keys.str_at(r).unwrap(),
                    merged_types.value_at(r).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            by_key,
            HashMap::from([
                ("d", AttributeValueType::Double as u8),
                ("null_bool", AttributeValueType::Empty as u8),
                ("null_map", AttributeValueType::Empty as u8),
                ("null_slice", AttributeValueType::Empty as u8),
                ("raw_bytes", AttributeValueType::Bytes as u8),
                ("added", AttributeValueType::Str as u8),
            ])
        );

        // 3. Malformed LogAttrs schemas return errors cleanly.
        let pid: ArrayRef = Arc::new(UInt16Array::from(vec![0u16]));
        let key: ArrayRef = Arc::new(StringArray::from(vec!["a"]));
        let ty_str: ArrayRef = Arc::new(UInt8Array::from(vec![1u8]));
        let logs_with_id = rb(vec![(
            consts::ID,
            true,
            Arc::new(UInt16Array::from(vec![Some(0u16)])),
        )]);
        let one_cand = [cand("k", AttrValue::Int(1))];
        let bad_batches = [
            rb(vec![
                (consts::ATTRIBUTE_KEY, false, key.clone()),
                (consts::ATTRIBUTE_TYPE, false, ty_str.clone()),
            ]),
            rb(vec![
                (consts::PARENT_ID, false, pid.clone()),
                (consts::ATTRIBUTE_TYPE, false, ty_str),
            ]),
            rb(vec![
                (consts::PARENT_ID, false, pid.clone()),
                (consts::ATTRIBUTE_KEY, false, key.clone()),
            ]),
            rb(vec![
                (consts::PARENT_ID, false, pid.clone()),
                (consts::ATTRIBUTE_KEY, false, key.clone()),
                (
                    consts::ATTRIBUTE_TYPE,
                    false,
                    Arc::new(UInt8Array::from(vec![AttributeValueType::Bool as u8])),
                ),
                (
                    consts::ATTRIBUTE_BOOL,
                    true,
                    Arc::new(Int32Array::from(vec![1])),
                ),
            ]),
            rb(vec![
                (consts::PARENT_ID, false, pid),
                (consts::ATTRIBUTE_KEY, false, key),
                (
                    consts::ATTRIBUTE_TYPE,
                    false,
                    Arc::new(UInt8Array::from(vec![255u8])),
                ),
            ]),
        ];
        for bad in &bad_batches {
            assert!(
                update_log_attributes(
                    &logs_with_id,
                    Some(bad),
                    &one_cand,
                    false,
                    &mut CooperativeBudget::default(),
                )
                .await
                .is_err()
            );
        }
    }

    /// Scenario: Many rows unpack identical JSON attribute keys, string values, and nested maps/arrays.
    /// Guarantees: Staging interns attribute keys, repeated string values, and CBOR map/slice bytes into single shared `Rc` allocations.
    #[tokio::test(flavor = "current_thread")]
    async fn stage_candidates_shares_attribute_string_allocations() {
        let rows = 32;
        let strings = StringArray::from(vec![
            r#"{"service":"checkout","meta":{"k":"v"},"tags":["a","b"]}"#;
            rows
        ]);
        let body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1; rows])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
                Arc::new(strings) as ArrayRef,
            ),
        ]);
        let config = serde_json::json!({
            "format": "json",
            "attributes": {"unpack_all": true},
            "on_error": "preserve",
            "limits": {
                "max_input_bytes": 1024, "max_scratch_bytes": 16384,
                "max_pattern_bytes": 100, "max_compiled_regex_bytes": 1024,
                "max_json_depth": 4, "max_entries": 16
            }
        });
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let times = TimestampNanosecondArray::from(vec![0; rows]);
        let (candidates, _, updated) = parser
            .stage_candidates(
                &body,
                &times,
                &times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert!(updated.attributes);
        let mut key_ptrs = HashSet::new();
        let mut str_ptrs = HashSet::new();
        let mut bytes_ptrs = HashSet::new();
        for candidate in &candidates {
            assert_eq!(candidate.attributes.len(), 3);
            for (k, v) in &candidate.attributes {
                let _ = key_ptrs.insert(k.as_ptr());
                match v {
                    AttrValue::Str(s) => {
                        let _ = str_ptrs.insert(s.as_ptr());
                    }
                    AttrValue::Map(b) | AttrValue::Slice(b) => {
                        let _ = bytes_ptrs.insert(b.as_ptr());
                    }
                    other => panic!("unexpected attr value: {other:?}"),
                }
            }
        }
        assert_eq!(key_ptrs.len(), 3);
        assert_eq!(str_ptrs.len(), 1);
        assert_eq!(bytes_ptrs.len(), 2);
    }

    /// Scenario: A byte column repeats one 64-KiB slice past i32::MAX logical bytes, then exceeds u16 dictionary cardinality.
    /// Guarantees: Repeated dictionary entries stay accepted through 65,536 distinct values until the 65,537th entry forces native fallback and checks expanded bytes.
    #[test]
    fn byte_col_budget_tracks_dictionary_and_native_fallback() {
        let shared = vec![b'x'; 64 * 1024];
        let mut plan = ByteColPlan::new();
        for _ in 0..32_768 {
            plan.record(&shared).unwrap();
        }
        let unique: Vec<[u8; 4]> = (0..=u32::from(u16::MAX) + 1)
            .map(u32::to_le_bytes)
            .collect();
        // 1 shared + 65,535 unique = 65,536 distinct values (exact u16 dictionary cap).
        for entry in &unique[..usize::from(u16::MAX)] {
            plan.record(entry).unwrap();
        }
        assert!(plan.dict.is_some());
        // The 65,537th distinct value overflows u16 into native fallback and rejects > i32::MAX.
        assert!(plan.record(&unique[usize::from(u16::MAX)]).is_err());

        let mut small_native = ByteColPlan::new();
        for entry in &unique {
            small_native.record(entry).unwrap();
        }
        assert!(small_native.dict.is_none());
    }

    /// Scenario: Attribute values repeat a large dictionary-backed string and cross the 65,536-entry dictionary limit into native Utf8.
    /// Guarantees: Two-pass column construction cooperates with a ready same-core task without synchronous dictionary-to-native replay and preserves all attribute values.
    #[tokio::test(flavor = "current_thread")]
    async fn update_log_attributes_cooperates_across_dictionary_to_native_fallback() {
        use std::cell::Cell;

        let shared_repeats = 512usize;
        let shared_text = "s".repeat(16 * 1024);
        let unique_count = usize::from(u16::MAX) + 2;
        let existing_keys: ArrayRef = Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![0u8; shared_repeats]),
                Arc::new(StringArray::from(vec!["shared"])),
            )
            .unwrap(),
        );
        let existing_vals: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![0u16; shared_repeats]),
                Arc::new(StringArray::from(vec![shared_text.as_str()])),
            )
            .unwrap(),
        );
        let existing = rb(vec![
            (
                consts::PARENT_ID,
                false,
                Arc::new(UInt16Array::from_iter_values(
                    (0..shared_repeats).map(|i| i as u16),
                )),
            ),
            (consts::ATTRIBUTE_KEY, false, existing_keys),
            (
                consts::ATTRIBUTE_TYPE,
                false,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8;
                    shared_repeats
                ])),
            ),
            (consts::ATTRIBUTE_STR, true, existing_vals),
        ]);
        let logs = rb(vec![(
            consts::ID,
            true,
            Arc::new(UInt16Array::from_iter_values(
                (0..shared_repeats).map(|i| i as u16),
            )),
        )]);
        let mut candidates: Vec<StagedCandidate> = (0..shared_repeats)
            .map(|_| StagedCandidate::default())
            .collect();
        let attr_key: Rc<str> = Rc::from("uniq");
        candidates[0].attributes = (0..unique_count)
            .map(|i| {
                (
                    Rc::clone(&attr_key),
                    AttrValue::Str(Rc::from(format!("v{i}"))),
                )
            })
            .collect();
        candidates[0].explicit_attrs = unique_count;

        let done = Rc::new(Cell::new(false));
        let progress = Rc::new(Cell::new(0u64));
        let local = tokio::task::LocalSet::new();
        let attrs = local
            .run_until(async {
                let observer = tokio::task::spawn_local({
                    let done = Rc::clone(&done);
                    let progress = Rc::clone(&progress);
                    async move {
                        while !done.get() {
                            progress.set(progress.get() + 1);
                            tokio::task::yield_now().await;
                        }
                    }
                });
                let mut budget = CooperativeBudget::default();
                let (_, attrs) =
                    update_log_attributes(&logs, Some(&existing), &candidates, false, &mut budget)
                        .await
                        .unwrap();
                done.set(true);
                observer.await.unwrap();
                attrs.unwrap()
            })
            .await;

        assert!(
            progress.get() > 32,
            "high-cardinality native fallback must cooperate across yields, saw {}",
            progress.get()
        );
        assert_eq!(attrs.num_rows(), shared_repeats + unique_count);
        let str_col = attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap();
        assert_eq!(str_col.data_type(), &DataType::Utf8);
        let strs = str_col.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(strs.value(0), shared_text);
        assert_eq!(strs.value(shared_repeats - 1), shared_text);
        assert_eq!(strs.value(shared_repeats), "v0");
        assert_eq!(
            strs.value(shared_repeats + unique_count - 1),
            format!("v{}", unique_count - 1)
        );
    }
}
