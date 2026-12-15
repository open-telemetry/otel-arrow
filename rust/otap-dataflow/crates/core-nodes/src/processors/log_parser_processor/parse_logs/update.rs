// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Staged native OTAP field updates.

use super::{DataError, ExtractedStr, ParsedTemplate, ParsedTimestamp, Parser};
use arrow::{
    array::{
        Array, ArrayRef, DictionaryArray, Int32Array, Int32Builder, RecordBatch, StringArray,
        StringBuilder, StructArray, TimestampNanosecondArray, TimestampNanosecondBuilder,
        UInt8Array, UInt8Builder, UInt16Builder,
    },
    compute::cast,
    datatypes::{ArrowDictionaryKeyType, DataType, Field, Schema, TimeUnit, UInt8Type, UInt16Type},
};
use hashbrown::HashTable;
use otel_arrow_dfe_pdata::arrays::{
    MaybeDictArrayAccessor, NullableArrayAccessor, StringArrayAccessor, sanitize::CooperativeBudget,
};
use otel_arrow_dfe_pdata::{OtapArrowRecords, error::Result, schema::consts};
use std::{
    collections::{
        HashMap,
        hash_map::{Entry, RandomState},
    },
    hash::BuildHasher,
    sync::Arc,
};

#[derive(Default)]
pub(in super::super) struct Counts([u64; 7]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagedBody {
    /// Byte span into the row's input string (zero-copy).
    Input { start: u32, len: u32 },
    /// Byte span into the batch's contiguous staging arena.
    Arena { start: u32, len: u32 },
}

#[derive(Default, Clone, Copy)]
struct StagedCandidate<'parser> {
    body: Option<StagedBody>,
    timestamp: Option<u64>,
    severity: Option<(&'parser str, u8)>,
}

fn dict_len(strings: &StringArrayAccessor<'_>) -> Option<usize> {
    match strings {
        StringArrayAccessor::Native(_) => None,
        StringArrayAccessor::Dictionary8(dict) => {
            Some(dict.values().len().min(usize::from(u8::MAX) + 1))
        }
        StringArrayAccessor::Dictionary16(dict) => {
            Some(dict.values().len().min(usize::from(u16::MAX) + 1))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedBody {
    /// Byte span into the row's input string (zero-copy).
    Input { start: u32, len: u32 },
    /// Byte span into the batch's contiguous staging arena.
    Arena { start: u32, len: u32 },
    /// Non-empty decoded body skipped because the first cached row failed `ObservedFallback`.
    /// Staged on demand if a later row for the same key has a valid event or observed timestamp.
    Deferred,
}

impl CachedBody {
    fn from_staged(body: StagedBody) -> Self {
        match body {
            StagedBody::Input { start, len } => Self::Input { start, len },
            StagedBody::Arena { start, len } => Self::Arena { start, len },
        }
    }

    fn into_staged(self) -> StagedBody {
        match self {
            Self::Input { start, len } => StagedBody::Input { start, len },
            Self::Arena { start, len } => StagedBody::Arena { start, len },
            Self::Deferred => unreachable!("deferred body only occurs on failed fallback"),
        }
    }
}

type DictCacheEntry<'parser> = std::result::Result<ParsedTemplate<'parser, CachedBody>, DataError>;

enum DictCache<'parser> {
    Disabled,
    Dense(Vec<Option<DictCacheEntry<'parser>>>),
    Sparse(HashMap<usize, DictCacheEntry<'parser>>),
}

impl<'parser> DictCache<'parser> {
    async fn new(
        dict_len: Option<usize>,
        rows: usize,
        has_types: bool,
        budget: &mut CooperativeBudget,
    ) -> Self {
        let Some(len) = dict_len.filter(|&len| has_types && rows > 1 && len > 0) else {
            return Self::Disabled;
        };
        if len <= rows {
            budget
                .consume(len, len * size_of::<Option<DictCacheEntry<'parser>>>())
                .await;
            Self::Dense(vec![None; len])
        } else {
            Self::Sparse(HashMap::new())
        }
    }

    fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    fn get_or_stage(
        &mut self,
        key: usize,
        can_fallback: bool,
        parse: impl FnOnce() -> DictCacheEntry<'parser>,
    ) -> DictCacheEntry<'parser> {
        let needs_stage = |entry: &DictCacheEntry<'parser>| {
            can_fallback
                && matches!(
                    entry,
                    Ok(ParsedTemplate {
                        body: Some(CachedBody::Deferred),
                        ..
                    })
                )
        };
        match self {
            Self::Disabled => parse(),
            Self::Dense(slots) => match &mut slots[key] {
                Some(entry) if !needs_stage(entry) => *entry,
                slot => *slot.insert(parse()),
            },
            Self::Sparse(map) => match map.entry(key) {
                Entry::Occupied(mut occupied) => {
                    if needs_stage(occupied.get()) {
                        let _ = occupied.insert(parse());
                    }
                    *occupied.get()
                }
                Entry::Vacant(vacant) => *vacant.insert(parse()),
            },
        }
    }
}

struct StagedCandidates<'parser, 'batch> {
    candidates: Vec<StagedCandidate<'parser>>,
    arena: String,
    input_strings: Option<StringArrayAccessor<'batch>>,
}

impl<'parser, 'batch> StagedCandidates<'parser, 'batch> {
    fn len(&self) -> usize {
        self.candidates.len()
    }

    fn body_str(&self, row: usize) -> Option<&str> {
        match self.candidates[row].body? {
            StagedBody::Input { start, len } => {
                let input = self
                    .input_strings
                    .as_ref()
                    .and_then(|strings| strings.str_at(row))
                    .expect("input slice requires valid row string");
                Some(&input[start as usize..start as usize + len as usize])
            }
            StagedBody::Arena { start, len } => {
                Some(&self.arena[start as usize..start as usize + len as usize])
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ArenaSpanEntry {
    hash: u64,
    start: u32,
    len: u32,
}

/// Contiguous staging buffer for decoded bodies (escaped JSON, CSV) with per-batch
/// content deduplication. Zero-copy input spans bypass both the buffer and index.
#[derive(Default)]
struct BodyArena {
    buf: String,
    index: HashTable<ArenaSpanEntry>,
    hasher: RandomState,
}

impl BodyArena {
    fn stage(&mut self, extracted: ExtractedStr<'_>) -> std::result::Result<StagedBody, DataError> {
        match extracted {
            ExtractedStr::Input { start, len } => Ok(StagedBody::Input {
                start: u32::try_from(start).map_err(|_| DataError::Limit)?,
                len: u32::try_from(len).map_err(|_| DataError::Limit)?,
            }),
            ExtractedStr::Borrowed("") => Ok(StagedBody::Arena { start: 0, len: 0 }),
            ExtractedStr::Borrowed(value) => {
                let hash = self.hasher.hash_one(value);
                self.stage_borrowed_with_hash(value, hash)
            }
        }
    }

    fn stage_borrowed_with_hash(
        &mut self,
        value: &str,
        hash: u64,
    ) -> std::result::Result<StagedBody, DataError> {
        if let Some(entry) = self.index.find(hash, |entry| {
            entry.hash == hash
                && &self.buf[entry.start as usize..entry.start as usize + entry.len as usize]
                    == value
        }) {
            return Ok(StagedBody::Arena {
                start: entry.start,
                len: entry.len,
            });
        }
        let start = u32::try_from(self.buf.len()).map_err(|_| DataError::Limit)?;
        let len = u32::try_from(value.len()).map_err(|_| DataError::Limit)?;
        let _ = start.checked_add(len).ok_or(DataError::Limit)?;
        self.buf.push_str(value);
        let _ = self
            .index
            .insert_unique(hash, ArenaSpanEntry { hash, start, len }, |entry| {
                entry.hash
            });
        Ok(StagedBody::Arena { start, len })
    }

    fn into_string(self) -> String {
        self.buf
    }
}

#[derive(Default)]
struct UpdatedFields {
    body: bool,
    timestamp: bool,
    severity: bool,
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
        let (staged, counts, updated) = self
            .stage_candidates(body, event, observed, fail_after, &mut budget)
            .await?;
        let mut output = root.clone();
        if updated.body {
            let replacement = update_strings(
                body.column_by_name(consts::ATTRIBUTE_STR),
                (0..staged.len()).map(|row| staged.body_str(row)),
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
            let mut replacement = TimestampNanosecondBuilder::with_capacity(staged.len());
            for (row, candidate) in staged.candidates.iter().enumerate() {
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
                staged
                    .candidates
                    .iter()
                    .map(|candidate| candidate.severity.map(|(text, _)| text)),
                &mut budget,
            )
            .await?;
            let mut replacement = Int32Builder::with_capacity(staged.len());
            for (row, candidate) in staged.candidates.iter().enumerate() {
                budget.consume(1, size_of::<i32>()).await;
                replacement.append_option(
                    candidate
                        .severity
                        .map(|(_, number)| i32::from(number))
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
        drop(staged);
        batch.set(batch.root_payload_type(), output)?;
        Ok((batch, counts))
    }

    async fn stage_candidates<'parser, 'batch>(
        &'parser self,
        body: &'batch StructArray,
        event: &TimestampNanosecondArray,
        observed: &TimestampNanosecondArray,
        fail_after: Option<usize>,
        budget: &mut CooperativeBudget,
    ) -> Result<(StagedCandidates<'parser, 'batch>, Counts, UpdatedFields)> {
        let types = body
            .column_by_name(consts::ATTRIBUTE_TYPE)
            .map(MaybeDictArrayAccessor::<UInt8Array>::try_new)
            .transpose()?;
        let strings = body
            .column_by_name(consts::ATTRIBUTE_STR)
            .map(StringArrayAccessor::try_new)
            .transpose()?;
        let mut counts = Counts::default();
        let mut updated = UpdatedFields::default();
        let mut arena = BodyArena::default();
        // Cache parsed templates per dictionary key so repeated dictionary values are parsed
        // at most once per distinct key, while bounding cache memory to O(min(rows, distinct_keys))
        // on sliced or unsanitized dictionaries. `BodyArena` deduplicates decoded bodies across
        // distinct dictionary keys and native rows.
        let mut dict_cache = DictCache::new(
            strings.as_ref().and_then(dict_len),
            body.len(),
            types.is_some(),
            budget,
        )
        .await;
        let mut candidates = Vec::with_capacity(body.len());
        for row in 0..body.len() {
            if fail_after == Some(row) {
                return Err(arrow_error(arrow::error::ArrowError::ComputeError(
                    "injected staging failure".into(),
                )));
            }
            let input = types
                .as_ref()
                .zip(strings.as_ref())
                .filter(|(types, _)| body.is_valid(row) && types.value_at(row) == Some(1))
                .and_then(|(_, strings)| strings.key_and_str_at(row));
            budget
                .consume(1, input.map_or(0, |(_, value)| value.len()))
                .await;
            let event_ts = if event.is_valid(row) {
                event.value(row) as u64
            } else {
                0
            };
            let observed_ts = if observed.is_valid(row) {
                observed.value(row) as u64
            } else {
                0
            };
            let outcome = match input {
                None => Err(DataError::UnsupportedBody),
                Some((Some(dict_key), text)) if !dict_cache.is_disabled() => {
                    let can_fallback = event_ts != 0 || observed_ts != 0;
                    let template = dict_cache.get_or_stage(dict_key, can_fallback, || {
                        self.parse_with(text, None, |extracted, timestamp| {
                            if !can_fallback
                                && matches!(timestamp, ParsedTimestamp::ObservedFallback)
                                && matches!(extracted, ExtractedStr::Borrowed(value) if !value.is_empty())
                            {
                                return Ok(CachedBody::Deferred);
                            }
                            arena.stage(extracted).map(CachedBody::from_staged)
                        })
                    });
                    template.and_then(|template| {
                        let (body, timestamp, severity, fallback) =
                            template.resolve(event_ts, observed_ts)?;
                        Ok((
                            body.map(CachedBody::into_staged),
                            timestamp,
                            severity,
                            fallback,
                        ))
                    })
                }
                Some((_, text)) => self
                    .parse_with(text, Some((event_ts, observed_ts)), |extracted, _| {
                        arena.stage(extracted)
                    })
                    .and_then(|template| template.resolve(event_ts, observed_ts)),
            };
            match outcome {
                Ok((body, timestamp, severity, fallback)) => {
                    if fallback {
                        counts.record(DataError::ObservedFallback);
                    }
                    updated.body |= body.is_some();
                    updated.timestamp |= timestamp.is_some();
                    updated.severity |= severity.is_some();
                    candidates.push(StagedCandidate {
                        body,
                        timestamp,
                        severity,
                    });
                }
                Err(reason) => {
                    counts.record(reason);
                    candidates.push(StagedCandidate::default());
                }
            }
        }
        Ok((
            StagedCandidates {
                candidates,
                arena: arena.into_string(),
                input_strings: strings,
            },
            counts,
            updated,
        ))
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

fn arrow_error(source: arrow::error::ArrowError) -> otel_arrow_dfe_pdata::error::Error {
    otel_arrow_dfe_pdata::error::Error::WriteRecordBatch { source }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::UInt16Array;
    use otel_arrow_dfe_pdata::{
        otap::transform::sanitize::sanitize_otap_batch,
        proto::opentelemetry::{common::v1::AnyValue, logs::v1::LogRecord},
        testing::round_trip::to_otap_logs,
    };
    use std::collections::HashSet;

    /// Scenario: Many rows reference one valid dictionary body with large unescaped or escaped strings.
    /// Guarantees: Staging borrows unescaped bodies zero-copy, borrows severity from config, and
    /// retains at most one arena copy per distinct dictionary value for escaped bodies.
    #[tokio::test(flavor = "current_thread")]
    async fn candidate_staging_shares_repeated_strings() {
        let rows = 128;
        for (escaped, text) in [
            (false, "x".repeat(16 * 1024)),
            (true, format!("x\n{}", "x".repeat(16 * 1024))),
        ] {
            let input = serde_json::json!({"body": text, "sev": text}).to_string();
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
            let (staged, counts, _) = parser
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
            assert_eq!(staged.arena.len(), if escaped { text.len() } else { 0 });
            let mut body_allocations = HashSet::new();
            let mut severity_allocations = HashSet::new();
            for row in 0..staged.len() {
                let body = staged.body_str(row).unwrap();
                let (severity, number) = staged.candidates[row].severity.unwrap();
                assert_eq!(body, text);
                assert_eq!(severity, text);
                assert_eq!(number, 9);
                let _ = body_allocations.insert(body.as_ptr());
                let _ = severity_allocations.insert(severity.as_ptr());
            }
            assert_eq!(
                body_allocations.len(),
                1,
                "staged body strings must share one backing slice"
            );
            assert_eq!(
                severity_allocations.len(),
                1,
                "staged severity strings must borrow one configured key"
            );
        }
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
        let event =
            TimestampNanosecondArray::from(vec![Some(11), None, None, Some(0), Some(0), Some(0)]);
        let observed = TimestampNanosecondArray::from(vec![
            Some(101),
            Some(202),
            None,
            Some(404),
            Some(505),
            Some(606),
        ]);
        let (staged, counts, _) = parser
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
        assert!(staged.arena.is_empty());
        assert_eq!(staged.candidates[0].timestamp, None);
        assert_eq!(staged.candidates[1].timestamp, Some(202));
        assert_eq!(staged.candidates[3].timestamp, Some(404));
        let first_body = staged.body_str(0).unwrap();
        let first_severity = staged.candidates[0].severity.unwrap().0;
        for row in [0, 1, 3] {
            let text = staged.body_str(row).unwrap();
            assert_eq!(text, "changed");
            assert!(std::ptr::eq(text, first_body));
            let (severity, number) = staged.candidates[row].severity.unwrap();
            assert_eq!(severity, "INFO");
            assert_eq!(number, 9);
            assert!(std::ptr::eq(severity, first_severity));
        }
        for row in [2, 4, 5] {
            let candidate = &staged.candidates[row];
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

    /// Scenario: A 2048-row high-entropy StringArray batch is staged across regex, unescaped JSON,
    /// escaped JSON, and CSV formats.
    /// Guarantees: Regex and unescaped JSON stage zero arena bytes with slices pointing into the
    /// input buffer; escaped JSON and CSV stage into one contiguous arena; severity always borrows
    /// configured keys; and full `apply()` produces exact bodies, timestamps, and severities.
    #[tokio::test(flavor = "current_thread")]
    async fn high_entropy_staging_avoids_per_row_allocations() {
        let rows = 2048_usize;
        let limits = serde_json::json!({
            "max_input_bytes": 4096,
            "max_scratch_bytes": 65536,
            "max_pattern_bytes": 1024,
            "max_compiled_regex_bytes": 65536,
            "max_json_depth": 8,
            "max_entries": 16
        });
        for mode in ["regex", "json_unescaped", "json_escaped", "csv"] {
            let mut inputs = Vec::with_capacity(rows);
            let mut expected_bodies = Vec::with_capacity(rows);
            for row in 0..rows {
                let sev = if row % 2 == 0 { "INFO" } else { "ERROR" };
                let (input, expected) = match mode {
                    "regex" => {
                        let msg = format!("request-{row:04}-payload-unique");
                        (format!("1970-01-01T00:00:02Z {sev} {msg}"), msg)
                    }
                    "json_unescaped" => {
                        let msg = format!("request-{row:04}-payload-unique");
                        (
                            format!(
                                r#"{{"ts":"1970-01-01T00:00:02Z","sev":"{sev}","body":"{msg}"}}"#
                            ),
                            msg,
                        )
                    }
                    "json_escaped" => {
                        let msg = format!("request-{row:04}\n\"escaped\"");
                        let input = serde_json::json!({
                            "ts": "1970-01-01T00:00:02Z",
                            "sev": sev,
                            "body": msg,
                        })
                        .to_string();
                        (input, msg)
                    }
                    _ => {
                        let msg = format!("request-{row:04}, \"quoted\"");
                        (
                            format!(
                                "1970-01-01T00:00:02Z,{sev},\"request-{row:04}, \"\"quoted\"\"\""
                            ),
                            msg,
                        )
                    }
                };
                inputs.push(input);
                expected_bodies.push(expected);
            }
            let format = match mode {
                "regex" => "regex",
                "csv" => "csv",
                _ => "json",
            };
            let prefix = if format == "json" { "/" } else { "" };
            let mut config = serde_json::json!({
                "format": format,
                "on_error": "preserve",
                "limits": limits,
                "body": {"source": format!("{prefix}body")},
                "timestamp": {"source": format!("{prefix}ts"), "format": "rfc3339", "on_missing": "observed"},
                "severity": {"source": format!("{prefix}sev"), "mapping": {"INFO": 9, "ERROR": 17}}
            });
            if format == "regex" {
                config["pattern"] = r"(?s)(?P<ts>\S+) (?P<sev>\S+) (?P<body>.*)".into();
            } else if format == "csv" {
                config["columns"] = serde_json::json!(["ts", "sev", "body"]);
                config["delimiter"] = ",".into();
                config["header"] = "none".into();
            }
            let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
            let input_array = StringArray::from(inputs.clone());
            let input_buf = input_array.value_data();
            let input_start = input_buf.as_ptr() as usize;
            let input_end = input_start + input_buf.len();
            let body = StructArray::from(vec![
                (
                    Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                    Arc::new(UInt8Array::from(vec![1; rows])) as ArrayRef,
                ),
                (
                    Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
                    Arc::new(input_array) as ArrayRef,
                ),
            ]);
            let times = TimestampNanosecondArray::from(vec![0; rows]);
            let (staged, counts, updated) = parser
                .stage_candidates(
                    &body,
                    &times,
                    &times,
                    None,
                    &mut CooperativeBudget::default(),
                )
                .await
                .unwrap();
            assert_eq!(counts.0, [0; 7], "{mode}");
            assert!(updated.body && updated.timestamp && updated.severity);

            let zero_copy = matches!(mode, "regex" | "json_unescaped");
            if zero_copy {
                assert_eq!(staged.arena.capacity(), 0, "{mode} must not allocate arena");
            } else {
                let expected_bytes: usize = expected_bodies.iter().map(String::len).sum();
                assert_eq!(staged.arena.len(), expected_bytes, "{mode}");
            }
            let arena_start = staged.arena.as_ptr() as usize;
            let arena_end = arena_start + staged.arena.len();
            let mut severity_ptrs = HashSet::new();
            for (row, expected_body) in expected_bodies.iter().enumerate() {
                let actual = staged.body_str(row).unwrap();
                assert_eq!(actual, expected_body.as_str(), "{mode} row {row}");
                let ptr = actual.as_ptr() as usize;
                if zero_copy {
                    assert!(
                        ptr >= input_start && ptr + actual.len() <= input_end,
                        "{mode} row {row} body must borrow from input StringArray buffer"
                    );
                } else {
                    assert!(
                        ptr >= arena_start && ptr + actual.len() <= arena_end,
                        "{mode} row {row} body must live in the contiguous staging arena"
                    );
                }
                assert_eq!(
                    staged.candidates[row].timestamp,
                    Some(2_000_000_000),
                    "{mode} row {row}"
                );
                let (sev_text, sev_num) = staged.candidates[row].severity.unwrap();
                let expected_sev = if row % 2 == 0 {
                    ("INFO", 9)
                } else {
                    ("ERROR", 17)
                };
                assert_eq!((sev_text, sev_num), expected_sev);
                let _ = severity_ptrs.insert(sev_text.as_ptr());
            }
            assert_eq!(
                severity_ptrs.len(),
                2,
                "{mode}: severity strings must borrow configured keys"
            );

            // Verify end-to-end batch transformation on the same high-entropy records.
            let batch = to_otap_logs(
                inputs
                    .iter()
                    .map(|input| {
                        LogRecord::build()
                            .body(AnyValue::new_string(input))
                            .finish()
                    })
                    .collect(),
            );
            let (output, apply_counts) = parser.apply(batch).await.unwrap();
            assert_eq!(apply_counts.0, [0; 7], "{mode}");
            let root = output.root_record_batch().unwrap();
            let out_body = root
                .column_by_name(consts::BODY)
                .unwrap()
                .as_any()
                .downcast_ref::<StructArray>()
                .unwrap();
            let out_strings = MaybeDictArrayAccessor::<StringArray>::try_new(
                out_body.column_by_name(consts::ATTRIBUTE_STR).unwrap(),
            )
            .unwrap();
            let out_times = root
                .column_by_name(consts::TIME_UNIX_NANO)
                .unwrap()
                .as_any()
                .downcast_ref::<TimestampNanosecondArray>()
                .unwrap();
            let out_sev_text = MaybeDictArrayAccessor::<StringArray>::try_new(
                root.column_by_name(consts::SEVERITY_TEXT).unwrap(),
            )
            .unwrap();
            let out_sev_num = MaybeDictArrayAccessor::<Int32Array>::try_new(
                root.column_by_name(consts::SEVERITY_NUMBER).unwrap(),
            )
            .unwrap();
            for (row, expected_body) in expected_bodies.iter().enumerate() {
                let (expected_sev, expected_num) = if row % 2 == 0 {
                    ("INFO", 9)
                } else {
                    ("ERROR", 17)
                };
                assert_eq!(out_strings.str_at(row), Some(expected_body.as_str()));
                assert_eq!(out_times.value(row), 2_000_000_000);
                assert_eq!(out_sev_text.str_at(row), Some(expected_sev));
                assert_eq!(out_sev_num.value_at(row), Some(expected_num));
            }
        }
    }

    /// Scenario: Cached dictionary entries have a missing timestamp (observed fallback) with an
    /// escaped body and either failing severity (unmapped, missing, null, non-string) or valid
    /// severity where the first row lacks both timestamps.
    /// Guarantees: Failing severity rows with zero/null times report `Timestamp` before `Severity`
    /// with zero arena writes and zero fallback counts; a valid dictionary key whose first row
    /// fails `Timestamp` still succeeds on later rows with one shared arena entry.
    #[tokio::test(flavor = "current_thread")]
    async fn dictionary_cache_preserves_error_priority_without_arena_writes() {
        let config = serde_json::json!({
            "format": "json",
            "body": {"source": "/body"},
            "timestamp": {"source": "/ts", "format": "rfc3339", "on_missing": "observed"},
            "severity": {"source": "/sev", "mapping": {"INFO": 9}},
            "on_error": "preserve",
            "limits": {
                "max_input_bytes": 1024, "max_scratch_bytes": 8192, "max_pattern_bytes": 100,
                "max_compiled_regex_bytes": 1024, "max_json_depth": 4, "max_entries": 10
            }
        });
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let event = TimestampNanosecondArray::from(vec![Some(0), None, Some(50)]);
        let observed = TimestampNanosecondArray::from(vec![None, Some(100), Some(0)]);
        for bad_record in [
            r#"{"body":"escaped\nline","sev":"UNKNOWN"}"#,
            r#"{"body":"escaped\nline"}"#,
            r#"{"body":"escaped\nline","sev":null}"#,
            r#"{"body":"escaped\nline","sev":42}"#,
        ] {
            let strings = DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![0, 0, 0]),
                Arc::new(StringArray::from(vec![bad_record])),
            )
            .unwrap();
            let body = StructArray::from(vec![
                (
                    Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                    Arc::new(UInt8Array::from(vec![1, 1, 1])) as ArrayRef,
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
            let (staged, counts, updated) = parser
                .stage_candidates(
                    &body,
                    &event,
                    &observed,
                    None,
                    &mut CooperativeBudget::default(),
                )
                .await
                .unwrap();
            assert_eq!(counts.0, [0, 0, 0, 1, 2, 0, 0], "{bad_record}");
            assert!(!updated.body && !updated.timestamp && !updated.severity);
            assert_eq!(staged.arena.capacity(), 0, "{bad_record}");
        }

        // First row fails `ObservedFallback` `(0, 0)`, second and third succeed on the same key.
        let strings = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![0, 0, 0]),
            Arc::new(StringArray::from(vec![
                r#"{"body":"escaped\nline","sev":"INFO"}"#,
            ])),
        )
        .unwrap();
        let body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1, 1, 1])) as ArrayRef,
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
        let (staged, counts, updated) = parser
            .stage_candidates(
                &body,
                &event,
                &observed,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(counts.0, [0, 0, 0, 1, 0, 0, 1]);
        assert!(updated.body && updated.timestamp && updated.severity);
        assert!(staged.body_str(0).is_none());
        assert_eq!(staged.candidates[1].timestamp, Some(100));
        assert_eq!(staged.candidates[2].timestamp, None);
        let row1 = staged.body_str(1).unwrap();
        let row2 = staged.body_str(2).unwrap();
        assert_eq!(row1, "escaped\nline");
        assert!(std::ptr::eq(row1, row2));
        assert_eq!(staged.arena.len(), "escaped\nline".len());
    }

    /// Scenario: Sliced UInt8 dictionaries contain repeated CSV rows, null keys, null dictionary
    /// values, and more dictionary entries than batch rows (plus a single-row dictionary batch).
    /// Guarantees: Dict8 slicing, null handling, sparse/disabled dictionary caches, and single-copy
    /// CSV arena staging all produce exact staged bodies and error counts.
    #[tokio::test(flavor = "current_thread")]
    async fn sliced_dict8_csv_staging_handles_nulls_and_sparse_cache() {
        // 5 dictionary values > 4 sliced rows -> exercises DictCache::Sparse and Dict8.
        let values = Arc::new(StringArray::from(vec![
            Some("1970-01-01T00:00:02Z,INFO,\"unused\""),
            Some("1970-01-01T00:00:02Z,INFO,\"hello, \"\"world\"\"\""),
            None,
            Some("1970-01-01T00:00:02Z,ERROR,\"other\""),
            Some("1970-01-01T00:00:02Z,INFO,\"extra\""),
        ]));
        let full_dict = DictionaryArray::<UInt8Type>::try_new(
            UInt8Array::from(vec![Some(0), Some(1), None, Some(2), Some(1)]),
            values,
        )
        .unwrap();
        let sliced: ArrayRef = Arc::new(full_dict.slice(1, 4));
        let body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1, 1, 1, 1])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    sliced.data_type().clone(),
                    true,
                )),
                sliced,
            ),
        ]);
        let config = serde_json::json!({
            "format": "csv",
            "columns": ["ts", "sev", "body"],
            "delimiter": ",",
            "header": "none",
            "body": {"source": "body"},
            "timestamp": {"source": "ts", "format": "rfc3339", "on_missing": "observed"},
            "severity": {"source": "sev", "mapping": {"INFO": 9, "ERROR": 17}},
            "on_error": "preserve",
            "limits": {
                "max_input_bytes": 1024, "max_scratch_bytes": 8192, "max_pattern_bytes": 100,
                "max_compiled_regex_bytes": 1024, "max_json_depth": 4, "max_entries": 10
            }
        });
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let times = TimestampNanosecondArray::from(vec![0; 4]);
        let (staged, counts, updated) = parser
            .stage_candidates(
                &body,
                &times,
                &times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(counts.0, [0, 0, 0, 0, 0, 2, 0]);
        assert!(updated.body && updated.timestamp && updated.severity);
        let expected_body = "hello, \"world\"";
        assert_eq!(staged.arena.len(), expected_body.len());
        let first = staged.body_str(0).unwrap();
        let last = staged.body_str(3).unwrap();
        assert_eq!(first, expected_body);
        assert!(std::ptr::eq(first, last));
        assert!(staged.body_str(1).is_none());
        assert!(staged.body_str(2).is_none());

        // Single-row Dict8 batch exercises DictCache::Disabled without arena allocation on failure.
        let single_dict: ArrayRef = Arc::new(full_dict.slice(1, 1));
        let single_body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    single_dict.data_type().clone(),
                    true,
                )),
                single_dict,
            ),
        ]);
        let single_time = TimestampNanosecondArray::from(vec![0]);
        let (single_staged, single_counts, _) = parser
            .stage_candidates(
                &single_body,
                &single_time,
                &single_time,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(single_counts.0, [0; 7]);
        assert_eq!(single_staged.body_str(0), Some(expected_body));
    }

    /// Scenario: `BodyArena::stage` receives input spans whose start or length exceeds `u32::MAX`.
    /// Guarantees: Overflowing spans fail with `DataError::Limit` without allocating the buffer or index.
    #[test]
    fn stage_body_rejects_u32_span_overflow() {
        let mut arena = BodyArena::default();
        assert_eq!(
            arena.stage(ExtractedStr::Input {
                start: (u32::MAX as usize) + 1,
                len: 0,
            }),
            Err(DataError::Limit)
        );
        assert_eq!(
            arena.stage(ExtractedStr::Input {
                start: 0,
                len: (u32::MAX as usize) + 1,
            }),
            Err(DataError::Limit)
        );
        assert_eq!(arena.buf.capacity(), 0);
        assert_eq!(arena.index.capacity(), 0);
    }

    /// Scenario: `BodyArena` stages empty strings and distinct strings that collide on hash.
    /// Guarantees: Empty borrowed strings do not allocate, colliding distinct strings never alias,
    /// and repeated strings reuse the original span without growing the arena.
    #[test]
    fn body_arena_resolves_hash_collisions_and_empty_strings() {
        let mut arena = BodyArena::default();
        assert_eq!(
            arena.stage(ExtractedStr::Borrowed("")),
            Ok(StagedBody::Arena { start: 0, len: 0 })
        );
        assert_eq!(arena.buf.capacity(), 0);
        assert_eq!(arena.index.capacity(), 0);

        let first = arena.stage_borrowed_with_hash("alpha", 0).unwrap();
        let second = arena.stage_borrowed_with_hash("beta", 0).unwrap();
        let repeat_first = arena.stage_borrowed_with_hash("alpha", 0).unwrap();
        let repeat_second = arena.stage_borrowed_with_hash("beta", 0).unwrap();
        assert_ne!(first, second);
        assert_eq!(first, repeat_first);
        assert_eq!(second, repeat_second);
        assert_eq!(arena.buf, "alphabeta");
    }

    /// Scenario: Distinct dictionary keys and native rows differ only in ignored fields (such as
    /// request IDs) while extracting the same large escaped JSON or CSV body.
    /// Guarantees: Staging retains a single decoded copy in the arena shared across all rows, and
    /// dictionary batch output emits one shared body value.
    #[tokio::test(flavor = "current_thread")]
    async fn arena_deduplicates_shared_bodies_across_distinct_records() {
        let rows = 128_usize;
        let limits = serde_json::json!({
            "max_input_bytes": 65536,
            "max_scratch_bytes": 1048576,
            "max_pattern_bytes": 100,
            "max_compiled_regex_bytes": 1024,
            "max_json_depth": 4,
            "max_entries": 10
        });
        let json_body = format!("line1\n\"escaped\"\n{}", "x".repeat(16 * 1024));
        let csv_body = format!("hello, \"quoted\", {}", "x".repeat(16 * 1024));
        let csv_escaped = csv_body.replace('"', "\"\"");

        for (format, expected_body, inputs, config) in [
            (
                "json",
                json_body.as_str(),
                (0..rows)
                    .map(|row| {
                        serde_json::json!({
                            "id": format!("req-{row:04}"),
                            "sev": "INFO",
                            "body": json_body,
                        })
                        .to_string()
                    })
                    .collect::<Vec<_>>(),
                serde_json::json!({
                    "format": "json",
                    "body": {"source": "/body"},
                    "severity": {"source": "/sev", "mapping": {"INFO": 9}},
                    "on_error": "preserve",
                    "limits": limits,
                }),
            ),
            (
                "csv",
                csv_body.as_str(),
                (0..rows)
                    .map(|row| format!("req-{row:04},INFO,\"{csv_escaped}\""))
                    .collect::<Vec<_>>(),
                serde_json::json!({
                    "format": "csv",
                    "columns": ["id", "sev", "body"],
                    "delimiter": ",",
                    "header": "none",
                    "body": {"source": "body"},
                    "severity": {"source": "sev", "mapping": {"INFO": 9}},
                    "on_error": "preserve",
                    "limits": limits,
                }),
            ),
        ] {
            let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
            let native: ArrayRef = Arc::new(StringArray::from(inputs.clone()));
            let dict: ArrayRef = Arc::new(
                DictionaryArray::<UInt16Type>::try_new(
                    UInt16Array::from_iter_values(0..rows as u16),
                    Arc::new(StringArray::from(inputs.clone())),
                )
                .unwrap(),
            );
            for (encoding, strings) in [("dict", dict.clone()), ("native", native)] {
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
                        strings,
                    ),
                ]);
                let times = TimestampNanosecondArray::from(vec![0; rows]);
                let (staged, counts, updated) = parser
                    .stage_candidates(
                        &body,
                        &times,
                        &times,
                        None,
                        &mut CooperativeBudget::default(),
                    )
                    .await
                    .unwrap();
                assert_eq!(counts.0, [0; 7], "{format}/{encoding}");
                assert!(updated.body && updated.severity, "{format}/{encoding}");
                assert_eq!(
                    staged.arena.len(),
                    expected_body.len(),
                    "{format}/{encoding}: distinct inputs sharing one decoded body must keep a single arena copy"
                );
                let mut body_ptrs = HashSet::new();
                for row in 0..rows {
                    let actual = staged.body_str(row).unwrap();
                    assert_eq!(actual, expected_body, "{format}/{encoding} row {row}");
                    let _ = body_ptrs.insert(actual.as_ptr());
                }
                assert_eq!(
                    body_ptrs.len(),
                    1,
                    "{format}/{encoding}: all staged rows must point to one shared arena slice"
                );
            }

            // Also verify end-to-end dictionary batch output collapses to a single body entry.
            let mut batch = to_otap_logs(vec![
                LogRecord::build()
                    .body(AnyValue::new_string("placeholder"))
                    .finish();
                rows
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
            upsert(&mut fields, &mut columns, consts::ATTRIBUTE_STR, dict);
            let body = StructArray::try_new(fields.into(), columns, body.nulls().cloned()).unwrap();
            let root = replace(root, consts::BODY, Arc::new(body)).unwrap();
            batch.set(batch.root_payload_type(), root).unwrap();
            let (output, counts) = parser.apply(batch).await.unwrap();
            assert_eq!(counts.0, [0; 7], "{format}");
            let out_body = output
                .root_record_batch()
                .unwrap()
                .column_by_name(consts::BODY)
                .unwrap()
                .as_any()
                .downcast_ref::<StructArray>()
                .unwrap();
            let out_dict = out_body
                .column_by_name(consts::ATTRIBUTE_STR)
                .unwrap()
                .as_any()
                .downcast_ref::<DictionaryArray<UInt16Type>>()
                .unwrap();
            let out_values = out_dict
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(out_values.len(), 1, "{format}");
            assert_eq!(out_values.value(0), expected_body, "{format}");
        }
    }

    /// Scenario: Escaped JSON records missing timestamps (absent or `null`, `on_missing: observed`)
    /// hit failed timestamp fallback (`event = 0`, `observed = 0`) across dense dictionary, sparse
    /// dictionary, and native encodings, both when all rows fail and when a later row succeeds.
    /// Guarantees: Failed timestamp fallback writes zero bytes into `BodyArena`, while keys with
    /// a later valid event or observed timestamp stage once on demand and share that arena slice.
    #[tokio::test(flavor = "current_thread")]
    async fn failed_timestamp_fallback_does_not_retain_decoded_bodies_in_arena() {
        let config = serde_json::json!({
            "format": "json",
            "body": {"source": "/body"},
            "timestamp": {"source": "/ts", "format": "rfc3339", "on_missing": "observed"},
            "severity": {"source": "/sev", "mapping": {"INFO": 9}},
            "on_error": "preserve",
            "limits": {
                "max_input_bytes": 65536,
                "max_scratch_bytes": 1048576,
                "max_pattern_bytes": 100,
                "max_compiled_regex_bytes": 1024,
                "max_json_depth": 4,
                "max_entries": 10
            }
        });
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let large_a = format!("failed-only\n\"quoted\"\n{}", "a".repeat(8 * 1024));
        let large_b = format!("recovered\n\"quoted\"\n{}", "b".repeat(8 * 1024));
        let rec_a = serde_json::json!({"body": large_a, "sev": "INFO"}).to_string();
        let rec_b = serde_json::json!({"body": large_b, "ts": null, "sev": "INFO"}).to_string();

        let make_body = |strings: ArrayRef| {
            let rows = strings.len();
            StructArray::from(vec![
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
                    strings,
                ),
            ])
        };

        // 1. All-failing batches across dense dict, sparse dict, and native encodings leave the
        // arena completely unallocated.
        let dense_all_fail: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![0, 0, 1, 1]),
                Arc::new(StringArray::from(vec![rec_a.as_str(), rec_b.as_str()])),
            )
            .unwrap(),
        );
        let sparse_all_fail: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![0, 0, 1, 1]),
                Arc::new(StringArray::from(vec![
                    rec_a.as_str(),
                    rec_b.as_str(),
                    "unused2",
                    "unused3",
                    "unused4",
                    "unused5",
                ])),
            )
            .unwrap(),
        );
        let native_all_fail: ArrayRef = Arc::new(StringArray::from(vec![
            rec_a.as_str(),
            rec_a.as_str(),
            rec_b.as_str(),
            rec_b.as_str(),
        ]));
        let event_zero = TimestampNanosecondArray::from(vec![Some(0), None, Some(0), None]);
        let observed_zero = TimestampNanosecondArray::from(vec![None, Some(0), Some(0), None]);

        for (mode, strings) in [
            ("dense_all_fail", dense_all_fail),
            ("sparse_all_fail", sparse_all_fail),
            ("native_all_fail", native_all_fail),
        ] {
            let body = make_body(strings);
            let (staged, counts, updated) = parser
                .stage_candidates(
                    &body,
                    &event_zero,
                    &observed_zero,
                    None,
                    &mut CooperativeBudget::default(),
                )
                .await
                .unwrap();
            assert_eq!(counts.0, [0, 0, 0, 4, 0, 0, 0], "{mode}");
            assert!(
                !updated.body && !updated.timestamp && !updated.severity,
                "{mode}"
            );
            assert_eq!(
                staged.arena.capacity(),
                0,
                "{mode}: failed timestamp fallback must not allocate or retain arena bytes"
            );
        }

        // 2. Mixed batch: key 0 fails every row (never enters arena); key 1 fails twice, then
        // recovers on observed fallback and event timestamp, then fails again.
        let mixed_keys = vec![0u16, 0, 1, 1, 1, 1, 1];
        let mixed_event = TimestampNanosecondArray::from(vec![
            Some(0),
            None,
            Some(0),
            None,
            None,
            Some(50),
            Some(0),
        ]);
        let mixed_observed = TimestampNanosecondArray::from(vec![
            None,
            Some(0),
            None,
            Some(0),
            Some(100),
            Some(0),
            None,
        ]);
        let dense_mixed: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(mixed_keys.clone()),
                Arc::new(StringArray::from(vec![rec_a.as_str(), rec_b.as_str()])),
            )
            .unwrap(),
        );
        let sparse_mixed: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(mixed_keys),
                Arc::new(StringArray::from(vec![
                    rec_a.as_str(),
                    rec_b.as_str(),
                    "u2",
                    "u3",
                    "u4",
                    "u5",
                    "u6",
                    "u7",
                    "u8",
                    "u9",
                ])),
            )
            .unwrap(),
        );

        for (mode, strings) in [("dense_mixed", dense_mixed), ("sparse_mixed", sparse_mixed)] {
            let body = make_body(strings);
            let (staged, counts, updated) = parser
                .stage_candidates(
                    &body,
                    &mixed_event,
                    &mixed_observed,
                    None,
                    &mut CooperativeBudget::default(),
                )
                .await
                .unwrap();
            assert_eq!(counts.0, [0, 0, 0, 5, 0, 0, 1], "{mode}");
            assert!(
                updated.body && updated.timestamp && updated.severity,
                "{mode}"
            );
            assert_eq!(
                staged.arena.len(),
                large_b.len(),
                "{mode}: only the recovered key's decoded body may live in the arena"
            );
            for failed_row in [0, 1, 2, 3, 6] {
                assert!(
                    staged.body_str(failed_row).is_none(),
                    "{mode} row {failed_row}"
                );
                assert!(
                    staged.candidates[failed_row].timestamp.is_none(),
                    "{mode} row {failed_row}"
                );
                assert!(
                    staged.candidates[failed_row].severity.is_none(),
                    "{mode} row {failed_row}"
                );
            }
            let row4 = staged.body_str(4).unwrap();
            let row5 = staged.body_str(5).unwrap();
            assert_eq!(row4, large_b.as_str(), "{mode}");
            assert!(std::ptr::eq(row4, row5), "{mode}");
            assert_eq!(staged.candidates[4].timestamp, Some(100), "{mode}");
            assert_eq!(staged.candidates[5].timestamp, None, "{mode}");
            assert_eq!(staged.candidates[4].severity, Some(("INFO", 9)), "{mode}");
            assert_eq!(staged.candidates[5].severity, Some(("INFO", 9)), "{mode}");
        }
    }
}
