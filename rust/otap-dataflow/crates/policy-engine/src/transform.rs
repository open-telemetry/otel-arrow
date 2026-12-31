// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Masked 4-stage `LogTransformPolicy` execution (`1. Rename -> 2. Add -> 3. Remove -> 4. Redact`)
//! over OTAP `OtapArrowRecords` for first-class log record fields and flat 1-segment log
//! attributes, using sparse overlay editors and `pdata` adaptive builders while preserving
//! untouched CBOR `Map` / `Slice` payloads byte-for-byte.

use std::borrow::Cow;
use std::sync::Arc;

use ahash::{AHashMap, AHashSet};
use arrow_array::{
    Array, ArrayRef, Int32Array, RecordBatch, RecordBatchOptions, StringArray, StructArray,
    UInt16Array,
};
use arrow_schema::{DataType, Field, Schema};
use otel_arrow_dfe_pdata::arrays::{
    MaybeDictArrayAccessor, NullableArrayAccessor, StringArrayAccessor,
};
use otel_arrow_dfe_pdata::cbor::CBOR_NULL;
use otel_arrow_dfe_pdata::encode::record::array::{
    ArrayAppend, ArrayAppendNulls, ArrayAppendStr, ArrayOptions, Int32ArrayBuilder,
    StringArrayBuilder, dictionary::DictionaryOptions,
};
use otel_arrow_dfe_pdata::encode::record::attributes::{
    AnyValuesRecordsBuilder, StrKeysAttributesRecordBatchBuilder,
};
use otel_arrow_dfe_pdata::encode::record::logs::LogsBodyBuilder;
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::common::AnyValueArrays;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::{FieldExt, consts};
use regex_automata::meta::Regex as MetaRegex;

use crate::bitset::DenseBitset;
use crate::model::{
    AttributePath, LogAdd, LogAttributeSelector, LogRecordField, LogRemove, LogRename,
    LogTargetSelector, PolicyError, ScalarValue, apply_regex_redaction_with_caps,
};
#[cfg(test)]
use crate::model::{LogTransformPolicy, compile_redact_regex};
use crate::otap_ops::ParentIdColumn;

/// Pre-compiled transform policy stage operations ready for global 4-stage execution.
#[derive(Debug, Clone)]
pub(crate) struct CompiledTransformPolicy {
    /// Stage 1: Rename operations.
    pub(crate) rename: Vec<LogRename>,
    /// Stage 2: Add operations.
    pub(crate) add: Vec<LogAdd>,
    /// Stage 3: Remove operations.
    pub(crate) remove: Vec<LogRemove>,
    /// Stage 4: Redact operations with pre-compiled optional `MetaRegex`.
    pub(crate) redact: Vec<CompiledLogRedact>,
}

impl CompiledTransformPolicy {
    /// Returns `true` if any operation in this transform policy reads or writes `LogAttrs`.
    #[must_use]
    pub(crate) fn touches_log_attributes(&self) -> bool {
        self.rename.iter().any(|op| {
            matches!(op.from, LogAttributeSelector::LogAttribute(_))
                || matches!(op.to, LogAttributeSelector::LogAttribute(_))
        }) || self
            .remove
            .iter()
            .any(|op| matches!(op.target, LogAttributeSelector::LogAttribute(_)))
            || self
                .add
                .iter()
                .any(|op| matches!(op.target, LogTargetSelector::LogAttribute(_)))
            || self
                .redact
                .iter()
                .any(|op| matches!(op.target, LogTargetSelector::LogAttribute(_)))
    }
}

/// Pre-compiled `LogRedact` operation.
#[derive(Debug, Clone)]
pub(crate) struct CompiledLogRedact {
    /// Target selector.
    pub(crate) target: LogTargetSelector,
    /// Effective replacement string (`"[REDACTED]"` if unset).
    pub(crate) replacement: String,
    /// Compiled bounded RE2-compatible regex if `pattern.regex` was set.
    pub(crate) regex: Option<MetaRegex>,
}

#[cfg(test)]
impl CompiledTransformPolicy {
    /// Compiles a `LogTransformPolicy` with its `policy_id`.
    pub(crate) fn compile(
        _policy_id: String,
        tx: &LogTransformPolicy,
    ) -> Result<Self, PolicyError> {
        let mut redact = Vec::with_capacity(tx.redact.len());
        for r in &tx.redact {
            let replacement = r.effective_replacement();
            let compiled_re = match &r.regex {
                Some(pat) => Some(compile_redact_regex(pat, replacement.contains('$'))?),
                None => None,
            };
            redact.push(CompiledLogRedact {
                target: r.target.clone(),
                replacement: replacement.to_owned(),
                regex: compiled_re,
            });
        }
        Ok(Self {
            rename: tx.rename.clone(),
            add: tx.add.clone(),
            remove: tx.remove.clone(),
            redact,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteMode {
    InsertOnly,
    Upsert,
    UpdateExistingOnly,
}

impl WriteMode {
    #[inline]
    fn from_upsert(upsert: bool) -> Self {
        if upsert {
            Self::Upsert
        } else {
            Self::InsertOnly
        }
    }

    #[inline]
    fn allows(self, exists: bool) -> bool {
        match self {
            Self::InsertOnly => !exists,
            Self::Upsert => true,
            Self::UpdateExistingOnly => exists,
        }
    }
}

// ============================================================================
// Zero-copy sparse overlay editors backed by pdata adaptive builders
// ============================================================================

enum OrigBody<'a> {
    Absent,
    Struct {
        sa: &'a StructArray,
        arrays: AnyValueArrays<'a>,
    },
}

/// Zero-copy sparse overlay editor for `logs.body`, borrowing untouched rows from the input batch
/// and writing directly into `LogsBodyBuilder` when rebuilding.
struct BodyEditor<'a> {
    orig: OrigBody<'a>,
    num_rows: usize,
    overrides: AHashMap<usize, ScalarValue>,
    dirty: bool,
}

impl<'a> BodyEditor<'a> {
    fn try_new(root: &'a RecordBatch, num_rows: usize) -> Result<Self, PolicyError> {
        let orig = match root.column_by_name(consts::BODY) {
            None => OrigBody::Absent,
            Some(col) => {
                let Some(sa) = col.as_any().downcast_ref::<StructArray>() else {
                    return Err(PolicyError::Evaluation(format!(
                        "unsupported logs.body column data type: {:?}",
                        col.data_type()
                    )));
                };
                let arrays = AnyValueArrays::try_from(sa)
                    .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
                OrigBody::Struct { sa, arrays }
            }
        };
        Ok(Self {
            orig,
            num_rows,
            overrides: AHashMap::new(),
            dirty: false,
        })
    }

    fn is_present(&self, row: usize) -> bool {
        if let Some(val) = self.overrides.get(&row) {
            return !matches!(val, ScalarValue::String(s) if s.is_empty());
        }
        match &self.orig {
            OrigBody::Absent => false,
            OrigBody::Struct { sa, arrays } => {
                if !sa.is_valid(row) || !arrays.attr_type.is_valid(row) {
                    return false;
                }
                match AttributeValueType::try_from(arrays.attr_type.value(row)) {
                    Ok(AttributeValueType::Empty) | Err(_) => false,
                    Ok(AttributeValueType::Str) => arrays
                        .attr_str
                        .as_ref()
                        .and_then(|acc| acc.str_at(row))
                        .is_some_and(|s| !s.is_empty()),
                    Ok(AttributeValueType::Bool) => {
                        arrays.attr_bool.is_some_and(|ba| ba.is_valid(row))
                    }
                    Ok(AttributeValueType::Map | AttributeValueType::Slice) => arrays
                        .attr_ser
                        .as_ref()
                        .and_then(|c| c.slice_at(row))
                        .is_some_and(|raw| raw != [CBOR_NULL]),
                    Ok(
                        AttributeValueType::Int
                        | AttributeValueType::Double
                        | AttributeValueType::Bytes,
                    ) => true,
                }
            }
        }
    }

    /// Borrows `logs.body` as a non-empty UTF-8 string for regex `LogRedact` without cloning
    /// non-string or untouched values, treating empty string `""` as absent per `policy.md`.
    fn get_str(&self, row: usize) -> Option<Cow<'_, str>> {
        if let Some(val) = self.overrides.get(&row) {
            return match val {
                ScalarValue::String(s) if !s.is_empty() => Some(Cow::Borrowed(s.as_str())),
                _ => None,
            };
        }
        match &self.orig {
            OrigBody::Absent => None,
            OrigBody::Struct { sa, arrays } => {
                if !sa.is_valid(row)
                    || !arrays.attr_type.is_valid(row)
                    || arrays.attr_type.value(row) != AttributeValueType::Str as u8
                {
                    return None;
                }
                arrays
                    .attr_str
                    .as_ref()
                    .and_then(|acc| acc.str_at(row))
                    .filter(|s| !s.is_empty())
                    .map(Cow::Borrowed)
            }
        }
    }

    fn set(&mut self, row: usize, val: ScalarValue) {
        let _ = self.overrides.insert(row, val);
        self.dirty = true;
    }

    fn build_struct_array(&self) -> Result<Option<ArrayRef>, PolicyError> {
        let mut builder = LogsBodyBuilder::new();

        for r in 0..self.num_rows {
            if let Some(val) = self.overrides.get(&r) {
                match val {
                    ScalarValue::String(s) => builder.append_str(s.as_bytes()),
                    ScalarValue::Int(i) => builder.append_int(*i),
                    ScalarValue::Double(d) => builder.append_double(*d),
                    ScalarValue::Bool(b) => builder.append_bool(*b),
                    ScalarValue::Bytes(b) => builder.append_bytes(b),
                }
                continue;
            }
            match &self.orig {
                OrigBody::Absent => builder.append_null(),
                OrigBody::Struct { sa, arrays } => {
                    if !sa.is_valid(r) || !arrays.attr_type.is_valid(r) {
                        builder.append_null();
                    } else {
                        match AttributeValueType::try_from(arrays.attr_type.value(r)) {
                            Ok(AttributeValueType::Str) => {
                                let s = arrays
                                    .attr_str
                                    .as_ref()
                                    .and_then(|c| c.str_at(r))
                                    .unwrap_or("");
                                builder.append_str(s.as_bytes());
                            }
                            Ok(AttributeValueType::Int) => {
                                let i = arrays
                                    .attr_int
                                    .as_ref()
                                    .and_then(|c| c.value_at(r))
                                    .unwrap_or(0);
                                builder.append_int(i);
                            }
                            Ok(AttributeValueType::Double) => {
                                let d = arrays
                                    .attr_double
                                    .and_then(|da| da.is_valid(r).then(|| da.value(r)))
                                    .unwrap_or(0.0);
                                builder.append_double(d);
                            }
                            Ok(AttributeValueType::Bool) => {
                                if let Some(ba) = arrays.attr_bool
                                    && ba.is_valid(r)
                                {
                                    builder.append_bool(ba.value(r));
                                } else {
                                    builder.append_null();
                                }
                            }
                            Ok(AttributeValueType::Bytes) => {
                                let b = arrays
                                    .attr_bytes
                                    .as_ref()
                                    .and_then(|c| c.slice_at(r))
                                    .unwrap_or(&[]);
                                builder.append_bytes(b);
                            }
                            Ok(AttributeValueType::Map) => {
                                if let Some(raw) =
                                    arrays.attr_ser.as_ref().and_then(|c| c.slice_at(r))
                                {
                                    builder.append_map(raw);
                                } else {
                                    builder.append_null();
                                }
                            }
                            Ok(AttributeValueType::Slice) => {
                                if let Some(raw) =
                                    arrays.attr_ser.as_ref().and_then(|c| c.slice_at(r))
                                {
                                    builder.append_slice(raw);
                                } else {
                                    builder.append_null();
                                }
                            }
                            Ok(AttributeValueType::Empty) | Err(_) => builder.append_null(),
                        }
                    }
                }
            }
        }

        builder
            .finish()
            .transpose()
            .map_err(|e| PolicyError::Evaluation(e.to_string()))
            .map(|opt| opt.map(|sa| Arc::new(sa) as ArrayRef))
    }
}

/// Zero-copy sparse overlay editor for root UTF-8 string fields (`severity_text`, `event_name`).
struct RootStrEditor<'a> {
    orig: Option<StringArrayAccessor<'a>>,
    num_rows: usize,
    overrides: AHashMap<usize, Option<String>>,
    dirty: bool,
}

impl<'a> RootStrEditor<'a> {
    fn try_new(
        root: &'a RecordBatch,
        col_name: &str,
        num_rows: usize,
    ) -> Result<Self, PolicyError> {
        let orig = match root.column_by_name(col_name) {
            None => None,
            Some(col) => Some(StringArrayAccessor::try_new(col).map_err(|e| {
                PolicyError::Evaluation(format!("invalid logs.{col_name} column: {e}"))
            })?),
        };
        Ok(Self {
            orig,
            num_rows,
            overrides: AHashMap::new(),
            dirty: false,
        })
    }

    fn get_str(&self, row: usize) -> Option<&str> {
        if let Some(ov) = self.overrides.get(&row) {
            return ov.as_deref();
        }
        self.orig.as_ref()?.str_at(row).filter(|s| !s.is_empty())
    }

    fn is_present(&self, row: usize) -> bool {
        if let Some(ov) = self.overrides.get(&row) {
            return ov.is_some();
        }
        self.orig
            .as_ref()
            .and_then(|acc| acc.str_at(row))
            .is_some_and(|s| !s.is_empty())
    }

    fn set(&mut self, row: usize, s: String) {
        let normalized = (!s.is_empty()).then_some(s);
        let _ = self.overrides.insert(row, normalized);
        self.dirty = true;
    }

    fn build_array(&self) -> Option<ArrayRef> {
        let mut builder = StringArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions::dict8()),
            ..Default::default()
        });
        for r in 0..self.num_rows {
            if let Some(ov) = self.overrides.get(&r) {
                match ov {
                    Some(s) => builder.append_str(s),
                    None => builder.append_null(),
                }
            } else if let Some(s) = self.orig.as_ref().and_then(|a| a.str_at(r))
                && !s.is_empty()
            {
                builder.append_str(s);
            } else {
                builder.append_null();
            }
        }
        builder.finish()
    }
}

/// Zero-copy sparse overlay editor for `logs.severity_number` (native or dictionary `Int32`).
struct RootSevNumEditor<'a> {
    orig: Option<MaybeDictArrayAccessor<'a, Int32Array>>,
    num_rows: usize,
    overrides: AHashMap<usize, i32>,
    dirty: bool,
}

impl<'a> RootSevNumEditor<'a> {
    fn try_new(
        root: &'a RecordBatch,
        col_name: &str,
        num_rows: usize,
    ) -> Result<Self, PolicyError> {
        let orig = match root.column_by_name(col_name) {
            None => None,
            Some(col) => {
                let acc = MaybeDictArrayAccessor::<Int32Array>::try_new(col).map_err(|_| {
                    PolicyError::Evaluation(format!(
                        "unsupported logs.{col_name} column data type: {:?}",
                        col.data_type()
                    ))
                })?;
                Some(acc)
            }
        };
        Ok(Self {
            orig,
            num_rows,
            overrides: AHashMap::new(),
            dirty: false,
        })
    }

    #[inline]
    fn get(&self, row: usize) -> Option<i32> {
        if let Some(&v) = self.overrides.get(&row) {
            return Some(v);
        }
        self.orig.as_ref()?.value_at(row).filter(|&v| v != 0)
    }

    #[inline]
    fn is_present(&self, row: usize) -> bool {
        self.overrides.contains_key(&row)
            || self
                .orig
                .as_ref()
                .and_then(|acc| acc.value_at(row))
                .is_some_and(|v| v != 0)
    }

    #[inline]
    fn set(&mut self, row: usize, val: i32) {
        let _ = self.overrides.insert(row, val);
        self.dirty = true;
    }

    fn build_array(&self) -> Option<ArrayRef> {
        let mut builder = Int32ArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions::dict8()),
            ..Default::default()
        });
        for r in 0..self.num_rows {
            match self.get(r) {
                Some(v) => builder.append_value(&v),
                None => builder.append_null(),
            }
        }
        builder.finish()
    }
}

fn append_scalar_to_any_values(builder: &mut AnyValuesRecordsBuilder, val: &ScalarValue) {
    match val {
        ScalarValue::String(s) => builder.append_str(s.as_bytes()),
        ScalarValue::Int(i) => builder.append_int(*i),
        ScalarValue::Double(d) => builder.append_double(*d),
        ScalarValue::Bool(b) => builder.append_bool(*b),
        ScalarValue::Bytes(b) => builder.append_bytes(b),
    }
}

/// Streams an unmodified row directly from borrowed `AnyValueArrays` into `AnyValuesRecordsBuilder`
/// without intermediate `String` or `Vec<u8>` allocations, preserving `Empty` and CBOR `Map` /
/// `Slice` payloads byte-for-byte.
fn append_anyval_from_arrays(
    builder: &mut AnyValuesRecordsBuilder,
    arrays: &AnyValueArrays<'_>,
    row: usize,
) {
    if !arrays.attr_type.is_valid(row) {
        builder.append_empty();
        return;
    }
    match AttributeValueType::try_from(arrays.attr_type.value(row)) {
        Ok(AttributeValueType::Str) => {
            let s = arrays
                .attr_str
                .as_ref()
                .and_then(|c| c.str_at(row))
                .unwrap_or("");
            builder.append_str(s.as_bytes());
        }
        Ok(AttributeValueType::Int) => {
            let i = arrays
                .attr_int
                .as_ref()
                .and_then(|c| c.value_at(row))
                .unwrap_or(0);
            builder.append_int(i);
        }
        Ok(AttributeValueType::Double) => {
            let d = arrays
                .attr_double
                .and_then(|da| da.is_valid(row).then(|| da.value(row)))
                .unwrap_or(0.0);
            builder.append_double(d);
        }
        Ok(AttributeValueType::Bool) => {
            if let Some(ba) = arrays.attr_bool
                && ba.is_valid(row)
            {
                builder.append_bool(ba.value(row));
            } else {
                builder.append_empty();
            }
        }
        Ok(AttributeValueType::Bytes) => {
            let b = arrays
                .attr_bytes
                .as_ref()
                .and_then(|c| c.slice_at(row))
                .unwrap_or(&[]);
            builder.append_bytes(b);
        }
        Ok(AttributeValueType::Map) => {
            if let Some(raw) = arrays.attr_ser.as_ref().and_then(|c| c.slice_at(row)) {
                builder.append_map(raw);
            } else {
                builder.append_empty();
            }
        }
        Ok(AttributeValueType::Slice) => {
            if let Some(raw) = arrays.attr_ser.as_ref().and_then(|c| c.slice_at(row)) {
                builder.append_slice(raw);
            } else {
                builder.append_empty();
            }
        }
        Ok(AttributeValueType::Empty) | Err(_) => builder.append_empty(),
    }
}

/// Entry stored in `FlatAttrsEditor`'s overlay for a touched `(parent_id, key)` pair.
enum AttrEntry {
    /// Points to an existing unmodified row in `orig_rb` (zero value cloning).
    /// When `moved == false`, the row is still emitted in-place during the `orig_rb` pass.
    /// When `moved == true`, `row` was marked superseded (flat-renamed to a new key) and is
    /// streamed from the overlay under its new key.
    OrigRow { row: usize, moved: bool },
    /// Newly added or mutated scalar value.
    Owned(ScalarValue),
}

struct OrigAttrs<'a> {
    rb: &'a RecordBatch,
    parent_ids: ParentIdColumn<'a>,
    keys: StringArrayAccessor<'a>,
    arrays: AnyValueArrays<'a>,
}

/// Sparse overlay editor for flat 1-segment `LogAttrs` backed by `pdata`'s adaptive
/// `StrKeysAttributesRecordBatchBuilder<u16>`.
///
/// Keys the overlay by `(u16, &'a str)` borrowed directly from `orig_rb` and `transforms` so
/// flat attribute operations incur zero key `String` allocations. Untouched attributes (including
/// `Empty` and CBOR `Map` / `Slice` payloads) stream directly from the input `RecordBatch`.
struct FlatAttrsEditor<'a> {
    orig: Option<OrigAttrs<'a>>,
    orig_superseded: DenseBitset,
    overlay: AHashMap<(u16, &'a str), Option<AttrEntry>>,
    dirty: bool,
}

impl<'a> FlatAttrsEditor<'a> {
    fn try_new(
        rb_opt: Option<&'a RecordBatch>,
        touched_pids: &DenseBitset,
        touched_keys: &AHashSet<&'a str>,
    ) -> Result<Self, PolicyError> {
        let Some(rb) = rb_opt else {
            return Ok(Self::empty());
        };
        let key_col = rb.column_by_name(consts::ATTRIBUTE_KEY).ok_or_else(|| {
            PolicyError::Evaluation("LogAttrs batch is missing required 'key' column".into())
        })?;
        let keys = StringArrayAccessor::try_new(key_col)
            .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
        let parent_ids = ParentIdColumn::from_batch(rb).ok_or_else(|| {
            PolicyError::Evaluation(
                "LogAttrs batch is missing or has invalid 'parent_id' column".into(),
            )
        })?;
        let arrays =
            AnyValueArrays::try_from(rb).map_err(|e| PolicyError::Evaluation(e.to_string()))?;

        let mut orig_superseded = DenseBitset::new();
        let mut overlay: AHashMap<(u16, &'a str), Option<AttrEntry>> = AHashMap::new();

        if !touched_pids.is_empty() && !touched_keys.is_empty() {
            // Fast dictionary pre-filter: when key_col is dictionary-encoded and scanning the
            // dictionary is cheap relative to the batch size, check touched_keys once per
            // dictionary entry instead of hashing every attribute row.
            let dict_watched: Option<(&'a StringArray, Vec<bool>)> = keys
                .dict_values()
                .filter(|vals| vals.len() <= 256 || vals.len() <= rb.num_rows())
                .map(|vals| {
                    let flags = (0..vals.len())
                        .map(|i| vals.is_valid(i) && touched_keys.contains(vals.value(i)))
                        .collect();
                    (vals, flags)
                });
            let any_watched = dict_watched
                .as_ref()
                .is_none_or(|(_, flags)| flags.iter().any(|&hit| hit));

            if any_watched {
                for r in 0..rb.num_rows() {
                    let k: &'a str = if let Some((vals, ref watched)) = dict_watched {
                        let Some(di) = keys.valid_dict_idx(r) else {
                            continue;
                        };
                        if !watched[di] {
                            continue;
                        }
                        vals.value(di)
                    } else {
                        let Some(s) = keys.str_at(r) else {
                            continue;
                        };
                        if !touched_keys.contains(s) {
                            continue;
                        }
                        s
                    };
                    let Some(pid) = parent_ids.value_at(r) else {
                        continue;
                    };
                    if !touched_pids.contains(u32::from(pid)) {
                        continue;
                    }
                    if let Some(Some(AttrEntry::OrigRow { row: prev_r, .. })) = overlay.insert(
                        (pid, k),
                        Some(AttrEntry::OrigRow {
                            row: r,
                            moved: false,
                        }),
                    ) {
                        // Duplicate key for the same parent_id: supersede earlier row (last-write-wins).
                        orig_superseded.insert(prev_r as u32);
                    }
                }
            }
        }

        Ok(Self {
            orig: Some(OrigAttrs {
                rb,
                parent_ids,
                keys,
                arrays,
            }),
            orig_superseded,
            overlay,
            dirty: false,
        })
    }

    fn empty() -> Self {
        Self {
            orig: None,
            orig_superseded: DenseBitset::new(),
            overlay: AHashMap::new(),
            dirty: false,
        }
    }

    /// Populates `used` with all `parent_id` values currently present in `orig` or `overlay` so
    /// newly allocated `log.id` values never collide with existing attribute rows.
    fn collect_used_parent_ids(&self, used: &mut DenseBitset) {
        if let Some(ref orig) = self.orig {
            for r in 0..orig.rb.num_rows() {
                if let Some(pid) = orig.parent_ids.value_at(r) {
                    used.insert(u32::from(pid));
                }
            }
        }
        for &(pid, _) in self.overlay.keys() {
            used.insert(u32::from(pid));
        }
    }

    fn contains_flat(&self, pid: u16, key: &'a str) -> bool {
        matches!(self.overlay.get(&(pid, key)), Some(Some(_)))
    }

    fn set_flat(
        &mut self,
        pid: u16,
        key: &'a str,
        val: Cow<'_, ScalarValue>,
        mode: WriteMode,
    ) -> bool {
        if !mode.allows(self.contains_flat(pid, key)) {
            return false;
        }
        let k = (pid, key);
        if let Some(Some(AttrEntry::OrigRow { row, moved: false })) = self.overlay.get(&k) {
            self.orig_superseded.insert(*row as u32);
        }
        let _ = self
            .overlay
            .insert(k, Some(AttrEntry::Owned(val.into_owned())));
        self.dirty = true;
        true
    }

    fn remove_flat(&mut self, pid: u16, key: &'a str) -> bool {
        let Some(prev) = self.overlay.get_mut(&(pid, key)).and_then(Option::take) else {
            return false;
        };
        if let AttrEntry::OrigRow { row, moved: false } = prev {
            self.orig_superseded.insert(row as u32);
        }
        self.dirty = true;
        true
    }

    /// Zero-copy flat-to-flat rename: preserves unmodified `OrigRow` values without cloning strings
    /// or CBOR buffers.
    fn rename_flat(&mut self, pid: u16, from_key: &'a str, to_key: &'a str, upsert: bool) {
        if from_key == to_key || !self.contains_flat(pid, from_key) {
            return;
        }
        if !upsert && self.contains_flat(pid, to_key) {
            return;
        }
        let Some(src_entry) = self
            .overlay
            .get_mut(&(pid, from_key))
            .and_then(Option::take)
        else {
            return;
        };
        let moved_entry = match src_entry {
            AttrEntry::OrigRow { row, .. } => {
                self.orig_superseded.insert(row as u32);
                AttrEntry::OrigRow { row, moved: true }
            }
            other => other,
        };
        let tk = (pid, to_key);
        if let Some(Some(AttrEntry::OrigRow { row, moved: false })) = self.overlay.get(&tk) {
            self.orig_superseded.insert(*row as u32);
        }
        let _ = self.overlay.insert(tk, Some(moved_entry));
        self.dirty = true;
    }

    fn get_flat_str(&self, pid: u16, key: &'a str) -> Option<Cow<'_, str>> {
        let entry = self.overlay.get(&(pid, key))?.as_ref()?;
        match entry {
            AttrEntry::Owned(ScalarValue::String(s)) => Some(Cow::Borrowed(s.as_str())),
            AttrEntry::Owned(_) => None,
            AttrEntry::OrigRow { row, .. } => {
                let arrays = &self.orig.as_ref()?.arrays;
                if !arrays.attr_type.is_valid(*row)
                    || arrays.attr_type.value(*row) != AttributeValueType::Str as u8
                {
                    return None;
                }
                let s = arrays
                    .attr_str
                    .as_ref()
                    .and_then(|c| c.str_at(*row))
                    .unwrap_or("");
                Some(Cow::Borrowed(s))
            }
        }
    }

    /// Streams surviving untouched original rows and mutated/moved overlay entries into `pdata`'s
    /// `StrKeysAttributesRecordBatchBuilder<u16>`. Preserves original schema metadata while
    /// removing `SORT_COLUMNS`. Returns `Ok(None)` when every attribute was removed (so the caller
    /// removes `LogAttrs` instead of attaching an empty 0-row batch).
    fn finish_record_batch(self) -> Result<Option<RecordBatch>, PolicyError> {
        let mut dirty_overlay: Vec<(u16, &str, &AttrEntry)> = self
            .overlay
            .iter()
            .filter_map(|(&(pid, key), opt)| match opt {
                Some(entry @ (AttrEntry::Owned(_) | AttrEntry::OrigRow { moved: true, .. })) => {
                    Some((pid, key, entry))
                }
                _ => None,
            })
            .collect();
        dirty_overlay.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));

        let mut builder = StrKeysAttributesRecordBatchBuilder::<u16>::new();
        let mut emitted_rows = 0usize;

        if let Some(ref orig) = self.orig {
            for r in 0..orig.rb.num_rows() {
                if self.orig_superseded.contains(r as u32) {
                    continue;
                }
                let Some(pid) = orig.parent_ids.value_at(r) else {
                    continue;
                };
                let Some(k) = orig.keys.str_at(r) else {
                    continue;
                };
                builder.append_parent_id(&pid);
                builder.append_key(k);
                append_anyval_from_arrays(&mut builder.any_values_builder, &orig.arrays, r);
                emitted_rows += 1;
            }
        }

        for (pid, key, entry) in dirty_overlay {
            builder.append_parent_id(&pid);
            builder.append_key(key);
            match entry {
                AttrEntry::Owned(val) => {
                    append_scalar_to_any_values(&mut builder.any_values_builder, val);
                }
                AttrEntry::OrigRow { row, .. } => {
                    if let Some(ref orig) = self.orig {
                        append_anyval_from_arrays(
                            &mut builder.any_values_builder,
                            &orig.arrays,
                            *row,
                        );
                    } else {
                        builder.any_values_builder.append_empty();
                    }
                }
            }
            emitted_rows += 1;
        }

        if emitted_rows == 0 {
            return Ok(None);
        }

        let rb = builder
            .finish()
            .map_err(|e| PolicyError::Evaluation(e.to_string()))?;

        let mut metadata = self
            .orig
            .as_ref()
            .map(|o| o.rb.schema().metadata().clone())
            .unwrap_or_default();
        let _ = metadata.remove(consts::metadata::SORT_COLUMNS);
        let rb = if metadata.is_empty() {
            rb
        } else {
            RecordBatch::try_new(
                Arc::new(Schema::new_with_metadata(
                    rb.schema().fields().clone(),
                    metadata,
                )),
                rb.columns().to_vec(),
            )
            .map_err(|e| PolicyError::Evaluation(e.to_string()))?
        };
        Ok(Some(rb))
    }
}

/// Mutable columnar working state across all 4 transform stages on one `Logs` batch.
struct TransformState<'a> {
    num_rows: usize,
    body_editor: Option<BodyEditor<'a>>,
    sev_text_editor: Option<RootStrEditor<'a>>,
    sev_num_editor: Option<RootSevNumEditor<'a>>,
    event_name_editor: Option<RootStrEditor<'a>>,
    attrs_editor: Option<FlatAttrsEditor<'a>>,
    existing_log_ids: Option<&'a UInt16Array>,
    mut_log_ids: Option<Vec<Option<u16>>>,
    used_log_ids: Option<DenseBitset>,
    next_log_id_candidate: u32,
}

impl<'a> TransformState<'a> {
    #[inline]
    fn get_log_id(&self, row: usize) -> Option<u16> {
        if let Some(ref ids) = self.mut_log_ids {
            ids[row]
        } else {
            self.existing_log_ids
                .and_then(|a| a.is_valid(row).then(|| a.value(row)))
        }
    }

    fn get_or_alloc_log_id(&mut self, row: usize) -> Option<u16> {
        if let Some(id) = self.get_log_id(row) {
            return Some(id);
        }
        // Find a free u16 ID before materializing `mut_log_ids` so exhaustion never dirties the root batch.
        let used = self.used_log_ids.get_or_insert_with(|| {
            let mut bm = DenseBitset::new();
            if let Some(arr) = self.existing_log_ids {
                for i in 0..self.num_rows {
                    if arr.is_valid(i) {
                        bm.insert(u32::from(arr.value(i)));
                    }
                }
            }
            if let Some(ref editor) = self.attrs_editor {
                editor.collect_used_parent_ids(&mut bm);
            }
            bm
        });
        while self.next_log_id_candidate <= u32::from(u16::MAX)
            && used.contains(self.next_log_id_candidate)
        {
            self.next_log_id_candidate += 1;
        }
        if self.next_log_id_candidate > u32::from(u16::MAX) {
            return None;
        }
        let new_id = self.next_log_id_candidate as u16;
        used.insert(self.next_log_id_candidate);
        self.next_log_id_candidate += 1;

        let num_rows = self.num_rows;
        let existing_log_ids = self.existing_log_ids;
        let ids = self.mut_log_ids.get_or_insert_with(|| {
            if let Some(arr) = existing_log_ids {
                (0..num_rows)
                    .map(|i| arr.is_valid(i).then(|| arr.value(i)))
                    .collect()
            } else {
                vec![None; num_rows]
            }
        });
        ids[row] = Some(new_id);
        Some(new_id)
    }

    fn get_str_for_redact(
        &self,
        row: usize,
        target: &'a LogTargetSelector,
    ) -> Option<Cow<'_, str>> {
        match target {
            LogTargetSelector::RecordField(LogRecordField::Body) => {
                self.body_editor.as_ref()?.get_str(row)
            }
            LogTargetSelector::RecordField(LogRecordField::SeverityText) => self
                .sev_text_editor
                .as_ref()?
                .get_str(row)
                .map(Cow::Borrowed),
            LogTargetSelector::RecordField(LogRecordField::EventName) => self
                .event_name_editor
                .as_ref()?
                .get_str(row)
                .map(Cow::Borrowed),
            LogTargetSelector::LogAttribute(AttributePath { path }) if path.len() == 1 => self
                .get_log_id(row)
                .and_then(|pid| self.attrs_editor.as_ref()?.get_flat_str(pid, &path[0])),
            LogTargetSelector::RecordField(_)
            | LogTargetSelector::LogAttribute(_)
            | LogTargetSelector::BodyField(_) => None,
        }
    }

    fn set_target_scalar(
        &mut self,
        row: usize,
        target: &'a LogTargetSelector,
        val: Cow<'_, ScalarValue>,
        mode: WriteMode,
    ) -> bool {
        if matches!(val.as_ref(), ScalarValue::Double(d) if !d.is_finite()) {
            return false;
        }
        match target {
            LogTargetSelector::RecordField(LogRecordField::Body) => {
                let Some(ref mut e) = self.body_editor else {
                    return false;
                };
                if !mode.allows(e.is_present(row)) {
                    return false;
                }
                e.set(row, val.into_owned());
                true
            }
            LogTargetSelector::RecordField(LogRecordField::SeverityText) => {
                let Some(ref mut e) = self.sev_text_editor else {
                    return false;
                };
                if !matches!(val.as_ref(), ScalarValue::String(_))
                    || !mode.allows(e.is_present(row))
                {
                    return false;
                }
                let ScalarValue::String(s) = val.into_owned() else {
                    return false;
                };
                e.set(row, s);
                true
            }
            LogTargetSelector::RecordField(LogRecordField::SeverityNumber) => {
                if let (Some(e), ScalarValue::Int(i)) = (&mut self.sev_num_editor, val.as_ref())
                    && (1..=24).contains(i)
                    && mode.allows(e.is_present(row))
                {
                    e.set(row, *i as i32);
                    true
                } else {
                    false
                }
            }
            LogTargetSelector::RecordField(LogRecordField::EventName) => {
                let Some(ref mut e) = self.event_name_editor else {
                    return false;
                };
                if !matches!(val.as_ref(), ScalarValue::String(_))
                    || !mode.allows(e.is_present(row))
                {
                    return false;
                }
                let ScalarValue::String(s) = val.into_owned() else {
                    return false;
                };
                e.set(row, s);
                true
            }
            LogTargetSelector::LogAttribute(AttributePath { path }) if path.len() == 1 => {
                let key = path[0].as_str();
                if let Some(pid) = self.get_log_id(row) {
                    return self
                        .attrs_editor
                        .as_mut()
                        .is_some_and(|ed| ed.set_flat(pid, key, val, mode));
                }
                // Missing `log.id` implies no existing attributes; never allocate an ID for update-only.
                if matches!(mode, WriteMode::UpdateExistingOnly) {
                    return false;
                }
                let Some(pid) = self.get_or_alloc_log_id(row) else {
                    return false;
                };
                self.attrs_editor
                    .as_mut()
                    .is_some_and(|ed| ed.set_flat(pid, key, val, mode))
            }
            LogTargetSelector::RecordField(_)
            | LogTargetSelector::LogAttribute(_)
            | LogTargetSelector::BodyField(_) => false,
        }
    }

    fn apply_rename_stage(
        &mut self,
        transforms: &'a [CompiledTransformPolicy],
        policy_matches: &[DenseBitset],
    ) {
        for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
            if mask.is_empty() || tx.rename.is_empty() {
                continue;
            }
            for op in &tx.rename {
                let (
                    LogAttributeSelector::LogAttribute(AttributePath { path: from_path }),
                    LogAttributeSelector::LogAttribute(AttributePath { path: to_path }),
                ) = (&op.from, &op.to)
                else {
                    continue;
                };
                if from_path.len() != 1 || to_path.len() != 1 || from_path == to_path {
                    continue;
                }
                let from_key = from_path[0].as_str();
                let to_key = to_path[0].as_str();
                for row_u32 in mask.iter() {
                    let row = row_u32 as usize;
                    let Some(pid) = self.get_log_id(row) else {
                        continue;
                    };
                    if let Some(ref mut ed) = self.attrs_editor {
                        ed.rename_flat(pid, from_key, to_key, op.upsert);
                    }
                }
            }
        }
    }

    fn apply_add_stage(
        &mut self,
        transforms: &'a [CompiledTransformPolicy],
        policy_matches: &[DenseBitset],
    ) {
        for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
            if mask.is_empty() || tx.add.is_empty() {
                continue;
            }
            for op in &tx.add {
                let mode = WriteMode::from_upsert(op.upsert);
                for row_u32 in mask.iter() {
                    let _ = self.set_target_scalar(
                        row_u32 as usize,
                        &op.target,
                        Cow::Borrowed(&op.value),
                        mode,
                    );
                }
            }
        }
    }

    fn apply_remove_stage(
        &mut self,
        transforms: &'a [CompiledTransformPolicy],
        policy_matches: &[DenseBitset],
    ) {
        for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
            if mask.is_empty() || tx.remove.is_empty() {
                continue;
            }
            for op in &tx.remove {
                let LogAttributeSelector::LogAttribute(AttributePath { path }) = &op.target else {
                    continue;
                };
                if path.len() != 1 {
                    continue;
                }
                let key = path[0].as_str();
                for row_u32 in mask.iter() {
                    let Some(pid) = self.get_log_id(row_u32 as usize) else {
                        continue;
                    };
                    if let Some(ref mut ed) = self.attrs_editor {
                        let _ = ed.remove_flat(pid, key);
                    }
                }
            }
        }
    }

    fn apply_redact_stage(
        &mut self,
        transforms: &'a [CompiledTransformPolicy],
        policy_matches: &[DenseBitset],
    ) {
        for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
            if mask.is_empty() || tx.redact.is_empty() {
                continue;
            }
            for op in &tx.redact {
                if matches!(
                    op.target,
                    LogTargetSelector::RecordField(
                        LogRecordField::SeverityNumber
                            | LogRecordField::TraceId
                            | LogRecordField::SpanId
                            | LogRecordField::Unspecified
                    )
                ) {
                    continue;
                }
                match &op.regex {
                    None => {
                        let replacement = ScalarValue::String(op.replacement.clone());
                        for row_u32 in mask.iter() {
                            let _ = self.set_target_scalar(
                                row_u32 as usize,
                                &op.target,
                                Cow::Borrowed(&replacement),
                                WriteMode::UpdateExistingOnly,
                            );
                        }
                    }
                    Some(re) => {
                        let mut caps = op.replacement.contains('$').then(|| re.create_captures());
                        for row_u32 in mask.iter() {
                            let row = row_u32 as usize;
                            let redacted = self.get_str_for_redact(row, &op.target).and_then(|s| {
                                // Fail-open per policy.md ("Runtime Errors"): if expansion
                                // exceeds MAX_REDACTION_EXPANSION_BYTES, keep the original value.
                                apply_regex_redaction_with_caps(
                                    re,
                                    &s,
                                    &op.replacement,
                                    caps.as_mut(),
                                )
                                .unwrap_or_default()
                            });
                            if let Some(redacted) = redacted {
                                let _ = self.set_target_scalar(
                                    row,
                                    &op.target,
                                    Cow::Owned(ScalarValue::String(redacted)),
                                    WriteMode::Upsert,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Rebuilds the root `Logs` `RecordBatch` in a single pass if any root column or `log.id`
    /// changed, moving owned `mut_log_ids` without cloning.
    fn rebuild_root_batch(
        &mut self,
        root: &RecordBatch,
    ) -> Result<Option<RecordBatch>, PolicyError> {
        enum ColumnUpdate {
            Replace(Arc<Field>, ArrayRef),
            Remove,
        }

        let schema = root.schema();
        let mut updates: Vec<(&'static str, ColumnUpdate)> = Vec::new();
        if let Some(ids) = self.mut_log_ids.take() {
            updates.push((
                consts::ID,
                ColumnUpdate::Replace(
                    Arc::new(Field::new(consts::ID, DataType::UInt16, true).with_plain_encoding()),
                    Arc::new(UInt16Array::from(ids)),
                ),
            ));
        }

        let mut record_update = |col_name: &'static str, opt_arr: Option<ArrayRef>| {
            if let Some(arr) = opt_arr {
                updates.push((
                    col_name,
                    ColumnUpdate::Replace(
                        Arc::new(Field::new(col_name, arr.data_type().clone(), true)),
                        arr,
                    ),
                ));
            } else if schema.index_of(col_name).is_ok() {
                updates.push((col_name, ColumnUpdate::Remove));
            }
        };

        if let Some(ref ed) = self.body_editor
            && ed.dirty
        {
            record_update(consts::BODY, ed.build_struct_array()?);
        }
        if let Some(ref ed) = self.sev_text_editor
            && ed.dirty
        {
            record_update(consts::SEVERITY_TEXT, ed.build_array());
        }
        if let Some(ref ed) = self.sev_num_editor
            && ed.dirty
        {
            record_update(consts::SEVERITY_NUMBER, ed.build_array());
        }
        if let Some(ref ed) = self.event_name_editor
            && ed.dirty
        {
            record_update(consts::EVENT_NAME, ed.build_array());
        }

        if updates.is_empty() {
            return Ok(None);
        }

        let mut new_fields: Vec<Arc<Field>> =
            Vec::with_capacity(schema.fields().len() + updates.len());
        let mut new_cols: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len() + updates.len());
        let mut consumed = vec![false; updates.len()];

        for (idx, field) in schema.fields().iter().enumerate() {
            if let Some(pos) = updates
                .iter()
                .position(|(name, _)| *name == field.name().as_str())
            {
                consumed[pos] = true;
                if let ColumnUpdate::Replace(ref new_field, ref new_arr) = updates[pos].1 {
                    new_fields.push(new_field.clone());
                    new_cols.push(new_arr.clone());
                }
            } else {
                new_fields.push(field.clone());
                new_cols.push(root.column(idx).clone());
            }
        }
        for ((_, update), was_consumed) in updates.into_iter().zip(consumed) {
            if !was_consumed && let ColumnUpdate::Replace(field, arr) = update {
                new_fields.push(field);
                new_cols.push(arr);
            }
        }

        let new_root = RecordBatch::try_new_with_options(
            Arc::new(Schema::new_with_metadata(
                new_fields,
                schema.metadata().clone(),
            )),
            new_cols,
            &RecordBatchOptions::new().with_row_count(Some(root.num_rows())),
        )
        .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
        Ok(Some(new_root))
    }
}

/// Executes all matching `CompiledTransformPolicy` stages in official `opentelemetry-proto#865`
/// order (`1. Rename -> 2. Add -> 3. Remove -> 4. Redact`) directly on `OtapArrowRecords` for
/// first-class record fields and flat 1-segment log attributes without splitting and
/// re-concatenating batches.
///
/// `policy_matches` must be aligned with `transforms` (which are pre-sorted by ascending
/// `policy_id`).
pub(crate) fn apply_spec_transforms_masked(
    batch: &mut OtapArrowRecords,
    transforms: &[CompiledTransformPolicy],
    policy_matches: &[DenseBitset],
) -> Result<(), PolicyError> {
    if transforms.is_empty() || policy_matches.iter().all(DenseBitset::is_empty) {
        return Ok(());
    }
    let Some(root) = batch.get(ArrowPayloadType::Logs).cloned() else {
        return Ok(());
    };
    let num_rows = root.num_rows();
    if num_rows == 0 {
        return Ok(());
    }

    let mut touches_root_body = false;
    let mut touches_sev_text = false;
    let mut touches_sev_num = false;
    let mut touches_event_name = false;
    let mut touches_log_attrs = false;
    let mut touched_attr_keys: AHashSet<&str> = AHashSet::new();
    let mut touched_attr_rows = DenseBitset::new();

    for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
        if mask.is_empty() {
            continue;
        }
        let mut policy_touches_attrs = false;
        for sel in tx
            .rename
            .iter()
            .flat_map(|op| [&op.from, &op.to])
            .chain(tx.remove.iter().map(|op| &op.target))
        {
            if let LogAttributeSelector::LogAttribute(p) = sel
                && p.path.len() == 1
            {
                let _ = touched_attr_keys.insert(p.path[0].as_str());
                policy_touches_attrs = true;
            }
        }
        for (target, is_redact) in tx
            .add
            .iter()
            .map(|op| (&op.target, false))
            .chain(tx.redact.iter().map(|op| (&op.target, true)))
        {
            match target {
                LogTargetSelector::RecordField(LogRecordField::Body) => touches_root_body = true,
                LogTargetSelector::RecordField(LogRecordField::SeverityText) => {
                    touches_sev_text = true;
                }
                LogTargetSelector::RecordField(LogRecordField::SeverityNumber) if !is_redact => {
                    touches_sev_num = true;
                }
                LogTargetSelector::RecordField(LogRecordField::EventName) => {
                    touches_event_name = true;
                }
                LogTargetSelector::LogAttribute(p) if p.path.len() == 1 => {
                    let _ = touched_attr_keys.insert(p.path[0].as_str());
                    policy_touches_attrs = true;
                }
                LogTargetSelector::RecordField(_)
                | LogTargetSelector::LogAttribute(_)
                | LogTargetSelector::BodyField(_) => {}
            }
        }
        if policy_touches_attrs {
            touches_log_attrs = true;
            touched_attr_rows.or_assign(mask);
        }
    }

    // Read existing log ID column directly without allocating a Vec copy up front.
    let existing_log_ids: Option<&UInt16Array> = if touches_log_attrs {
        match root.column_by_name(consts::ID) {
            None => None,
            Some(c) => Some(c.as_any().downcast_ref::<UInt16Array>().ok_or_else(|| {
                PolicyError::Evaluation(format!(
                    "unsupported logs.id column data type: {:?}",
                    c.data_type()
                ))
            })?),
        }
    } else {
        None
    };

    let mut touched_pids = DenseBitset::new();
    if touches_log_attrs && let Some(id_arr) = existing_log_ids {
        for row_u32 in touched_attr_rows.iter() {
            let r = row_u32 as usize;
            if r < id_arr.len() && id_arr.is_valid(r) {
                touched_pids.insert(u32::from(id_arr.value(r)));
            }
        }
    }

    let orig_log_attrs = if touches_log_attrs {
        batch.get(ArrowPayloadType::LogAttrs).cloned()
    } else {
        None
    };

    let body_editor = if touches_root_body {
        Some(BodyEditor::try_new(&root, num_rows)?)
    } else {
        None
    };
    let sev_text_editor = if touches_sev_text {
        Some(RootStrEditor::try_new(
            &root,
            consts::SEVERITY_TEXT,
            num_rows,
        )?)
    } else {
        None
    };
    let sev_num_editor = if touches_sev_num {
        Some(RootSevNumEditor::try_new(
            &root,
            consts::SEVERITY_NUMBER,
            num_rows,
        )?)
    } else {
        None
    };
    let event_name_editor = if touches_event_name {
        Some(RootStrEditor::try_new(&root, consts::EVENT_NAME, num_rows)?)
    } else {
        None
    };
    let attrs_editor = if touches_log_attrs {
        Some(FlatAttrsEditor::try_new(
            orig_log_attrs.as_ref(),
            &touched_pids,
            &touched_attr_keys,
        )?)
    } else {
        None
    };

    let mut state = TransformState {
        num_rows,
        body_editor,
        sev_text_editor,
        sev_num_editor,
        event_name_editor,
        attrs_editor,
        existing_log_ids,
        mut_log_ids: None,
        used_log_ids: None,
        next_log_id_candidate: 0,
    };

    state.apply_rename_stage(transforms, policy_matches);
    state.apply_add_stage(transforms, policy_matches);
    state.apply_remove_stage(transforms, policy_matches);
    state.apply_redact_stage(transforms, policy_matches);

    if let Some(new_root) = state.rebuild_root_batch(&root)? {
        batch
            .set(ArrowPayloadType::Logs, new_root)
            .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
    }

    if let Some(editor) = state.attrs_editor
        && editor.dirty
    {
        match editor.finish_record_batch()? {
            None => {
                let _ = batch.remove(ArrowPayloadType::LogAttrs);
            }
            Some(rb) => {
                batch
                    .set(ArrowPayloadType::LogAttrs, rb)
                    .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
pub(crate) fn validate_root_editors_for_test(
    root: &RecordBatch,
    check_body: bool,
    check_sev_text: bool,
    check_sev_num: bool,
) -> Result<(), PolicyError> {
    let num_rows = root.num_rows();
    if check_body {
        let _ = BodyEditor::try_new(root, num_rows)?;
    }
    if check_sev_text {
        let _ = RootStrEditor::try_new(root, consts::SEVERITY_TEXT, num_rows)?;
    }
    if check_sev_num {
        let _ = RootSevNumEditor::try_new(root, consts::SEVERITY_NUMBER, num_rows)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn validate_attr_editor_for_test(
    root: &RecordBatch,
    attrs: Option<&RecordBatch>,
    check_log_id: bool,
    check_attrs: bool,
) -> Result<(), PolicyError> {
    if check_log_id
        && let Some(c) = root.column_by_name(consts::ID)
        && c.as_any().downcast_ref::<UInt16Array>().is_none()
    {
        return Err(PolicyError::Evaluation(format!(
            "unsupported logs.id column data type: {:?}",
            c.data_type()
        )));
    }
    if check_attrs {
        let empty_pids = DenseBitset::new();
        let empty_keys = AHashSet::new();
        let _ = FlatAttrsEditor::try_new(attrs, &empty_pids, &empty_keys)?;
    }
    Ok(())
}
