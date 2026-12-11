// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Staged native OTAP field updates.

use super::{AttrValue, Candidate, DataError, Parser};
use arrow::{
    array::{
        Array, ArrayRef, BooleanArray, DictionaryArray, Float64Array, Int32Array, Int32Builder,
        Int64Array, RecordBatch, StringArray, StringBuilder, StructArray, TimestampNanosecondArray,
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
    encode::record::attributes::StrKeysAttributesRecordBatchBuilder,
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

type StagedCandidate = Candidate<Rc<str>>;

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

impl Parser {
    pub(in super::super) async fn apply(
        &self,
        batch: OtapArrowRecords,
    ) -> Result<(OtapArrowRecords, Counts)> {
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
    ) -> Result<(OtapArrowRecords, Counts)> {
        let mut counts = Counts::default();
        if !matches!(batch, OtapArrowRecords::Logs(_)) {
            return Ok((batch, counts));
        }
        let Some(root) = batch.root_record_batch() else {
            return Ok((batch, counts));
        };
        let Some(body) = root
            .column_by_name(consts::BODY)
            .and_then(|array| array.as_any().downcast_ref::<StructArray>())
        else {
            counts.0[DataError::UnsupportedBody as usize] = root.num_rows() as u64;
            return Ok((batch, counts));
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
        if updated.attributes {
            let (new_output, new_log_attrs) = update_log_attributes(
                &output,
                batch.get(ArrowPayloadType::LogAttrs),
                &candidates,
                &mut budget,
            )
            .await?;
            output = new_output;
            if let Some(log_attrs) = new_log_attrs {
                batch.set(ArrowPayloadType::LogAttrs, log_attrs)?;
            }
        }
        for candidate in candidates {
            budget.consume(candidate.attributes.len().max(1), 0).await;
            drop(candidate);
        }
        batch.set(batch.root_payload_type(), output)?;
        Ok((batch, counts))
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
        // Use HashSet<Rc<str>> so lookups probe by &str without per-row allocations on cache hits.
        let mut staged_strings = HashSet::<Rc<str>>::new();
        let mut intern = |value: &str| -> Rc<str> {
            if let Some(shared) = staged_strings.get(value) {
                return Rc::clone(shared);
            }
            let shared: Rc<str> = Rc::from(value);
            let _ = staged_strings.insert(Rc::clone(&shared));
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
                    &mut intern,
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
                            AttrValue::Int(_) | AttrValue::Double(_) | AttrValue::Bool(_) => 0,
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

fn replace_with_field(batch: &RecordBatch, field: Field, array: ArrayRef) -> Result<RecordBatch> {
    let mut fields = batch.schema().fields().to_vec();
    let mut columns = batch.columns().to_vec();
    match fields
        .iter()
        .position(|existing| existing.name() == field.name())
    {
        Some(index) => {
            fields[index] = Arc::new(field);
            columns[index] = array;
        }
        None => {
            fields.push(Arc::new(field));
            columns.push(array);
        }
    }
    RecordBatch::try_new(
        Arc::new(Schema::new_with_metadata(
            fields,
            batch.schema().metadata().clone(),
        )),
        columns,
    )
    .map_err(arrow_error)
}

async fn resolve_log_ids(
    output: &RecordBatch,
    candidates: &[StagedCandidate],
    budget: &mut CooperativeBudget,
) -> Result<(RecordBatch, Vec<Option<u16>>, Option<HashMap<u16, u16>>)> {
    let num_rows = output.num_rows();
    let Some(id_col) = output.column_by_name(consts::ID) else {
        if num_rows > usize::from(u16::MAX) + 1 {
            return Err(arrow_error(arrow::error::ArrowError::ComputeError(
                "log batch exceeds u16 id limit".into(),
            )));
        }
        let mut builder = UInt16Builder::with_capacity(num_rows);
        let mut row_ids = Vec::with_capacity(num_rows);
        for row in 0..num_rows {
            budget.consume(1, size_of::<u16>()).await;
            let id = row as u16;
            builder.append_value(id);
            row_ids.push(Some(id));
        }
        let field = Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding();
        let updated = replace_with_field(output, field, Arc::new(builder.finish()))?;
        // No log rows had IDs previously, so any existing LogAttrs rows are orphaned and must be dropped.
        return Ok((updated, row_ids, Some(HashMap::new())));
    };

    let accessor = MaybeDictArrayAccessor::<UInt16Array>::try_new(id_col)?;
    let mut row_ids = Vec::with_capacity(num_rows);
    let mut needs_fill = false;
    for (row, candidate) in candidates.iter().enumerate() {
        budget.consume(1, size_of::<u16>()).await;
        let id = accessor.value_at(row);
        if id.is_none() && !candidate.attributes.is_empty() {
            needs_fill = true;
        }
        row_ids.push(id);
    }

    if !needs_fill {
        return Ok((output.clone(), row_ids, None));
    }

    if num_rows > usize::from(u16::MAX) + 1 {
        return Err(arrow_error(arrow::error::ArrowError::ComputeError(
            "log batch exceeds u16 id limit".into(),
        )));
    }

    // Reassign monotonic 0..num_rows IDs so downstream root-batch sorting by
    // (resource_id, scope_id, id) preserves original log record order, and remap
    // existing LogAttrs parent_id values accordingly.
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

// Tracks Arrow i32 byte offsets matching StrKeysAttributesRecordBatchBuilder's u16::MAX
// dictionary cap so repeated dictionary entries are counted once until native fallback.
struct ByteColBudget<'a> {
    distinct: Option<HashSet<&'a [u8]>>,
    dict_bytes: usize,
    total_bytes: usize,
}

impl<'a> ByteColBudget<'a> {
    fn new() -> Self {
        Self {
            distinct: Some(HashSet::new()),
            dict_bytes: 0,
            total_bytes: 0,
        }
    }

    fn record(&mut self, value: &'a [u8]) -> Result<()> {
        self.total_bytes = self.total_bytes.saturating_add(value.len());
        let Some(distinct) = &mut self.distinct else {
            let _ = checked_string_bytes(self.total_bytes, 0)?;
            return Ok(());
        };
        if distinct.insert(value) {
            if distinct.len() > usize::from(u16::MAX) {
                self.distinct = None;
                let _ = checked_string_bytes(self.total_bytes, 0)?;
                return Ok(());
            }
            self.dict_bytes = checked_string_bytes(self.dict_bytes, value.len())?;
        }
        Ok(())
    }
}

async fn update_log_attributes<'a>(
    output: &RecordBatch,
    existing_attrs: Option<&'a RecordBatch>,
    candidates: &'a [StagedCandidate],
    budget: &mut CooperativeBudget,
) -> Result<(RecordBatch, Option<RecordBatch>)> {
    let (updated_output, row_ids, parent_id_remap) =
        resolve_log_ids(output, candidates, budget).await?;
    let mut builder = StrKeysAttributesRecordBatchBuilder::<u16>::new();
    let (mut key_budget, mut str_budget, mut bytes_budget, mut ser_budget) = (
        ByteColBudget::new(),
        ByteColBudget::new(),
        ByteColBudget::new(),
        ByteColBudget::new(),
    );

    if let Some(existing) = existing_attrs
        && existing.num_rows() > 0
        && !parent_id_remap.as_ref().is_some_and(HashMap::is_empty)
    {
        let overridden_cap: usize = candidates.iter().map(|c| c.attributes.len()).sum();
        let mut overridden: HashSet<(u16, &str)> = HashSet::with_capacity(overridden_cap);
        for (row, candidate) in candidates.iter().enumerate() {
            if candidate.attributes.is_empty() {
                continue;
            }
            let parent_id = row_ids[row].expect("assigned parent id");
            for (key, _) in &candidate.attributes {
                budget.consume(1, 0).await;
                let _ = overridden.insert((parent_id, key.as_ref()));
            }
        }

        let parent_ids = MaybeDictArrayAccessor::<UInt16Array>::try_new(
            existing.column_by_name(consts::PARENT_ID).ok_or_else(|| {
                arrow_error(arrow::error::ArrowError::ComputeError(
                    "LogAttrs missing parent_id column".into(),
                ))
            })?,
        )?;
        let keys = MaybeDictArrayAccessor::<StringArray>::try_new(
            existing
                .column_by_name(consts::ATTRIBUTE_KEY)
                .ok_or_else(|| {
                    arrow_error(arrow::error::ArrowError::ComputeError(
                        "LogAttrs missing key column".into(),
                    ))
                })?,
        )?;
        let types = MaybeDictArrayAccessor::<UInt8Array>::try_new(
            existing
                .column_by_name(consts::ATTRIBUTE_TYPE)
                .ok_or_else(|| {
                    arrow_error(arrow::error::ArrowError::ComputeError(
                        "LogAttrs missing type column".into(),
                    ))
                })?,
        )?;
        let strs = existing
            .column_by_name(consts::ATTRIBUTE_STR)
            .map(MaybeDictArrayAccessor::<StringArray>::try_new)
            .transpose()?;
        let ints = existing
            .column_by_name(consts::ATTRIBUTE_INT)
            .map(MaybeDictArrayAccessor::<Int64Array>::try_new)
            .transpose()?;
        let doubles = existing
            .column_by_name(consts::ATTRIBUTE_DOUBLE)
            .map(MaybeDictArrayAccessor::<Float64Array>::try_new)
            .transpose()?;
        let bools = existing
            .column_by_name(consts::ATTRIBUTE_BOOL)
            .map(|col| {
                col.as_any().downcast_ref::<BooleanArray>().ok_or_else(|| {
                    arrow_error(arrow::error::ArrowError::ComputeError(
                        "LogAttrs bool column has unexpected type".into(),
                    ))
                })
            })
            .transpose()?;
        let bytes = existing
            .column_by_name(consts::ATTRIBUTE_BYTES)
            .map(ByteArrayAccessor::try_new)
            .transpose()?;
        let sers = existing
            .column_by_name(consts::ATTRIBUTE_SER)
            .map(ByteArrayAccessor::try_new)
            .transpose()?;

        for row in 0..existing.num_rows() {
            budget.consume(1, 0).await;
            let (Some(raw_parent_id), Some(key), Some(raw_type)) = (
                parent_ids.value_at(row),
                keys.str_at(row),
                types.value_at(row),
            ) else {
                continue;
            };
            let parent_id = match &parent_id_remap {
                Some(remap) => match remap.get(&raw_parent_id) {
                    Some(&mapped) => mapped,
                    None => continue,
                },
                None => raw_parent_id,
            };
            if overridden.contains(&(parent_id, key)) {
                continue;
            }
            let value_type = AttributeValueType::try_from(raw_type).map_err(|_| {
                arrow_error(arrow::error::ArrowError::ComputeError(format!(
                    "unsupported LogAttrs value type {raw_type}"
                )))
            })?;
            key_budget.record(key.as_bytes())?;
            builder.append_parent_id(&parent_id);
            builder.append_key(key);
            budget.consume(0, key.len()).await;
            // OTAP omits all-default str, int, double, and bytes columns
            // (`default_values_optional: true`), so missing columns or null
            // slots resolve to each type's default rather than `Empty`.
            match value_type {
                AttributeValueType::Empty => builder.any_values_builder.append_empty(),
                AttributeValueType::Str => {
                    let value = strs
                        .as_ref()
                        .and_then(|col| col.str_at(row))
                        .unwrap_or_default();
                    str_budget.record(value.as_bytes())?;
                    budget.consume(0, value.len()).await;
                    builder.any_values_builder.append_str(value.as_bytes());
                }
                AttributeValueType::Int => {
                    let value = ints
                        .as_ref()
                        .and_then(|col| col.value_at(row))
                        .unwrap_or_default();
                    builder.any_values_builder.append_int(value);
                }
                AttributeValueType::Double => {
                    let value = doubles
                        .as_ref()
                        .and_then(|col| col.value_at(row))
                        .unwrap_or_default();
                    builder.any_values_builder.append_double(value);
                }
                AttributeValueType::Bool => {
                    if let Some(value) = bools
                        .filter(|col| col.is_valid(row))
                        .map(|col| col.value(row))
                    {
                        builder.any_values_builder.append_bool(value);
                    } else {
                        builder.any_values_builder.append_empty();
                    }
                }
                AttributeValueType::Bytes => {
                    let value = bytes
                        .as_ref()
                        .and_then(|col| col.slice_at(row))
                        .unwrap_or_default();
                    bytes_budget.record(value)?;
                    budget.consume(0, value.len()).await;
                    builder.any_values_builder.append_bytes(value);
                }
                AttributeValueType::Map => {
                    if let Some(value) = sers.as_ref().and_then(|col| col.slice_at(row)) {
                        ser_budget.record(value)?;
                        budget.consume(0, value.len()).await;
                        builder.any_values_builder.append_map(value);
                    } else {
                        builder.any_values_builder.append_empty();
                    }
                }
                AttributeValueType::Slice => {
                    if let Some(value) = sers.as_ref().and_then(|col| col.slice_at(row)) {
                        ser_budget.record(value)?;
                        budget.consume(0, value.len()).await;
                        builder.any_values_builder.append_slice(value);
                    } else {
                        builder.any_values_builder.append_empty();
                    }
                }
            }
        }
        for entry in overridden {
            budget.consume(1, 0).await;
            let _ = entry;
        }
    }

    for (row, candidate) in candidates.iter().enumerate() {
        if candidate.attributes.is_empty() {
            continue;
        }
        let parent_id = row_ids[row].expect("assigned parent id");
        builder.append_parent_id_n(&parent_id, candidate.attributes.len());
        for (key, value) in &candidate.attributes {
            key_budget.record(key.as_bytes())?;
            budget.consume(1, key.len()).await;
            builder.append_key(key.as_ref());
            match value {
                AttrValue::Str(s) => {
                    str_budget.record(s.as_bytes())?;
                    budget.consume(0, s.len()).await;
                    builder.any_values_builder.append_str(s.as_bytes());
                }
                AttrValue::Int(v) => builder.any_values_builder.append_int(*v),
                AttrValue::Double(v) => builder.any_values_builder.append_double(*v),
                AttrValue::Bool(v) => builder.any_values_builder.append_bool(*v),
            }
        }
    }

    let attrs_batch = builder.finish().map_err(arrow_error)?;
    if attrs_batch.num_rows() == 0 {
        return Ok((updated_output, None));
    }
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
        let (mut output, counts) = parser.apply(batch).await.unwrap();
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
        let (mut output, counts) = parser.apply(batch).await.unwrap();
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
        let (output, counts) = parser.apply(batch.clone()).await.unwrap();
        assert_eq!(output, batch);
        assert_eq!(counts.0[DataError::UnsupportedBody as usize], 2);
        let batch = OtapArrowRecords::Metrics(Default::default());
        let (output, counts) = parser.apply(batch.clone()).await.unwrap();
        assert_eq!(output, batch);
        assert_eq!(counts.0, [0; 7]);
    }

    /// Scenario: `resolve_log_ids` processes exact u16 boundaries (65536 and 65537 rows) and partial-null IDs with or without attribute needs.
    /// Guarantees: 65536 rows succeed, 65537 rows fail with a u16 limit error, and partial-null batches skip remapping when null rows have no attributes.
    #[tokio::test(flavor = "current_thread")]
    async fn resolve_log_ids_enforces_u16_bounds_and_partial_null_paths() {
        let make_batch_no_id = |rows: usize| {
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![Field::new(
                    "dummy",
                    DataType::UInt8,
                    true,
                )])),
                vec![Arc::new(UInt8Array::from(vec![0u8; rows])) as ArrayRef],
            )
            .unwrap()
        };
        let mut attr_candidate = StagedCandidate::default();
        attr_candidate
            .attributes
            .push((Rc::from("k"), AttrValue::Int(1)));

        // Exact 65536 rows without ID column succeeds (last ID is 65535) and returns empty remap.
        let max_rows = usize::from(u16::MAX) + 1;
        let candidates: Vec<StagedCandidate> =
            (0..max_rows).map(|_| StagedCandidate::default()).collect();
        let (updated, ids, remap) = resolve_log_ids(
            &make_batch_no_id(max_rows),
            &candidates,
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        assert_eq!(ids.len(), max_rows);
        assert_eq!(ids[max_rows - 1], Some(u16::MAX));
        assert_eq!(remap, Some(HashMap::new()));
        assert!(updated.column_by_name(consts::ID).is_some());

        // 65537 rows without ID column fails cleanly.
        let over_rows = max_rows + 1;
        let over_candidates: Vec<StagedCandidate> =
            (0..over_rows).map(|_| StagedCandidate::default()).collect();
        assert!(
            resolve_log_ids(
                &make_batch_no_id(over_rows),
                &over_candidates,
                &mut CooperativeBudget::default(),
            )
            .await
            .is_err()
        );

        // 65537 rows with partial-null ID needing fill fails cleanly.
        let mut id_vals = vec![Some(0u16); over_rows];
        id_vals[over_rows - 1] = None;
        let over_with_null = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::ID,
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::from(id_vals)) as ArrayRef],
        )
        .unwrap();
        let mut over_need_fill: Vec<StagedCandidate> =
            (0..over_rows).map(|_| StagedCandidate::default()).collect();
        over_need_fill[over_rows - 1]
            .attributes
            .push((Rc::from("k"), AttrValue::Int(1)));
        assert!(
            resolve_log_ids(
                &over_with_null,
                &over_need_fill,
                &mut CooperativeBudget::default(),
            )
            .await
            .is_err()
        );

        // Partial-null ID where only non-null rows have attributes keeps existing IDs without remapping.
        let partial_null = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::ID,
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::from(vec![Some(10), None, Some(20)])) as ArrayRef],
        )
        .unwrap();
        let mut c0 = StagedCandidate::default();
        c0.attributes.push((Rc::from("a"), AttrValue::Bool(true)));
        let c1 = StagedCandidate::default();
        let mut c2 = StagedCandidate::default();
        c2.attributes.push((Rc::from("b"), AttrValue::Int(2)));
        let (_, ids, remap) = resolve_log_ids(
            &partial_null,
            &[c0, c1, c2],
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

        let make_cand = |k: &str, v: AttrValue<Rc<str>>| {
            let mut c = StagedCandidate::default();
            c.attributes.push((Rc::from(k), v));
            c
        };

        // 1. Orphan LogAttrs when Logs has no ID column must be dropped rather than attached to 0..N.
        let logs_no_id = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "dummy",
                DataType::UInt8,
                true,
            )])),
            vec![Arc::new(UInt8Array::from(vec![0u8, 0u8])) as ArrayRef],
        )
        .unwrap();
        let orphan_attrs = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1u16])) as ArrayRef,
                Arc::new(StringArray::from(vec!["leaked", "secret"])) as ArrayRef,
                Arc::new(UInt8Array::from(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])) as ArrayRef,
                Arc::new(StringArray::from(vec!["v0", "v1"])) as ArrayRef,
            ],
        )
        .unwrap();
        let (_, result_attrs) = update_log_attributes(
            &logs_no_id,
            Some(&orphan_attrs),
            &[
                make_cand("new", AttrValue::Int(1)),
                StagedCandidate::default(),
            ],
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
        let logs_dict_id = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::ID,
                dict_log_ids.data_type().clone(),
                true,
            )])),
            vec![Arc::new(dict_log_ids) as ArrayRef],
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
            Arc::new(UInt16Array::from(vec![5u16, 99u16])),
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
        let existing_mixed = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, dict_pids.data_type().clone(), true),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, true),
                Field::new(consts::ATTRIBUTE_TYPE, dict_types.data_type().clone(), true),
                Field::new(
                    consts::ATTRIBUTE_DOUBLE,
                    dict_doubles.data_type().clone(),
                    true,
                ),
                Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true),
            ])),
            vec![
                Arc::new(dict_pids) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    Some("d"),
                    Some("orphan"),
                    Some("null_pid"),
                    Some("null_bool"),
                    Some("null_map"),
                    Some("null_slice"),
                    Some("raw_bytes"),
                ])) as ArrayRef,
                Arc::new(dict_types) as ArrayRef,
                Arc::new(dict_doubles) as ArrayRef,
                Arc::new(BinaryArray::from_opt_vec(vec![
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(b"\x01\x02"),
                ])) as ArrayRef,
            ],
        )
        .unwrap();
        let (_, merged) = update_log_attributes(
            &logs_dict_id,
            Some(&existing_mixed),
            &[
                StagedCandidate::default(),
                make_cand("added", AttrValue::Str(Rc::from("ok"))),
            ],
            &mut CooperativeBudget::default(),
        )
        .await
        .unwrap();
        let merged = merged.unwrap();
        // Kept rows: d, null_bool, null_map, null_slice, raw_bytes (parent 0) + added (parent 1) = 6.
        assert_eq!(merged.num_rows(), 6);
        let merged_keys = MaybeDictArrayAccessor::<StringArray>::try_new(
            merged.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
        )
        .unwrap();
        let merged_types = MaybeDictArrayAccessor::<UInt8Array>::try_new(
            merged.column_by_name(consts::ATTRIBUTE_TYPE).unwrap(),
        )
        .unwrap();
        let mut by_key = HashMap::new();
        for row in 0..merged.num_rows() {
            let _ = by_key.insert(
                merged_keys.str_at(row).unwrap().to_owned(),
                merged_types.value_at(row).unwrap(),
            );
        }
        assert!(!by_key.contains_key("orphan"));
        assert!(!by_key.contains_key("null_pid"));
        assert_eq!(by_key.get("d"), Some(&(AttributeValueType::Double as u8)));
        assert_eq!(
            by_key.get("null_bool"),
            Some(&(AttributeValueType::Empty as u8))
        );
        assert_eq!(
            by_key.get("null_map"),
            Some(&(AttributeValueType::Empty as u8))
        );
        assert_eq!(
            by_key.get("null_slice"),
            Some(&(AttributeValueType::Empty as u8))
        );
        assert_eq!(
            by_key.get("raw_bytes"),
            Some(&(AttributeValueType::Bytes as u8))
        );
        assert_eq!(by_key.get("added"), Some(&(AttributeValueType::Str as u8)));

        // 3. Malformed LogAttrs schemas return errors cleanly.
        let logs_with_id = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::ID,
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::from(vec![Some(0u16)])) as ArrayRef],
        )
        .unwrap();
        let one_cand = [make_cand("k", AttrValue::Int(1))];
        let bad_batches = [
            // Missing parent_id
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                ])),
                vec![
                    Arc::new(StringArray::from(vec!["a"])) as ArrayRef,
                    Arc::new(UInt8Array::from(vec![1u8])) as ArrayRef,
                ],
            )
            .unwrap(),
            // Missing key
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                ])),
                vec![
                    Arc::new(UInt16Array::from(vec![0u16])) as ArrayRef,
                    Arc::new(UInt8Array::from(vec![1u8])) as ArrayRef,
                ],
            )
            .unwrap(),
            // Missing type
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                ])),
                vec![
                    Arc::new(UInt16Array::from(vec![0u16])) as ArrayRef,
                    Arc::new(StringArray::from(vec!["a"])) as ArrayRef,
                ],
            )
            .unwrap(),
            // Wrong bool column type
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                    Field::new(consts::ATTRIBUTE_BOOL, DataType::Int32, true),
                ])),
                vec![
                    Arc::new(UInt16Array::from(vec![0u16])) as ArrayRef,
                    Arc::new(StringArray::from(vec!["a"])) as ArrayRef,
                    Arc::new(UInt8Array::from(vec![AttributeValueType::Bool as u8])) as ArrayRef,
                    Arc::new(Int32Array::from(vec![1])) as ArrayRef,
                ],
            )
            .unwrap(),
            // Unsupported AttributeValueType discriminant
            RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                ])),
                vec![
                    Arc::new(UInt16Array::from(vec![0u16])) as ArrayRef,
                    Arc::new(StringArray::from(vec!["a"])) as ArrayRef,
                    Arc::new(UInt8Array::from(vec![255u8])) as ArrayRef,
                ],
            )
            .unwrap(),
        ];
        for bad in &bad_batches {
            assert!(
                update_log_attributes(
                    &logs_with_id,
                    Some(bad),
                    &one_cand,
                    &mut CooperativeBudget::default(),
                )
                .await
                .is_err()
            );
        }
    }

    /// Scenario: Many rows unpack identical JSON attribute keys and repeated string values.
    /// Guarantees: Staging interns attribute keys and repeated string values into single shared `Rc<str>` allocations.
    #[tokio::test(flavor = "current_thread")]
    async fn stage_candidates_shares_attribute_string_allocations() {
        let rows = 32;
        let strings = StringArray::from(vec![r#"{"service":"checkout","env":"prod"}"#; rows]);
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
        let mut val_ptrs = HashSet::new();
        for candidate in &candidates {
            assert_eq!(candidate.attributes.len(), 2);
            for (k, v) in &candidate.attributes {
                let _ = key_ptrs.insert(k.as_ptr());
                let AttrValue::Str(s) = v else {
                    panic!("expected string attribute");
                };
                let _ = val_ptrs.insert(s.as_ptr());
            }
        }
        assert_eq!(key_ptrs.len(), 2);
        assert_eq!(val_ptrs.len(), 2);
    }

    /// Scenario: A byte column repeats one 64-KiB slice past i32::MAX logical bytes, then exceeds u16::MAX distinct entries.
    /// Guarantees: Repeated dictionary entries stay accepted until cardinality overflows into native fallback.
    #[test]
    fn byte_col_budget_tracks_dictionary_and_native_fallback() {
        let shared = vec![b'x'; 64 * 1024];
        let mut budget = ByteColBudget::new();
        for _ in 0..32_768 {
            budget.record(&shared).unwrap();
        }
        let unique: Vec<[u8; 4]> = (0..=u32::from(u16::MAX)).map(u32::to_le_bytes).collect();
        for entry in &unique[..usize::from(u16::MAX) - 1] {
            budget.record(entry).unwrap();
        }
        assert!(budget.record(&unique[usize::from(u16::MAX)]).is_err());

        let mut small_native = ByteColBudget::new();
        for entry in &unique {
            small_native.record(entry).unwrap();
        }
    }
}
