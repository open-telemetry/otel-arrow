// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Staged native OTAP field updates.

use super::{
    AttrInterner, AttrValue, DataError, ExtractedStr, ParsedTemplate, ParsedTimestamp, Parser,
};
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
use hashbrown::HashTable;
use otel_arrow_dfe_pdata::{
    OtapArrowRecords,
    arrays::{
        ByteArrayAccessor, MaybeDictArrayAccessor, NullableArrayAccessor, StringArrayAccessor,
        sanitize::CooperativeBudget,
    },
    error::Result,
    otlp::attributes::AttributeValueType,
    proto::opentelemetry::arrow::v1::ArrowPayloadType,
    schema::{FieldExt, consts},
};
use std::{
    collections::{
        HashMap, HashSet,
        hash_map::{Entry, RandomState},
    },
    hash::BuildHasher,
    rc::Rc,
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

#[derive(Default)]
struct StagedAttributes {
    entries: Vec<(Rc<str>, AttrValue<Rc<str>, Rc<[u8]>>)>,
    explicit_attrs: usize,
}

#[derive(Default, Clone)]
struct StagedCandidate<'parser> {
    body: Option<StagedBody>,
    timestamp: Option<u64>,
    severity: Option<(&'parser str, u8)>,
    attributes: Option<Rc<StagedAttributes>>,
}

impl StagedCandidate<'_> {
    fn attr_entries(&self) -> &[(Rc<str>, AttrValue<Rc<str>, Rc<[u8]>>)] {
        self.attributes
            .as_deref()
            .map_or(&[], |attrs| attrs.entries.as_slice())
    }

    fn explicit_attrs(&self) -> usize {
        self.attributes
            .as_deref()
            .map_or(0, |attrs| attrs.explicit_attrs)
    }

    fn has_attributes(&self) -> bool {
        !self.attr_entries().is_empty()
    }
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

#[derive(Clone)]
enum CachedAttrs {
    Ready(Option<Rc<StagedAttributes>>),
    Deferred,
}

impl CachedAttrs {
    fn from_vec(
        entries: Vec<(Rc<str>, AttrValue<Rc<str>, Rc<[u8]>>)>,
        explicit_attrs: usize,
        deferred: bool,
    ) -> Self {
        if deferred {
            Self::Deferred
        } else {
            Self::Ready(wrap_staged_attrs(entries, explicit_attrs))
        }
    }

    fn into_staged(self) -> Option<Rc<StagedAttributes>> {
        match self {
            Self::Ready(attrs) => attrs,
            Self::Deferred => unreachable!("deferred attributes only occur on failed fallback"),
        }
    }
}

fn wrap_staged_attrs(
    entries: Vec<(Rc<str>, AttrValue<Rc<str>, Rc<[u8]>>)>,
    explicit_attrs: usize,
) -> Option<Rc<StagedAttributes>> {
    if entries.is_empty() {
        None
    } else {
        Some(Rc::new(StagedAttributes {
            entries,
            explicit_attrs,
        }))
    }
}

fn staged_attrs_list_bytes_for_capacity(capacity: usize) -> usize {
    size_of::<StagedAttributes>().saturating_add(
        capacity.saturating_mul(size_of::<(Rc<str>, AttrValue<Rc<str>, Rc<[u8]>>)>()),
    )
}

fn staged_attrs_list_bytes(attrs: &StagedAttributes) -> usize {
    // Charge reserved Vec capacity rather than len() because extraction reserves for all
    // top-level fields before skipping null, excluded, or consumed entries.
    staged_attrs_list_bytes_for_capacity(attrs.entries.capacity())
}

/// Batch-scoped interner for attribute strings and CBOR byte blobs with atomic per-row rollback.
///
/// Tracks newly interned allocations per row so a record that exceeds `max_batch_attribute_bytes`
/// can be rolled back and preserved under `on_error: preserve` without retaining leaked entries.
struct AttrStagingPool {
    max_bytes: usize,
    committed_bytes: usize,
    row_bytes: usize,
    row_overflowed: bool,
    strings: HashSet<Rc<str>>,
    bytes: HashSet<Rc<[u8]>>,
    row_new_strings: Vec<Rc<str>>,
    row_new_bytes: Vec<Rc<[u8]>>,
    // Lazily allocated sentinel values returned after overflow so the happy path stays allocation-free.
    empty_str: Option<Rc<str>>,
    empty_bytes: Option<Rc<[u8]>>,
}

impl AttrStagingPool {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            committed_bytes: 0,
            row_bytes: 0,
            row_overflowed: false,
            strings: HashSet::new(),
            bytes: HashSet::new(),
            row_new_strings: Vec::new(),
            row_new_bytes: Vec::new(),
            empty_str: None,
            empty_bytes: None,
        }
    }

    fn empty_str(&mut self) -> Rc<str> {
        Rc::clone(self.empty_str.get_or_insert_with(|| Rc::from("")))
    }

    fn empty_bytes(&mut self) -> Rc<[u8]> {
        Rc::clone(self.empty_bytes.get_or_insert_with(|| Rc::from(&[][..])))
    }

    fn commit_row(&mut self, list_bytes: usize) -> bool {
        let next = self
            .committed_bytes
            .saturating_add(self.row_bytes)
            .saturating_add(list_bytes);
        if self.row_overflowed || next > self.max_bytes {
            self.rollback_row();
            return false;
        }
        self.committed_bytes = next;
        self.row_bytes = 0;
        self.row_new_strings.clear();
        self.row_new_bytes.clear();
        true
    }

    fn rollback_row(&mut self) {
        for shared in self.row_new_strings.drain(..) {
            let _ = self.strings.remove(&shared);
        }
        for shared in self.row_new_bytes.drain(..) {
            let _ = self.bytes.remove(&shared);
        }
        self.row_bytes = 0;
        self.row_overflowed = false;
    }
}

impl AttrInterner for AttrStagingPool {
    type Str = Rc<str>;
    type Bytes = Rc<[u8]>;

    fn intern_str(&mut self, value: &str) -> Rc<str> {
        if self.row_overflowed {
            return self.empty_str();
        }
        if let Some(shared) = self.strings.get(value) {
            return Rc::clone(shared);
        }
        let add = value.len().saturating_add(size_of::<Rc<str>>() * 2);
        if self
            .committed_bytes
            .saturating_add(self.row_bytes)
            .saturating_add(add)
            > self.max_bytes
        {
            self.row_overflowed = true;
            return self.empty_str();
        }
        let shared: Rc<str> = Rc::from(value);
        let _ = self.strings.insert(Rc::clone(&shared));
        self.row_new_strings.push(Rc::clone(&shared));
        self.row_bytes = self.row_bytes.saturating_add(add);
        shared
    }

    fn intern_bytes(&mut self, value: &[u8]) -> Rc<[u8]> {
        if self.row_overflowed {
            return self.empty_bytes();
        }
        if let Some(shared) = self.bytes.get(value) {
            return Rc::clone(shared);
        }
        let add = value.len().saturating_add(size_of::<Rc<[u8]>>() * 2);
        if self
            .committed_bytes
            .saturating_add(self.row_bytes)
            .saturating_add(add)
            > self.max_bytes
        {
            self.row_overflowed = true;
            return self.empty_bytes();
        }
        let shared: Rc<[u8]> = Rc::from(value);
        let _ = self.bytes.insert(Rc::clone(&shared));
        self.row_new_bytes.push(Rc::clone(&shared));
        self.row_bytes = self.row_bytes.saturating_add(add);
        shared
    }

    fn overflowed(&self) -> bool {
        self.row_overflowed
    }

    fn fits_entries(&self, capacity: usize, is_empty: bool) -> bool {
        if self.row_overflowed {
            return false;
        }
        let list_bytes = if is_empty {
            0
        } else {
            staged_attrs_list_bytes_for_capacity(capacity)
        };
        self.committed_bytes
            .saturating_add(self.row_bytes)
            .saturating_add(list_bytes)
            <= self.max_bytes
    }
}

#[derive(Clone)]
struct CachedTemplate<'parser> {
    body: Option<CachedBody>,
    timestamp: ParsedTimestamp,
    severity: std::result::Result<Option<(&'parser str, u8)>, DataError>,
    attributes: CachedAttrs,
}

impl<'parser> CachedTemplate<'parser> {
    fn from_parsed(template: ParsedTemplate<'parser, CachedBody, Rc<str>, Rc<[u8]>>) -> Self {
        Self {
            body: template.body,
            timestamp: template.timestamp,
            severity: template.severity,
            attributes: CachedAttrs::from_vec(
                template.attributes,
                template.explicit_attrs,
                template.attrs_deferred,
            ),
        }
    }

    fn resolve(
        self,
        event: u64,
        observed: u64,
    ) -> std::result::Result<
        (
            Option<StagedBody>,
            Option<u64>,
            Option<(&'parser str, u8)>,
            bool,
            Option<Rc<StagedAttributes>>,
        ),
        DataError,
    > {
        let (timestamp, fallback) = match self.timestamp {
            ParsedTimestamp::None => (None, false),
            ParsedTimestamp::Value(value) => (Some(value), false),
            ParsedTimestamp::ObservedFallback if event != 0 => (None, false),
            ParsedTimestamp::ObservedFallback => {
                if observed == 0 {
                    return Err(DataError::Timestamp);
                }
                (Some(observed), true)
            }
        };
        let severity = self.severity?;
        Ok((
            self.body.map(CachedBody::into_staged),
            timestamp,
            severity,
            fallback,
            self.attributes.into_staged(),
        ))
    }
}

type DictCacheEntry<'parser> = std::result::Result<CachedTemplate<'parser>, DataError>;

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
                    Ok(CachedTemplate {
                        body: Some(CachedBody::Deferred),
                        ..
                    }) | Ok(CachedTemplate {
                        attributes: CachedAttrs::Deferred,
                        ..
                    })
                )
        };
        match self {
            Self::Disabled => parse(),
            Self::Dense(slots) => match &mut slots[key] {
                Some(entry) if !needs_stage(entry) => entry.clone(),
                slot => slot.insert(parse()).clone(),
            },
            Self::Sparse(map) => match map.entry(key) {
                Entry::Occupied(mut occupied) => {
                    if needs_stage(occupied.get()) {
                        let _ = occupied.insert(parse());
                    }
                    occupied.get().clone()
                }
                Entry::Vacant(vacant) => vacant.insert(parse()).clone(),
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
        // Release `staged.input_strings` (which borrows `batch`) before mutating `batch`.
        let StagedCandidates {
            candidates: staged_candidates,
            arena,
            input_strings: _,
        } = staged;
        drop(arena);
        if updated.timestamp {
            let mut replacement =
                TimestampNanosecondBuilder::with_capacity(staged_candidates.len());
            for (row, candidate) in staged_candidates.iter().enumerate() {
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
                staged_candidates
                    .iter()
                    .map(|candidate| candidate.severity.map(|(text, _)| text)),
                &mut budget,
            )
            .await?;
            let mut replacement = Int32Builder::with_capacity(staged_candidates.len());
            for (row, candidate) in staged_candidates.iter().enumerate() {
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
        let out_batches = if updated.attributes {
            if needs_split_for_u16_ids(&output, &staged_candidates, &mut budget).await? {
                let existing_res = batch.get(ArrowPayloadType::ResourceAttrs);
                let existing_scope = batch.get(ArrowPayloadType::ScopeAttrs);
                let existing_log_attrs = batch.get(ArrowPayloadType::LogAttrs);
                let num_rows = output.num_rows();
                let mut chunks = Vec::with_capacity(num_rows.div_ceil(MAX_U16_ROWS));
                for start in (0..num_rows).step_by(MAX_U16_ROWS) {
                    let len = (num_rows - start).min(MAX_U16_ROWS);
                    let chunk_logs = output.slice(start, len);
                    let chunk_candidates = &staged_candidates[start..start + len];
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
                    &staged_candidates,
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
        if updated.attributes {
            for candidate in staged_candidates {
                budget
                    .consume(candidate.attr_entries().len().max(1), 0)
                    .await;
                drop(candidate);
            }
        } else {
            drop(staged_candidates);
        }
        Ok((out_batches, counts))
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
        // Use HashSet<Rc<str>> / HashSet<Rc<[u8]>> so attribute keys, repeated string values,
        // and CBOR map/slice bytes are interned once per batch without per-row allocations on hits.
        let mut attr_pool = AttrStagingPool::new(self.max_batch_attribute_bytes());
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
                        match self.parse_with(
                            text,
                            None,
                            |extracted, timestamp| {
                                if !can_fallback
                                    && matches!(timestamp, ParsedTimestamp::ObservedFallback)
                                    && matches!(extracted, ExtractedStr::Borrowed(value) if !value.is_empty())
                                {
                                    return Ok(CachedBody::Deferred);
                                }
                                arena.stage(extracted).map(CachedBody::from_staged)
                            },
                            |timestamp| {
                                can_fallback
                                    || !matches!(timestamp, ParsedTimestamp::ObservedFallback)
                            },
                            &mut attr_pool,
                        ) {
                            Ok(parsed) => {
                                let cached = CachedTemplate::from_parsed(parsed);
                                let list_bytes = match &cached.attributes {
                                    CachedAttrs::Ready(Some(attrs)) => {
                                        staged_attrs_list_bytes(attrs)
                                    }
                                    _ => 0,
                                };
                                if attr_pool.commit_row(list_bytes) {
                                    Ok(cached)
                                } else {
                                    Err(DataError::Limit)
                                }
                            }
                            Err(err) => {
                                attr_pool.rollback_row();
                                Err(err)
                            }
                        }
                    });
                    template.and_then(|template| template.resolve(event_ts, observed_ts))
                }
                Some((_, text)) => match self.parse_with(
                    text,
                    Some((event_ts, observed_ts)),
                    |extracted, _| arena.stage(extracted),
                    |_| true,
                    &mut attr_pool,
                ) {
                    Ok(template) => match template.resolve(event_ts, observed_ts) {
                        Ok((body, timestamp, severity, fallback, attrs, explicit_attrs)) => {
                            let wrapped = wrap_staged_attrs(attrs, explicit_attrs);
                            let list_bytes = wrapped.as_deref().map_or(0, staged_attrs_list_bytes);
                            if attr_pool.commit_row(list_bytes) {
                                Ok((body, timestamp, severity, fallback, wrapped))
                            } else {
                                Err(DataError::Limit)
                            }
                        }
                        Err(err) => {
                            attr_pool.rollback_row();
                            Err(err)
                        }
                    },
                    Err(err) => {
                        attr_pool.rollback_row();
                        Err(err)
                    }
                },
            };
            match outcome {
                Ok((body, timestamp, severity, fallback, attributes)) => {
                    if fallback {
                        counts.record(DataError::ObservedFallback);
                    }
                    updated.body |= body.is_some();
                    updated.timestamp |= timestamp.is_some();
                    updated.severity |= severity.is_some();
                    if let Some(attrs) = &attributes {
                        updated.attributes = true;
                        for (key, value) in &attrs.entries {
                            let val_bytes = match value {
                                AttrValue::Str(s) => s.len(),
                                AttrValue::Map(b) | AttrValue::Slice(b) => b.len(),
                                _ => 0,
                            };
                            budget.consume(1, key.len() + val_bytes).await;
                        }
                    }
                    candidates.push(StagedCandidate {
                        body,
                        timestamp,
                        severity,
                        attributes,
                    });
                }
                Err(reason) => {
                    counts.record(reason);
                    candidates.push(StagedCandidate::default());
                }
            }
        }
        for shared in attr_pool.strings {
            budget.consume(1, 0).await;
            drop(shared);
        }
        for shared in attr_pool.bytes {
            budget.consume(1, 0).await;
            drop(shared);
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
    candidates: &[StagedCandidate<'_>],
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
        if candidate.has_attributes() && accessor.value_at(row).is_none() {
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
    candidates: &[StagedCandidate<'_>],
    restrict_existing: bool,
    budget: &mut CooperativeBudget,
) -> Result<(RecordBatch, Vec<Option<u16>>, Option<HashMap<u16, u16>>)> {
    let num_rows = output.num_rows();
    let has_extracted = candidates.iter().any(StagedCandidate::has_attributes);
    let (mut row_ids, needs_fill) = match output.column_by_name(consts::ID) {
        Some(id_col) => {
            let accessor = MaybeDictArrayAccessor::<UInt16Array>::try_new(id_col)?;
            let mut row_ids = Vec::with_capacity(num_rows);
            let mut needs_fill = false;
            for (row, candidate) in candidates.iter().enumerate() {
                budget.consume(1, size_of::<u16>()).await;
                let id = accessor.value_at(row);
                needs_fill |= id.is_none() && candidate.has_attributes();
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
        if let Entry::Vacant(slot) = indices.entry(value) {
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
        if let Entry::Vacant(slot) = indices.entry(value) {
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
    candidates: &'a [StagedCandidate<'_>],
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
        let explicit_cap: usize = candidates.iter().map(StagedCandidate::explicit_attrs).sum();
        let unpacked_cap: usize = candidates
            .iter()
            .map(|c| c.attr_entries().len() - c.explicit_attrs())
            .sum();
        overridden.reserve(explicit_cap);
        unpacked_keys.reserve(unpacked_cap);
        for (row, candidate) in candidates.iter().enumerate() {
            let attrs = candidate.attr_entries();
            if attrs.is_empty() {
                continue;
            }
            let parent_id = row_ids[row].expect("assigned parent id");
            let explicit = candidate.explicit_attrs();
            for (idx, (key, _)) in attrs.iter().enumerate() {
                budget.consume(1, 0).await;
                if idx < explicit {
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
        let attrs = candidate.attr_entries();
        if attrs.is_empty() {
            continue;
        }
        let parent_id = row_ids[row].expect("assigned parent id");
        let explicit = candidate.explicit_attrs();
        for (idx, (key, value)) in attrs.iter().enumerate() {
            if idx >= explicit && preserved_existing.contains(&(parent_id, key.as_ref())) {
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
        let attrs = candidate.attr_entries();
        if attrs.is_empty() {
            continue;
        }
        let parent_id = row_ids[row].expect("assigned parent id");
        let explicit = candidate.explicit_attrs();
        for (idx, (key, value)) in attrs.iter().enumerate() {
            if idx >= explicit && preserved_existing.contains(&(parent_id, key.as_ref())) {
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

    fn cand(k: &str, v: AttrValue<Rc<str>, Rc<[u8]>>) -> StagedCandidate<'static> {
        StagedCandidate {
            attributes: wrap_staged_attrs(vec![(Rc::from(k), v)], 1),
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
        let (staged, _, updated) = parser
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
        for candidate in &staged.candidates {
            assert_eq!(candidate.attr_entries().len(), 3);
            for (k, v) in candidate.attr_entries() {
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
            let (outputs, apply_counts) = parser.apply(batch).await.unwrap();
            assert_eq!(outputs.len(), 1, "{mode}");
            assert_eq!(apply_counts.0, [0; 7], "{mode}");
            let root = outputs[0].root_record_batch().unwrap();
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
            let (outputs, counts) = parser.apply(batch).await.unwrap();
            assert_eq!(outputs.len(), 1, "{format}");
            assert_eq!(counts.0, [0; 7], "{format}");
            let out_body = outputs[0]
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
        let mut candidates: Vec<StagedCandidate<'_>> = (0..shared_repeats)
            .map(|_| StagedCandidate::default())
            .collect();
        let attr_key: Rc<str> = Rc::from("uniq");
        candidates[0].attributes = wrap_staged_attrs(
            (0..unique_count)
                .map(|i| {
                    (
                        Rc::clone(&attr_key),
                        AttrValue::Str(Rc::from(format!("v{i}"))),
                    )
                })
                .collect(),
            unique_count,
        );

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

    /// Scenario: A batch stages wide JSON attributes via dictionary-shared bodies, mixed fitting/oversized dictionary keys, distinct native rows exceeding `max_batch_attribute_bytes`, and sparse mostly-null objects.
    /// Guarantees: Dictionary-shared rows share one `Rc<StagedAttributes>` under a tight batch budget, while rows exceeding `max_batch_attribute_bytes` (including reserved `Vec` capacity) are preserved with `DataError::Limit` without aborting the batch or poisoning cached keys.
    #[tokio::test(flavor = "current_thread")]
    async fn stage_candidates_enforces_batch_attribute_memory_limit() {
        let field_count = 512usize;
        let obj: serde_json::Map<String, serde_json::Value> = (0..field_count)
            .map(|i| (format!("k{i:04}"), serde_json::json!("val")))
            .collect();
        let wide_json = serde_json::to_string(&obj).unwrap();

        let make_parser = |max_batch_attribute_bytes: usize| {
            let config = serde_json::json!({
                "format": "json",
                "attributes": {"unpack_all": true},
                "on_error": "preserve",
                "limits": {
                    "max_input_bytes": 65536,
                    "max_scratch_bytes": 1048576,
                    "max_pattern_bytes": 100,
                    "max_compiled_regex_bytes": 1024,
                    "max_json_depth": 4,
                    "max_entries": 4096,
                    "max_batch_attribute_bytes": max_batch_attribute_bytes
                }
            });
            Parser::new(serde_json::from_value(config).unwrap()).unwrap()
        };

        // 4,096 dictionary-backed rows sharing one wide JSON body stage attributes once and fit in 256 KiB.
        let dict_rows = 4096usize;
        let dict = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![0u16; dict_rows]),
            Arc::new(StringArray::from(vec![wide_json.as_str()])),
        )
        .unwrap();
        let dict_body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1u8; dict_rows])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    dict.data_type().clone(),
                    true,
                )),
                Arc::new(dict) as ArrayRef,
            ),
        ]);
        let dict_times = TimestampNanosecondArray::from(vec![0; dict_rows]);
        let parser = make_parser(256 * 1024);
        let (staged, counts, updated) = parser
            .stage_candidates(
                &dict_body,
                &dict_times,
                &dict_times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert_eq!(counts.0, [0; 7]);
        assert!(updated.attributes);
        let first_ptr = staged.candidates[0]
            .attributes
            .as_ref()
            .map(Rc::as_ptr)
            .unwrap();
        assert!(
            staged
                .candidates
                .iter()
                .all(|c| c.attributes.as_ref().map(Rc::as_ptr) == Some(first_ptr)),
            "dictionary-shared rows must share one StagedAttributes allocation"
        );

        // Distinct native rows exceeding `max_batch_attribute_bytes` preserve over-budget rows
        // under `on_error: preserve` and record `DataError::Limit` without aborting the batch.
        let native_rows = 32usize;
        let native_inputs: Vec<String> = (0..native_rows)
            .map(|r| format!(r#"{{"row":"r{r}","payload":"{}"}}"#, "x".repeat(256)))
            .collect();
        let native_body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1u8; native_rows])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
                Arc::new(StringArray::from(native_inputs)) as ArrayRef,
            ),
        ]);
        let native_times = TimestampNanosecondArray::from(vec![0; native_rows]);
        let tight_parser = make_parser(1024);
        let (staged, counts, updated) = tight_parser
            .stage_candidates(
                &native_body,
                &native_times,
                &native_times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert!(updated.attributes);
        let parsed_count = staged
            .candidates
            .iter()
            .filter(|c| c.has_attributes())
            .count();
        let limit_count = counts.0[DataError::Limit as usize] as usize;
        assert!(parsed_count > 0 && parsed_count < native_rows);
        assert_eq!(parsed_count + limit_count, native_rows);
        assert!(staged.candidates[0].has_attributes());
        assert!(!staged.candidates[native_rows - 1].has_attributes());

        // Dictionary-backed rows with one fitting key and one oversized key preserve every
        // occurrence of the oversized key while reusing the fitting cached key across rows.
        let small_json = r#"{"ok":"yes"}"#;
        let big_json = format!(r#"{{"big":"{}"}}"#, "z".repeat(2048));
        let mixed_dict = DictionaryArray::<UInt16Type>::try_new(
            UInt16Array::from(vec![0u16, 1, 0, 1]),
            Arc::new(StringArray::from(vec![small_json, big_json.as_str()])),
        )
        .unwrap();
        let mixed_body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1u8; 4])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    consts::ATTRIBUTE_STR,
                    mixed_dict.data_type().clone(),
                    true,
                )),
                Arc::new(mixed_dict) as ArrayRef,
            ),
        ]);
        let mixed_times = TimestampNanosecondArray::from(vec![0; 4]);
        let (staged, counts, updated) = tight_parser
            .stage_candidates(
                &mixed_body,
                &mixed_times,
                &mixed_times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert!(updated.attributes);
        assert_eq!(counts.0[DataError::Limit as usize], 2);
        assert!(staged.candidates[0].has_attributes());
        assert!(!staged.candidates[1].has_attributes());
        assert!(staged.candidates[2].has_attributes());
        assert!(!staged.candidates[3].has_attributes());
        assert_eq!(
            staged.candidates[0].attributes.as_ref().map(Rc::as_ptr),
            staged.candidates[2].attributes.as_ref().map(Rc::as_ptr),
        );

        // Mostly-null wide JSON reserves capacity for every top-level field even when only one
        // entry survives; capacity accounting must preserve that row as a limit error.
        let mut sparse_obj: serde_json::Map<String, serde_json::Value> = (0..field_count)
            .map(|i| (format!("n{i:04}"), serde_json::Value::Null))
            .collect();
        let _ = sparse_obj.insert("keep".into(), serde_json::json!("v"));
        let sparse_json = serde_json::to_string(&sparse_obj).unwrap();
        let sparse_body = StructArray::from(vec![
            (
                Arc::new(Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false)),
                Arc::new(UInt8Array::from(vec![1u8])) as ArrayRef,
            ),
            (
                Arc::new(Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true)),
                Arc::new(StringArray::from(vec![sparse_json.as_str()])) as ArrayRef,
            ),
        ]);
        let sparse_times = TimestampNanosecondArray::from(vec![0]);
        let (staged, counts, updated) = tight_parser
            .stage_candidates(
                &sparse_body,
                &sparse_times,
                &sparse_times,
                None,
                &mut CooperativeBudget::default(),
            )
            .await
            .unwrap();
        assert!(!updated.attributes);
        assert_eq!(counts.0[DataError::Limit as usize], 1);
        assert!(!staged.candidates[0].has_attributes());
    }
}
