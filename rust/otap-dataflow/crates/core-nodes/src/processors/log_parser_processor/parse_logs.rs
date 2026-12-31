// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Record-local extraction and normalization for already-framed logs.

use chrono::{DateTime, Timelike};
use regex_automata::{Anchored, Input, PatternID, meta, nfa::thompson, util::captures::Captures};
use serde::Deserialize;
#[cfg(any(test, feature = "bench"))]
use std::borrow::Cow;
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashSet},
    num::NonZeroUsize,
};

mod json;
mod update;
pub(super) use update::Counts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, otel_arrow_dfe_telemetry_macros::AttributeEnum)]
pub(super) enum DataError {
    Limit,
    Extraction,
    Body,
    Timestamp,
    Severity,
    UnsupportedBody,
    ObservedFallback,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum AttrValue<S = String, B = Vec<u8>> {
    Str(S),
    Int(i64),
    Double(f64),
    Bool(bool),
    Map(B),
    Slice(B),
}

pub(super) trait AttrInterner {
    type Str;
    type Bytes;

    fn intern_str(&mut self, value: &str) -> Self::Str;
    fn intern_bytes(&mut self, value: &[u8]) -> Self::Bytes;

    fn overflowed(&self) -> bool {
        false
    }

    fn fits_entries(&self, _capacity: usize, _is_empty: bool) -> bool {
        true
    }
}

#[cfg(any(test, feature = "bench"))]
pub(super) struct OwnedAttrInterner;

#[cfg(any(test, feature = "bench"))]
impl AttrInterner for OwnedAttrInterner {
    type Str = String;
    type Bytes = Vec<u8>;

    fn intern_str(&mut self, value: &str) -> String {
        value.to_owned()
    }

    fn intern_bytes(&mut self, value: &[u8]) -> Vec<u8> {
        value.to_vec()
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ExtractedStr<'a> {
    /// Byte span into the original record `input`.
    Input { start: usize, len: usize },
    /// Borrowed slice backed by a parser-local scratch buffer.
    Borrowed(&'a str),
}

impl<'a> ExtractedStr<'a> {
    pub(super) fn as_str(self, input: &'a str) -> &'a str {
        match self {
            Self::Input { start, len } => &input[start..start + len],
            Self::Borrowed(value) => value,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) enum ParsedTimestamp {
    None,
    ObservedFallback,
    Value(u64),
}

#[derive(Debug, Clone)]
pub(super) struct ParsedTemplate<'parser, B, S = String, Bytes = Vec<u8>> {
    pub body: Option<B>,
    pub timestamp: ParsedTimestamp,
    /// Deferred until timestamp fallback checks run so missing-timestamp errors preserve priority.
    pub severity: Result<Option<(&'parser str, u8)>, DataError>,
    pub attributes: Vec<(S, AttrValue<S, Bytes>)>,
    /// Number of leading `attributes` entries produced by explicit `attributes.mapping`
    /// rules (which overwrite existing attributes). Remaining entries come from
    /// `attributes.unpack_all` and preserve existing attributes on key collision.
    pub explicit_attrs: usize,
    /// True when attribute extraction was skipped because the first cached row failed `ObservedFallback`.
    pub attrs_deferred: bool,
}

impl<'parser, B, S, Bytes> ParsedTemplate<'parser, B, S, Bytes> {
    pub(super) fn resolve(
        self,
        event: u64,
        observed: u64,
    ) -> Result<
        (
            Option<B>,
            Option<u64>,
            Option<(&'parser str, u8)>,
            bool,
            Vec<(S, AttrValue<S, Bytes>)>,
            usize,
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
            self.body,
            timestamp,
            severity,
            fallback,
            self.attributes,
            self.explicit_attrs,
        ))
    }
}

#[cfg(any(test, feature = "bench"))]
#[derive(Debug, Default, PartialEq)]
pub(super) struct Candidate<'parser, 'input> {
    pub body: Option<Cow<'input, str>>,
    pub timestamp: Option<u64>,
    pub severity: Option<(&'parser str, u8)>,
    pub fallback: bool,
    pub attributes: Vec<(String, AttrValue)>,
    /// Number of leading `attributes` entries produced by explicit `attributes.mapping`
    /// rules (which overwrite existing attributes). Remaining entries come from
    /// `attributes.unpack_all` and preserve existing attributes on key collision.
    pub explicit_attrs: usize,
}

/// Default batch-level cap on staged attribute memory (64 MiB).
pub(super) const DEFAULT_MAX_BATCH_ATTRIBUTE_BYTES: usize = 64 * 1024 * 1024;

/// Lazy DFA cache capacity for non-onepass regex patterns.
const HYBRID_CACHE_CAPACITY: usize = 128 * 1024;
/// Upper bound on dense DFA compilation size for small non-onepass patterns.
const MAX_FULL_DFA_BYTES: usize = 40 * 1024;
/// Matches regex-automata's default heuristic NFA state cap for dense DFAs so we
/// skip building an unused reverse NFA when hybrid fallback is disabled.
const MAX_FULL_DFA_STATES: usize = 30;

pub(super) struct Parser {
    config: ParseConfig,
    regex: Option<meta::Regex>,
    regex_scratch_bound: usize,
    regex_workspace: RefCell<Option<(meta::Cache, Captures)>>,
    csv_workspace: RefCell<Option<Box<CsvWorkspace>>>,
    sources: Vec<Vec<String>>,
    regex_attr_groups: Vec<(usize, String)>,
    regex_explicit_attr_count: usize,
    json_attr_mappings: Vec<(Vec<String>, String)>,
    json_unpack_all: bool,
    json_skip_keys: HashSet<String>,
    #[cfg(test)]
    pub(super) fail_after: Option<usize>,
}

struct CsvWorkspace {
    reader: csv_core::Reader,
    output: Vec<u8>,
    ends: Vec<usize>,
}

impl Parser {
    pub(super) fn new(config: ParseConfig) -> Result<Self, String> {
        config.validate()?;
        let (regex, regex_scratch_bound) = if let Some(pattern) = &config.pattern {
            let (regex, bound) = compile_regex(
                pattern,
                config.limits.max_compiled_regex_bytes.get(),
                config.limits.max_scratch_bytes.get(),
                config.limits.max_input_bytes.get(),
            )?;
            (Some(regex), bound)
        } else {
            (None, 0)
        };
        let mut regex_attr_groups = Vec::new();
        let mut regex_explicit_attr_count = 0;
        if let Some(regex) = &regex {
            let group_info = regex.group_info();
            let group_index = |name: &str| {
                group_info
                    .to_index(PatternID::ZERO, name)
                    .ok_or_else(|| "unknown regex capture".to_owned())
            };
            for source in config.sources() {
                let _ = group_index(source)?;
            }
            if let Some(attrs) = &config.attributes {
                for (source, target) in &attrs.mapping {
                    regex_attr_groups.push((group_index(source)?, target.clone()));
                }
                regex_explicit_attr_count = regex_attr_groups.len();
                for excluded in &attrs.exclude {
                    let _ = group_index(excluded)?;
                }
                if attrs.unpack_all {
                    let mut skip: HashSet<&str> = attrs
                        .exclude
                        .iter()
                        .chain(attrs.mapping.keys())
                        .chain(attrs.mapping.values())
                        .map(String::as_str)
                        .collect();
                    if attrs.skip_consumed.unwrap_or(true) {
                        skip.extend(config.sources());
                    }
                    for (idx, name) in group_info.pattern_names(PatternID::ZERO).enumerate() {
                        if let Some(name) = name.filter(|name| !skip.contains(name)) {
                            regex_attr_groups.push((idx, name.to_owned()));
                        }
                    }
                }
            }
        }
        let sources: Vec<Vec<String>> = config
            .sources()
            .map(|source| {
                if config.format == Format::Json {
                    parse_json_pointer(source)
                } else {
                    vec![source.to_owned()]
                }
            })
            .collect();
        let mut json_attr_mappings = Vec::new();
        let mut json_unpack_all = false;
        let mut json_skip_keys = HashSet::new();
        if config.format == Format::Json
            && let Some(attrs) = &config.attributes
        {
            for (source, target) in &attrs.mapping {
                let tokens = parse_json_pointer(source);
                if attrs.unpack_all {
                    if tokens.len() == 1 {
                        let _ = json_skip_keys.insert(tokens[0].clone());
                    }
                    // Reserve explicit mapping targets consistently with regex `mapped_targets`.
                    let _ = json_skip_keys.insert(target.clone());
                }
                json_attr_mappings.push((tokens, target.clone()));
            }
            if attrs.unpack_all {
                json_unpack_all = true;
                for excluded in &attrs.exclude {
                    if let Some(key) = parse_json_pointer(excluded).into_iter().next() {
                        let _ = json_skip_keys.insert(key);
                    }
                }
                if attrs.skip_consumed.unwrap_or(true) {
                    for source_tokens in &sources {
                        if source_tokens.len() == 1 {
                            let _ = json_skip_keys.insert(source_tokens[0].clone());
                        }
                    }
                }
            }
        }
        Ok(Self {
            config,
            regex,
            regex_scratch_bound,
            regex_workspace: RefCell::new(None),
            csv_workspace: RefCell::new(None),
            sources,
            regex_attr_groups,
            regex_explicit_attr_count,
            json_attr_mappings,
            json_unpack_all,
            json_skip_keys,
            #[cfg(test)]
            fail_after: None,
        })
    }

    pub(super) fn format(&self) -> Format {
        self.config.format
    }

    pub(super) fn max_batch_attribute_bytes(&self) -> usize {
        self.config
            .limits
            .max_batch_attribute_bytes
            .map_or(DEFAULT_MAX_BATCH_ATTRIBUTE_BYTES, NonZeroUsize::get)
    }

    pub(super) fn scratch_bound(&self, input: &str) -> Result<usize, DataError> {
        let extra = input.len().checked_mul(2).ok_or(DataError::Limit)?;
        let scratch = match self.config.format {
            Format::Json => {
                json::Document::scratch_bound(input.len(), self.config.limits.max_entries.get())
            }
            Format::Csv => {
                let slots = self
                    .config
                    .columns
                    .as_ref()
                    .map_or(0, Vec::len)
                    .checked_add(1)
                    .ok_or(DataError::Limit)?;
                let workspace = self.csv_workspace.borrow();
                let (bytes, slots) = workspace
                    .as_ref()
                    .map_or((input.len(), slots), |workspace| {
                        (
                            input.len().max(workspace.output.capacity()),
                            slots.max(workspace.ends.capacity()),
                        )
                    });
                bytes
                    .checked_add(
                        slots
                            .checked_mul(size_of::<usize>())
                            .ok_or(DataError::Limit)?,
                    )
                    .and_then(|amount| amount.checked_add(size_of::<CsvWorkspace>()))
            }
            Format::Regex => self.regex.as_ref().map(|_| self.regex_scratch_bound),
        }
        .and_then(|amount| amount.checked_add(extra))
        .and_then(|amount| amount.checked_add(self.attributes_scratch_bound(input.len())?))
        .ok_or(DataError::Limit)?;
        Ok(scratch)
    }

    fn attributes_scratch_bound(&self, input_len: usize) -> Option<usize> {
        if self.config.attributes.is_none() {
            return Some(0);
        }
        let slot_size = size_of::<(String, AttrValue)>().max(size_of::<(
            std::rc::Rc<str>,
            AttrValue<std::rc::Rc<str>, std::rc::Rc<[u8]>>,
        )>());
        fn sum_key_lens<T>(items: &[(T, String)]) -> Option<usize> {
            items
                .iter()
                .try_fold(0usize, |acc, (_, k)| acc.checked_add(k.len()))
        }
        match self.config.format {
            Format::Json => {
                let entries = self.config.limits.max_entries.get().min(input_len);
                let mappings = self.json_attr_mappings.len();
                let slots = mappings.checked_add(if self.json_unpack_all { entries } else { 0 })?;
                let keys = sum_key_lens(&self.json_attr_mappings)?;
                // Each JSON node encoded to CBOR adds at most 9 bytes for float64 plus a
                // key/string length header (<= 7 bytes over JSON quotes), bounded by 24 bytes/entry.
                let node_exp = entries.checked_mul(24)?;
                let passes = mappings.checked_add(usize::from(self.json_unpack_all))?;
                let output = passes.checked_mul(input_len.checked_add(node_exp)?)?;
                // Cover reusable CBOR scratch buffer growth while keeping 1 MiB unpack_all
                // configs within the 8 MiB default scratch budget.
                let buf_overhead = node_exp.checked_mul(2 * usize::from(passes > 0))?;
                slots
                    .checked_mul(slot_size)?
                    .checked_add(keys)?
                    .checked_add(output)?
                    .checked_add(buf_overhead)
            }
            Format::Regex => {
                let count = self.regex_attr_groups.len();
                let keys = sum_key_lens(&self.regex_attr_groups)?;
                count
                    .checked_mul(slot_size.checked_add(input_len)?)?
                    .checked_add(keys)
            }
            Format::Csv => Some(0),
        }
    }

    #[cfg(any(test, feature = "bench"))]
    pub(super) fn parse<'parser, 'input>(
        &'parser self,
        input: &'input str,
        event: u64,
        observed: u64,
    ) -> Result<Candidate<'parser, 'input>, DataError> {
        let mut interner = OwnedAttrInterner;
        let template = self.parse_with(
            input,
            Some((event, observed)),
            |extracted, _| {
                Ok(match extracted {
                    ExtractedStr::Input { start, len } => Cow::Borrowed(&input[start..start + len]),
                    ExtractedStr::Borrowed(value) => Cow::Owned(value.to_owned()),
                })
            },
            |_| true,
            &mut interner,
        )?;
        let (body, timestamp, severity, fallback, attributes, explicit_attrs) =
            template.resolve(event, observed)?;
        Ok(Candidate {
            body,
            timestamp,
            severity,
            fallback,
            attributes,
            explicit_attrs,
        })
    }

    pub(super) fn parse_with<'parser, B, I: AttrInterner>(
        &'parser self,
        input: &str,
        row_times: Option<(u64, u64)>,
        store_body: impl FnOnce(ExtractedStr<'_>, ParsedTimestamp) -> Result<B, DataError>,
        should_extract_attrs: impl FnOnce(ParsedTimestamp) -> bool,
        interner: &mut I,
    ) -> Result<ParsedTemplate<'parser, B, I::Str, I::Bytes>, DataError> {
        if input.len() > self.config.limits.max_input_bytes.get() {
            return Err(DataError::Limit);
        }
        let ErrorPolicy::Preserve = self.config.on_error;
        let scratch = self.scratch_bound(input)?;
        if scratch > self.config.limits.max_scratch_bytes.get() {
            return Err(DataError::Limit);
        }
        match self.config.format {
            Format::Json => {
                let document = json::Document::parse(
                    input,
                    self.config.limits.max_entries.get(),
                    self.config.limits.max_json_depth.get(),
                )
                .map_err(|limit| {
                    if limit {
                        DataError::Limit
                    } else {
                        DataError::Extraction
                    }
                })?;
                let (raw_body, timestamp, severity) =
                    self.map_fields(input, row_times, |index| {
                        document.lookup_extracted(&self.sources[index])
                    })?;
                let mut attributes = Vec::new();
                let mut explicit_attrs = 0;
                let mut attrs_deferred = false;
                if severity.is_ok() && (!self.json_attr_mappings.is_empty() || self.json_unpack_all)
                {
                    if should_extract_attrs(timestamp) {
                        self.extract_json_attributes(
                            &document,
                            &mut attributes,
                            &mut explicit_attrs,
                            interner,
                        );
                        if !interner.fits_entries(attributes.capacity(), attributes.is_empty()) {
                            return Err(DataError::Limit);
                        }
                    } else {
                        attrs_deferred = true;
                    }
                }
                let body = stage_mapped_body(raw_body, timestamp, &severity, store_body)?;
                Ok(ParsedTemplate {
                    body,
                    timestamp,
                    severity,
                    attributes,
                    explicit_attrs,
                    attrs_deferred,
                })
            }
            Format::Regex => {
                let regex = self.regex.as_ref().ok_or(DataError::Extraction)?;
                let mut workspace = self.regex_workspace.borrow_mut();
                let (cache, captures) = workspace
                    .get_or_insert_with(|| (regex.create_cache(), regex.create_captures()));
                regex.search_captures_with(
                    cache,
                    &Input::new(input).anchored(Anchored::Yes),
                    captures,
                );
                if !captures.is_match() {
                    return Err(DataError::Extraction);
                }
                let (raw_body, timestamp, severity) =
                    self.map_fields(input, row_times, |index| {
                        Ok(captures
                            .get_group_by_name(&self.sources[index][0])
                            .map(|span| ExtractedStr::Input {
                                start: span.start,
                                len: span.end - span.start,
                            }))
                    })?;
                let mut attributes = Vec::new();
                let mut explicit_attrs = 0;
                let mut attrs_deferred = false;
                if severity.is_ok() && !self.regex_attr_groups.is_empty() {
                    if should_extract_attrs(timestamp) {
                        attributes.reserve(self.regex_attr_groups.len());
                        for (idx, (group_index, target_key)) in
                            self.regex_attr_groups.iter().enumerate()
                        {
                            if interner.overflowed() {
                                break;
                            }
                            if let Some(span) = captures.get_group(*group_index) {
                                attributes.push((
                                    interner.intern_str(target_key.as_str()),
                                    AttrValue::Str(
                                        interner.intern_str(&input[span.start..span.end]),
                                    ),
                                ));
                                if idx < self.regex_explicit_attr_count {
                                    explicit_attrs += 1;
                                }
                            }
                        }
                        if !interner.fits_entries(attributes.capacity(), attributes.is_empty()) {
                            return Err(DataError::Limit);
                        }
                    } else {
                        attrs_deferred = true;
                    }
                }
                let body = stage_mapped_body(raw_body, timestamp, &severity, store_body)?;
                Ok(ParsedTemplate {
                    body,
                    timestamp,
                    severity,
                    attributes,
                    explicit_attrs,
                    attrs_deferred,
                })
            }
            Format::Csv => {
                let columns = self.config.columns.as_ref().ok_or(DataError::Extraction)?;
                let delimiter = self
                    .config
                    .delimiter
                    .as_ref()
                    .ok_or(DataError::Extraction)?
                    .as_bytes()[0];
                if input.is_empty() && columns.len() == 1 {
                    let (raw_body, timestamp, severity) =
                        self.map_fields(input, row_times, |_| {
                            Ok(Some(ExtractedStr::Input { start: 0, len: 0 }))
                        })?;
                    let body = stage_mapped_body(raw_body, timestamp, &severity, store_body)?;
                    return Ok(ParsedTemplate {
                        body,
                        timestamp,
                        severity,
                        attributes: Vec::new(),
                        explicit_attrs: 0,
                        attrs_deferred: false,
                    });
                }
                let fields = validate_csv(input, delimiter)?;
                if fields > self.config.limits.max_entries.get() {
                    return Err(DataError::Limit);
                }
                let mut workspace = self.csv_workspace.borrow_mut();
                let workspace = workspace.get_or_insert_with(|| {
                    Box::new(CsvWorkspace {
                        reader: csv_core::ReaderBuilder::new().delimiter(delimiter).build(),
                        output: Vec::new(),
                        ends: vec![0; columns.len() + 1],
                    })
                });
                let CsvWorkspace {
                    reader,
                    output,
                    ends,
                } = workspace.as_mut();
                reader.reset();
                ends.fill(0);
                if input.len() > output.len() {
                    output
                        .try_reserve_exact(input.len() - output.len())
                        .map_err(|_| DataError::Limit)?;
                }
                output.resize(input.len(), 0);
                let (mut result, consumed, mut written, mut fields) =
                    reader.read_record(input.as_bytes(), output, ends);
                if result == csv_core::ReadRecordResult::InputEmpty && consumed == input.len() {
                    let (next, _, added_bytes, added) =
                        reader.read_record(&[], &mut output[written..], &mut ends[fields..]);
                    result = next;
                    written += added_bytes;
                    fields += added;
                }
                if result != csv_core::ReadRecordResult::Record || fields != columns.len() {
                    return Err(DataError::Extraction);
                }
                let text =
                    std::str::from_utf8(&output[..written]).map_err(|_| DataError::Extraction)?;
                let (raw_body, timestamp, severity) =
                    self.map_fields(input, row_times, |index| {
                        let column = columns
                            .iter()
                            .position(|column| column == &self.sources[index][0])
                            .ok_or(())?;
                        let start = if column == 0 { 0 } else { ends[column - 1] };
                        Ok(Some(ExtractedStr::Borrowed(&text[start..ends[column]])))
                    })?;
                let body = stage_mapped_body(raw_body, timestamp, &severity, store_body)?;
                Ok(ParsedTemplate {
                    body,
                    timestamp,
                    severity,
                    attributes: Vec::new(),
                    explicit_attrs: 0,
                    attrs_deferred: false,
                })
            }
        }
    }

    #[allow(clippy::type_complexity)]
    fn map_fields<'parser, 'tmp>(
        &'parser self,
        input: &str,
        row_times: Option<(u64, u64)>,
        mut lookup: impl FnMut(usize) -> Result<Option<ExtractedStr<'tmp>>, ()>,
    ) -> Result<
        (
            Option<ExtractedStr<'tmp>>,
            ParsedTimestamp,
            Result<Option<(&'parser str, u8)>, DataError>,
        ),
        DataError,
    > {
        let mut index = 0;
        let raw_body = if self.config.body.is_some() {
            let value = lookup(index)
                .map_err(|_| DataError::Body)?
                .ok_or(DataError::Body)?;
            index += 1;
            Some(value)
        } else {
            None
        };
        let timestamp = if let Some(mapping) = &self.config.timestamp {
            let TimestampFormat::Rfc3339 = mapping.format;
            let timestamp = match lookup(index).map_err(|_| DataError::Timestamp)? {
                Some(value) => ParsedTimestamp::Value(
                    parse_timestamp(value.as_str(input)).ok_or(DataError::Timestamp)?,
                ),
                None => match mapping.on_missing {
                    MissingTimestamp::Preserve => ParsedTimestamp::None,
                    MissingTimestamp::Observed => {
                        if let Some((0, 0)) = row_times {
                            return Err(DataError::Timestamp);
                        }
                        ParsedTimestamp::ObservedFallback
                    }
                },
            };
            index += 1;
            timestamp
        } else {
            ParsedTimestamp::None
        };
        let severity = if let Some(mapping) = &self.config.severity {
            // Defer lookup/mapping failures until `resolve()` so dictionary-cached records still
            // report missing-timestamp (`ObservedFallback`) errors ahead of severity errors.
            lookup(index)
                .map_err(|_| DataError::Severity)
                .and_then(|value| value.ok_or(DataError::Severity))
                .and_then(|value| {
                    // Borrow the configured severity key directly to avoid per-record allocations.
                    mapping
                        .mapping
                        .get_key_value(value.as_str(input))
                        .map(|(key, &number)| Some((key.as_str(), number)))
                        .ok_or(DataError::Severity)
                })
        } else {
            Ok(None)
        };
        if row_times.is_some() {
            let severity = severity?;
            return Ok((raw_body, timestamp, Ok(severity)));
        }
        Ok((raw_body, timestamp, severity))
    }

    fn extract_json_attributes<I: AttrInterner>(
        &self,
        document: &json::Document<'_>,
        attributes: &mut Vec<(I::Str, AttrValue<I::Str, I::Bytes>)>,
        explicit_attrs: &mut usize,
        interner: &mut I,
    ) {
        attributes.reserve(
            self.json_attr_mappings.len()
                + document.top_level_count * usize::from(self.json_unpack_all),
        );
        let mut scratch_buf = Vec::new();
        for (tokens, target_key) in &self.json_attr_mappings {
            if interner.overflowed() {
                return;
            }
            if let Some(value) = document.lookup_attr_with(tokens, &mut scratch_buf, interner) {
                attributes.push((interner.intern_str(target_key.as_str()), value));
            }
        }
        *explicit_attrs = attributes.len();
        if self.json_unpack_all {
            for (key, node_index) in document.top_level_entries() {
                if interner.overflowed() {
                    return;
                }
                if key.is_empty() || self.json_skip_keys.contains(key) {
                    continue;
                }
                if let Some(value) =
                    document.node_to_attr_with(node_index, &mut scratch_buf, interner)
                {
                    attributes.push((interner.intern_str(key), value));
                }
            }
        }
    }
}

/// Only stage body bytes when severity and attribute checks succeeded; otherwise the row fails atomically.
fn stage_mapped_body<'parser, 'tmp, B>(
    raw_body: Option<ExtractedStr<'tmp>>,
    timestamp: ParsedTimestamp,
    severity: &Result<Option<(&'parser str, u8)>, DataError>,
    store_body: impl FnOnce(ExtractedStr<'tmp>, ParsedTimestamp) -> Result<B, DataError>,
) -> Result<Option<B>, DataError> {
    if severity.is_ok() {
        raw_body
            .map(|raw_body| store_body(raw_body, timestamp))
            .transpose()
    } else {
        Ok(None)
    }
}

fn compile_regex(
    pattern: &str,
    max_compiled: usize,
    max_scratch: usize,
    max_input: usize,
) -> Result<(meta::Regex, usize), String> {
    let anchored = format!("\\A(?:{pattern})\\z");
    let hir = regex_syntax::Parser::new()
        .parse(&anchored)
        .map_err(|_| "invalid or oversized regex")?;
    // Compile the forward NFA once to enforce max_compiled_regex_bytes early and
    // extract state/slot counts needed for conservative scratch accounting.
    let nfa = thompson::NFA::compiler()
        .configure(thompson::Config::new().nfa_size_limit(Some(max_compiled)))
        .build_from_hir(&hir)
        .map_err(|_| "invalid or oversized regex")?;
    let nfa_bytes = nfa.memory_usage();
    if nfa_bytes > max_compiled {
        return Err("invalid or oversized regex".into());
    }
    let states = nfa.states().len();
    let slots = nfa.group_info().slot_len();
    let has_explicit_captures = nfa.group_info().explicit_slot_len() > 0;
    let pike_bound = pikevm_scratch_bound(states, slots).ok_or("invalid or oversized regex")?;
    drop(nfa);

    // Disable the internal CachePool because Parser reuses a single RefCell workspace.
    // Disable bounded backtracking because meta::Config cannot cap its visited capacity
    // and its heap frame stack grows without a fixed bound while retaining capacity across records.
    let base = meta::Config::new()
        .nfa_size_limit(Some(max_compiled))
        .pool_capacity(0)
        .backtrack(false);

    // Prefer a one-pass DFA when explicit captures exist: anchored capture searches
    // stay inside the one-pass engine without compiling a reverse NFA or allocating
    // lazy-DFA or PikeVM caches.
    if has_explicit_captures {
        let onepass_budget = max_compiled.saturating_sub(nfa_bytes);
        if let Ok(regex) = meta::Regex::builder()
            .configure(
                base.clone()
                    .onepass(true)
                    .onepass_size_limit(Some(onepass_budget))
                    .dfa(false)
                    .hybrid(false),
            )
            .build_from_hir(&hir)
            && regex.memory_usage() <= max_compiled
        {
            // With hybrid/dfa/backtrack/pikevm caches all lazy or disabled, a
            // nonzero initial cache proves OnePass actually built.
            let cache_bytes = regex.create_cache().memory_usage();
            if cache_bytes > 0 {
                let bound = fixed_regex_scratch_bound(cache_bytes, slots)
                    .ok_or("invalid or oversized regex")?;
                return Ok((regex, bound));
            }
        }
    }

    // Fall back to dense/lazy DFA acceleration for fast match/non-match detection,
    // paired with PikeVM for capture resolution, only when the accelerator fits both
    // max_compiled_regex_bytes and max_scratch_bytes.
    let dfa_budget = max_compiled
        .saturating_sub(nfa_bytes.saturating_mul(2))
        .min(MAX_FULL_DFA_BYTES);
    let allow_dfa = dfa_budget > 0 && states <= MAX_FULL_DFA_STATES;
    let min_hybrid_bound = HYBRID_CACHE_CAPACITY.saturating_mul(4);
    let allow_hybrid = hybrid_fits_scratch(pike_bound, min_hybrid_bound, max_scratch, max_input);

    let mut accelerated = None;
    let mut hybrid_bound = 0;
    if (allow_dfa || allow_hybrid)
        && let Ok(candidate) = meta::Regex::builder()
            .configure(
                base.clone()
                    .onepass(false)
                    .dfa(allow_dfa)
                    .dfa_size_limit(Some(dfa_budget))
                    .dfa_state_limit(Some(MAX_FULL_DFA_STATES))
                    .hybrid(allow_hybrid)
                    .hybrid_cache_capacity(HYBRID_CACHE_CAPACITY),
            )
            .build_from_hir(&hir)
        && candidate.memory_usage() <= max_compiled
    {
        let initial_cache = candidate.create_cache().memory_usage();
        // Anchored searches skip the reverse lazy DFA, so only the forward cache grows.
        // A 4x multiplier conservatively covers vector reallocation overlap and map load.
        let candidate_hybrid_bound = if initial_cache > 0 {
            initial_cache
                .checked_add(HYBRID_CACHE_CAPACITY)
                .and_then(|bytes| bytes.checked_mul(4))
        } else {
            Some(0)
        };
        if let Some(bound) = candidate_hybrid_bound
            && (bound == 0 || hybrid_fits_scratch(pike_bound, bound, max_scratch, max_input))
        {
            accelerated = Some(candidate);
            hybrid_bound = bound;
        }
    }

    let regex = match accelerated {
        Some(regex) => regex,
        None => {
            // The forward NFA fit within max_compiled, so fall back to PikeVM-only when
            // DFA/hybrid accelerators exceed compiled memory or max_scratch_bytes.
            let regex = meta::Regex::builder()
                .configure(base.onepass(false).dfa(false).hybrid(false))
                .build_from_hir(&hir)
                .map_err(|_| "invalid or oversized regex")?;
            if regex.memory_usage() > max_compiled {
                return Err("invalid or oversized regex".into());
            }
            regex
        }
    };
    let scratch_bound = pike_bound
        .checked_add(hybrid_bound)
        .ok_or("invalid or oversized regex")?;
    Ok((regex, scratch_bound))
}

fn hybrid_fits_scratch(
    pike_bound: usize,
    hybrid_bound: usize,
    max_scratch: usize,
    max_input: usize,
) -> bool {
    // Enable lazy-DFA scratch only when it fits alongside PikeVM and the full
    // max_input_bytes headroom; otherwise disabling it avoids shrinking the
    // maximum record size that PikeVM alone can parse under max_scratch_bytes.
    max_input
        .checked_mul(2)
        .and_then(|headroom| pike_bound.checked_add(hybrid_bound)?.checked_add(headroom))
        .is_some_and(|needed| needed <= max_scratch)
}

fn fixed_regex_scratch_bound(cache_bytes: usize, slots: usize) -> Option<usize> {
    // Account for the one-pass cache plus both Captures buffers (meta::Cache::capmatches
    // and the workspace Captures) and fixed wrapper overhead.
    let captures_bytes = slots.checked_mul(2 * size_of::<usize>())?;
    cache_bytes
        .checked_add(captures_bytes)?
        .checked_add(size_of::<meta::Cache>())?
        .checked_add(size_of::<Captures>())?
        .checked_add(512)
}

fn pikevm_scratch_bound(states: usize, slots: usize) -> Option<usize> {
    states
        .checked_add(1)?
        .checked_mul(slots)?
        .checked_mul(2 * size_of::<usize>())?
        .checked_add(states.checked_mul(128)?)?
        .checked_add(slots.checked_mul(2 * size_of::<usize>())?)?
        .checked_add(size_of::<meta::Cache>())?
        .checked_add(size_of::<Captures>())?
        .checked_add(512)
}

fn validate_csv(input: &str, delimiter: u8) -> Result<usize, DataError> {
    let mut fields = 1;
    let mut quoted = false;
    let mut after_quote = false;
    let mut field_start = true;
    let mut bytes = input.bytes().peekable();
    while let Some(byte) = bytes.next() {
        if matches!(byte, b'\r' | b'\n') {
            return Err(DataError::Extraction);
        }
        if quoted {
            if byte == b'"' {
                if bytes.peek() == Some(&b'"') {
                    let _ = bytes.next();
                } else {
                    quoted = false;
                    after_quote = true;
                }
            }
        } else if byte == delimiter {
            fields += 1;
            after_quote = false;
            field_start = true;
        } else if after_quote {
            return Err(DataError::Extraction);
        } else if byte == b'"' {
            if !field_start {
                return Err(DataError::Extraction);
            }
            quoted = true;
            field_start = false;
        } else {
            field_start = false;
        }
    }
    if quoted {
        Err(DataError::Extraction)
    } else {
        Ok(fields)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ParseConfig {
    pub format: Format,
    pub pattern: Option<String>,
    pub columns: Option<Vec<String>>,
    pub delimiter: Option<String>,
    pub header: Option<Header>,
    pub body: Option<Source>,
    pub timestamp: Option<Timestamp>,
    pub severity: Option<Severity>,
    pub attributes: Option<AttributesConfig>,
    pub on_error: ErrorPolicy,
    pub limits: Limits,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AttributesConfig {
    #[serde(default)]
    pub unpack_all: bool,
    #[serde(default)]
    pub mapping: BTreeMap<String, String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub skip_consumed: Option<bool>,
}

#[derive(
    Debug, Clone, Copy, Deserialize, PartialEq, Eq, otel_arrow_dfe_telemetry_macros::AttributeEnum,
)]
#[serde(rename_all = "snake_case")]
pub(super) enum Format {
    Regex,
    Json,
    Csv,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Header {
    None,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ErrorPolicy {
    Preserve,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub source: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Timestamp {
    pub source: String,
    pub format: TimestampFormat,
    pub on_missing: MissingTimestamp,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TimestampFormat {
    Rfc3339,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum MissingTimestamp {
    Observed,
    Preserve,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Severity {
    pub source: String,
    pub mapping: BTreeMap<String, u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    pub max_input_bytes: NonZeroUsize,
    pub max_scratch_bytes: NonZeroUsize,
    pub max_pattern_bytes: NonZeroUsize,
    pub max_compiled_regex_bytes: NonZeroUsize,
    pub max_json_depth: NonZeroUsize,
    pub max_entries: NonZeroUsize,
    #[serde(default)]
    pub max_batch_attribute_bytes: Option<NonZeroUsize>,
}

impl ParseConfig {
    pub(super) fn validate(&self) -> Result<(), String> {
        match self.format {
            Format::Regex => {
                let pattern = self.pattern.as_ref().ok_or("regex requires pattern")?;
                if pattern.len() > self.limits.max_pattern_bytes.get() {
                    return Err("regex pattern exceeds limit".into());
                }
                if self.columns.is_some() || self.delimiter.is_some() || self.header.is_some() {
                    return Err("CSV options require CSV format".into());
                }
            }
            Format::Csv => {
                if self.pattern.is_some() {
                    return Err("pattern requires regex format".into());
                }
                let columns = self.columns.as_ref().ok_or("CSV requires columns")?;
                let delimiter = self.delimiter.as_ref().ok_or("CSV requires delimiter")?;
                if self.header.is_none()
                    || columns.is_empty()
                    || columns.len() > self.limits.max_entries.get()
                    || delimiter.len() != 1
                    || !delimiter.is_ascii()
                    || matches!(delimiter.as_bytes()[0], b'"' | b'\r' | b'\n')
                {
                    return Err("invalid CSV columns, delimiter or header".into());
                }
                for (index, column) in columns.iter().enumerate() {
                    if column.is_empty() || columns[..index].contains(column) {
                        return Err("empty or duplicate CSV column".into());
                    }
                }
                for source in self.sources() {
                    if !columns.iter().any(|column| column == source) {
                        return Err("unknown CSV column".into());
                    }
                }
            }
            Format::Json => {
                if self.limits.max_json_depth.get() > 64 {
                    return Err("max_json_depth cannot exceed 64".into());
                }
                if self.pattern.is_some()
                    || self.columns.is_some()
                    || self.delimiter.is_some()
                    || self.header.is_some()
                {
                    return Err("format-specific options do not apply to JSON".into());
                }
                for source in self.sources() {
                    if !valid_pointer(source) {
                        return Err("invalid JSON pointer".into());
                    }
                }
            }
        }
        if let Some(severity) = &self.severity
            && (severity.mapping.is_empty()
                || severity
                    .mapping
                    .values()
                    .any(|number| !(1..=24).contains(number)))
        {
            return Err("severity mapping requires numbers in 1..=24".into());
        }
        if let Some(attrs) = &self.attributes {
            if self.format == Format::Csv {
                return Err(
                    "attributes extraction is only supported for json and regex formats".into(),
                );
            }
            if !attrs.unpack_all && attrs.mapping.is_empty() {
                return Err("attributes requires unpack_all or a non-empty mapping".into());
            }
            if !attrs.unpack_all && !attrs.exclude.is_empty() {
                return Err("attributes.exclude requires unpack_all".into());
            }
            if !attrs.unpack_all && attrs.skip_consumed.is_some() {
                return Err("attributes.skip_consumed requires unpack_all".into());
            }
            let mut excluded_keys = HashSet::with_capacity(attrs.exclude.len());
            for excluded in &attrs.exclude {
                let key = if self.format == Format::Json {
                    if !valid_pointer(excluded) {
                        return Err("invalid JSON pointer".into());
                    }
                    let mut tokens = parse_json_pointer(excluded);
                    if tokens.len() != 1 || tokens[0].is_empty() {
                        return Err(
                            "JSON attributes.exclude must be a non-empty top-level JSON pointer"
                                .into(),
                        );
                    }
                    tokens.swap_remove(0)
                } else if excluded.is_empty() {
                    return Err("attributes.exclude entry cannot be empty".into());
                } else {
                    excluded.clone()
                };
                if !excluded_keys.insert(key) {
                    return Err("duplicate attributes.exclude entry".into());
                }
            }
            let mut targets = HashSet::with_capacity(attrs.mapping.len());
            for (source, target) in &attrs.mapping {
                if target.is_empty() {
                    return Err("attribute target key cannot be empty".into());
                }
                if !targets.insert(target.as_str()) {
                    return Err("duplicate attribute target key".into());
                }
                if self.format == Format::Json && !valid_pointer(source) {
                    return Err("invalid JSON pointer".into());
                }
            }
        }
        Ok(())
    }

    fn sources(&self) -> impl Iterator<Item = &str> {
        self.body
            .iter()
            .map(|mapping| mapping.source.as_str())
            .chain(self.timestamp.iter().map(|mapping| mapping.source.as_str()))
            .chain(self.severity.iter().map(|mapping| mapping.source.as_str()))
    }
}

fn parse_json_pointer(source: &str) -> Vec<String> {
    source
        .split('/')
        .skip(1)
        .map(|token| token.replace("~1", "/").replace("~0", "~"))
        .collect()
}

fn valid_pointer(source: &str) -> bool {
    if !source.is_empty() && !source.starts_with('/') {
        return false;
    }
    let mut bytes = source.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

fn parse_timestamp(value: &str) -> Option<u64> {
    let time_start = value.find('T').or_else(|| value.find('t'))?;
    let time = value.get(time_start + 1..)?;
    if let Some(fraction_start) = time.find('.') {
        let precision = time[fraction_start + 1..]
            .bytes()
            .take_while(u8::is_ascii_digit)
            .count();
        if precision == 0 || precision > 9 {
            return None;
        }
    }
    let parsed = DateTime::parse_from_rfc3339(value).ok()?;
    if parsed.nanosecond() >= 1_000_000_000 {
        return None;
    }
    let seconds = u64::try_from(parsed.timestamp()).ok()?;
    seconds
        .checked_mul(1_000_000_000)?
        .checked_add(u64::from(parsed.nanosecond()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(format: &str) -> serde_json::Value {
        serde_json::json!({
            "format": format,
            "on_error": "preserve",
            "limits": {
                "max_input_bytes": 1048576, "max_scratch_bytes": 8388608,
                "max_pattern_bytes": 4096, "max_compiled_regex_bytes": 1048576,
                "max_json_depth": 32, "max_entries": 4096
            }
        })
    }

    fn parser_config(format: &str) -> serde_json::Value {
        let mut value = config(format);
        let prefix = if format == "json" { "/" } else { "" };
        value["body"] = serde_json::json!({"source": format!("{prefix}message")});
        value["timestamp"] = serde_json::json!({"source": format!("{prefix}ts"), "format": "rfc3339", "on_missing": "observed"});
        value["severity"] =
            serde_json::json!({"source": format!("{prefix}sev"), "mapping": {"ERROR":17,"INFO":9}});
        match format {
            "regex" => {
                value["pattern"] = r"(?s)START: (?P<ts>\S+) (?P<sev>\S+) (?P<message>.*)".into()
            }
            "csv" => {
                value["columns"] = serde_json::json!(["ts", "sev", "message"]);
                value["delimiter"] = ",".into();
                value["header"] = "none".into();
            }
            _ => (),
        }
        value
    }

    /// Scenario: Complete framed records use regex, JSON or quoted headerless CSV.
    /// Guarantees: All formats produce equivalent exact timestamp and severity candidates.
    #[test]
    fn extracts_all_formats() {
        for (format, input, body, severity) in [
            (
                "regex",
                "START: 1970-01-01T00:00:02Z ERROR failure\n detail",
                "failure\n detail",
                ("ERROR", 17),
            ),
            (
                "json",
                r#"{"message":"failure","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
                "failure",
                ("ERROR", 17),
            ),
            (
                "csv",
                "1970-01-01T00:00:02Z,INFO,\"hello, \"\"world\"\"\"",
                "hello, \"world\"",
                ("INFO", 9),
            ),
        ] {
            let parser =
                Parser::new(serde_json::from_value(parser_config(format)).unwrap()).unwrap();
            assert_eq!(
                parser.parse(input, 0, 3_000_000_000),
                Ok(Candidate {
                    body: Some(body.into()),
                    timestamp: Some(2_000_000_000),
                    severity: Some(severity),
                    fallback: false,
                    attributes: Vec::new(),
                    explicit_attrs: 0,
                }),
                "{format}"
            );
        }
    }

    /// Scenario: Timestamp fallback is followed by successful or invalid severity mapping.
    /// Guarantees: Fallback preserves existing event time and a later error discards all candidates.
    #[test]
    fn fallback_and_atomic_candidates() {
        let parser = Parser::new(serde_json::from_value(parser_config("json")).unwrap()).unwrap();
        let input = r#"{"message":"failure","ts":null,"sev":"ERROR"}"#;
        let candidate = parser.parse(input, 0, 3_000_000_000).unwrap();
        assert_eq!(candidate.timestamp, Some(3_000_000_000));
        assert!(candidate.fallback);
        let candidate = parser.parse(input, 2_000_000_000, 3_000_000_000).unwrap();
        assert_eq!(candidate.timestamp, None);
        assert!(!candidate.fallback);
        assert_eq!(parser.parse(input, 0, 0), Err(DataError::Timestamp));
        assert_eq!(
            parser.parse(r#"{"message":"failure","sev":"unknown"}"#, 0, 3_000_000_000),
            Err(DataError::Severity)
        );
        assert_eq!(
            parser.parse(
                r#"{"message":42,"ts":"bad","sev":"unknown"}"#,
                0,
                3_000_000_000
            ),
            Err(DataError::Body)
        );
    }

    /// Scenario: CSV input has headers, malformed quotes, wrong counts or embedded newlines.
    /// Guarantees: Rows are independently rejected without consuming header state.
    #[test]
    fn rejects_malformed_csv_and_partial_regex() {
        let parser = Parser::new(serde_json::from_value(parser_config("csv")).unwrap()).unwrap();
        for input in [
            "ts,sev,message",
            "one,two",
            "one,two,three,four",
            "\"unterminated",
            "one,two,\"bad\"tail",
            "one,two,bad\"quote",
            "one,two,\"embedded\nnewline\"",
        ] {
            assert!(parser.parse(input, 0, 3_000_000_000).is_err(), "{input}");
        }
        let parser = Parser::new(serde_json::from_value(parser_config("regex")).unwrap()).unwrap();
        assert_eq!(
            parser.parse("prefix START: 1970-01-01T00:00:02Z ERROR failure", 0, 0),
            Err(DataError::Extraction)
        );
    }

    /// Scenario: Each parser is configured exactly at and one byte below its input and scratch reservation.
    /// Guarantees: Exact limits succeed, smaller limits preserve input, and many-capture regex caches are included.
    #[test]
    fn exact_input_and_scratch_limits() {
        for (format, input) in [
            ("regex", "START: 1970-01-01T00:00:02Z ERROR failure"),
            (
                "json",
                r#"{"message":"failure","ts":"1970-01-01T00:00:02Z","sev":"ERROR"}"#,
            ),
            ("csv", "1970-01-01T00:00:02Z,ERROR,failure"),
        ] {
            let mut parser =
                Parser::new(serde_json::from_value(parser_config(format)).unwrap()).unwrap();
            parser.config.limits.max_input_bytes = NonZeroUsize::new(input.len()).unwrap();
            let bound = parser.scratch_bound(input).unwrap();
            parser.config.limits.max_scratch_bytes = NonZeroUsize::new(bound).unwrap();
            assert!(parser.parse(input, 0, 0).is_ok(), "{format}");
            parser.config.limits.max_scratch_bytes = NonZeroUsize::new(bound - 1).unwrap();
            assert_eq!(parser.parse(input, 0, 0), Err(DataError::Limit));
            parser.config.limits.max_scratch_bytes = NonZeroUsize::new(bound).unwrap();
            parser.config.limits.max_input_bytes = NonZeroUsize::new(input.len() - 1).unwrap();
            assert_eq!(parser.parse(input, 0, 0), Err(DataError::Limit));
        }
        let mut config = config("regex");
        config["pattern"] = "(a?)".repeat(40).into();
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        let regex = parser.regex.as_ref().unwrap();
        let cache = regex.create_cache();
        assert!(cache.memory_usage() < parser.scratch_bound("").unwrap());
    }

    /// Scenario: A 4096-member JSON record is parsed at its scratch reservation and one byte below it.
    /// Guarantees: The key index is accounted before extraction and insufficient scratch rejects the record.
    #[test]
    fn wide_json_scratch_limit() {
        let object: serde_json::Map<String, serde_json::Value> = (0..4096)
            .map(|index| (format!("key{index:04}"), serde_json::json!("value")))
            .collect();
        let input = serde_json::to_string(&object).unwrap();
        let mut configuration = config("json");
        configuration["body"] = serde_json::json!({"source":"/key0000"});
        let mut parser = Parser::new(serde_json::from_value(configuration).unwrap()).unwrap();
        let bound = parser.scratch_bound(&input).unwrap();
        parser.config.limits.max_scratch_bytes = NonZeroUsize::new(bound).unwrap();
        assert_eq!(
            parser.parse(&input, 0, 0).unwrap().body.as_deref(),
            Some("value")
        );
        parser.config.limits.max_scratch_bytes = NonZeroUsize::new(bound - 1).unwrap();
        assert_eq!(parser.parse(&input, 0, 0), Err(DataError::Limit));
    }

    /// Scenario: A headerless single-column CSV record is an empty string.
    /// Guarantees: The field is present and can map to an empty body without being treated as missing.
    #[test]
    fn empty_csv_field_is_present() {
        let mut config = config("csv");
        config["columns"] = serde_json::json!(["body"]);
        config["delimiter"] = ",".into();
        config["header"] = "none".into();
        config["body"] = serde_json::json!({"source":"body"});
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        assert_eq!(parser.parse("", 0, 0).unwrap().body.as_deref(), Some(""));
    }

    /// Scenario: CSV records alternate large UTF-8, short, empty and malformed fields.
    /// Guarantees: Reused buffers and EOF state never leak prior text and retained capacity is bounded.
    #[test]
    fn csv_workspace_reuse_preserves_independent_records() {
        let mut value = config("csv");
        value["columns"] = serde_json::json!(["tag", "message"]);
        value["delimiter"] = ",".into();
        value["header"] = "none".into();
        value["body"] = serde_json::json!({"source":"message"});
        let parser = Parser::new(serde_json::from_value(value.clone()).unwrap()).unwrap();
        assert!(parser.csv_workspace.borrow().is_none());
        let large_text = "\u{00e9}".repeat(1024);
        let large = format!("INFO,\"{large_text}\"");
        assert_eq!(
            parser.parse(&large, 0, 0).unwrap().body.as_deref(),
            Some(large_text.as_str())
        );
        let (output_pointer, offsets_pointer, capacity) = {
            let workspace = parser.csv_workspace.borrow();
            let workspace = workspace.as_ref().unwrap();
            (
                workspace.output.as_ptr(),
                workspace.ends.as_ptr(),
                workspace.output.capacity(),
            )
        };
        for (input, expected) in [
            ("INFO,x", Some("x")),
            ("INFO,", Some("")),
            ("INFO,\"unterminated", None),
            ("INFO", None),
            ("INFO,\"\"", Some("")),
            ("INFO,\u{00e9}", Some("\u{00e9}")),
            ("INFO,last", Some("last")),
        ] {
            match expected {
                Some(expected) => assert_eq!(
                    parser.parse(input, 0, 0).unwrap().body.as_deref(),
                    Some(expected)
                ),
                None => assert_eq!(parser.parse(input, 0, 0), Err(DataError::Extraction)),
            }
            let workspace = parser.csv_workspace.borrow();
            let workspace = workspace.as_ref().unwrap();
            assert_eq!(workspace.output.as_ptr(), output_pointer);
            assert_eq!(workspace.ends.as_ptr(), offsets_pointer);
            assert_eq!(workspace.output.capacity(), capacity);
        }
        let retained = {
            let workspace = parser.csv_workspace.borrow();
            let workspace = workspace.as_ref().unwrap();
            size_of::<CsvWorkspace>()
                + workspace.output.capacity()
                + workspace.ends.capacity() * size_of::<usize>()
        };
        assert!(retained <= parser.scratch_bound("INFO,x").unwrap());
        assert!(
            parser.scratch_bound("INFO,x").unwrap() <= parser.config.limits.max_scratch_bytes.get()
        );
        let other = Parser::new(serde_json::from_value(value).unwrap()).unwrap();
        assert!(other.csv_workspace.borrow().is_none());
        assert_eq!(
            other.parse("INFO,other", 0, 0).unwrap().body.as_deref(),
            Some("other")
        );
        assert_ne!(
            other
                .csv_workspace
                .borrow()
                .as_ref()
                .unwrap()
                .output
                .as_ptr(),
            output_pointer
        );
        let oversized = "x".repeat(parser.config.limits.max_input_bytes.get() + 1);
        assert_eq!(parser.parse(&oversized, 0, 0), Err(DataError::Limit));
        assert_eq!(
            parser
                .csv_workspace
                .borrow()
                .as_ref()
                .unwrap()
                .output
                .capacity(),
            capacity
        );
    }

    /// Scenario: Reused regex workspace alternates matches, missing captures and a nonmatch.
    /// Guarantees: Captures reset per search and timestamp fallback remains record-local.
    #[test]
    fn regex_workspace_reuse_clears_previous_captures() {
        let mut value = parser_config("regex");
        value["pattern"] = r"(?:(?P<ts>\S+) )?(?P<sev>INFO|ERROR) (?P<message>.*)".into();
        let parser = Parser::new(serde_json::from_value(value).unwrap()).unwrap();
        assert!(parser.regex_workspace.borrow().is_none());
        assert_eq!(
            parser
                .parse("1970-01-01T00:00:02Z ERROR first", 0, 0)
                .unwrap()
                .timestamp,
            Some(2_000_000_000)
        );
        assert!(parser.regex_workspace.borrow().is_some());
        assert_eq!(
            parser.parse("not-a-match", 0, 0),
            Err(DataError::Extraction)
        );
        let candidate = parser.parse("INFO next", 0, 3_000_000_000).unwrap();
        assert_eq!(candidate.body.as_deref(), Some("next"));
        assert_eq!(candidate.timestamp, Some(3_000_000_000));
        assert!(candidate.fallback);
        assert_eq!(
            parser.parse("INFO missing", 0, 0),
            Err(DataError::Timestamp)
        );
        let candidate = parser.parse("ERROR last", 1_000_000_000, 0).unwrap();
        assert_eq!(candidate.body.as_deref(), Some("last"));
        assert_eq!(candidate.timestamp, None);
        assert!(!candidate.fallback);
        assert!(
            parser
                .regex_workspace
                .borrow()
                .as_ref()
                .unwrap()
                .0
                .memory_usage()
                < parser.scratch_bound("ERROR last").unwrap()
        );
    }

    /// Scenario: JSON timestamp values are missing, null, empty or malformed under preserve fallback.
    /// Guarantees: Only missing values preserve event time while malformed values discard the whole candidate.
    #[test]
    fn missing_timestamp_preserve_policy() {
        let mut config = parser_config("json");
        config["timestamp"]["on_missing"] = "preserve".into();
        let parser = Parser::new(serde_json::from_value(config).unwrap()).unwrap();
        for input in [
            r#"{"message":"ok","sev":"ERROR"}"#,
            r#"{"message":"ok","sev":"ERROR","ts":null}"#,
        ] {
            let result = parser.parse(input, 0, 0).unwrap();
            assert_eq!(result.timestamp, None);
            assert!(!result.fallback);
            assert_eq!(result.body.as_deref(), Some("ok"));
        }
        for timestamp in ["", "bad", "1970-01-01T00:00:02"] {
            let input =
                serde_json::json!({"message":"ok","sev":"ERROR","ts":timestamp}).to_string();
            assert_eq!(
                parser.parse(&input, 2_000_000_000, 3_000_000_000),
                Err(DataError::Timestamp)
            );
        }
    }

    /// Scenario: Parsing configurations contain unknown keys, zero limits or invalid references.
    /// Guarantees: Invalid configuration is rejected before processing input.
    #[test]
    fn invalid_configuration_is_rejected() {
        let mut value = config("json");
        value["unknown"] = true.into();
        assert!(serde_json::from_value::<ParseConfig>(value).is_err());
        let mut value = config("json");
        value["limits"]["max_input_bytes"] = 0.into();
        assert!(serde_json::from_value::<ParseConfig>(value).is_err());
        for source in ["dotted.path", "/bad~", "/bad~2"] {
            let mut value = config("json");
            value["body"] = serde_json::json!({"source": source});
            assert!(
                serde_json::from_value::<ParseConfig>(value)
                    .unwrap()
                    .validate()
                    .is_err()
            );
        }
        let mut value = config("regex");
        value["pattern"] = "(?P<message>.*)".into();
        value["body"] = serde_json::json!({"source": "absent"});
        assert!(Parser::new(serde_json::from_value(value).unwrap()).is_err());
        let mut value = config("csv");
        value["columns"] = serde_json::json!(["body", "body"]);
        value["delimiter"] = ",".into();
        value["header"] = "none".into();
        assert!(
            serde_json::from_value::<ParseConfig>(value)
                .unwrap()
                .validate()
                .is_err()
        );
    }

    /// Scenario: RFC 6901 pointers select escaped keys, array indices or the document root.
    /// Guarantees: Pointer syntax accepts only the two defined tilde escapes.
    #[test]
    fn json_pointer_syntax() {
        for pointer in ["", "/a~1b", "/a~0b", "/nested/0/value", "/"] {
            assert!(valid_pointer(pointer));
        }
    }

    #[test]
    /// Scenario: RFC 3339 inputs express equivalent offsets and nanosecond precision.
    /// Guarantees: Event time is an exact unsigned Unix nanosecond count.
    fn timestamp_offsets_and_precision() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:02Z"), Some(2_000_000_000));
        assert_eq!(
            parse_timestamp("1970-01-01T01:00:02+01:00"),
            Some(2_000_000_000)
        );
        assert_eq!(
            parse_timestamp("1970-01-01T00:00:02.123456789Z"),
            Some(2_123_456_789)
        );
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z"), Some(0));
    }

    /// Scenario: One-pass, non-onepass (CRI-style), and tightly-budgeted regexes compile and match.
    /// Guarantees: Compiled memory never exceeds `max_compiled_regex_bytes`, one-pass avoids lazy-DFA
    /// scratch reservations, and tight compiled limits gracefully fall back to NFA-only execution.
    #[test]
    fn meta_regex_tiers_and_compiled_limits() {
        // Tier 1: one-pass pattern (ASCII glog-style) uses only fixed one-pass scratch.
        let mut glog = config("regex");
        glog["pattern"] = r"(?s)(?P<sev>[IWEF])(?P<date>[0-9]{4}) (?P<time>[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{6})[ \t]+(?P<pid>[0-9]+) (?P<file>[^:]+):(?P<line>[0-9]+)\] (?P<message>.*)".into();
        glog["body"] = serde_json::json!({"source": "message"});
        glog["severity"] =
            serde_json::json!({"source": "sev", "mapping": {"I": 9, "W": 13, "E": 17, "F": 21}});
        let glog_parser = Parser::new(serde_json::from_value(glog.clone()).unwrap()).unwrap();
        let glog_regex = glog_parser.regex.as_ref().unwrap();
        assert!(glog_regex.memory_usage() <= 1_048_576);
        assert!(glog_parser.scratch_bound("").unwrap() < HYBRID_CACHE_CAPACITY);
        let parsed = glog_parser
            .parse(
                "E0412 10:15:30.123456    42 worker.cc:99] failed\n  detail",
                0,
                0,
            )
            .unwrap();
        assert_eq!(parsed.body.as_deref(), Some("failed\n  detail"));
        assert_eq!(parsed.severity, Some(("E", 17)));
        assert_eq!(
            glog_parser.parse("2026-04-12T10:15:30Z stdout F not glog", 0, 0),
            Err(DataError::Extraction)
        );

        // Tier 2: non-onepass pattern (CRI with optional space before greedy body).
        let mut cri = config("regex");
        cri["pattern"] =
            r"(?s)(?P<ts>[^ ]+) (?P<stream>stdout|stderr) (?P<tag>[^ ]*) ?(?P<log>.*)".into();
        cri["body"] = serde_json::json!({"source": "log"});
        cri["timestamp"] =
            serde_json::json!({"source": "ts", "format": "rfc3339", "on_missing": "preserve"});
        let cri_parser = Parser::new(serde_json::from_value(cri).unwrap()).unwrap();
        let cri_regex = cri_parser.regex.as_ref().unwrap();
        assert!(cri_regex.memory_usage() <= 1_048_576);
        assert!(!cri_regex.get_config().get_backtrack());
        let parsed = cri_parser
            .parse("1970-01-01T00:00:02Z stdout F hello world", 0, 0)
            .unwrap();
        assert_eq!(parsed.body.as_deref(), Some("hello world"));
        assert_eq!(parsed.timestamp, Some(2_000_000_000));
        let long_payload = "x".repeat(32 * 1024);
        let long_cri = format!("1970-01-01T00:00:02Z stdout F {long_payload}");
        let parsed_long = cri_parser.parse(&long_cri, 0, 0).unwrap();
        assert_eq!(parsed_long.body.as_deref(), Some(long_payload.as_str()));
        let empty_log = cri_parser
            .parse("1970-01-01T00:00:02Z stderr P", 0, 0)
            .unwrap();
        assert_eq!(empty_log.body.as_deref(), Some(""));
        assert_eq!(
            cri_parser.parse("E0412 10:15:30.123456 42 worker.cc:99] not cri", 0, 0),
            Err(DataError::Extraction)
        );
        assert!(
            cri_parser
                .regex_workspace
                .borrow()
                .as_ref()
                .unwrap()
                .0
                .memory_usage()
                < cri_parser.scratch_bound("").unwrap()
        );

        // Tier 3: tight compiled limit below both one-pass and hybrid sizes falls back to
        // NFA-only while still enforcing max_compiled_regex_bytes strictly.
        let onepass_bytes = glog_regex.memory_usage();
        let glog_anchored = format!("\\A(?:{})\\z", glog["pattern"].as_str().unwrap());
        let hybrid_bytes = meta::Regex::builder()
            .configure(
                meta::Config::new()
                    .pool_capacity(0)
                    .backtrack(false)
                    .onepass(false)
                    .dfa(false)
                    .hybrid(true)
                    .hybrid_cache_capacity(HYBRID_CACHE_CAPACITY),
            )
            .build(&glog_anchored)
            .unwrap()
            .memory_usage();
        let tight_limit = onepass_bytes.min(hybrid_bytes) - 1;
        let mut tight = glog.clone();
        tight["limits"]["max_compiled_regex_bytes"] = tight_limit.into();
        let tight_parser = Parser::new(serde_json::from_value(tight).unwrap()).unwrap();
        let tight_regex = tight_parser.regex.as_ref().unwrap();
        assert!(tight_regex.memory_usage() <= tight_limit);
        assert!(!tight_regex.get_config().get_onepass());
        assert!(!tight_regex.get_config().get_dfa());
        assert!(!tight_regex.get_config().get_hybrid());
        assert_eq!(tight_regex.create_cache().memory_usage(), 0);
        let parsed = tight_parser
            .parse("I0412 10:15:30.123456 7 main.cc:1] ok", 0, 0)
            .unwrap();
        assert_eq!(parsed.body.as_deref(), Some("ok"));
        assert_eq!(parsed.severity, Some(("I", 9)));
        // Strictly reject limits too small for even the forward NFA.
        let mut tiny = glog;
        tiny["limits"]["max_compiled_regex_bytes"] = 64.into();
        assert!(Parser::new(serde_json::from_value(tiny).unwrap()).is_err());
    }

    /// Scenario: A non-one-pass regex is configured with tight scratch limits, including
    /// budgets that fit `max_input_bytes` only under PikeVM or cap records below `max_input_bytes`.
    /// Guarantees: Compilation falls back to PikeVM instead of reserving lazy-DFA scratch,
    /// preserving the full input headroom that PikeVM alone supports.
    #[test]
    fn tight_scratch_limit_falls_back_to_pikevm() {
        let mut cri = config("regex");
        cri["pattern"] =
            r"(?s)(?P<ts>[^ ]+) (?P<stream>stdout|stderr) (?P<tag>[^ ]*) ?(?P<log>.*)".into();
        cri["body"] = serde_json::json!({"source": "log"});
        cri["timestamp"] =
            serde_json::json!({"source": "ts", "format": "rfc3339", "on_missing": "preserve"});
        cri["limits"]["max_scratch_bytes"] = (256 * 1024).into();

        let parser = Parser::new(serde_json::from_value(cri.clone()).unwrap()).unwrap();
        let regex = parser.regex.as_ref().unwrap();
        assert!(!regex.get_config().get_hybrid());
        assert_eq!(regex.create_cache().memory_usage(), 0);

        let record = "1970-01-01T00:00:02Z stdout F hello world";
        assert!(parser.scratch_bound(record).unwrap() <= 256 * 1024);
        let parsed = parser.parse(record, 0, 0).unwrap();
        assert_eq!(parsed.body.as_deref(), Some("hello world"));
        assert_eq!(parsed.timestamp, Some(2_000_000_000));
        assert_eq!(parser.parse("not cri", 0, 0), Err(DataError::Extraction));

        // Preserve full max_input_bytes headroom when PikeVM fits it under max_scratch_bytes
        // but lazy-DFA scratch would crowd out large records.
        cri["limits"]["max_input_bytes"] = (64 * 1024).into();
        cri["limits"]["max_scratch_bytes"] = (560 * 1024).into();
        let headroom_parser = Parser::new(serde_json::from_value(cri.clone()).unwrap()).unwrap();
        assert!(
            !headroom_parser
                .regex
                .as_ref()
                .unwrap()
                .get_config()
                .get_hybrid()
        );
        let prefix = "1970-01-01T00:00:02Z stdout F ";
        let max_record = format!("{prefix}{}", "a".repeat(64 * 1024 - prefix.len()));
        assert_eq!(
            headroom_parser
                .parse(&max_record, 0, 0)
                .unwrap()
                .body
                .as_deref()
                .map(str::len),
            Some(64 * 1024 - prefix.len())
        );

        // When max_scratch_bytes already caps record sizes below max_input_bytes,
        // keep hybrid disabled so records near the PikeVM headroom limit still parse.
        cri["limits"]["max_input_bytes"] = (1024 * 1024).into();
        cri["limits"]["max_scratch_bytes"] = (1536 * 1024).into();
        let capped_parser = Parser::new(serde_json::from_value(cri).unwrap()).unwrap();
        assert!(
            !capped_parser
                .regex
                .as_ref()
                .unwrap()
                .get_config()
                .get_hybrid()
        );
        let pike_only_max_len = (1536 * 1024 - capped_parser.scratch_bound("").unwrap()) / 2;
        let near_cap_record = format!("{prefix}{}", "b".repeat(pike_only_max_len - prefix.len()));
        assert_eq!(
            capped_parser
                .parse(&near_cap_record, 0, 0)
                .unwrap()
                .body
                .as_deref()
                .map(str::len),
            Some(pike_only_max_len - prefix.len())
        );
    }

    #[test]
    /// Scenario: Source timestamps lack required precision, range, or timezone validity.
    /// Guarantees: Invalid timestamps are rejected without rounding or timezone inference.
    fn timestamp_rejects_prohibited_values() {
        for value in [
            "",
            "1970-01-01T00:00:02",
            "1969-12-31T23:59:59.999999999Z",
            "2016-12-31T23:59:60Z",
            "1970-01-01T00:00:02.1234567890Z",
            "1970-01-01T00:00:02.Z",
            "9999-12-31T23:59:59Z",
        ] {
            assert_eq!(parse_timestamp(value), None, "{value}");
        }
    }

    /// Scenario: JSON attributes use mapping-only mode, top-level renames, target collisions, escaped pointers, empty keys, and nested consumed body pointers.
    /// Guarantees: Mapping-only skips unmapped keys, mapping targets reserve keys consistently, escaped pointers unescape cleanly, and empty top-level keys are omitted.
    #[test]
    fn json_attributes_mapping_only_precedence_escaped_and_empty_keys() {
        let mut mapping_only = config("json");
        mapping_only["attributes"] = serde_json::json!({
            "mapping": {"/arr/0": "first", "/missing": "absent", "/nil": "null_target"}
        });
        let parser = Parser::new(serde_json::from_value(mapping_only).unwrap()).unwrap();
        assert_eq!(
            parser
                .parse(r#"{"arr":[7,8],"nil":null,"extra":"ignored"}"#, 0, 0)
                .unwrap()
                .attributes,
            vec![("first".into(), AttrValue::Int(7))]
        );

        let mut combined = config("json");
        combined["body"] = serde_json::json!({"source": "/nested/msg"});
        combined["attributes"] = serde_json::json!({
            "unpack_all": true,
            "exclude": ["/c~0d"],
            "mapping": {"/src": "dst", "/a~1b": "slash.key", "/nested/foo": "foo"}
        });
        let parser = Parser::new(serde_json::from_value(combined).unwrap()).unwrap();
        let present = parser
            .parse(
                r#"{"src":"renamed","a/b":"val","c~d":"drop","":"empty","foo":"top","nested":{"msg":"hi","foo":"mapped"},"keep":true}"#,
                0,
                0,
            )
            .unwrap();
        assert_eq!(present.body.as_deref(), Some("hi"));
        assert_eq!(present.explicit_attrs, 3);
        let present_map: BTreeMap<_, _> = present.attributes.into_iter().collect();
        assert_eq!(
            present_map.get("dst"),
            Some(&AttrValue::Str("renamed".into()))
        );
        assert_eq!(
            present_map.get("foo"),
            Some(&AttrValue::Str("mapped".into()))
        );
        assert_eq!(present_map.get("keep"), Some(&AttrValue::Bool(true)));
        assert_eq!(
            present_map.get("slash.key"),
            Some(&AttrValue::Str("val".into()))
        );
        let Some(AttrValue::Map(nested_cbor)) = present_map.get("nested") else {
            panic!("expected native Map for nested object: {present_map:?}");
        };
        assert_eq!(present_map.len(), 5);
        assert!(!nested_cbor.is_empty());
        // Absent mapped pointer keeps target key "foo" reserved (matching regex) and skips null "src".
        let absent = parser
            .parse(
                r#"{"src":null,"foo":"top","nested":{"msg":"hi"},"keep":1}"#,
                0,
                0,
            )
            .unwrap();
        assert_eq!(absent.explicit_attrs, 0);
        let absent_map: BTreeMap<_, _> = absent.attributes.into_iter().collect();
        assert_eq!(absent_map.get("keep"), Some(&AttrValue::Int(1)));
        assert!(matches!(absent_map.get("nested"), Some(AttrValue::Map(_))));
        assert_eq!(absent_map.len(), 2);
    }

    /// Scenario: Regex combines unpack_all, skip_consumed=false, and explicit mapping colliding with another named capture.
    /// Guarantees: Consumed captures emit when skip_consumed=false, mapped sources are not duplicated, and mapping targets stay reserved when optional captures miss.
    #[test]
    fn regex_attributes_unpack_all_with_mapping_and_skip_consumed_false() {
        let mut cfg = config("regex");
        cfg["pattern"] = r"(?:(?P<a>\w+) )?(?P<b>\w+) (?P<c>\w+) (?P<message>.*)".into();
        cfg["body"] = serde_json::json!({"source": "message"});
        cfg["attributes"] = serde_json::json!({
            "unpack_all": true,
            "skip_consumed": false,
            "mapping": {"a": "b", "c": "renamed_c"}
        });
        let parser = Parser::new(serde_json::from_value(cfg).unwrap()).unwrap();
        let matched = parser.parse("alpha beta gamma hello", 0, 0).unwrap();
        assert_eq!(matched.body.as_deref(), Some("hello"));
        assert_eq!(matched.explicit_attrs, 2);
        assert_eq!(
            matched.attributes.into_iter().collect::<BTreeMap<_, _>>(),
            BTreeMap::from([
                ("b".into(), AttrValue::Str("alpha".into())),
                ("message".into(), AttrValue::Str("hello".into())),
                ("renamed_c".into(), AttrValue::Str("gamma".into())),
            ])
        );
        let unmatched = parser.parse("beta gamma world", 0, 0).unwrap();
        assert_eq!(unmatched.explicit_attrs, 1);
        assert_eq!(
            unmatched.attributes.into_iter().collect::<BTreeMap<_, _>>(),
            BTreeMap::from([
                ("message".into(), AttrValue::Str("world".into())),
                ("renamed_c".into(), AttrValue::Str("gamma".into())),
            ])
        );
    }

    /// Scenario: Timestamp, severity, or batch attribute budget fails after body extraction.
    /// Guarantees: `parse_with` does not stage body bytes for failed rows.
    #[test]
    fn failed_mapping_does_not_intern_body() {
        struct CountingInterner {
            interned: usize,
            reject_attrs: bool,
        }

        impl AttrInterner for CountingInterner {
            type Str = String;
            type Bytes = Vec<u8>;

            fn intern_str(&mut self, value: &str) -> String {
                self.interned += 1;
                value.to_owned()
            }

            fn intern_bytes(&mut self, value: &[u8]) -> Vec<u8> {
                self.interned += 1;
                value.to_vec()
            }

            fn fits_entries(&self, _capacity: usize, _is_empty: bool) -> bool {
                !self.reject_attrs
            }
        }

        let parser = Parser::new(serde_json::from_value(parser_config("json")).unwrap()).unwrap();
        for input in [
            r#"{"message":"drop-me-ts","ts":"bad","sev":"INFO"}"#,
            r#"{"message":"drop-me-sev","ts":"1970-01-01T00:00:02Z","sev":"UNKNOWN"}"#,
        ] {
            let mut staged_body = 0usize;
            let mut interner = CountingInterner {
                interned: 0,
                reject_attrs: false,
            };
            assert!(
                parser
                    .parse_with(
                        input,
                        Some((0, 0)),
                        |extracted, _| {
                            staged_body += 1;
                            Ok(extracted.as_str(input).to_owned())
                        },
                        |_| true,
                        &mut interner,
                    )
                    .is_err()
            );
            assert_eq!(staged_body + interner.interned, 0, "{input}");
        }

        let mut cfg = parser_config("json");
        cfg["attributes"] = serde_json::json!({"unpack_all": true});
        let attr_parser = Parser::new(serde_json::from_value(cfg).unwrap()).unwrap();
        let input = r#"{"message":"drop-me-limit\nescaped","ts":"1970-01-01T00:00:02Z","sev":"INFO","k":"v"}"#;
        let mut staged_body = 0usize;
        let mut interner = CountingInterner {
            interned: 0,
            reject_attrs: true,
        };
        assert_eq!(
            attr_parser
                .parse_with(
                    input,
                    Some((0, 0)),
                    |extracted, _| {
                        staged_body += 1;
                        Ok(extracted.as_str(input).to_owned())
                    },
                    |_| true,
                    &mut interner,
                )
                .unwrap_err(),
            DataError::Limit
        );
        assert_eq!(
            staged_body, 0,
            "body must not be staged when attrs exceed limit"
        );
    }
}
