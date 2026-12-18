// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Masked `LogTransformPolicy` execution (`Add -> Redact`) over OTAP `OtapArrowRecords` for
//! first-class log record fields (`body`, `severity_text`, `severity_number`, `event_name`),
//! using sparse overlay editors and `pdata` adaptive builders while preserving untouched CBOR
//! `Map` / `Slice` body payloads byte-for-byte.

use std::borrow::Cow;
use std::sync::Arc;

use ahash::AHashMap;
use arrow_array::{
    Array, ArrayRef, Int32Array, Int64Array, RecordBatch, RecordBatchOptions, StructArray,
};
use arrow_schema::{Field, Schema};
use otel_arrow_dfe_pdata::arrays::{
    MaybeDictArrayAccessor, NullableArrayAccessor, StringArrayAccessor,
};
use otel_arrow_dfe_pdata::cbor::CBOR_NULL;
use otel_arrow_dfe_pdata::encode::record::array::{
    ArrayAppend, ArrayAppendNulls, ArrayAppendStr, ArrayOptions, Int32ArrayBuilder,
    StringArrayBuilder, dictionary::DictionaryOptions,
};
use otel_arrow_dfe_pdata::encode::record::logs::LogsBodyBuilder;
use otel_arrow_dfe_pdata::otap::OtapArrowRecords;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::common::AnyValueArrays;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;
use regex_automata::meta::Regex as MetaRegex;

use crate::bitset::DenseBitset;
use crate::model::{
    LogAdd, LogRecordField, LogTargetSelector, PolicyError, ScalarValue,
    apply_regex_redaction_with_caps,
};
#[cfg(test)]
use crate::model::{LogTransformPolicy, compile_redact_regex};

/// Pre-compiled transform policy stage operations ready for global execution (`Add -> Redact`).
#[derive(Debug, Clone)]
pub(crate) struct CompiledTransformPolicy {
    /// Stage 2: Add operations.
    pub(crate) add: Vec<LogAdd>,
    /// Stage 4: Redact operations with pre-compiled optional `MetaRegex`.
    pub(crate) redact: Vec<CompiledLogRedact>,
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
            add: tx.add.clone(),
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
    StrCol(StringArrayAccessor<'a>),
}

/// Zero-copy sparse overlay editor for `logs.body`, borrowing untouched rows from the input batch
/// and writing directly into lazy Arrow builders when rebuilding.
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
                if let Some(sa) = col.as_any().downcast_ref::<StructArray>() {
                    let arrays = AnyValueArrays::try_from(sa)
                        .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
                    OrigBody::Struct { sa, arrays }
                } else if let Ok(acc) = StringArrayAccessor::try_new(col) {
                    OrigBody::StrCol(acc)
                } else {
                    return Err(PolicyError::Evaluation(format!(
                        "unsupported logs.body column data type: {:?}",
                        col.data_type()
                    )));
                }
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
            OrigBody::StrCol(acc) => acc.str_at(row).is_some_and(|s| !s.is_empty()),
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
            OrigBody::StrCol(acc) => acc.str_at(row).filter(|s| !s.is_empty()).map(Cow::Borrowed),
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
                OrigBody::StrCol(acc) => {
                    if let Some(s) = acc.str_at(r) {
                        builder.append_str(s.as_bytes());
                    } else {
                        builder.append_null();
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

enum OrigSevNum<'a> {
    Absent,
    Int32(MaybeDictArrayAccessor<'a, Int32Array>),
    Int64(MaybeDictArrayAccessor<'a, Int64Array>),
}

impl<'a> OrigSevNum<'a> {
    fn try_from_column(col: &'a ArrayRef) -> Result<Self, PolicyError> {
        if let Ok(acc) = MaybeDictArrayAccessor::<Int32Array>::try_new(col) {
            Ok(Self::Int32(acc))
        } else if let Ok(acc) = MaybeDictArrayAccessor::<Int64Array>::try_new(col) {
            Ok(Self::Int64(acc))
        } else {
            Err(PolicyError::Evaluation(format!(
                "unsupported logs.severity_number column data type: {:?}",
                col.data_type()
            )))
        }
    }

    #[inline]
    fn get_non_zero(&self, row: usize) -> Option<i32> {
        match self {
            Self::Absent => None,
            Self::Int32(acc) => acc.value_at(row).filter(|&v| v != 0),
            Self::Int64(acc) => acc
                .value_at(row)
                .filter(|&v| v != 0)
                .and_then(|v| i32::try_from(v).ok()),
        }
    }
}

/// Zero-copy sparse overlay editor for `logs.severity_number` (native or dictionary `Int32`/`Int64`).
struct RootSevNumEditor<'a> {
    orig: OrigSevNum<'a>,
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
            None => OrigSevNum::Absent,
            Some(col) => OrigSevNum::try_from_column(col)?,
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
        self.orig.get_non_zero(row)
    }

    #[inline]
    fn is_present(&self, row: usize) -> bool {
        self.overrides.contains_key(&row) || self.orig.get_non_zero(row).is_some()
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

/// Mutable columnar working state across root log record-field transform stages.
struct TransformState<'a> {
    body_editor: Option<BodyEditor<'a>>,
    sev_text_editor: Option<RootStrEditor<'a>>,
    sev_num_editor: Option<RootSevNumEditor<'a>>,
    event_name_editor: Option<RootStrEditor<'a>>,
}

impl<'a> TransformState<'a> {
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
            LogTargetSelector::RecordField(_)
            | LogTargetSelector::LogAttribute(_)
            | LogTargetSelector::BodyField(_) => false,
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

    /// Rebuilds the root `Logs` `RecordBatch` in a single pass if any root column changed.
    fn rebuild_root_batch(&self, root: &RecordBatch) -> Result<Option<RecordBatch>, PolicyError> {
        enum ColumnUpdate {
            Replace(Arc<Field>, ArrayRef),
            Remove,
        }

        let schema = root.schema();
        let mut updates: Vec<(&'static str, ColumnUpdate)> = Vec::new();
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
            if !was_consumed
                && let ColumnUpdate::Replace(field, arr) = update
            {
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

/// Executes matching `CompiledTransformPolicy` operations (`Add -> Redact`) directly on
/// `OtapArrowRecords` for first-class record fields without splitting and re-concatenating
/// batches.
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

    for (tx, mask) in transforms.iter().zip(policy_matches.iter()) {
        if mask.is_empty() {
            continue;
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
                LogTargetSelector::RecordField(_)
                | LogTargetSelector::LogAttribute(_)
                | LogTargetSelector::BodyField(_) => {}
            }
        }
    }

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

    let mut state = TransformState {
        body_editor,
        sev_text_editor,
        sev_num_editor,
        event_name_editor,
    };

    state.apply_add_stage(transforms, policy_matches);
    state.apply_redact_stage(transforms, policy_matches);

    if let Some(new_root) = state.rebuild_root_batch(&root)? {
        batch
            .set(ArrowPayloadType::Logs, new_root)
            .map_err(|e| PolicyError::Evaluation(e.to_string()))?;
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
