// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::{
    fmt::{self, Write},
    rc::Rc,
};

use ahash::{AHashMap, AHashSet};
use arrow::{array::*, buffer::*, compute::FilterPredicate, datatypes::*, error::ArrowError};
use otel_arrow_contrib_data_engine_expressions::*;
use roaring::RoaringBitmap;
use thiserror::Error;

use crate::{
    dictionary_transform::{dictionary_with_unchanged_keys, report_referenced_comparison_failures},
    selection::*,
    *,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Dictionary<'a> {
    keys: DictionaryKeyArray,
    values: DictionaryValueArray<'a>,
}

impl Dictionary<'_> {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    /// Selects rows in order without changing the value table or its indexes.
    pub(crate) fn filter_rows(
        &mut self,
        keep_rows: &BooleanArray,
        predicate: &FilterPredicate,
    ) -> Result<(), ArrowError> {
        self.keys.filter_rows(keep_rows, predicate)
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Returns true if there are no rows or every row is null.
    /// Checks stored validity without allocating a row bitmap or converting values.
    pub fn is_null(&self) -> bool {
        if self.keys.is_empty() || self.keys.is_null() {
            return true;
        }

        let rows = if matches!(self.keys, DictionaryKeyArray::SingleValue { .. }) {
            1
        } else {
            self.len()
        };
        let mut indexes = (0..rows).filter_map(|row| self.get_value_index(row));
        match &self.values {
            DictionaryValueArray::Array(values) => {
                let null_count = values.null_count();
                null_count == values.len()
                    || (null_count != 0 && indexes.all(|i| values.is_null(i)))
            }
            DictionaryValueArray::Vec(values) => {
                indexes.all(|i| matches!(values[i], ValueOrRef::Null))
            }
            DictionaryValueArray::Set(values) => {
                values.contains(&ValueOrRef::Null)
                    && indexes.all(|i| matches!(values.get_index(i), Some(ValueOrRef::Null)))
            }
            DictionaryValueArray::Boolean => false,
        }
    }

    /// Recognizes canonical null storage, not every all-null representation.
    #[cfg(test)]
    fn is_null_variant(&self) -> bool {
        matches!(
            &self.keys,
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length: _,
                value_index: None
            }
        )
    }

    pub fn nulls(&self) -> Option<NullBuffer> {
        let key_nulls = self.keys.nulls();

        if let Some(v) = key_nulls.as_ref()
            && v.null_count() == self.keys.len()
        {
            return key_nulls;
        }

        if let Some(value_nulls) = self.values.nulls()
            && value_nulls.null_count() > 0
        {
            let key_length = self.keys.len();

            let mut builder: BooleanBufferBuilder = key_nulls.map_or_else(
                || {
                    let mut builder = BooleanBufferBuilder::new(key_length);
                    builder.append_n(key_length, true);
                    builder
                },
                |v| {
                    let mut builder = BooleanBufferBuilder::new(v.len());
                    builder.append_buffer(v.inner());
                    builder
                },
            );

            for key_index in 0..key_length {
                if let Some(value_index) = self.keys.get_value_index_for_key_index(key_index)
                    && (value_index >= self.values.len() || value_nulls.is_null(value_index))
                {
                    builder.set_bit(key_index, false);
                }
            }

            return Some(NullBuffer::new(builder.into()));
        }

        key_nulls
    }

    pub fn keys(&self) -> &DictionaryKeyArray {
        &self.keys
    }

    pub fn get_value_index(&self, key_index: usize) -> Option<usize> {
        self.keys.get_value_index_for_key_index(key_index)
    }

    pub fn diagnostic_fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("{keys:[")?;
        for key in 0..self.keys.len() {
            if key > 0 {
                f.write_char(',')?;
            }
            write!(f, "{:?}", self.get_value_index(key))?;
        }
        f.write_str("],values:[")?;
        for value in 0..self.values.len() {
            if value > 0 {
                f.write_char(',')?;
            }
            self.values
                .get_value_at(value)
                .unwrap_or(ValueOrRef::Null)
                .to_value()
                .diagnostic_fmt(f)?;
        }
        f.write_str("]}")
    }

    fn can_reuse_unmodified_set(&self, key_filter: Option<&RoaringBitmap>) -> bool {
        let DictionaryValueArray::Set(values) = &self.values else {
            return false;
        };
        // Leave normalization, prefix trimming, and synthetic-index overflow to the kernels.
        key_filter.is_some_and(RoaringBitmap::is_empty)
            && !self.is_empty()
            && values.len() > 1
            && !values.contains(&ValueOrRef::Null)
            && match &self.keys {
                DictionaryKeyArray::SingleValue { .. } => false,
                DictionaryKeyArray::UniqueValues(_) => self.len() == values.len(),
                _ => true,
            }
    }
}

impl<'a> Dictionary<'a> {
    pub fn new(
        keys: DictionaryKeyArray,
        values: DictionaryValueArray<'a>,
    ) -> Result<Dictionary<'a>, DictionaryError> {
        match &keys {
            DictionaryKeyArray::KeyArray(array) => {
                for (key_index, value_index) in array.iter().enumerate() {
                    if let Some(value_index) = value_index
                        && value_index >= values.len()
                    {
                        return Err(DictionaryError::InvalidKey { key_index });
                    }
                }
            }
            DictionaryKeyArray::BooleanArray { .. } => {
                if values.len() != 2 {
                    return Err(DictionaryError::InvalidBooleanValues);
                }
            }
            DictionaryKeyArray::SingleValue { value_index, .. } => {
                if let Some(value_index) = value_index
                    && *value_index >= values.len()
                {
                    return Err(DictionaryError::InvalidKey { key_index: 0 });
                }
            }
            DictionaryKeyArray::UniqueValues(_) => {
                let length = keys.len();
                if length > values.len() {
                    return Err(DictionaryError::InvalidKey { key_index: length });
                }
            }
        }
        Ok(Self { keys, values })
    }

    /// # Safety
    ///
    /// Validation that keys point to valid values is NOT performed. Only call
    /// when prior validation has been performed to ensure keys point to valid
    /// values (or null).
    pub unsafe fn new_unvalidated(
        keys: DictionaryKeyArray,
        values: DictionaryValueArray<'a>,
    ) -> Dictionary<'a> {
        Self { keys, values }
    }

    pub fn new_boolean(key_data_type: DictionaryKeyType, values: BooleanArray) -> Dictionary<'a> {
        Self {
            keys: DictionaryKeyArray::BooleanArray {
                data_type: key_data_type,
                values,
            },
            values: DictionaryValueArray::Boolean,
        }
    }

    /// Creates a dictionary whose row indexes implicitly address the values.
    ///
    /// The requested key type widens when needed to represent every implicit index.
    /// Keys remain implicit; widening does not allocate a key buffer.
    pub fn new_unique_values(
        key_data_type: DictionaryKeyType,
        values: DictionaryValueArray<'a>,
    ) -> Dictionary<'a> {
        Self {
            keys: DictionaryKeyArray::new_unique_values(key_data_type, values.len()),
            values,
        }
    }

    pub fn new_scalar(
        key_data_type: DictionaryKeyType,
        key_count: usize,
        value: ValueOrRef<'a>,
    ) -> Dictionary<'a> {
        Self {
            keys: DictionaryKeyArray::SingleValue {
                data_type: key_data_type,
                length: key_count,
                value_index: Some(0),
            },
            values: vec![value].into(),
        }
    }

    pub fn new_null(key_data_type: DictionaryKeyType, key_count: usize) -> Dictionary<'a> {
        Self {
            keys: DictionaryKeyArray::SingleValue {
                data_type: key_data_type,
                length: key_count,
                value_index: None,
            },
            values: vec![].into(),
        }
    }

    pub fn values(&self) -> &DictionaryValueArray<'a> {
        &self.values
    }

    pub fn into_parts(self) -> (DictionaryKeyArray, DictionaryValueArray<'a>) {
        (self.keys, self.values)
    }

    pub fn get_value(&self, key_index: usize) -> Result<ValueOrRef<'a>, DictionaryValueError> {
        if let Some(value_index) = self.get_value_index(key_index) {
            return self.values.get_value_at(value_index);
        }

        Ok(ValueOrRef::Null)
    }

    /// Replaces selected rows without changing the dictionary's key type or row count.
    /// Unconvertible sources and replacements become null; only referenced entries warn.
    /// Full replacements retain only referenced replacement values, not overwritten source values.
    /// Explicit filters selecting every row also use the full-replacement path.
    /// Unused value slots are reclaimed before materialized key overflow makes rows null and warns per affected row.
    /// Genuine overflow prioritizes values used by unselected rows over replacement-only values.
    /// Growing partial-write tables are compacted once they exceed twice the row count.
    /// Empty filters can reuse unchanged keys and null-free interned value sets.
    /// Sparse filters can initialize unchanged keys in bulk when normalization preserves their indexes.
    /// Repeated replacement indexes can use a selection-bounded dense cache.
    pub fn with_values<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        key_filter: Option<&RoaringBitmap>,
        values: &Dictionary<'a>,
    ) -> Dictionary<'a> {
        if self.can_reuse_unmodified_set(key_filter) {
            return self;
        }
        let (source_keys, source_values) = self.into_parts();

        match source_keys.data_type() {
            DictionaryKeyType::UInt8 => with_values_typed::<UInt8Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::UInt16 => with_values_typed::<UInt16Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::UInt32 => with_values_typed::<UInt32Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::UInt64 => with_values_typed::<UInt64Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),

            DictionaryKeyType::Int8 => with_values_typed::<Int8Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::Int16 => with_values_typed::<Int16Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::Int32 => with_values_typed::<Int32Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
            DictionaryKeyType::Int64 => with_values_typed::<Int64Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                values,
            ),
        }
    }

    /// Updates selected rows without changing the dictionary's key type.
    /// Unconvertible sources and replacements become null; failed selectors leave rows unchanged.
    /// Only referenced entries produce conversion warnings.
    /// Scalar conversions are cached lazily and respect each input's row count.
    /// Full-span scalar dictionary accessors can use constant-path caching and broadcasting.
    /// Changed full-row updates retain only live output roots.
    /// Unused value slots are reclaimed before materialized key overflow makes rows null and warns per affected row.
    /// Genuine overflow prioritizes values used by unselected rows over replacement-only values.
    /// Growing partial-write tables are compacted once they exceed twice the row count.
    /// Non-null single-value inputs with scalar replacements and constant paths retain implicit keys.
    /// Empty filters can reuse unchanged keys and null-free interned value sets.
    /// Sparse filters can initialize unchanged keys in bulk when normalization preserves their indexes.
    pub fn with_values_and_path<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
        self,
        diagnostic_receiver: &TDiagnostics,
        key_filter: Option<&RoaringBitmap>,
        path: &[ColumnarEngineSelectionPath<'a>],
        values: &Dictionary<'a>,
    ) -> Dictionary<'a> {
        assert!(!path.is_empty());
        if self.can_reuse_unmodified_set(key_filter) {
            return self;
        }
        let (source_keys, source_values) = self.into_parts();

        match source_keys.data_type() {
            DictionaryKeyType::UInt8 => with_values_and_path_typed::<UInt8Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::UInt16 => with_values_and_path_typed::<UInt16Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::UInt32 => with_values_and_path_typed::<UInt32Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::UInt64 => with_values_and_path_typed::<UInt64Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),

            DictionaryKeyType::Int8 => with_values_and_path_typed::<Int8Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::Int16 => with_values_and_path_typed::<Int16Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::Int32 => with_values_and_path_typed::<Int32Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
            DictionaryKeyType::Int64 => with_values_and_path_typed::<Int64Type, _>(
                diagnostic_receiver,
                source_keys,
                source_values,
                key_filter,
                path,
                values,
            ),
        }
    }
}

macro_rules! impl_from_dictionary_array {
    ($arrow_ty:ty, $variant:ident) => {
        impl<'a, 'b, V> From<TypedDictionaryArray<'b, $arrow_ty, V>> for Dictionary<'a>
        where
            DictionaryValueArray<'a>: From<&'b V>,
        {
            fn from(value: TypedDictionaryArray<'b, $arrow_ty, V>) -> Self {
                Dictionary {
                    keys: value.keys().into(),
                    values: value.values().into(),
                }
            }
        }
    };
}

impl_from_dictionary_array!(Int8Type, Int8);
impl_from_dictionary_array!(Int16Type, Int16);
impl_from_dictionary_array!(Int32Type, Int32);
impl_from_dictionary_array!(Int64Type, Int64);
impl_from_dictionary_array!(UInt8Type, UInt8);
impl_from_dictionary_array!(UInt16Type, UInt16);
impl_from_dictionary_array!(UInt32Type, UInt32);
impl_from_dictionary_array!(UInt64Type, UInt64);

#[derive(Error, Debug, PartialEq)]
pub enum DictionaryError {
    #[error("Key index '{key_index}' refers to an invalid value")]
    InvalidKey { key_index: usize },

    #[error("Boolean dictionary should have exactly two values")]
    InvalidBooleanValues,
}

// Specialize once so ordinary replacements avoid a per-row scalar-cache branch.
fn with_values_typed<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    key_filter: Option<&RoaringBitmap>,
    values: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    if values.len() >= source_keys.len()
        && matches!(values.keys(), DictionaryKeyArray::SingleValue { .. })
    {
        with_values_typed_impl::<K, TDiagnostics, true, false>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            values,
        )
    } else if selected_update_count(source_keys.len(), key_filter) == source_keys.len() as u64 {
        with_full_replacements::<K, _>(diagnostic_receiver, source_keys, source_values, values)
    } else {
        with_indexed_replacements::<K, _>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            values,
        )
    }
}

fn with_indexed_replacements<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    key_filter: Option<&RoaringBitmap>,
    values: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let value_count = values.values().len();
    let selected_count = selected_update_count(source_keys.len().min(values.len()), key_filter);
    if value_count > 0 && value_count as u64 <= selected_count / 4 {
        with_values_typed_impl::<K, TDiagnostics, false, true>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            values,
        )
    } else {
        with_values_typed_impl::<K, TDiagnostics, false, false>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            values,
        )
    }
}

// Keep full-replacement normalization out of the sparse-update kernel's stack frame.
#[inline(never)]
fn with_full_replacements<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    values: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_length = source_keys.len();
    let key_data_type = source_keys.data_type();
    if key_length == 0 {
        return Dictionary::new_null(key_data_type, 0);
    }
    report_overwritten_source_failures(diagnostic_receiver, &source_keys, source_values);
    drop(source_keys);
    if matches!(values.keys(), DictionaryKeyArray::UniqueValues(_)) {
        let replacement_keys = DictionaryKeyArray::new_unique_values(
            values.keys().data_type(),
            key_length.min(values.len()),
        );
        let (replacements, lookup) = collect_update_values(
            diagnostic_receiver,
            &replacement_keys,
            values.values().clone(),
        );
        return with_interned_replacements::<K, _>(
            diagnostic_receiver,
            key_data_type,
            key_length,
            &replacement_keys,
            replacements,
            lookup,
        );
    }
    // Oversized tables must still be interned in row order before checking key capacity.
    if let DictionaryValueArray::Set(replacements) = values.values()
        && replacements.len() <= key_length
        && !replacements.contains(&ValueOrRef::Null)
        && K::Native::from_usize(replacements.len().saturating_sub(1)).is_some()
    {
        return with_interned_replacements::<K, _>(
            diagnostic_receiver,
            key_data_type,
            key_length,
            values.keys(),
            replacements.clone(),
            None,
        );
    }
    with_indexed_replacements::<K, _>(
        diagnostic_receiver,
        DictionaryKeyArray::SingleValue {
            data_type: key_data_type,
            length: key_length,
            value_index: None,
        },
        DictionaryValueArray::Set(Rc::default()),
        None,
        values,
    )
}

fn with_values_typed_impl<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    const SCALAR_REPLACEMENT: bool,
    const DENSE_REPLACEMENT: bool,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    key_filter: Option<&RoaringBitmap>,
    values: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_length = source_keys.len();
    let key_data_type = source_keys.data_type();
    if key_length == 0 {
        return Dictionary::new_null(key_data_type, 0);
    }

    let track_failures =
        diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn);
    let mut replacement_failures = AHashMap::new();
    if SCALAR_REPLACEMENT && selected_update_count(key_length, key_filter) == key_length as u64 {
        // Unlike the unfiltered scalar shortcut, explicit filters evaluate source conversions.
        if key_filter.is_some() {
            report_overwritten_source_failures(diagnostic_receiver, &source_keys, source_values);
        }
        let value = read_update_value(values, 0, track_failures, &mut replacement_failures)
            .unwrap_or(ValueOrRef::Null);
        report_comparison_failures(diagnostic_receiver, replacement_failures.into_values());
        return match value {
            ValueOrRef::Null => Dictionary::new_null(key_data_type, key_length),
            value => Dictionary::new_scalar(key_data_type, key_length, value),
        };
    }

    let (mut source_values, source_value_lookup) =
        collect_update_values(diagnostic_receiver, &source_keys, source_values);
    if key_filter.is_some_and(RoaringBitmap::is_empty)
        && (source_values.is_empty()
            || (source_value_lookup.is_none()
                && !matches!(&source_keys, DictionaryKeyArray::SingleValue { .. })))
    {
        return dictionary_with_unchanged_keys(source_keys, Rc::unwrap_or_clone(source_values));
    }
    let source_value_count = source_values.len();
    let mut visited_values = AHashMap::new();
    let mut scalar_update = None;
    let mut dense_updates = if DENSE_REPLACEMENT {
        vec![None; values.values().len()]
    } else {
        Vec::new()
    };
    let mut overflowed_keys = None;
    let copied_keys = key_filter
        .filter(|filter| filter.len() <= (key_length / 4) as u64)
        .filter(|_| source_value_lookup.is_none())
        .and_then(|_| source_keys.copy_key_builder::<K>());
    let patch_keys = copied_keys.is_some();
    let mut key_builder =
        copied_keys.unwrap_or_else(|| DictionaryKeyArrayBuilder::<K>::new(key_length));
    let mut key_writer = key_builder.get_writer();

    for (key_index, selected) in update_key_indexes(key_length, key_filter, patch_keys, 0) {
        let value_index = if selected {
            let replacement_index = (!SCALAR_REPLACEMENT)
                .then(|| values.get_value_index(key_index))
                .flatten();
            let read_replacement = || match read_update_value_at_index(
                values.values(),
                if SCALAR_REPLACEMENT {
                    values.get_value_index(key_index)
                } else {
                    replacement_index
                },
                track_failures,
                &mut replacement_failures,
            )
            .unwrap_or(ValueOrRef::Null)
            {
                ValueOrRef::Null => None,
                value => Some(intern_update_value(&mut source_values, value)),
            };
            if SCALAR_REPLACEMENT {
                *scalar_update.get_or_insert_with(read_replacement)
            } else if DENSE_REPLACEMENT {
                replacement_index
                    .and_then(|index| *dense_updates[index].get_or_insert_with(read_replacement))
            } else {
                *visited_values
                    .entry(replacement_index)
                    .or_insert_with(read_replacement)
            }
        } else {
            source_keys
                .get_value_index_for_key_index(key_index)
                .and_then(|index| match source_value_lookup.as_ref() {
                    Some(lookup) => lookup.get(index).copied().flatten(),
                    None => (index < source_value_count).then_some(index),
                })
        };
        if let Some(value_index) = value_index {
            if unsafe {
                key_writer
                    .set_value_index_unchecked(key_index, value_index)
                    .is_ok()
            } {
                if patch_keys {
                    unsafe { key_writer.set_valid_unchecked(key_index) };
                }
                continue;
            }
            UpdateKeyOverflows::record(&mut overflowed_keys, key_index, value_index, key_filter);
        }

        unsafe { key_writer.set_null_unchecked(key_index) }
    }

    report_comparison_failures(diagnostic_receiver, replacement_failures.into_values());
    if overflowed_keys.is_some()
        || update_values_need_compaction(source_value_count, source_values.len(), key_length)
    {
        return compact_update_values(
            diagnostic_receiver,
            key_builder.finish(),
            source_values,
            overflowed_keys,
        );
    }

    if source_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    } else if source_values.len() == 1 && !key_builder.has_nulls() {
        return Dictionary::new_scalar(
            key_data_type,
            key_length,
            source_values.get_index(0).expect("has value").clone(),
        );
    }

    unsafe {
        Dictionary::new_unvalidated(
            key_builder.finish().into(),
            DictionaryValueArray::Set(source_values),
        )
    }
}

fn with_interned_replacements<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    key_data_type: DictionaryKeyType,
    key_length: usize,
    replacement_keys: &DictionaryKeyArray,
    replacement_values: Rc<ValueOrRefSet<'a>>,
    replacement_value_lookup: IndexLookup,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    if replacement_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    }
    let mut referenced = BooleanBufferBuilder::new(replacement_values.len());
    referenced.append_n(replacement_values.len(), false);
    let mut referenced_count = 0;
    let keys = collect_key_indexes::<K, _>(
        diagnostic_receiver,
        (0..key_length).map(|row| {
            let index = replacement_keys
                .get_value_index_for_key_index(row)
                .and_then(|index| match &replacement_value_lookup {
                    Some(lookup) => lookup.get(index).copied().flatten(),
                    None => Some(index),
                })
                .filter(|index| *index < replacement_values.len());
            if let Some(index) = index
                && referenced_count < replacement_values.len()
                && !referenced.get_bit(index)
            {
                referenced.set_bit(index, true);
                referenced_count += 1;
            }
            Ok(index)
        }),
    );
    if referenced_count < replacement_values.len()
        || K::Native::from_usize(replacement_values.len() - 1).is_none()
    {
        return compact_update_values(diagnostic_receiver, keys.finish(), replacement_values, None);
    }
    if replacement_values.len() == 1 && !keys.has_nulls() {
        return Dictionary::new_scalar(key_data_type, key_length, replacement_values[0].clone());
    }
    unsafe {
        Dictionary::new_unvalidated(
            keys.finish().into(),
            DictionaryValueArray::Set(replacement_values),
        )
    }
}

// Boxing keeps cold overflow bookkeeping to one pointer in the mutation kernels.
#[derive(Default)]
struct UpdateKeyOverflows<'a> {
    keys: Vec<(usize, usize)>,
    key_filter: Option<&'a RoaringBitmap>,
}

impl<'a> UpdateKeyOverflows<'a> {
    #[cold]
    fn record(
        overflows: &mut Option<Box<Self>>,
        row: usize,
        value_index: usize,
        key_filter: Option<&'a RoaringBitmap>,
    ) {
        overflows
            .get_or_insert_with(|| {
                Box::new(Self {
                    key_filter,
                    ..Self::default()
                })
            })
            .keys
            .push((row, value_index));
    }
}

#[cold]
fn compact_update_values<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: PrimitiveArray<K>,
    values: Rc<ValueOrRefSet<'a>>,
    overflows: Option<Box<UpdateKeyOverflows<'_>>>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let (overflowed_keys, key_filter) = overflows.map_or_else(
        || (Vec::new(), None),
        |overflows| (overflows.keys, overflows.key_filter),
    );
    let mut lookup = vec![None; values.len()];
    for index in keys.iter().flatten() {
        lookup[index.as_usize()] = Some(0);
    }
    for &(_, index) in &overflowed_keys {
        lookup[index] = Some(0);
    }
    // Stable source order preserves already-fitting values unless untouched rows need priority.
    let mut next_index = 0_usize;
    for index in &mut lookup {
        if index.is_some() {
            *index = Some(next_index);
            next_index += 1;
        }
    }
    if K::Native::from_usize(next_index.saturating_sub(1)).is_none()
        && let Some(filter) = key_filter
        && overflowed_keys
            .iter()
            .any(|(row, _)| !u32::try_from(*row).is_ok_and(|row| filter.contains(row)))
    {
        prioritize_untouched_update_values::<K>(
            &keys,
            &overflowed_keys,
            filter,
            &mut lookup,
            next_index,
        );
    }
    if next_index == values.len() && next_index > 1 && overflowed_keys.is_empty() {
        return unsafe {
            Dictionary::new_unvalidated(keys.into(), DictionaryValueArray::Set(values))
        };
    }
    // Keep rejected indexes in the lookup for warning counts, but not their unused payloads.
    let keep_value =
        |index: usize| lookup[index].is_some_and(|index| K::Native::from_usize(index).is_some());
    let values = match Rc::try_unwrap(values) {
        Ok(mut values) => {
            let mut index = 0;
            values.retain(|_| {
                let keep = keep_value(index);
                index += 1;
                keep
            });
            values
        }
        Err(values) => values
            .iter()
            .enumerate()
            .filter(|(index, _)| keep_value(*index))
            .map(|(_, value)| value.clone())
            .collect(),
    };
    let keys = collect_key_indexes::<K, _>(
        diagnostic_receiver,
        final_update_value_indexes(&keys, &overflowed_keys)
            .map(|index| Ok(index.and_then(|index| lookup[index]))),
    );
    dictionary_with_unchanged_keys(keys.finish().into(), values)
}

fn final_update_value_indexes<'a, K: ArrowDictionaryKeyType>(
    keys: &'a PrimitiveArray<K>,
    overflowed_keys: &'a [(usize, usize)],
) -> impl ExactSizeIterator<Item = Option<usize>> + 'a {
    let mut overflowed_keys = overflowed_keys.iter().copied().peekable();
    keys.iter().enumerate().map(move |(row, key)| {
        overflowed_keys
            .next_if(|(overflowed_row, _)| *overflowed_row == row)
            .map(|(_, index)| index)
            .or_else(|| key.map(|index| index.as_usize()))
    })
}

#[cold]
fn prioritize_untouched_update_values<K: ArrowDictionaryKeyType>(
    keys: &PrimitiveArray<K>,
    overflowed_keys: &[(usize, usize)],
    key_filter: &RoaringBitmap,
    lookup: &mut [Option<usize>],
    live_count: usize,
) {
    // Compacted live indexes are below live_count, leaving it free to mark untouched slots.
    let mut untouched_count = 0;
    for ((_, selected), index) in update_key_indexes(keys.len(), Some(key_filter), false, 0)
        .zip(final_update_value_indexes(keys, overflowed_keys))
    {
        if !selected
            && let Some(index) = index
            && lookup[index] != Some(live_count)
        {
            lookup[index] = Some(live_count);
            untouched_count += 1;
        }
    }
    let mut next_untouched = 0;
    let mut next_replacement = untouched_count;
    let mut next_output = 0;
    // This index is known not to fit, so rejected rows still produce overflow warnings.
    let rejected_index = live_count - 1;
    // Choose survivors by priority, but retain their source order to match payload compaction.
    for index in lookup {
        if index.is_none() {
            continue;
        }
        let priority_index = if *index == Some(live_count) {
            let index = next_untouched;
            next_untouched += 1;
            index
        } else {
            let index = next_replacement;
            next_replacement += 1;
            index
        };
        *index = Some(if K::Native::from_usize(priority_index).is_some() {
            let index = next_output;
            next_output += 1;
            index
        } else {
            rejected_index
        });
    }
}

#[inline]
fn update_values_need_compaction(before: usize, after: usize, key_length: usize) -> bool {
    // Compaction leaves at most one value per row; another row-count of insertions amortizes its scan.
    after > before && after > key_length.saturating_mul(2)
}

#[inline]
fn intern_update_value<'a>(values: &mut Rc<ValueOrRefSet<'a>>, value: ValueOrRef<'a>) -> usize {
    if let Some(values) = Rc::get_mut(values) {
        return values.insert_full(value).0;
    }
    if let Some(index) = values.get_index_of(&value) {
        return index;
    }
    Rc::make_mut(values).insert_full(value).0
}

#[inline]
fn selected_update_count(key_length: usize, key_filter: Option<&RoaringBitmap>) -> u64 {
    if key_length == 0 {
        return 0;
    }
    key_filter.map_or(key_length as u64, |filter| {
        filter.rank((key_length - 1).min(u32::MAX as usize) as u32)
    })
}

#[inline]
fn update_key_indexes(
    key_length: usize,
    key_filter: Option<&RoaringBitmap>,
    selected_only: bool,
    first_key: usize,
) -> impl Iterator<Item = (usize, bool)> + '_ {
    let mut selected_keys = key_filter.map(|filter| filter.iter().peekable());
    let all_keys = (first_key..if selected_only { 0 } else { key_length }).map(move |key_index| {
        let selected = selected_keys
            .as_mut()
            .is_none_or(|keys| keys.next_if(|key| *key as usize == key_index).is_some());
        (key_index, selected)
    });
    let sparse_keys = key_filter
        .filter(|_| selected_only)
        .into_iter()
        .flat_map(RoaringBitmap::iter)
        .map(|key| key as usize)
        .take_while(move |key| *key < key_length)
        .map(|key| (key, true));
    all_keys.chain(sparse_keys)
}

fn collect_update_values<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: &DictionaryKeyArray,
    values: DictionaryValueArray<'a>,
) -> (Rc<ValueOrRefSet<'a>>, IndexLookup) {
    let implicit = matches!(keys, DictionaryKeyArray::UniqueValues(_));
    if implicit && keys.len() != values.len() {
        let (values, lookup) =
            values.evaluate_prefix_into_set(diagnostic_receiver, keys.len(), Clone::clone);
        return (Rc::new(values), lookup);
    }

    let values = match values {
        DictionaryValueArray::Set(values) if !values.contains(&ValueOrRef::Null) => {
            return (values, None);
        }
        values => values,
    };
    let value_count = values.len();
    let outcome = values.into_set(
        diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn),
    );
    if implicit {
        report_comparison_failures(
            diagnostic_receiver,
            outcome.failures.into_iter().map(|failure| failure.error),
        );
    } else {
        report_referenced_comparison_failures(
            diagnostic_receiver,
            (0..keys.len()).map(|key_index| {
                keys.get_value_index_for_key_index(key_index)
                    .filter(|index| *index < value_count)
            }),
            value_count,
            outcome.failures,
        );
    }
    (Rc::new(outcome.output.0), outcome.output.1)
}

/// Reports distinct referenced conversion failures without materializing discarded source values.
fn report_overwritten_source_failures<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: &DictionaryKeyArray,
    values: DictionaryValueArray<'a>,
) {
    if diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn)
        && matches!(&values, DictionaryValueArray::Array(values) if values.is_fallible_conversion())
    {
        report_distinct_source_conversion_failures(diagnostic_receiver, keys, &values);
    }
}

// Keep diagnostics-only state out of the full-replacement kernel's stack frame.
#[inline(never)]
fn report_distinct_source_conversion_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: &DictionaryKeyArray,
    values: &DictionaryValueArray<'a>,
) {
    let key_count = if matches!(keys, DictionaryKeyArray::SingleValue { .. }) {
        keys.len().min(1)
    } else {
        keys.len()
    };
    let deduplicate = !matches!(
        keys,
        DictionaryKeyArray::UniqueValues(_) | DictionaryKeyArray::SingleValue { .. }
    );
    let mut referenced = AHashSet::new();
    let failures = (0..key_count)
        .filter_map(|row| keys.get_value_index_for_key_index(row))
        .filter(|index| !deduplicate || referenced.insert(*index))
        .filter_map(|index| values.get_value_at(index).err())
        .map(DictionaryComparisonFailure::Conversion);
    report_comparison_failures::<_, ExpressionError>(diagnostic_receiver, failures);
}

#[inline]
fn is_constant_update_accessor(path: &ColumnarEngineSelectionPath<'_>, key_length: usize) -> bool {
    match path {
        ColumnarEngineSelectionPath::Dictionary { value, .. } => {
            value.len() >= key_length
                && matches!(value.keys(), DictionaryKeyArray::SingleValue { .. })
        }
        _ => true,
    }
}

// Keep broadcast fallback state out of the ordinary kernel's row loop.
fn with_values_and_path_typed<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &TDiagnostics,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    key_filter: Option<&RoaringBitmap>,
    path: &[ColumnarEngineSelectionPath<'a>],
    value: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let broadcast = key_filter.is_none()
        && source_values.len() == 1
        && matches!(
            &source_keys,
            DictionaryKeyArray::SingleValue {
                value_index: Some(0),
                ..
            }
        )
        && value.len() >= source_keys.len()
        && matches!(value.keys(), DictionaryKeyArray::SingleValue { .. })
        && path
            .iter()
            .any(|path| matches!(path, ColumnarEngineSelectionPath::Dictionary { .. }))
        && path
            .iter()
            .all(|path| is_constant_update_accessor(path, source_keys.len()));
    if broadcast {
        with_values_and_path_typed_impl::<K, TDiagnostics, true, false>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            path,
            value,
        )
    } else if is_constant_update_accessor(&path[0], source_keys.len()) {
        with_values_and_path_typed_impl::<K, TDiagnostics, false, false>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            path,
            value,
        )
    } else {
        with_values_and_path_typed_impl::<K, TDiagnostics, false, true>(
            diagnostic_receiver,
            source_keys,
            source_values,
            key_filter,
            path,
            value,
        )
    }
}

fn with_values_and_path_typed_impl<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    const BROADCAST: bool,
    const DYNAMIC_ROOT: bool,
>(
    diagnostic_receiver: &TDiagnostics,
    source_keys: DictionaryKeyArray,
    source_values: DictionaryValueArray<'a>,
    key_filter: Option<&RoaringBitmap>,
    path: &[ColumnarEngineSelectionPath<'a>],
    value: &Dictionary<'a>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_length = source_keys.len();
    if key_length == 0 || source_keys.is_null() {
        return Dictionary::new_null(source_keys.data_type(), key_length);
    }

    let mut path_updater = ValuePathUpdater::new(diagnostic_receiver, path);
    let expression = path_updater.expression(0);
    let bound_receiver = diagnostic_receiver.bind(expression);
    let track_failures =
        bound_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn);
    let mut replacement_failures = AHashMap::new();
    if key_filter.is_none()
        && source_values.len() == 1
        && source_keys
            .nulls()
            .is_none_or(|nulls| nulls.null_count() == 0)
        && value.len() >= key_length
        && matches!(value.keys(), DictionaryKeyArray::SingleValue { .. })
        && !path
            .iter()
            .any(|path| matches!(path, ColumnarEngineSelectionPath::Dictionary { .. }))
    {
        let source = Dictionary {
            keys: source_keys,
            values: source_values,
        };
        let mut source_failures = AHashMap::new();
        let source_value = read_update_value(&source, 0, track_failures, &mut source_failures)
            .unwrap_or(ValueOrRef::Null);
        report_comparison_failures(&bound_receiver, source_failures.into_values());
        let updated = if matches!(source_value, ValueOrRef::Null) {
            source_value
        } else {
            let path_value = path_updater
                .resolve(0, Some(0))
                .expect("constant accessors always resolve");
            let replacement =
                read_update_value(value, 0, track_failures, &mut replacement_failures)
                    .unwrap_or(ValueOrRef::Null);
            path_updater
                .update_resolved(Some(0), 0, source_value, path_value, replacement)
                .0
        };
        path_updater.report_failures();
        report_comparison_failures(&bound_receiver, replacement_failures.into_values());
        return updated.into_dictionary(source.keys.data_type(), key_length);
    }

    let (mut source_values, source_value_lookup) =
        collect_update_values(&bound_receiver, &source_keys, source_values);
    if source_values.is_empty() {
        return Dictionary::new_null(source_keys.data_type(), key_length);
    }
    if key_filter.is_some_and(RoaringBitmap::is_empty)
        && source_value_lookup.is_none()
        && !matches!(&source_keys, DictionaryKeyArray::SingleValue { .. })
    {
        return dictionary_with_unchanged_keys(source_keys, Rc::unwrap_or_clone(source_values));
    }
    let source_value_count = source_values.len();
    let mut visited_values = AHashMap::new();
    // Implicit sources without remapping never revisit an original source index.
    let repeated_sources = source_value_lookup.is_some()
        || !matches!(&source_keys, DictionaryKeyArray::UniqueValues(_));
    let literal_suffix = !path[1..]
        .iter()
        .any(|path| matches!(path, ColumnarEngineSelectionPath::Dictionary { .. }));
    let cache_updates = repeated_sources && literal_suffix;
    let constant_suffix = literal_suffix
        || path[1..]
            .iter()
            .all(|path| is_constant_update_accessor(path, key_length));
    let constant_replacement =
        value.len() >= key_length && matches!(value.keys(), DictionaryKeyArray::SingleValue { .. });
    let mut scalar_replacement = None;
    let mut changed_values = false;
    // Only selected, in-range rows can amortize dense storage.
    let selected_count = selected_update_count(key_length, key_filter);
    let mut scalar_updates = (repeated_sources
        && constant_suffix
        && !DYNAMIC_ROOT
        && constant_replacement
        && source_value_count as u64 <= selected_count / 4)
        .then(|| vec![None; source_value_count]);
    let first_key = if BROADCAST {
        if let Some(path_value) = path_updater.resolve(0, Some(0)) {
            let replacement =
                read_update_value(value, 0, track_failures, &mut replacement_failures)
                    .unwrap_or(ValueOrRef::Null);
            scalar_replacement = Some(replacement.clone());
            let (updated, changed) = path_updater.update_resolved(
                Some(0),
                0,
                source_values[0].clone(),
                path_value,
                replacement,
            );
            // Literal suffix failures were already coalesced by the ordinary memoization.
            if changed || literal_suffix {
                path_updater.report_failures();
                report_comparison_failures(&bound_receiver, replacement_failures.into_values());
                return updated.into_dictionary(source_keys.data_type(), key_length);
            }
        }
        // Row zero was already evaluated and retains source index zero.
        1
    } else {
        0
    };

    let mut overflowed_keys = None;
    let copied_keys = key_filter
        .filter(|filter| filter.len() <= (key_length / 4) as u64)
        .filter(|_| source_value_lookup.is_none())
        .and_then(|_| source_keys.copy_key_builder::<K>());
    let patch_keys = copied_keys.is_some();
    let mut key_builder =
        copied_keys.unwrap_or_else(|| DictionaryKeyArrayBuilder::<K>::new(key_length));
    let mut key_writer = key_builder.get_writer();

    for (key_index, selected) in update_key_indexes(key_length, key_filter, patch_keys, first_key) {
        let value_index = source_keys
            .get_value_index_for_key_index(key_index)
            .and_then(|v| match source_value_lookup.as_ref() {
                Some(l) => l.get(v).and_then(|v| *v),
                None => (v < source_value_count).then_some(v),
            });

        if let Some(mut value_index) = value_index {
            if selected {
                let source_index = value_index;
                if let Some(index) = scalar_updates
                    .as_ref()
                    .and_then(|updates| updates[source_index])
                {
                    value_index = index;
                } else if let Some(path_value) = path_updater.resolve(0, Some(key_index)) {
                    let cache_key = (cache_updates && scalar_updates.is_none()).then(|| {
                        (
                            value_index,
                            // Literal selectors are fixed for this call and need no distinct token.
                            if DYNAMIC_ROOT {
                                path_value.clone()
                            } else {
                                ValueOrRef::Null
                            },
                            value.get_value_index(key_index),
                        )
                    });
                    value_index = match cache_key
                        .as_ref()
                        .and_then(|key| visited_values.get(key).copied())
                    {
                        Some(index) => index,
                        None => {
                            let mut read_replacement = || {
                                read_update_value(
                                    value,
                                    key_index,
                                    track_failures,
                                    &mut replacement_failures,
                                )
                                .unwrap_or(ValueOrRef::Null)
                            };
                            let replacement = if constant_replacement {
                                scalar_replacement
                                    .get_or_insert_with(read_replacement)
                                    .clone()
                            } else {
                                read_replacement()
                            };
                            let (updated, changed) = path_updater.update_resolved(
                                Some(key_index),
                                0,
                                source_values[value_index].clone(),
                                path_value,
                                replacement,
                            );
                            changed_values |= changed;
                            let index = if changed {
                                intern_update_value(&mut source_values, updated)
                            } else {
                                value_index
                            };
                            if let Some(cache_key) = cache_key {
                                visited_values.insert(cache_key, index);
                            }
                            // Failed dictionary suffixes must retain their per-row structural warnings.
                            if let Some(updates) = scalar_updates.as_mut()
                                && (literal_suffix || changed)
                            {
                                updates[source_index] = Some(index);
                            }
                            index
                        }
                    };
                }
            }

            if unsafe {
                key_writer
                    .set_value_index_unchecked(key_index, value_index)
                    .is_ok()
            } {
                continue;
            }
            UpdateKeyOverflows::record(&mut overflowed_keys, key_index, value_index, key_filter);
        }

        unsafe { key_writer.set_null_unchecked(key_index) }
    }

    path_updater.report_failures();
    report_comparison_failures(&bound_receiver, replacement_failures.into_values());
    if overflowed_keys.is_some()
        || (changed_values && selected_count == key_length as u64)
        || update_values_need_compaction(source_value_count, source_values.len(), key_length)
    {
        return compact_update_values(
            &bound_receiver,
            key_builder.finish(),
            source_values,
            overflowed_keys,
        );
    }

    if source_values.len() == 1 && !key_builder.has_nulls() {
        return Dictionary::new_scalar(
            source_keys.data_type(),
            key_length,
            source_values.get_index(0).expect("has value").clone(),
        );
    }

    unsafe {
        Dictionary::new_unvalidated(
            key_builder.finish().into(),
            DictionaryValueArray::Set(source_values),
        )
    }
}

fn read_update_value<'a>(
    dictionary: &Dictionary<'a>,
    key_index: usize,
    track_failures: bool,
    failures: &mut AHashMap<usize, DictionaryComparisonFailure>,
) -> Option<ValueOrRef<'a>> {
    read_update_value_at_index(
        dictionary.values(),
        dictionary.get_value_index(key_index),
        track_failures,
        failures,
    )
}

#[inline]
fn read_update_value_at_index<'a>(
    values: &DictionaryValueArray<'a>,
    value_index: Option<usize>,
    track_failures: bool,
    failures: &mut AHashMap<usize, DictionaryComparisonFailure>,
) -> Option<ValueOrRef<'a>> {
    let Some(value_index) = value_index else {
        return Some(ValueOrRef::Null);
    };
    match values.get_value_at(value_index) {
        Ok(value) => Some(value),
        Err(error) => {
            if track_failures {
                failures
                    .entry(value_index)
                    .or_insert(DictionaryComparisonFailure::Conversion(error));
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn map_value(value: ValueOrRef<'_>) -> ValueOrRef<'_> {
        ValueOrRef::Map([("x".into(), value)].into())
    }

    fn array_value(values: Vec<ValueOrRef<'_>>) -> ValueOrRef<'_> {
        ValueOrRef::Array(ArrayValueOrRef::Owned(OwnedArrayValue::from(values).into()))
    }

    fn regex_matches(value: Value<'_>, haystack: &str) -> bool {
        match value {
            Value::Regex(value) => value.get_value().is_match(haystack),
            Value::Map(value) => regex_matches(value.get("x").unwrap().to_value(), haystack),
            Value::Array(value) => regex_matches(value.get(0).unwrap().to_value(), haystack),
            _ => panic!("expected a regex or a container holding one"),
        }
    }

    /// Scenario: Filtered scalar or indexed writes replace a regex with the same pattern compiled case-insensitively, directly or through map/array paths.
    /// Guarantees: Updated rows gain case-insensitive matching without changing unselected rows, shared sources, key types, or row counts.
    #[test]
    fn regex_storage_updates_preserve_matching_options() {
        let sensitive = RegexValueOrRef::new_owned(regex::Regex::new("^otel$").unwrap());
        let insensitive = RegexValueOrRef::new_owned(
            regex::RegexBuilder::new("^otel$")
                .case_insensitive(true)
                .build()
                .unwrap(),
        );
        let rows = 4;
        let filter = RoaringBitmap::from_iter([1, 3]);
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        for kind in ["regex", "map", "array", "map_array"] {
            let wrap = |regex| {
                let value = ValueOrRef::Regex(regex);
                match kind {
                    "regex" => value,
                    "map" => map_value(value),
                    "array" => array_value(vec![value]),
                    "map_array" => map_value(array_value(vec![value])),
                    _ => unreachable!(),
                }
            };
            let source =
                Dictionary::new_scalar(DictionaryKeyType::Int8, rows, wrap(sensitive.clone()));
            let mut path = vec![];
            if matches!(kind, "map" | "map_array") {
                path.push(ColumnarEngineSelectionPath::Key {
                    expression: &expression,
                    value: StringValueOrRef::new_ref("x"),
                });
            }
            if matches!(kind, "array" | "map_array") {
                path.push(ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: 0,
                });
            }
            for nested in [false, true] {
                if nested && path.is_empty() {
                    continue;
                }
                let replacement = if nested {
                    ValueOrRef::Regex(insensitive.clone())
                } else {
                    wrap(insensitive.clone())
                };
                for replacement in [
                    Dictionary::new_scalar(DictionaryKeyType::Int8, rows, replacement.clone()),
                    Dictionary::new(
                        Int8Array::from(vec![0; rows]).into(),
                        vec![replacement].into(),
                    )
                    .unwrap(),
                ] {
                    let output = if nested {
                        source.clone().with_values_and_path(
                            &receiver,
                            Some(&filter),
                            &path,
                            &replacement,
                        )
                    } else {
                        source.clone().with_values(
                            &receiver.bind(&expression),
                            Some(&filter),
                            &replacement,
                        )
                    };
                    assert_eq!(output.len(), rows);
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    for row in 0..rows {
                        let actual = output.get_value(row).unwrap();
                        assert!(regex_matches(actual.to_value(), "otel"));
                        assert_eq!(
                            regex_matches(actual.to_value(), "OTEL"),
                            filter.contains(row as u32),
                            "{kind}, nested={nested}, row={row}",
                        );
                        let original = source.get_value(row).unwrap();
                        assert!(regex_matches(original.to_value(), "otel"));
                        assert!(!regex_matches(original.to_value(), "OTEL"));
                    }
                    assert!(diagnostics.borrow().is_empty());
                }
            }
        }
    }

    /// Scenario: Implicit or nullable explicit source keys reference duplicate regex objects and equal patterns compiled with different options.
    /// Guarantees: Source normalization preserves matching behavior for untouched rows with empty or partial update filters.
    #[test]
    fn regex_storage_normalization_preserves_matching_options() {
        let sensitive = ValueOrRef::Regex(RegexValueOrRef::new_owned(
            regex::Regex::new("^otel$").unwrap(),
        ));
        let insensitive = ValueOrRef::Regex(RegexValueOrRef::new_owned(
            regex::RegexBuilder::new("^otel$")
                .case_insensitive(true)
                .build()
                .unwrap(),
        ));
        let values: DictionaryValueArray<'_> =
            vec![sensitive.clone(), insensitive, sensitive].into();
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let empty = RoaringBitmap::new();
        let partial = RoaringBitmap::from_iter([2]);
        for source in [
            Dictionary::new_unique_values(DictionaryKeyType::Int8, values.clone()),
            Dictionary::new(
                Int8Array::from(vec![Some(0), Some(1), Some(2), None]).into(),
                values,
            )
            .unwrap(),
        ] {
            let replacement = Dictionary::new_scalar(
                DictionaryKeyType::Int8,
                source.len(),
                ValueOrRef::Integer(7),
            );
            for filter in [&empty, &partial] {
                let output = source.clone().with_values(
                    &receiver.bind(&expression),
                    Some(filter),
                    &replacement,
                );
                assert_eq!(output.len(), source.len());
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                for row in 0..source.len() {
                    let actual = output.get_value(row).unwrap();
                    if filter.contains(row as u32) {
                        assert_eq!(actual, ValueOrRef::Integer(7));
                    } else if row == 3 {
                        assert_eq!(actual, ValueOrRef::Null);
                    } else {
                        assert!(regex_matches(actual.to_value(), "otel"));
                        assert_eq!(regex_matches(actual.to_value(), "OTEL"), row == 1);
                    }
                }
                assert!(diagnostics.borrow().is_empty());
            }
        }
    }

    /// Scenario: Filtered scalar or indexed replacements change only the offset of timestamps, directly or through nested map/array paths.
    /// Guarantees: Cached writes preserve requested offsets and instants without changing unselected rows, shared sources, key types, or row counts.
    #[test]
    fn timestamp_storage_updates_preserve_selected_and_shared_offsets() {
        fn timestamp(value: Value<'_>) -> chrono::DateTime<chrono::FixedOffset> {
            match value {
                Value::DateTime(value) => value.get_value(),
                Value::Map(value) => timestamp(value.get("x").unwrap().to_value()),
                Value::Array(value) => timestamp(value.get(0).unwrap().to_value()),
                _ => panic!("expected a timestamp or a container holding one"),
            }
        }

        let rows = 16;
        let utc = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00.123456789Z").unwrap();
        let shifted =
            chrono::DateTime::parse_from_rfc3339("2024-01-01T01:00:00.123456789+01:00").unwrap();
        let other =
            chrono::DateTime::parse_from_rfc3339("2023-12-31T19:00:00.123456789-05:00").unwrap();
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let sparse = RoaringBitmap::from_iter([1, 2, 5, 6]);
        let dense = RoaringBitmap::from_iter(1..13);
        for kind in ["datetime", "map", "array", "map_array"] {
            let wrap = |timestamp| {
                let value = ValueOrRef::DateTime(timestamp);
                match kind {
                    "datetime" => value,
                    "map" => map_value(value),
                    "array" => array_value(vec![value]),
                    "map_array" => map_value(array_value(vec![value])),
                    _ => unreachable!(),
                }
            };
            let source = Dictionary::new_scalar(DictionaryKeyType::Int8, rows, wrap(utc));
            for nested in [false, true] {
                if nested && kind == "datetime" {
                    continue;
                }
                let mut path = vec![];
                if matches!(kind, "map" | "map_array") {
                    path.push(ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    });
                }
                if matches!(kind, "array" | "map_array") {
                    path.push(ColumnarEngineSelectionPath::Index {
                        expression: &expression,
                        value: 0,
                    });
                }
                let replacements = [shifted, other].map(|timestamp| {
                    if nested {
                        ValueOrRef::DateTime(timestamp)
                    } else {
                        wrap(timestamp)
                    }
                });
                for replacement in [
                    Dictionary::new_scalar(DictionaryKeyType::Int8, rows, replacements[0].clone()),
                    Dictionary::new(
                        Int8Array::from((0..rows).map(|row| (row % 2) as i8).collect::<Vec<_>>())
                            .into(),
                        replacements.to_vec().into(),
                    )
                    .unwrap(),
                ] {
                    for filter in [&sparse, &dense] {
                        let output = if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                Some(filter),
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                Some(filter),
                                &replacement,
                            )
                        };
                        assert_eq!(output.len(), rows);
                        assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                        for row in 0..rows {
                            let expected = if filter.contains(row as u32) {
                                timestamp(replacement.get_value(row).unwrap().to_value())
                            } else {
                                utc
                            };
                            let actual = timestamp(output.get_value(row).unwrap().to_value());
                            assert_eq!(actual, expected, "{kind}, nested={nested}, row={row}");
                            assert_eq!(
                                actual.offset(),
                                expected.offset(),
                                "{kind}, nested={nested}, row={row}",
                            );
                            let original = timestamp(source.get_value(row).unwrap().to_value());
                            assert_eq!(original, utc);
                            assert_eq!(original.offset(), utc.offset());
                        }
                        assert!(diagnostics.borrow().is_empty());
                    }
                }
            }
        }
    }

    /// Scenario: Implicit or nullable materialized sources store multiple offsets of the same instant alongside duplicate entries.
    /// Guarantees: Empty filters and writes to other rows preserve each source offset when normalizing values and remapping keys.
    #[test]
    fn timestamp_storage_normalization_preserves_source_offsets() {
        let utc = chrono::DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").unwrap();
        let shifted = chrono::DateTime::parse_from_rfc3339("2024-01-01T01:00:00+01:00").unwrap();
        let values: DictionaryValueArray<'_> = vec![
            ValueOrRef::DateTime(utc),
            ValueOrRef::DateTime(shifted),
            ValueOrRef::DateTime(utc),
        ]
        .into();
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let empty = RoaringBitmap::new();
        let sparse = RoaringBitmap::from_iter([2]);
        for source in [
            Dictionary::new_unique_values(DictionaryKeyType::Int8, values.clone()),
            Dictionary::new(
                Int8Array::from(vec![Some(0), Some(1), Some(2), None]).into(),
                values,
            )
            .unwrap(),
        ] {
            let replacement = Dictionary::new_scalar(
                DictionaryKeyType::Int8,
                source.len(),
                ValueOrRef::Integer(7),
            );
            for filter in [&empty, &sparse] {
                let output = source.clone().with_values(
                    &receiver.bind(&expression),
                    Some(filter),
                    &replacement,
                );
                assert_eq!(output.len(), source.len());
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                for row in 0..source.len() {
                    let expected = if filter.contains(row as u32) {
                        ValueOrRef::Integer(7)
                    } else {
                        source.get_value(row).unwrap()
                    };
                    let actual = output.get_value(row).unwrap();
                    assert_eq!(actual, expected);
                    if let (ValueOrRef::DateTime(actual), ValueOrRef::DateTime(expected)) =
                        (actual, expected)
                    {
                        assert_eq!(actual.offset(), expected.offset());
                    }
                }
                assert!(diagnostics.borrow().is_empty());
            }
        }
    }

    /// Scenario: Materialized keys describe all-null rows, uniform maps, or uniform conversion failures.
    /// Guarantees: Constant paths broadcast only non-null rows, unused inputs stay silent, and source failures retain attribution.
    #[test]
    fn materialized_constant_paths_preserve_nulls_and_diagnostics() {
        let rows = 16;
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            let invalid =
                Dictionary::new_scalar(DictionaryKeyType::Int8, rows, ValueOrRef::Integer(0));
            let invalid = Dictionary::new(
                invalid.keys().clone(),
                UInt64Array::from(vec![u64::MAX]).into(),
            )
            .unwrap();
            let nulls = Dictionary::new(
                Int8Array::new_null(rows).into(),
                UInt64Array::from(vec![u64::MAX; 32]).into(),
            )
            .unwrap();
            let output = nulls.with_values_and_path(
                &receiver,
                None,
                &[ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: invalid.clone(),
                }],
                &invalid,
            );
            assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
            assert_eq!(output.len(), rows);
            assert!(output.keys().is_null());
            assert!(diagnostics.borrow().is_empty());

            let path = [ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("x"),
            }];
            let replacement =
                Dictionary::new_scalar(DictionaryKeyType::Int8, rows, ValueOrRef::Integer(7));
            for nullable in [false, true] {
                let keys = Int8Array::from(
                    (0..rows + 2)
                        .map(|row| (!nullable || row != 4).then_some(0))
                        .collect::<Vec<_>>(),
                )
                .slice(1, rows);
                let source =
                    Dictionary::new(keys.into(), vec![map_value(ValueOrRef::Integer(0))].into())
                        .unwrap();
                let output = source.with_values_and_path(&receiver, None, &path, &replacement);
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(output.len(), rows);
                if !nullable {
                    assert!(matches!(
                        output.keys(),
                        DictionaryKeyArray::SingleValue { .. }
                    ));
                }
                for row in 0..rows {
                    assert_eq!(
                        output.get_value(row),
                        Ok(if nullable && row == 3 {
                            ValueOrRef::Null
                        } else {
                            map_value(ValueOrRef::Integer(7))
                        }),
                    );
                }
                assert!(diagnostics.borrow().is_empty());
            }
            let source = Dictionary::new(
                Int8Array::from(vec![0; rows]).into(),
                UInt64Array::from(vec![u64::MAX]).into(),
            )
            .unwrap();
            let output = source.with_values_and_path(&receiver, None, &path, &invalid);
            assert!(output.keys().is_null());
            assert_eq!(output.len(), rows);
            let warnings = diagnostics.take();
            assert_eq!(
                warnings.len(),
                usize::from(level == ColumnarEngineDiagnosticLevel::Warn)
            );
            if level == ColumnarEngineDiagnosticLevel::Warn {
                assert_eq!(
                    warnings[0].get_message(),
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                );
                assert!(std::ptr::addr_eq(
                    warnings[0].get_expression(),
                    &expression as &dyn Expression,
                ));
            }
        }
    }

    /// Scenario: Sparse filters patch sliced signed, unsigned, and widened implicit keys with nulls and replacements beyond the original value table.
    /// Guarantees: Both kernels reclaim unused slots, preserve untouched validity, fill replacement nulls, and ignore out-of-range filters without false overflow warnings.
    #[test]
    fn sparse_key_patches_preserve_validity_and_reclaim_slots() {
        let rows = 24;
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let filter = RoaringBitmap::from_iter([3, 7, 11, 23, u32::MAX]);
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            for unsigned in [false, true] {
                let value_count = if unsigned { 256 } else { 128 };
                let indexes = (0..rows + 3)
                    .map(|row| (!matches!(row, 6 | 22)).then_some(0_i8))
                    .collect::<Vec<_>>();
                let keys: DictionaryKeyArray = if unsigned {
                    UInt8Array::from(
                        indexes
                            .iter()
                            .map(|index| index.map(|index| index as u8))
                            .collect::<Vec<_>>(),
                    )
                    .slice(3, rows)
                    .into()
                } else {
                    Int8Array::from(indexes).slice(3, rows).into()
                };
                for nested in [false, true] {
                    let make_value = |value| {
                        if nested {
                            map_value(ValueOrRef::Integer(value))
                        } else {
                            ValueOrRef::Integer(value)
                        }
                    };
                    let source = Dictionary::new(
                        keys.clone(),
                        (0..value_count).map(make_value).collect::<Vec<_>>().into(),
                    )
                    .unwrap();
                    for target in [17, 1_000] {
                        let replacement = Dictionary::new_scalar(
                            DictionaryKeyType::Int8,
                            rows,
                            ValueOrRef::Integer(target),
                        );
                        let output = if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                Some(&filter),
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                Some(&filter),
                                &replacement,
                            )
                        };
                        assert_eq!(output.len(), rows);
                        assert_eq!(output.keys().data_type(), keys.data_type());
                        for row in 0..rows {
                            let selected = filter.contains(row as u32);
                            let expected = if row == 19 || (nested && row == 3) {
                                ValueOrRef::Null
                            } else if selected {
                                make_value(target)
                            } else {
                                make_value(0)
                            };
                            assert_eq!(output.get_value(row), Ok(expected), "row {row}");
                        }
                        assert!(diagnostics.borrow().is_empty());
                    }
                }
            }
        }
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new(
            Int8Array::from(
                (0..rows)
                    .map(|row| (row != 3).then_some(0))
                    .collect::<Vec<_>>(),
            )
            .into(),
            vec![ValueOrRef::Integer(7)].into(),
        )
        .unwrap();
        let replacement =
            Dictionary::new_scalar(DictionaryKeyType::Int8, rows, ValueOrRef::Integer(7));
        let output = source.with_values(
            &receiver.bind(&expression),
            Some(&RoaringBitmap::from_iter([3])),
            &replacement,
        );
        assert!(matches!(
            output.keys(),
            DictionaryKeyArray::SingleValue { .. }
        ));
        for row in 0..rows {
            assert_eq!(output.get_value(row), Ok(ValueOrRef::Integer(7)));
        }
        assert!(diagnostics.borrow().is_empty());
        for rows in [128_usize, 256] {
            let filter = RoaringBitmap::from_iter([0, (rows - 1) as u32]);
            for nested in [false, true] {
                let make_value = |value| {
                    if nested {
                        map_value(ValueOrRef::Integer(value))
                    } else {
                        ValueOrRef::Integer(value)
                    }
                };
                let source = Dictionary::new_unique_values(
                    DictionaryKeyType::Int8,
                    (0..rows)
                        .map(|row| make_value(row as i64))
                        .collect::<Vec<_>>()
                        .into(),
                );
                let replacement =
                    Dictionary::new_scalar(DictionaryKeyType::Int8, rows, ValueOrRef::Integer(-1));
                let output = if nested {
                    source.clone().with_values_and_path(
                        &receiver,
                        Some(&filter),
                        &path,
                        &replacement,
                    )
                } else {
                    source.clone().with_values(
                        &receiver.bind(&expression),
                        Some(&filter),
                        &replacement,
                    )
                };
                assert_eq!(output.len(), rows);
                assert_eq!(output.keys().data_type(), source.keys().data_type());
                for row in 0..rows {
                    let expected = if row == 0 || row == rows - 1 {
                        make_value(-1)
                    } else {
                        make_value(row as i64)
                    };
                    assert_eq!(output.get_value(row), Ok(expected), "row {row}");
                }
                assert!(diagnostics.borrow().is_empty());
            }
        }
    }

    /// Scenario: Implicit unique inputs produce merging updates or normalize duplicate sources before a rejected path.
    /// Guarantees: Cache bypasses retain original source indexes, and remapped duplicates still coalesce structural warnings.
    #[test]
    fn unique_source_updates_preserve_merges_and_remapped_warnings() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            (0..3)
                .map(|value| map_value(ValueOrRef::Integer(value)))
                .collect::<Vec<_>>()
                .into(),
        );
        let output = source.with_values_and_path(
            &receiver,
            None,
            &[ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("x"),
            }],
            &Dictionary::new_null(DictionaryKeyType::Int8, 3),
        );
        assert_eq!(output.len(), 3);
        assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
        for row in 0..3 {
            assert_eq!(output.get_value(row), Ok(ValueOrRef::Map([].into())));
        }
        assert!(diagnostics.borrow().is_empty());
        let source = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            [0, 0, 1]
                .into_iter()
                .map(|value| array_value(vec![ValueOrRef::Integer(value)]))
                .collect::<Vec<_>>()
                .into(),
        );
        let output = source.clone().with_values_and_path(
            &receiver,
            None,
            &[ColumnarEngineSelectionPath::Index {
                expression: &expression,
                value: 2,
            }],
            &Dictionary::new_scalar(DictionaryKeyType::Int8, 3, ValueOrRef::Integer(7)),
        );
        for row in 0..3 {
            assert_eq!(output.get_value(row), source.get_value(row));
        }
        let warnings = diagnostics.borrow();
        assert_eq!(warnings.len(), 2);
        for warning in warnings.iter() {
            assert_eq!(
                warning.get_message(),
                "Array index '2' specified in accessor expression is invalid"
            );
            assert!(std::ptr::addr_eq(
                warning.get_expression(),
                &expression as &dyn Expression
            ));
        }
    }

    /// Scenario: Replacements contain repeated values, null keys, and null values across all source key representations.
    /// Guarantees: Selected nulls can become non-null, unselected rows survive remapping, and out-of-range filter entries are ignored.
    #[test]
    fn value_updates_preserve_rows_and_nulls() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let sources = [
            Dictionary::new(
                Int8Array::from(vec![Some(1), Some(2), None, Some(1), Some(2)]).into(),
                vec![
                    ValueOrRef::Null,
                    ValueOrRef::Integer(10),
                    ValueOrRef::Integer(20),
                ]
                .into(),
            )
            .unwrap(),
            Dictionary::new_scalar(DictionaryKeyType::Int8, 5, ValueOrRef::Integer(10)),
            Dictionary::new_null(DictionaryKeyType::Int8, 5),
            Dictionary::new_unique_values(
                DictionaryKeyType::Int8,
                vec![
                    ValueOrRef::Integer(10),
                    ValueOrRef::Integer(20),
                    ValueOrRef::Null,
                    ValueOrRef::Integer(10),
                    ValueOrRef::Integer(20),
                ]
                .into(),
            ),
            Dictionary::new(
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![
                        Some(false),
                        Some(true),
                        None,
                        Some(false),
                        Some(true),
                    ]),
                },
                vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
            )
            .unwrap(),
        ];
        let replacements = Dictionary::new(
            Int16Array::from(vec![Some(0), Some(0), Some(0), None, Some(1)]).into(),
            vec![ValueOrRef::Integer(7), ValueOrRef::Null].into(),
        )
        .unwrap();
        let filter = RoaringBitmap::from_iter([0, 2, 3, 4, u32::MAX]);
        for source in sources {
            for filter in [None, Some(&filter)] {
                let second = if filter.is_some() {
                    source.get_value(1).unwrap()
                } else {
                    ValueOrRef::Integer(7)
                };
                let output =
                    source
                        .clone()
                        .with_values(&receiver.bind(&expression), filter, &replacements);
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(
                    (0..output.len())
                        .map(|row| output.get_value(row).unwrap())
                        .collect::<Vec<_>>(),
                    vec![
                        ValueOrRef::Integer(7),
                        second,
                        ValueOrRef::Integer(7),
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                    ],
                );
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Repeated full indexed replacements write fresh strings, nulls, and missing rows over owned or shared Vec/Set sources.
    /// Guarantees: Only referenced non-null replacements occupy output slots, without changing row counts, key types, or shared inputs.
    #[test]
    fn full_replacements_keep_only_referenced_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        for rows in [1_usize, 8] {
            for interned in [false, true] {
                for shared in [false, true] {
                    let initial = (0..rows)
                        .map(|row| {
                            ValueOrRef::String(StringValueOrRef::new_owned(format!(
                                "initial-{row}"
                            )))
                        })
                        .collect::<Vec<_>>();
                    let values = if interned {
                        initial
                            .iter()
                            .cloned()
                            .collect::<ValueOrRefSet<'_>>()
                            .into()
                    } else {
                        initial.clone().into()
                    };
                    let mut source =
                        Dictionary::new_unique_values(DictionaryKeyType::Int32, values);
                    let shared_source = shared.then(|| source.clone());
                    for generation in 0..16 {
                        let replacement_rows = rows.saturating_sub(generation % 3);
                        let expected = (0..rows)
                            .map(|row| {
                                if row >= replacement_rows || row % 4 == 3 {
                                    ValueOrRef::Null
                                } else {
                                    ValueOrRef::String(StringValueOrRef::new_owned(format!(
                                        "replacement-{generation}-{row}"
                                    )))
                                }
                            })
                            .collect::<Vec<_>>();
                        let mut values = expected[..replacement_rows].to_vec();
                        values.push(map_value(ValueOrRef::Integer(-1)));
                        let replacement = Dictionary::new(
                            DictionaryKeyArray::new_unique_values(
                                DictionaryKeyType::Int16,
                                replacement_rows,
                            ),
                            values.into(),
                        )
                        .unwrap();
                        source =
                            source.with_values(&receiver.bind(&expression), None, &replacement);
                        assert_eq!(source.len(), rows);
                        assert_eq!(source.keys().data_type(), DictionaryKeyType::Int32);
                        assert_eq!(
                            source.values().len(),
                            expected
                                .iter()
                                .filter(|value| !matches!(value, ValueOrRef::Null))
                                .count(),
                        );
                        for (row, value) in expected.iter().enumerate() {
                            assert_eq!(source.get_value(row).as_ref(), Ok(value));
                        }
                    }
                    if let Some(shared_source) = shared_source {
                        for (row, value) in initial.iter().enumerate() {
                            assert_eq!(shared_source.get_value(row).as_ref(), Ok(value));
                        }
                    }
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Full indexed writes replace nested containers held only by a consumed Vec/Set source.
    /// Guarantees: The latest result does not keep obsolete source containers and their nested allocations alive.
    #[test]
    fn full_replacements_release_obsolete_nested_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        for interned in [false, true] {
            let old = map_value(array_value(vec![map_value(ValueOrRef::Integer(1))]));
            let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &old else {
                panic!("fixture must own its map");
            };
            let obsolete = Rc::downgrade(map);
            let values = vec![old, map_value(ValueOrRef::Integer(2))];
            let values = if interned {
                values.into_iter().collect::<ValueOrRefSet<'_>>().into()
            } else {
                values.into()
            };
            let source = Dictionary::new_unique_values(DictionaryKeyType::Int32, values);
            let replacement = Dictionary::new_unique_values(
                DictionaryKeyType::Int8,
                vec![
                    map_value(ValueOrRef::Integer(3)),
                    array_value(vec![ValueOrRef::Integer(4)]),
                ]
                .into(),
            );
            let output = source.with_values(&receiver.bind(&expression), None, &replacement);
            assert!(obsolete.upgrade().is_none());
            for row in 0..2 {
                assert_eq!(output.get_value(row), replacement.get_value(row));
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Explicit filters select every row plus an out-of-range entry across successive scalar and indexed writes.
    /// Guarantees: Full filtered writes discard overwritten containers and retain only live replacement values.
    #[test]
    fn full_filter_replacements_discard_overwritten_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::from_iter([0, 1, 2, 3, u32::MAX]);
        for scalar in [false, true] {
            let old = map_value(array_value(vec![ValueOrRef::Integer(-1)]));
            let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &old else {
                panic!("fixture must own its map");
            };
            let obsolete = Rc::downgrade(map);
            let mut source = Dictionary::new_scalar(DictionaryKeyType::Int32, 4, old);
            for generation in 0..4 {
                let replacement = if scalar {
                    Dictionary::new_scalar(
                        DictionaryKeyType::Int8,
                        4,
                        map_value(ValueOrRef::Integer(generation)),
                    )
                } else {
                    Dictionary::new_unique_values(
                        DictionaryKeyType::Int8,
                        vec![
                            map_value(ValueOrRef::Integer(generation * 2)),
                            ValueOrRef::Null,
                            map_value(ValueOrRef::Integer(generation * 2 + 1)),
                        ]
                        .into(),
                    )
                };
                source =
                    source.with_values(&receiver.bind(&expression), Some(&filter), &replacement);
                assert_eq!(source.len(), 4);
                assert_eq!(source.keys().data_type(), DictionaryKeyType::Int32);
                assert_eq!(source.values().len(), if scalar { 1 } else { 2 });
                assert!(obsolete.upgrade().is_none());
                for row in 0..4 {
                    assert_eq!(
                        source.get_value(row),
                        Ok(replacement.get_value(row).unwrap_or(ValueOrRef::Null)),
                    );
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Explicit full filters and unfiltered scalar writes overwrite fallible sources with valid or invalid scalar replacements.
    /// Guarantees: Filter recognition preserves the existing source-warning distinction and reports replacement failures once.
    #[test]
    fn full_filter_scalar_replacements_preserve_source_diagnostics() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let filter = RoaringBitmap::from_iter([0, 1, 2, 3, u32::MAX]);
        for filtered in [false, true] {
            for invalid_replacement in [false, true] {
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    let diagnostics = RefCell::new(vec![]);
                    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                    let source = Dictionary::new(
                        Int8Array::from(vec![Some(0), Some(0), Some(1), None]).into(),
                        UInt64Array::from(vec![u64::MAX, 5, u64::MAX]).into(),
                    )
                    .unwrap();
                    let replacement = Dictionary::new(
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: 4,
                            value_index: Some(0),
                        },
                        UInt64Array::from(vec![if invalid_replacement { u64::MAX } else { 7 }])
                            .into(),
                    )
                    .unwrap();
                    let output = source.with_values(
                        &receiver.bind(&expression),
                        filtered.then_some(&filter),
                        &replacement,
                    );
                    assert_eq!(output.values().len(), usize::from(!invalid_replacement));
                    for row in 0..4 {
                        assert_eq!(
                            output.get_value(row),
                            Ok(if invalid_replacement {
                                ValueOrRef::Null
                            } else {
                                ValueOrRef::Integer(7)
                            }),
                        );
                    }
                    let diagnostics = diagnostics.borrow();
                    let expected = if level == ColumnarEngineDiagnosticLevel::Warn {
                        usize::from(filtered) + usize::from(invalid_replacement)
                    } else {
                        0
                    };
                    assert_eq!(diagnostics.len(), expected);
                    for diagnostic in diagnostics.iter() {
                        assert_eq!(
                            diagnostic.get_message(),
                            "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                        );
                        assert!(std::ptr::addr_eq(
                            diagnostic.get_expression(),
                            &expression as &dyn Expression,
                        ));
                    }
                }
            }
        }
    }

    /// Scenario: Full nested writes mix unchanged roots, changed repeated roots, null rows, and unused source slots.
    /// Guarantees: Compaction preserves source-index caches and shared inputs while releasing overwritten roots on every generation.
    #[test]
    fn full_path_updates_retain_only_live_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::from_iter([0, 1, 2, 3, 4, 5, u32::MAX]);
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for filtered in [false, true] {
            for interned in [false, true] {
                let old = map_value(ValueOrRef::Integer(1));
                let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &old else {
                    panic!("fixture must own its map");
                };
                let obsolete = Rc::downgrade(map);
                let values = vec![
                    map_value(ValueOrRef::Integer(0)),
                    old,
                    map_value(ValueOrRef::Integer(99)),
                ];
                let values = if interned {
                    values.into_iter().collect::<ValueOrRefSet<'_>>().into()
                } else {
                    values.into()
                };
                let mut source = Dictionary::new(
                    Int32Array::from(vec![Some(1), Some(0), Some(1), None, Some(0), Some(1)])
                        .into(),
                    values,
                )
                .unwrap();
                let original = source.clone();
                for generation in 2..6 {
                    let replacement = Dictionary::new(
                        Int8Array::from(vec![Some(0), Some(0), Some(1), None, Some(0), Some(1)])
                            .into(),
                        vec![ValueOrRef::Integer(0), ValueOrRef::Integer(generation)].into(),
                    )
                    .unwrap();
                    source = source.with_values_and_path(
                        &receiver,
                        filtered.then_some(&filter),
                        &path,
                        &replacement,
                    );
                    assert_eq!(source.len(), 6);
                    assert_eq!(source.keys().data_type(), DictionaryKeyType::Int32);
                    assert_eq!(source.values().len(), 2);
                    for row in 0..6 {
                        let expected = match row {
                            3 => ValueOrRef::Null,
                            2 | 5 => map_value(ValueOrRef::Integer(generation)),
                            _ => map_value(ValueOrRef::Integer(0)),
                        };
                        assert_eq!(source.get_value(row), Ok(expected));
                    }
                    assert_eq!(original.get_value(0), Ok(map_value(ValueOrRef::Integer(1))));
                }
                drop(original);
                assert!(obsolete.upgrade().is_none());
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Full nested writes reuse existing roots, either permuting both live values or replacing all rows with one.
    /// Guarantees: Fully live tables remain shared, while unused roots are dropped even when no new value is inserted.
    #[test]
    fn full_path_updates_reuse_only_live_existing_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        let filter = RoaringBitmap::from_iter([0, 1, u32::MAX]);
        let source = Dictionary::new_unique_values(
            DictionaryKeyType::Int32,
            [
                map_value(ValueOrRef::Integer(0)),
                map_value(ValueOrRef::Integer(1)),
            ]
            .into_iter()
            .collect::<ValueOrRefSet<'_>>()
            .into(),
        );
        for filtered in [false, true] {
            for collapse in [false, true] {
                let replacement = Dictionary::new_unique_values(
                    DictionaryKeyType::Int8,
                    vec![
                        ValueOrRef::Integer(i64::from(!collapse)),
                        ValueOrRef::Integer(0),
                    ]
                    .into(),
                );
                let output = source.clone().with_values_and_path(
                    &receiver,
                    filtered.then_some(&filter),
                    &path,
                    &replacement,
                );
                assert_eq!(output.values().len(), if collapse { 1 } else { 2 });
                for row in 0..2 {
                    assert_eq!(
                        output.get_value(row),
                        Ok(map_value(replacement.get_value(row).unwrap())),
                    );
                }
                if !collapse {
                    let (DictionaryValueArray::Set(original), DictionaryValueArray::Set(output)) =
                        (source.values(), output.values())
                    else {
                        panic!("fully referenced tables must remain interned");
                    };
                    assert!(Rc::ptr_eq(original, output));
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Successive one-row root or nested writes add fresh containers to small and larger Int32-key batches.
    /// Guarantees: Growing tables stay within twice the row count, release obsolete roots, and preserve unselected and null rows.
    #[test]
    fn sparse_updates_bound_retained_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::from_iter([0, u32::MAX]);
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for rows in [8, 64] {
            for nested in [false, true] {
                let old = map_value(array_value(vec![ValueOrRef::Integer(0)]));
                let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &old else {
                    panic!("fixture must own its map");
                };
                let obsolete = Rc::downgrade(map);
                let unchanged = map_value(array_value(vec![ValueOrRef::Integer(-1)]));
                let mut source = Dictionary::new(
                    Int32Array::from(
                        (0..rows)
                            .map(|row| (row + 1 != rows).then_some(i32::from(row != 0)))
                            .collect::<Vec<_>>(),
                    )
                    .into(),
                    [old, unchanged.clone()]
                        .into_iter()
                        .collect::<ValueOrRefSet<'_>>()
                        .into(),
                )
                .unwrap();
                let original = source.clone();
                for generation in 1..=rows * 4 {
                    let target = array_value(vec![ValueOrRef::Integer(generation as i64)]);
                    let expected = map_value(target.clone());
                    let replacement = Dictionary::new_scalar(
                        DictionaryKeyType::Int32,
                        rows,
                        if nested { target } else { expected.clone() },
                    );
                    source = if nested {
                        source.with_values_and_path(&receiver, Some(&filter), &path, &replacement)
                    } else {
                        source.with_values(&receiver.bind(&expression), Some(&filter), &replacement)
                    };
                    assert!(source.values().len() <= rows * 2);
                    if generation <= rows * 2 - 2 {
                        assert_eq!(source.values().len(), generation + 2);
                    } else if generation == rows * 2 - 1 {
                        assert_eq!(source.values().len(), 2);
                    }
                    assert_eq!(source.len(), rows);
                    assert_eq!(source.keys().data_type(), DictionaryKeyType::Int32);
                    for row in 0..rows {
                        assert_eq!(
                            source.get_value(row),
                            Ok(if row == 0 {
                                expected.clone()
                            } else if row + 1 == rows {
                                ValueOrRef::Null
                            } else {
                                unchanged.clone()
                            }),
                        );
                    }
                }
                assert_eq!(
                    original.get_value(0),
                    Ok(map_value(array_value(vec![ValueOrRef::Integer(0)]))),
                );
                drop(original);
                assert!(obsolete.upgrade().is_none());
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: No-op writes target a shared table already larger than twice the row count.
    /// Guarantees: Sparse root writes and sparse or full nested writes do not compact or clone the unchanged table.
    #[test]
    fn no_op_updates_preserve_oversized_shared_tables() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new(
            Int32Array::from(vec![0; 8]).into(),
            (0..32)
                .map(|value| map_value(ValueOrRef::Integer(value)))
                .collect::<ValueOrRefSet<'_>>()
                .into(),
        )
        .unwrap();
        let filter = RoaringBitmap::from_iter([0]);
        let full_filter = RoaringBitmap::from_iter((0..8).chain([u32::MAX]));
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for (nested, filter) in [
            (false, Some(&filter)),
            (true, Some(&filter)),
            (true, Some(&full_filter)),
            (true, None),
        ] {
            let replacement = Dictionary::new_scalar(
                DictionaryKeyType::Int32,
                8,
                if nested {
                    ValueOrRef::Integer(0)
                } else {
                    map_value(ValueOrRef::Integer(0))
                },
            );
            let output = if nested {
                source
                    .clone()
                    .with_values_and_path(&receiver, filter, &path, &replacement)
            } else {
                source
                    .clone()
                    .with_values(&receiver.bind(&expression), filter, &replacement)
            };
            assert_eq!(output, source);
            let (DictionaryValueArray::Set(original), DictionaryValueArray::Set(output)) =
                (source.values(), output.values())
            else {
                panic!("fixture must retain interned values");
            };
            assert!(Rc::ptr_eq(original, output));
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Full indexed writes replace fallible Arrow sources, including implicit prefixes, with null, invalid, and missing replacements.
    /// Guarantees: Rebuilding the output preserves referenced-entry warning counts and levels without retaining overwritten values.
    #[test]
    fn full_replacements_preserve_source_and_replacement_diagnostics() {
        for (implicit, replacement_implicit) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let keys = if implicit {
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 4)
                } else {
                    Int8Array::from(vec![Some(0), Some(0), Some(1), None]).into()
                };
                let source = Dictionary::new(
                    keys,
                    UInt64Array::from(vec![u64::MAX, 5, u64::MAX, 5, u64::MAX]).into(),
                )
                .unwrap();
                let replacement_keys = if replacement_implicit {
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int16, 3)
                } else {
                    Int16Array::from(vec![Some(0), Some(1), None]).into()
                };
                let replacement = Dictionary::new(
                    replacement_keys,
                    UInt64Array::from(vec![u64::MAX, 7, u64::MAX, u64::MAX]).into(),
                )
                .unwrap();
                let output = source.with_values(&receiver.bind(&expression), None, &replacement);
                assert_eq!(output.len(), 4);
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(output.values().len(), 1);
                for (row, expected) in [
                    ValueOrRef::Null,
                    ValueOrRef::Integer(7),
                    ValueOrRef::Null,
                    ValueOrRef::Null,
                ]
                .into_iter()
                .enumerate()
                {
                    assert_eq!(output.get_value(row), Ok(expected));
                }
                let diagnostics = diagnostics.borrow();
                if level == ColumnarEngineDiagnosticLevel::Warn {
                    assert_eq!(diagnostics.len(), 2);
                    assert_eq!(
                        diagnostics[0].get_message(),
                        format!(
                            "Encountered {} UInt64 value(s) which could not be converted into 'Integer'",
                            if implicit { 2 } else { 1 },
                        ),
                    );
                    assert_eq!(
                        diagnostics[1].get_message(),
                        format!(
                            "Encountered {} UInt64 value(s) which could not be converted into 'Integer'",
                            if replacement_implicit { 2 } else { 1 },
                        ),
                    );
                } else {
                    assert!(diagnostics.is_empty());
                }
            }
        }
    }

    /// Scenario: Full overwrites discard sliced fallible Arrow tables addressed by repeated, implicit, scalar, Boolean, or null keys.
    /// Guarantees: Warnings count distinct referenced failing slots, not rows or equal payloads, and exclude unused slots and empty inputs.
    #[test]
    fn full_replacement_diagnostics_count_distinct_referenced_slots() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        for (keys, expected_failures) in [
            (
                Int32Array::from(vec![
                    Some(9),
                    Some(3),
                    Some(1),
                    Some(3),
                    Some(0),
                    None,
                    Some(1),
                    Some(4),
                    Some(9),
                ])
                .slice(1, 7)
                .into(),
                2,
            ),
            (
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int32, 2),
                1,
            ),
            (
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int32,
                    length: 7,
                    value_index: Some(3),
                },
                1,
            ),
            (
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int32,
                    length: 7,
                    value_index: None,
                },
                0,
            ),
            (Int32Array::from(vec![None; 7]).into(), 0),
            (
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int32,
                    values: BooleanArray::from(vec![
                        Some(true),
                        Some(false),
                        None,
                        Some(false),
                        Some(true),
                        Some(false),
                        Some(true),
                        None,
                    ])
                    .slice(1, 7),
                },
                1,
            ),
            (
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int32,
                    length: 0,
                    value_index: Some(3),
                },
                0,
            ),
        ] {
            let value_count = if matches!(keys, DictionaryKeyArray::BooleanArray { .. }) {
                2
            } else {
                5
            };
            let timestamps = vec![
                Some(0),
                Some(i64::MAX),
                Some(7),
                Some(i64::MAX),
                Some(i64::MAX),
                None,
            ];
            for (values, message) in [
                (
                    UInt64Array::from(vec![
                        Some(0),
                        Some(u64::MAX),
                        Some(7),
                        Some(u64::MAX),
                        Some(u64::MAX),
                        None,
                    ])
                    .slice(1, value_count)
                    .into(),
                    "UInt64 value(s) which could not be converted into 'Integer'",
                ),
                (
                    TimestampSecondArray::from(timestamps.clone())
                        .slice(1, value_count)
                        .into(),
                    "Timestamp value(s) which could not be converted into 'DateTime'",
                ),
                (
                    TimestampMillisecondArray::from(timestamps.clone())
                        .slice(1, value_count)
                        .into(),
                    "Timestamp value(s) which could not be converted into 'DateTime'",
                ),
                (
                    TimestampMicrosecondArray::from(timestamps)
                        .slice(1, value_count)
                        .into(),
                    "Timestamp value(s) which could not be converted into 'DateTime'",
                ),
            ] {
                let source = Dictionary::new(keys.clone(), values).unwrap();
                let replacement = Dictionary::new_unique_values(
                    DictionaryKeyType::Int32,
                    vec![ValueOrRef::Integer(7); keys.len()].into(),
                );
                let filter = (0..keys.len())
                    .map(|row| u32::try_from(row).unwrap())
                    .collect::<RoaringBitmap>();
                for filtered in [false, true] {
                    for level in [
                        ColumnarEngineDiagnosticLevel::Warn,
                        ColumnarEngineDiagnosticLevel::Error,
                    ] {
                        let diagnostics = RefCell::new(vec![]);
                        let receiver =
                            ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                        let output = source.clone().with_values(
                            &receiver.bind(&expression),
                            filtered.then_some(&filter),
                            &replacement,
                        );
                        assert_eq!(output.len(), source.len());
                        assert_eq!(output.keys().data_type(), source.keys().data_type());
                        for row in 0..output.len() {
                            assert_eq!(output.get_value(row), Ok(ValueOrRef::Integer(7)));
                        }
                        let diagnostics = diagnostics.borrow();
                        if level == ColumnarEngineDiagnosticLevel::Warn && expected_failures > 0 {
                            assert_eq!(diagnostics.len(), 1);
                            assert_eq!(
                                diagnostics[0].get_message(),
                                format!("Encountered {expected_failures} {message}"),
                            );
                            assert!(std::ptr::addr_eq(
                                diagnostics[0].get_expression(),
                                &expression as &dyn Expression,
                            ));
                        } else {
                            assert!(diagnostics.is_empty());
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Full writes use interned replacements with sliced/null/missing keys and unused high indexes.
    /// Guarantees: Fully referenced tables are shared, while unused slots are dropped without false key overflows.
    #[test]
    fn full_replacements_reuse_only_live_interned_values() {
        for (key_type, all_referenced) in [
            (DictionaryKeyType::Int16, true),
            (DictionaryKeyType::Int16, false),
            (DictionaryKeyType::Int8, false),
        ] {
            let expression = NullScalarExpression::new(QueryLocation::new_fake());
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let source = Dictionary::new_null(key_type.clone(), 301);
            let expected = (0..300)
                .map(|row| {
                    (row % 17 != 0).then_some(if all_referenced {
                        row % 150
                    } else if row % 2 == 0 {
                        149
                    } else {
                        2
                    })
                })
                .collect::<Vec<_>>();
            let keys = Int16Array::from(
                [None, None]
                    .into_iter()
                    .chain(expected.iter().map(|index| index.map(|index| index as i16)))
                    .collect::<Vec<_>>(),
            )
            .slice(2, 300);
            let values = (0..150)
                .map(ValueOrRef::Integer)
                .collect::<ValueOrRefSet<'_>>();
            let replacement = Dictionary::new(keys.into(), values.into()).unwrap();
            let output = source.with_values(&receiver.bind(&expression), None, &replacement);
            assert_eq!(output.len(), 301);
            assert_eq!(output.keys().data_type(), key_type);
            for (row, index) in expected.iter().copied().chain([None]).enumerate() {
                let expected =
                    index.map_or(ValueOrRef::Null, |index| ValueOrRef::Integer(index as i64));
                assert_eq!(output.get_value(row), Ok(expected));
            }
            if all_referenced {
                let (DictionaryValueArray::Set(output), DictionaryValueArray::Set(replacement)) =
                    (output.values(), replacement.values())
                else {
                    panic!("fully referenced tables must remain interned");
                };
                assert!(Rc::ptr_eq(output, replacement));
            } else {
                assert_eq!(output.values().len(), 2);
            }
            assert!(diagnostics.borrow().is_empty());
        }
    }

    /// Scenario: Full replacements exceed Int8 key capacity with implicit or reverse-ordered explicit keys over Vec or Set storage.
    /// Guarantees: Both representations retain the first referenced values and null only the same genuinely overflowing rows.
    #[test]
    fn full_replacement_key_overflow_is_representation_independent() {
        for (interned, implicit) in [(false, false), (false, true), (true, false), (true, true)] {
            let expression = NullScalarExpression::new(QueryLocation::new_fake());
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let values = (0..150).map(ValueOrRef::Integer).collect::<Vec<_>>();
            let values = if interned {
                values.into_iter().collect::<ValueOrRefSet<'_>>().into()
            } else {
                values.into()
            };
            let keys = if implicit {
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int16, 150)
            } else {
                Int16Array::from((0_i16..150).rev().collect::<Vec<_>>()).into()
            };
            let replacement = Dictionary::new(keys, values).unwrap();
            let output = Dictionary::new_null(DictionaryKeyType::Int8, 150).with_values(
                &receiver.bind(&expression),
                None,
                &replacement,
            );
            assert_eq!(output.values().len(), 128);
            for row in 0..150 {
                let expected = if row < 128 {
                    ValueOrRef::Integer(if implicit {
                        row as i64
                    } else {
                        149 - row as i64
                    })
                } else {
                    ValueOrRef::Null
                };
                assert_eq!(output.get_value(row), Ok(expected));
            }
            let diagnostics = diagnostics.borrow();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(
                diagnostics[0].get_message(),
                "Encountered 22 value(s) which could not be stored due to key overflow",
            );
        }
    }

    /// Scenario: Root and nested Int8 writes genuinely overflow using implicit or explicit Vec/Set replacements.
    /// Guarantees: Rejected rows are null, their nested allocations are released, and one warning counts the affected rows.
    #[test]
    fn overflowing_updates_release_rejected_values() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for nested in [false, true] {
            for implicit in [false, true] {
                for interned in [false, true] {
                    let diagnostics = RefCell::new(vec![]);
                    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                        ColumnarEngineDiagnosticLevel::Warn,
                        &diagnostics,
                    );
                    let values = (0..150)
                        .map(|value| map_value(ValueOrRef::Integer(value)))
                        .collect::<Vec<_>>();
                    let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &values[149] else {
                        panic!("fixture must own its map");
                    };
                    let rejected = Rc::downgrade(map);
                    let values = if interned {
                        values.into_iter().collect::<ValueOrRefSet<'_>>().into()
                    } else {
                        values.into()
                    };
                    let keys = if implicit {
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int16, 150)
                    } else {
                        Int16Array::from((0_i16..150).collect::<Vec<_>>()).into()
                    };
                    let replacement = Dictionary::new(keys, values).unwrap();
                    let output = if nested {
                        Dictionary::new_scalar(
                            DictionaryKeyType::Int8,
                            150,
                            map_value(ValueOrRef::Integer(-1)),
                        )
                        .with_values_and_path(
                            &receiver,
                            None,
                            &path,
                            &replacement,
                        )
                    } else {
                        Dictionary::new_null(DictionaryKeyType::Int8, 150).with_values(
                            &receiver.bind(&expression),
                            None,
                            &replacement,
                        )
                    };
                    drop(replacement);
                    assert!(rejected.upgrade().is_none());
                    assert_eq!(output.values().len(), 128);
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    assert_eq!(output.len(), 150);
                    for row in 0..150 {
                        let expected = if row >= 128 {
                            ValueOrRef::Null
                        } else {
                            let value = map_value(ValueOrRef::Integer(row as i64));
                            if nested { map_value(value) } else { value }
                        };
                        assert_eq!(output.get_value(row), Ok(expected));
                    }
                    let diagnostics = diagnostics.borrow();
                    assert_eq!(diagnostics.len(), 1);
                    assert_eq!(
                        diagnostics[0].get_message(),
                        "Encountered 22 value(s) which could not be stored due to key overflow",
                    );
                }
            }
        }
    }

    /// Scenario: Empty filters apply to sliced primitive, Boolean, and implicit keys whose source values need no remapping.
    /// Guarantees: Both update kernels reuse the original keys and validity buffers without evaluating invalid accessors or replacements.
    #[test]
    fn empty_update_filters_reuse_unchanged_keys() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::new();
        let invalid = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            UInt64Array::from(vec![u64::MAX; 3]).into(),
        );
        let values = || vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into();
        for source in [
            Dictionary::new(
                Int8Array::from(vec![Some(1), Some(0), None, Some(1)])
                    .slice(1, 3)
                    .into(),
                values(),
            )
            .unwrap(),
            Dictionary::new(
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![Some(true), Some(false), None, Some(true)])
                        .slice(1, 3),
                },
                values(),
            )
            .unwrap(),
            Dictionary::new_unique_values(
                DictionaryKeyType::Int8,
                vec![
                    ValueOrRef::Integer(10),
                    ValueOrRef::Integer(20),
                    ValueOrRef::Integer(30),
                ]
                .into(),
            ),
        ] {
            for nested in [false, true] {
                let output = if nested {
                    source.clone().with_values_and_path(
                        &receiver,
                        Some(&filter),
                        &[ColumnarEngineSelectionPath::Dictionary {
                            expression: &expression,
                            value: invalid.clone(),
                        }],
                        &invalid,
                    )
                } else {
                    source
                        .clone()
                        .with_values(&receiver.bind(&expression), Some(&filter), &invalid)
                };
                assert_eq!(output.len(), source.len());
                assert_eq!(output.keys(), source.keys());
                for row in 0..source.len() {
                    assert_eq!(output.get_value(row), source.get_value(row));
                }
                if !matches!(source.keys(), DictionaryKeyArray::UniqueValues(_)) {
                    let data = |keys: &DictionaryKeyArray| match keys {
                        DictionaryKeyArray::KeyArray(keys) => keys.as_array().to_data(),
                        DictionaryKeyArray::BooleanArray { values, .. } => values.to_data(),
                        other => panic!("expected array keys: {other:?}"),
                    };
                    assert!(data(source.keys()).ptr_eq(&data(output.keys())));
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Full-length implicit sets receive filters outside the row range, with and without stored nulls.
    /// Guarantees: Both kernels move null-free set storage without rehashing, preserve rows, and still remap stored nulls.
    #[test]
    fn implicit_update_sources_reuse_owned_sets_and_remap_nulls() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::from_iter([u32::MAX]);
        let invalid = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            UInt64Array::from(vec![u64::MAX; 3]).into(),
        );
        for nullable in [false, true] {
            for nested in [false, true] {
                let mut expected = vec![map_value(ValueOrRef::Integer(10))];
                if nullable {
                    expected.push(ValueOrRef::Null);
                }
                expected.push(map_value(ValueOrRef::Integer(20)));
                let values = expected.iter().cloned().collect::<ValueOrRefSet<'_>>();
                let original_entry = std::ptr::from_ref(values.get_index(0).unwrap());
                let source = Dictionary::new_unique_values(DictionaryKeyType::Int8, values.into());
                let output = if nested {
                    source.with_values_and_path(
                        &receiver,
                        Some(&filter),
                        &[ColumnarEngineSelectionPath::Key {
                            expression: &expression,
                            value: StringValueOrRef::new_ref("x"),
                        }],
                        &invalid,
                    )
                } else {
                    source.with_values(&receiver.bind(&expression), Some(&filter), &invalid)
                };
                assert_eq!(output.len(), expected.len());
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                for (row, value) in expected.into_iter().enumerate() {
                    assert_eq!(output.get_value(row), Ok(value));
                }
                if !nullable {
                    let DictionaryValueArray::Set(values) = output.values() else {
                        panic!("expected interned output");
                    };
                    assert_eq!(
                        std::ptr::from_ref(values.get_index(0).unwrap()),
                        original_entry,
                    );
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Filtered scalar replacements are full-length, short, empty, or invalid, with selected null rows and out-of-range filter entries.
    /// Guarantees: Lazy index caching respects row bounds, restores validity, and emits one conversion warning only when the stored value is referenced.
    #[test]
    fn filtered_scalar_replacements_preserve_bounds_and_diagnostics() {
        let rows = 12;
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let source = Dictionary::new(
            Int8Array::from(
                (0..rows)
                    .map(|row| (row % 3 != 0).then_some((row % 3) as i8))
                    .collect::<Vec<_>>(),
            )
            .into(),
            (0..3).map(ValueOrRef::Integer).collect::<Vec<_>>().into(),
        )
        .unwrap();
        let sparse = RoaringBitmap::from_iter([0, 7, u32::MAX]);
        let full = (0..rows as u32).collect::<RoaringBitmap>();
        let empty = RoaringBitmap::new();
        let outside = RoaringBitmap::from_iter([u32::MAX]);
        for invalid in [false, true] {
            for replacement_rows in [0, 5, rows] {
                let replacement = Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: replacement_rows,
                        value_index: Some(0),
                    },
                    if invalid {
                        TimestampSecondArray::from(vec![i64::MAX]).into()
                    } else {
                        vec![ValueOrRef::Integer(7)].into()
                    },
                )
                .unwrap();
                for filter in [&sparse, &full, &empty, &outside] {
                    let diagnostics = RefCell::new(vec![]);
                    let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                        ColumnarEngineDiagnosticLevel::Warn,
                        &diagnostics,
                    );
                    let output = source.clone().with_values(
                        &receiver.bind(&expression),
                        Some(filter),
                        &replacement,
                    );
                    assert_eq!(output.len(), rows);
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    for row in 0..rows {
                        let expected = if filter.contains(row as u32) {
                            if invalid || row >= replacement_rows {
                                ValueOrRef::Null
                            } else {
                                ValueOrRef::Integer(7)
                            }
                        } else {
                            source.get_value(row).unwrap()
                        };
                        assert_eq!(output.get_value(row), Ok(expected));
                    }
                    let referenced = (0..replacement_rows).any(|row| filter.contains(row as u32));
                    let diagnostics = diagnostics.borrow();
                    assert_eq!(diagnostics.len(), usize::from(invalid && referenced));
                    if invalid && referenced {
                        assert_eq!(
                            diagnostics[0].get_message(),
                            "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'"
                        );
                        assert!(std::ptr::addr_eq(
                            diagnostics[0].get_expression(),
                            &expression as &dyn Expression,
                        ));
                    }
                }
            }
        }
    }

    /// Scenario: Repeated replacement indexes reference nulls, invalid values, and reclaimable results on either side of the dense-cache threshold.
    /// Guarantees: Caching preserves short-input bounds, selected null rows, and referenced-only conversion warnings without false key overflows.
    #[test]
    fn replacement_index_caches_preserve_bounds_and_diagnostics() {
        let rows = 40;
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let mut full = (0..rows as u32).collect::<RoaringBitmap>();
        full.insert(u32::MAX);
        let sparse = RoaringBitmap::from_iter([2, 12, 22, 32, u32::MAX]);
        let empty = RoaringBitmap::new();
        let outside = RoaringBitmap::from_iter([u32::MAX]);
        for key_type in [DictionaryKeyType::Int8, DictionaryKeyType::UInt8] {
            let keys = match key_type {
                DictionaryKeyType::Int8 => Int8Array::from(
                    (0..rows)
                        .map(|row| (row % 5 != 0).then_some(0))
                        .collect::<Vec<_>>(),
                )
                .into(),
                DictionaryKeyType::UInt8 => UInt8Array::from(
                    (0..rows)
                        .map(|row| (row % 5 != 0).then_some(0))
                        .collect::<Vec<_>>(),
                )
                .into(),
                _ => unreachable!(),
            };
            let value_limit = if key_type == DictionaryKeyType::Int8 {
                128
            } else {
                256
            };
            let source = Dictionary::new(
                keys,
                (0..value_limit)
                    .map(ValueOrRef::Integer)
                    .collect::<Vec<_>>()
                    .into(),
            )
            .unwrap();
            for replacement_rows in [0, rows / 2, rows] {
                for value_count in [5, 6] {
                    let replacement = Dictionary::new(
                        Int8Array::from(
                            (0..replacement_rows)
                                .map(|row| (row % 7 != 3).then_some((row % 4) as i8))
                                .collect::<Vec<_>>(),
                        )
                        .into(),
                        UInt64Array::from(
                            vec![1_000, u64::MAX, 7, 1_001, u64::MAX, u64::MAX]
                                .into_iter()
                                .take(value_count)
                                .collect::<Vec<_>>(),
                        )
                        .into(),
                    )
                    .unwrap();
                    for filter in [
                        None,
                        Some(&full),
                        Some(&sparse),
                        Some(&empty),
                        Some(&outside),
                    ] {
                        for level in [
                            ColumnarEngineDiagnosticLevel::Warn,
                            ColumnarEngineDiagnosticLevel::Error,
                        ] {
                            let diagnostics = RefCell::new(vec![]);
                            let receiver =
                                ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                            let output = source.clone().with_values(
                                &receiver.bind(&expression),
                                filter,
                                &replacement,
                            );
                            assert_eq!(output.len(), rows);
                            assert_eq!(output.keys().data_type(), key_type);
                            let mut conversion_referenced = false;
                            for row in 0..rows {
                                let expected =
                                    if filter.is_none_or(|filter| filter.contains(row as u32)) {
                                        if row >= replacement_rows || row % 7 == 3 {
                                            ValueOrRef::Null
                                        } else {
                                            match row % 4 {
                                                1 => {
                                                    conversion_referenced = true;
                                                    ValueOrRef::Null
                                                }
                                                2 => ValueOrRef::Integer(7),
                                                0 => ValueOrRef::Integer(1_000),
                                                _ => ValueOrRef::Integer(1_001),
                                            }
                                        }
                                    } else {
                                        source.get_value(row).unwrap()
                                    };
                                assert_eq!(output.get_value(row), Ok(expected), "row {row}");
                            }
                            let mut expected = vec![];
                            if level == ColumnarEngineDiagnosticLevel::Warn && conversion_referenced
                            {
                                expected.push("Encountered 1 UInt64 value(s) which could not be converted into 'Integer'".to_owned());
                            }
                            let diagnostics = diagnostics.borrow();
                            assert_eq!(
                                diagnostics
                                    .iter()
                                    .map(|diagnostic| diagnostic.get_message())
                                    .collect::<Vec<_>>(),
                                expected,
                            );
                            assert!(diagnostics.iter().all(|diagnostic| std::ptr::addr_eq(
                                diagnostic.get_expression(),
                                &expression as &dyn Expression,
                            )));
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Full, short, or overlong scalar dictionary roots select maps, arrays, and nested arrays under filters and nullable sources.
    /// Guarantees: Constant-root caching matches materialized selectors for results and diagnostics, including failed conversions, rejected paths, and no-ops; successful scalar writes broadcast.
    #[test]
    fn constant_dictionary_roots_match_materialized_accessors() {
        let root_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let suffix_expression = NullScalarExpression::new(QueryLocation::new_fake());
        for rows in [1_usize, 3, 16] {
            let mut full = (0..rows as u32).collect::<RoaringBitmap>();
            full.insert(u32::MAX);
            let sparse = RoaringBitmap::from_iter([0, 2, 7, u32::MAX]);
            let empty = RoaringBitmap::new();
            for kind in ["map", "array", "nested"] {
                let make_value = |value| match kind {
                    "map" => map_value(ValueOrRef::Integer(value)),
                    "array" => array_value(vec![ValueOrRef::Integer(value)]),
                    "nested" => map_value(array_value(vec![ValueOrRef::Integer(value)])),
                    _ => unreachable!(),
                };
                for scalar_source in [false, true] {
                    let source = if scalar_source {
                        Dictionary::new_scalar(DictionaryKeyType::Int8, rows, make_value(0))
                    } else {
                        Dictionary::new(
                            Int8Array::from(
                                (0..rows)
                                    .map(|row| (row % 5 != 4).then_some((row % 2) as i8))
                                    .collect::<Vec<_>>(),
                            )
                            .into(),
                            vec![make_value(0), make_value(1)].into(),
                        )
                        .unwrap()
                    };
                    for selector_rows in [rows - 1, rows, rows + 1] {
                        for selector_kind in ["valid", "wrong", "invalid", "null"] {
                            let valid = if kind == "array" {
                                ValueOrRef::Integer(0)
                            } else {
                                ValueOrRef::String(StringValueOrRef::new_ref("x"))
                            };
                            let stored: DictionaryValueArray<'_> = match selector_kind {
                                "valid" => vec![valid].into(),
                                "wrong" => vec![if kind == "array" {
                                    ValueOrRef::String(StringValueOrRef::new_ref("x"))
                                } else {
                                    ValueOrRef::Integer(0)
                                }]
                                .into(),
                                _ => UInt64Array::from(vec![u64::MAX]).into(),
                            };
                            let index = (selector_kind != "null").then_some(0_i8);
                            let scalar = Dictionary::new(
                                DictionaryKeyArray::SingleValue {
                                    data_type: DictionaryKeyType::Int8,
                                    length: selector_rows,
                                    value_index: index.map(|index| index as usize),
                                },
                                stored.clone(),
                            )
                            .unwrap();
                            let materialized = Dictionary::new(
                                Int8Array::from(vec![index; selector_rows]).into(),
                                stored,
                            )
                            .unwrap();
                            for dictionary_suffix in [false, true] {
                                if kind != "nested" && dictionary_suffix {
                                    continue;
                                }
                                for replacement_kind in ["changed", "same", "invalid"] {
                                    let replacement =
                                        if replacement_kind == "invalid" {
                                            Dictionary::new(
                                                DictionaryKeyArray::SingleValue {
                                                    data_type: DictionaryKeyType::Int8,
                                                    length: rows,
                                                    value_index: Some(0),
                                                },
                                                TimestampSecondArray::from(vec![i64::MAX]).into(),
                                            )
                                            .unwrap()
                                        } else {
                                            Dictionary::new_scalar(
                                                DictionaryKeyType::Int8,
                                                rows,
                                                ValueOrRef::Integer(
                                                    if replacement_kind == "same" { 0 } else { 7 },
                                                ),
                                            )
                                        };
                                    for filter in [None, Some(&full), Some(&sparse), Some(&empty)] {
                                        for level in [
                                            ColumnarEngineDiagnosticLevel::Warn,
                                            ColumnarEngineDiagnosticLevel::Error,
                                        ] {
                                            let evaluate = |selector| {
                                                let diagnostics = RefCell::new(vec![]);
                                                let receiver =
                                                    ColumnarEngineDiagnosticReceiverImpl::new(
                                                        level,
                                                        &diagnostics,
                                                    );
                                                let mut path =
                                                    vec![ColumnarEngineSelectionPath::Dictionary {
                                                        expression: &root_expression,
                                                        value: selector,
                                                    }];
                                                if kind == "nested" {
                                                    path.push(if dictionary_suffix {
                                                        ColumnarEngineSelectionPath::Dictionary {
                                                            expression: &suffix_expression,
                                                            value: Dictionary::new_scalar(
                                                                DictionaryKeyType::Int8,
                                                                rows,
                                                                ValueOrRef::Integer(0),
                                                            ),
                                                        }
                                                    } else {
                                                        ColumnarEngineSelectionPath::Index {
                                                            expression: &suffix_expression,
                                                            value: 0,
                                                        }
                                                    });
                                                }
                                                let output = source.clone().with_values_and_path(
                                                    &receiver,
                                                    filter,
                                                    &path,
                                                    &replacement,
                                                );
                                                let mut warnings = diagnostics
                                                    .into_inner()
                                                    .into_iter()
                                                    .map(|diagnostic| {
                                                        let root = std::ptr::addr_eq(
                                                            diagnostic.get_expression(),
                                                            &root_expression as &dyn Expression,
                                                        );
                                                        assert!(
                                                            root || std::ptr::addr_eq(
                                                                diagnostic.get_expression(),
                                                                &suffix_expression
                                                                    as &dyn Expression
                                                            )
                                                        );
                                                        (diagnostic.get_message().to_owned(), root)
                                                    })
                                                    .collect::<Vec<_>>();
                                                warnings.sort();
                                                (output, warnings)
                                            };
                                            let (actual, warnings) = evaluate(scalar.clone());
                                            let (expected, expected_warnings) =
                                                evaluate(materialized.clone());
                                            assert_eq!(actual.len(), rows);
                                            assert_eq!(
                                                actual.keys().data_type(),
                                                DictionaryKeyType::Int8
                                            );
                                            for row in 0..rows {
                                                assert_eq!(
                                                    actual.get_value(row),
                                                    expected.get_value(row),
                                                    "{kind} {selector_kind} {selector_rows} row {row}"
                                                );
                                            }
                                            assert_eq!(
                                                warnings, expected_warnings,
                                                "{kind} {selector_kind} {selector_rows}"
                                            );
                                            if scalar_source
                                                && selector_kind == "valid"
                                                && selector_rows >= rows
                                                && filter.is_none()
                                                && replacement_kind == "changed"
                                            {
                                                assert!(matches!(
                                                    actual.keys(),
                                                    DictionaryKeyArray::SingleValue {
                                                        value_index: Some(0),
                                                        ..
                                                    }
                                                ));
                                                assert_eq!(actual.values().len(), 1);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Nonempty filters perform no-ops, reuse existing values, or insert new values into shared interned tables.
    /// Guarantees: Both kernels clone only for new entries and preserve source values, nulls, key types, and unselected rows.
    #[test]
    fn nonempty_update_filters_preserve_shared_value_allocations() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let values: DictionaryValueArray<'_> = (0..3)
            .map(|value| map_value(ValueOrRef::Integer(value)))
            .collect::<ValueOrRefSet<'_>>()
            .into();
        let filter = RoaringBitmap::from_iter([0, 1, u32::MAX]);
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for source in [
            Dictionary::new(
                Int8Array::from(
                    (0..16)
                        .map(|row| (row % 4 != 3).then_some((row % 4) as i8))
                        .collect::<Vec<_>>(),
                )
                .into(),
                values.clone(),
            )
            .unwrap(),
            Dictionary::new_unique_values(DictionaryKeyType::Int8, values),
        ] {
            for nested in [false, true] {
                for new_entry in [false, true] {
                    let target = if new_entry {
                        9
                    } else if nested {
                        0
                    } else {
                        2
                    };
                    let replacement = Dictionary::new_scalar(
                        DictionaryKeyType::Int8,
                        source.len(),
                        if nested {
                            ValueOrRef::Integer(target)
                        } else {
                            map_value(ValueOrRef::Integer(target))
                        },
                    );
                    let output = if nested {
                        source.clone().with_values_and_path(
                            &receiver,
                            Some(&filter),
                            &path,
                            &replacement,
                        )
                    } else {
                        source.clone().with_values(
                            &receiver.bind(&expression),
                            Some(&filter),
                            &replacement,
                        )
                    };
                    assert_eq!(output.len(), source.len());
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    for row in 0..source.len() {
                        let expected = if row < 2 {
                            map_value(ValueOrRef::Integer(target))
                        } else {
                            source.get_value(row).unwrap()
                        };
                        assert_eq!(output.get_value(row), Ok(expected));
                    }
                    for row in 0..2 {
                        assert_eq!(
                            source.get_value(row),
                            Ok(map_value(ValueOrRef::Integer(row as i64))),
                        );
                    }
                    let (DictionaryValueArray::Set(original), DictionaryValueArray::Set(updated)) =
                        (source.values(), output.values())
                    else {
                        panic!("expected interned values");
                    };
                    assert_eq!(Rc::ptr_eq(original, updated), !new_entry);
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Empty filters target shared interned values through primitive, Boolean, and full-length implicit keys.
    /// Guarantees: Both kernels preserve the value-set allocation without evaluating unreachable selectors or replacements.
    #[test]
    fn empty_update_filters_preserve_shared_value_allocations() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::new();
        let values: DictionaryValueArray<'_> = [
            map_value(ValueOrRef::Integer(10)),
            map_value(ValueOrRef::Integer(20)),
        ]
        .into_iter()
        .collect::<ValueOrRefSet<'_>>()
        .into();
        let invalid = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            UInt64Array::from(vec![u64::MAX; 3]).into(),
        );
        for source in [
            Dictionary::new(
                Int8Array::from(vec![Some(1), None, Some(0)]).into(),
                values.clone(),
            )
            .unwrap(),
            Dictionary::new(
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![Some(true), None, Some(false)]),
                },
                values.clone(),
            )
            .unwrap(),
            Dictionary::new_unique_values(DictionaryKeyType::Int8, values),
        ] {
            for nested in [false, true] {
                let output = if nested {
                    source.clone().with_values_and_path(
                        &receiver,
                        Some(&filter),
                        &[ColumnarEngineSelectionPath::Dictionary {
                            expression: &expression,
                            value: invalid.clone(),
                        }],
                        &invalid,
                    )
                } else {
                    source
                        .clone()
                        .with_values(&receiver.bind(&expression), Some(&filter), &invalid)
                };
                assert_eq!(output, source);
                let (DictionaryValueArray::Set(original), DictionaryValueArray::Set(output)) =
                    (source.values(), output.values())
                else {
                    panic!("expected interned values");
                };
                assert!(std::rc::Rc::ptr_eq(original, output));
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: An empty path accompanies an empty filter and reusable interned source values.
    /// Guarantees: The shared-set fast return cannot bypass the non-empty path requirement.
    #[test]
    #[should_panic(expected = "!path.is_empty()")]
    fn empty_update_filters_reject_empty_paths() {
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            [ValueOrRef::Integer(10), ValueOrRef::Integer(20)]
                .into_iter()
                .collect::<ValueOrRefSet<'_>>()
                .into(),
        );
        source
            .clone()
            .with_values_and_path(&receiver, Some(&RoaringBitmap::new()), &[], &source);
    }

    /// Scenario: Empty filters target empty, null, scalar, nullable, or prefix-limited sources, including a synthetic index beyond its key type.
    /// Guarantees: Vec and Set storage retain normalization, remapping, and prefix trimming while reclaiming unused slots before materialization.
    #[test]
    fn empty_update_filters_preserve_normalization_and_reclaim_slots() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::new();
        let null = Dictionary::new_null(DictionaryKeyType::Int8, 3);
        for (source, expected) in [
            (
                Dictionary::new(Int8Array::from(vec![None; 3]).into(), vec![].into()).unwrap(),
                null.clone(),
            ),
            (
                Dictionary::new(
                    Int8Array::from(vec![0; 3]).into(),
                    vec![ValueOrRef::Integer(10)].into(),
                )
                .unwrap(),
                Dictionary::new_scalar(DictionaryKeyType::Int8, 3, ValueOrRef::Integer(10)),
            ),
            (
                Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 3,
                        value_index: Some(128),
                    },
                    (0..=128)
                        .map(ValueOrRef::Integer)
                        .collect::<Vec<_>>()
                        .into(),
                )
                .unwrap(),
                Dictionary::new_scalar(DictionaryKeyType::Int8, 3, ValueOrRef::Integer(128)),
            ),
            (
                Dictionary::new(
                    Int8Array::from(Vec::<i8>::new()).into(),
                    vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                )
                .unwrap(),
                Dictionary::new_null(DictionaryKeyType::Int8, 0),
            ),
            (
                Dictionary::new(
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 2),
                    vec![
                        ValueOrRef::Integer(10),
                        ValueOrRef::Integer(20),
                        ValueOrRef::Integer(30),
                    ]
                    .into(),
                )
                .unwrap(),
                Dictionary::new_unique_values(
                    DictionaryKeyType::Int8,
                    vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                ),
            ),
            (
                Dictionary::new(
                    Int8Array::from(vec![0, 1, 2]).into(),
                    vec![
                        ValueOrRef::Integer(10),
                        ValueOrRef::Null,
                        ValueOrRef::Integer(20),
                    ]
                    .into(),
                )
                .unwrap(),
                Dictionary::new(
                    Int8Array::from(vec![Some(0), None, Some(1)]).into(),
                    vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                )
                .unwrap(),
            ),
        ] {
            for set_values in [false, true] {
                let source = if set_values {
                    Dictionary::new(
                        source.keys().clone(),
                        (0..source.values().len())
                            .map(|index| source.values().get_value_at(index).unwrap())
                            .collect::<ValueOrRefSet<'_>>()
                            .into(),
                    )
                    .unwrap()
                } else {
                    source.clone()
                };
                for nested in [false, true] {
                    let output = if nested {
                        source.clone().with_values_and_path(
                            &receiver,
                            Some(&filter),
                            &[ColumnarEngineSelectionPath::Key {
                                expression: &expression,
                                value: StringValueOrRef::new_ref("unused"),
                            }],
                            &null,
                        )
                    } else {
                        source.clone().with_values(
                            &receiver.bind(&expression),
                            Some(&filter),
                            &null,
                        )
                    };
                    assert_eq!(output.len(), expected.len());
                    assert_eq!(output.keys().data_type(), expected.keys().data_type());
                    for row in 0..output.len() {
                        assert_eq!(output.get_value(row), expected.get_value(row));
                    }
                    assert_eq!(output, expected);
                    assert!(diagnostics.borrow().is_empty());
                }
            }
        }
    }

    /// Scenario: Whole-column scalar replacements use a different key type, extra rows, and valid, null, or unconvertible values.
    /// Guarantees: Source key types and row counts survive, failures become null and warn once, and empty sources never warn.
    #[test]
    fn value_updates_normalize_scalar_replacements() {
        for key_type in [
            DictionaryKeyType::Int8,
            DictionaryKeyType::Int16,
            DictionaryKeyType::Int32,
            DictionaryKeyType::Int64,
            DictionaryKeyType::UInt8,
            DictionaryKeyType::UInt16,
            DictionaryKeyType::UInt32,
            DictionaryKeyType::UInt64,
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                for rows in [0, 3] {
                    for value_index in [None, Some(0), Some(1)] {
                        let expression = NullScalarExpression::new(QueryLocation::new_fake());
                        let diagnostics = RefCell::new(vec![]);
                        let receiver =
                            ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                        let replacement = Dictionary::new(
                            DictionaryKeyArray::SingleValue {
                                data_type: DictionaryKeyType::UInt64,
                                length: 5,
                                value_index,
                            },
                            UInt64Array::from(vec![u64::MAX, 7, u64::MAX]).into(),
                        )
                        .unwrap();
                        let output = Dictionary::new_null(key_type.clone(), rows).with_values(
                            &receiver.bind(&expression),
                            None,
                            &replacement,
                        );
                        assert_eq!(output.keys().data_type(), key_type);
                        assert_eq!(output.len(), rows);
                        if rows > 0 && value_index == Some(1) {
                            assert_eq!(output.get_value(0), Ok(ValueOrRef::Integer(7)));
                            assert!(matches!(
                                output.keys(),
                                DictionaryKeyArray::SingleValue {
                                    value_index: Some(0),
                                    ..
                                }
                            ));
                        } else {
                            assert!(output.is_null_variant());
                        }
                        let diagnostics = diagnostics.borrow();
                        let has_failure = rows > 0
                            && value_index == Some(0)
                            && level == ColumnarEngineDiagnosticLevel::Warn;
                        assert_eq!(diagnostics.len(), usize::from(has_failure));
                        if has_failure {
                            assert_eq!(
                                diagnostics[0].get_message(),
                                "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                            );
                            assert!(std::ptr::addr_eq(
                                diagnostics[0].get_expression(),
                                &expression as &dyn Expression,
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Source and replacement Arrow tables contain repeated references and unreferenced conversion failures.
    /// Guarantees: Failures become null and enabled warnings count distinct referenced entries, excluding filtered replacements.
    #[test]
    fn value_updates_track_referenced_conversion_failures() {
        for (source_values, replacement_values, message) in [
            (
                DictionaryValueArray::from(UInt64Array::from(vec![
                    u64::MAX,
                    5,
                    u64::MAX,
                    u64::MAX,
                ])),
                DictionaryValueArray::from(UInt64Array::from(vec![u64::MAX; 3])),
                "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                DictionaryValueArray::from(TimestampSecondArray::from(vec![
                    i64::MAX,
                    5,
                    i64::MAX,
                    i64::MAX,
                ])),
                DictionaryValueArray::from(TimestampSecondArray::from(vec![i64::MAX; 3])),
                "Encountered 2 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let source = Dictionary::new(
                    Int8Array::from(vec![Some(0), Some(0), Some(1), Some(1), Some(2), None]).into(),
                    source_values.clone(),
                )
                .unwrap();
                let unchanged = source.get_value(3).unwrap();
                let replacements = Dictionary::new(
                    Int8Array::from(vec![Some(0), Some(0), Some(1), Some(2), None, Some(0)]).into(),
                    replacement_values.clone(),
                )
                .unwrap();
                let output = source.with_values(
                    &receiver.bind(&expression),
                    Some(&RoaringBitmap::from_iter([0, 1, 2, 4, 5])),
                    &replacements,
                );
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(
                    (0..output.len())
                        .map(|row| output.get_value(row).unwrap())
                        .collect::<Vec<_>>(),
                    vec![
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                        unchanged,
                        ValueOrRef::Null,
                        ValueOrRef::Null,
                    ],
                );
                let diagnostics = diagnostics.borrow();
                assert_eq!(
                    diagnostics.len(),
                    if level == ColumnarEngineDiagnosticLevel::Warn {
                        2
                    } else {
                        0
                    },
                );
                for diagnostic in diagnostics.iter() {
                    assert_eq!(diagnostic.get_message(), message);
                    assert!(std::ptr::addr_eq(
                        diagnostic.get_expression(),
                        &expression as &dyn Expression,
                    ));
                }
            }
        }
    }

    /// Scenario: Implicit sources retain unused Arrow suffixes, and scalar replacements have fewer rows than the source.
    /// Guarantees: Unused failures do not warn or occupy output indexes, and missing replacements become null without extending rows.
    #[test]
    fn value_updates_respect_implicit_prefixes_and_missing_replacements() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new(
            DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 2),
            UInt64Array::from(vec![5, 6, u64::MAX]).into(),
        )
        .unwrap();
        let replacements = Dictionary::new_unique_values(
            DictionaryKeyType::UInt16,
            UInt64Array::from(vec![7, u64::MAX]).into(),
        );
        let output = source.with_values(
            &receiver.bind(&expression),
            Some(&RoaringBitmap::from_iter([0])),
            &replacements,
        );
        assert_eq!(output.len(), 2);
        assert_eq!(output.get_value_index(0), Some(2));
        assert_eq!(output.get_value(0), Ok(ValueOrRef::Integer(7)));
        assert_eq!(output.get_value(1), Ok(ValueOrRef::Integer(6)));

        let output = Dictionary::new_null(DictionaryKeyType::Int8, 3).with_values(
            &receiver.bind(&expression),
            None,
            &Dictionary::new_scalar(DictionaryKeyType::Int16, 1, ValueOrRef::Integer(7)),
        );
        assert_eq!(output.len(), 3);
        assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
        assert_eq!(output.get_value(0), Ok(ValueOrRef::Integer(7)));
        assert_eq!(output.get_value(1), Ok(ValueOrRef::Null));
        assert_eq!(output.get_value(2), Ok(ValueOrRef::Null));
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Int8 and UInt8 sources at capacity receive one-row or full indexed replacements, directly or through a nested path.
    /// Guarantees: Dead source slots do not cause data loss, shared inputs remain unchanged, and both value-table representations preserve the destination key type.
    #[test]
    fn mutation_updates_compact_live_values_at_key_capacity() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let single = RoaringBitmap::from_iter([0]);
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for (key_type, capacity) in [
            (DictionaryKeyType::Int8, 128),
            (DictionaryKeyType::UInt8, 256),
        ] {
            for nested in [false, true] {
                let wrap = |value| {
                    if nested {
                        map_value(ValueOrRef::Integer(value))
                    } else {
                        ValueOrRef::Integer(value)
                    }
                };
                let source_values = (0..capacity)
                    .map(|index| wrap(index as i64))
                    .collect::<Vec<_>>();
                for values in [
                    DictionaryValueArray::from(source_values.clone()),
                    source_values
                        .into_iter()
                        .collect::<ValueOrRefSet<'_>>()
                        .into(),
                ] {
                    let source = Dictionary::new_unique_values(key_type.clone(), values);
                    let replacement = Dictionary::new_unique_values(
                        DictionaryKeyType::Int16,
                        (capacity..capacity * 2)
                            .map(|index| ValueOrRef::Integer(index as i64))
                            .collect::<Vec<_>>()
                            .into(),
                    );
                    for filter in [Some(&single), None] {
                        let output = if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                filter,
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                filter,
                                &replacement,
                            )
                        };
                        assert_eq!(output.len(), capacity);
                        assert_eq!(output.keys().data_type(), key_type);
                        assert_eq!(output.values().len(), capacity);
                        for row in 0..capacity {
                            let expected = if filter.is_none() || row == 0 {
                                capacity + row
                            } else {
                                row
                            };
                            assert_eq!(output.get_value(row), Ok(wrap(expected as i64)));
                            assert_eq!(source.get_value(row), Ok(wrap(row as i64)));
                        }
                        assert!(diagnostics.borrow().is_empty());
                    }
                }
            }
        }
    }

    /// Scenario: Int8 and UInt8 mutations add two repeated new values while all or all but one original value remain live.
    /// Guarantees: Reclaimed capacity admits representable replacements, only remaining overflows become null, and unselected values retain their indexes.
    #[test]
    fn mutation_updates_report_true_key_overflows_per_row() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for (key_type, capacity) in [
            (DictionaryKeyType::Int8, 128),
            (DictionaryKeyType::UInt8, 256),
        ] {
            for live in [capacity - 1, capacity] {
                let indexes = (0..live).chain([0, 0, 0, 0]).collect::<Vec<_>>();
                let keys: DictionaryKeyArray = match key_type {
                    DictionaryKeyType::Int8 => Int8Array::from(
                        indexes.iter().map(|index| *index as i8).collect::<Vec<_>>(),
                    )
                    .into(),
                    DictionaryKeyType::UInt8 => UInt8Array::from(
                        indexes.iter().map(|index| *index as u8).collect::<Vec<_>>(),
                    )
                    .into(),
                    _ => unreachable!(),
                };
                for nested in [false, true] {
                    let wrap = |value| {
                        if nested {
                            map_value(ValueOrRef::Integer(value))
                        } else {
                            ValueOrRef::Integer(value)
                        }
                    };
                    let source = Dictionary::new(
                        keys.clone(),
                        (0..capacity)
                            .map(|index| wrap(index as i64))
                            .collect::<Vec<_>>()
                            .into(),
                    )
                    .unwrap();
                    let replacement = Dictionary::new(
                        Int8Array::from(
                            (0..source.len())
                                .map(|row| (row.saturating_sub(live) % 2) as i8)
                                .collect::<Vec<_>>(),
                        )
                        .into(),
                        vec![
                            ValueOrRef::Integer(capacity as i64),
                            ValueOrRef::Integer(capacity as i64 + 1),
                        ]
                        .into(),
                    )
                    .unwrap();
                    let filter =
                        RoaringBitmap::from_iter((live..source.len()).map(|row| row as u32));
                    for level in [
                        ColumnarEngineDiagnosticLevel::Warn,
                        ColumnarEngineDiagnosticLevel::Error,
                    ] {
                        let diagnostics = RefCell::new(vec![]);
                        let receiver =
                            ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                        let output = if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                Some(&filter),
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                Some(&filter),
                                &replacement,
                            )
                        };
                        assert_eq!(output.len(), source.len());
                        assert_eq!(output.keys().data_type(), key_type);
                        assert_eq!(output.values().len(), capacity);
                        for row in 0..live {
                            assert_eq!(output.get_value(row), Ok(wrap(row as i64)));
                            assert_eq!(output.get_value_index(row), Some(row));
                        }
                        for row in live..source.len() {
                            let expected = if live < capacity && (row - live) % 2 == 0 {
                                wrap(capacity as i64)
                            } else {
                                ValueOrRef::Null
                            };
                            assert_eq!(output.get_value(row), Ok(expected));
                            assert_eq!(source.get_value(row), Ok(wrap(0)));
                        }
                        let diagnostics = diagnostics.borrow();
                        assert_eq!(
                            diagnostics.len(),
                            usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                        );
                        if level == ColumnarEngineDiagnosticLevel::Warn {
                            assert_eq!(
                                diagnostics[0].get_message(),
                                format!(
                                    "Encountered {} value(s) which could not be stored due to key overflow",
                                    if live < capacity { 2 } else { 4 },
                                ),
                            );
                            assert!(std::ptr::addr_eq(
                                diagnostics[0].get_expression(),
                                &expression as &dyn Expression,
                            ));
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Narrow synthetic scalars reference a slot beyond native capacity while prefix writes leave one more live value than fits.
    /// Guarantees: Root and nested writes preserve every untouched row, reject only the final replacement, and retain key types and warning levels.
    #[test]
    fn overflowing_updates_prioritize_untouched_scalar_rows() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let path = [ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        }];
        for (key_type, capacity) in [
            (DictionaryKeyType::Int8, 128),
            (DictionaryKeyType::UInt8, 256),
        ] {
            let rows = capacity * 8;
            let filter = (0..capacity)
                .map(|row| u32::try_from(row).unwrap())
                .chain([u32::MAX])
                .collect::<RoaringBitmap>();
            let replacement = Dictionary::new_unique_values(
                DictionaryKeyType::Int16,
                (0..capacity)
                    .map(|value| ValueOrRef::Integer(value as i64))
                    .collect::<Vec<_>>()
                    .into(),
            );
            for nested in [false, true] {
                let wrap = |value| {
                    let value = ValueOrRef::Integer(value as i64);
                    if nested { map_value(value) } else { value }
                };
                for interned in [false, true] {
                    let values = (0..=capacity).map(wrap).collect::<Vec<_>>();
                    let values = if interned {
                        values.into_iter().collect::<ValueOrRefSet<'_>>().into()
                    } else {
                        DictionaryValueArray::from(values)
                    };
                    let source = Dictionary::new(
                        DictionaryKeyArray::SingleValue {
                            data_type: key_type.clone(),
                            length: rows,
                            value_index: Some(capacity),
                        },
                        values,
                    )
                    .unwrap();
                    for level in [
                        ColumnarEngineDiagnosticLevel::Warn,
                        ColumnarEngineDiagnosticLevel::Error,
                    ] {
                        let diagnostics = RefCell::new(vec![]);
                        let receiver =
                            ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                        let output = if nested {
                            source.clone().with_values_and_path(
                                &receiver,
                                Some(&filter),
                                &path,
                                &replacement,
                            )
                        } else {
                            source.clone().with_values(
                                &receiver.bind(&expression),
                                Some(&filter),
                                &replacement,
                            )
                        };
                        assert_eq!(output.len(), rows);
                        assert_eq!(output.keys().data_type(), key_type);
                        assert_eq!(output.values().len(), capacity);
                        for row in 0..rows {
                            let expected = if row < capacity - 1 {
                                wrap(row)
                            } else if row == capacity - 1 {
                                ValueOrRef::Null
                            } else {
                                wrap(capacity)
                            };
                            assert_eq!(output.get_value(row), Ok(expected), "row {row}");
                            assert_eq!(source.get_value(row), Ok(wrap(capacity)));
                        }
                        let diagnostics = diagnostics.borrow();
                        assert_eq!(
                            diagnostics.len(),
                            usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                        );
                        if let Some(diagnostic) = diagnostics.first() {
                            assert_eq!(
                                diagnostic.get_message(),
                                "Encountered 1 value(s) which could not be stored due to key overflow",
                            );
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Interleaved indexed replacements reuse an untouched high scalar value, repeat a rejected map three times, and skip null replacement keys.
    /// Guarantees: Priority is per distinct value, warnings count rejected rows, accepted indexes match retained payloads, and rejected maps are released.
    #[test]
    fn overflowing_updates_prioritize_shared_values_and_release_rejections() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let values = (0..=128)
            .map(|value| map_value(ValueOrRef::Integer(value)))
            .collect::<Vec<_>>();
        let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &values[127] else {
            panic!("fixture must own its map");
        };
        let rejected = Rc::downgrade(map);
        let source = Dictionary::new(
            DictionaryKeyArray::SingleValue {
                data_type: DictionaryKeyType::Int8,
                length: 1_024,
                value_index: Some(128),
            },
            values.into(),
        )
        .unwrap();
        let replacement = Dictionary::new(
            Int16Array::from(
                (0_i16..128)
                    .chain([127, 127, 128])
                    .flat_map(|index| [Some(index), None])
                    .collect::<Vec<_>>(),
            )
            .into(),
            (0..=128)
                .map(|value| map_value(ValueOrRef::Integer(value)))
                .collect::<Vec<_>>()
                .into(),
        )
        .unwrap();
        let output = source.with_values(
            &receiver.bind(&expression),
            Some(&RoaringBitmap::from_iter((0_u32..131).map(|row| row * 2))),
            &replacement,
        );
        assert_eq!(output.len(), 1_024);
        assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
        assert_eq!(output.values().len(), 128);
        for row in 0..1_024 {
            let expected = if row % 2 == 0 && row / 2 < 127 {
                map_value(ValueOrRef::Integer((row / 2) as i64))
            } else if row % 2 == 0 && row / 2 < 130 {
                ValueOrRef::Null
            } else {
                map_value(ValueOrRef::Integer(128))
            };
            assert_eq!(output.get_value(row), Ok(expected), "row {row}");
        }
        assert!(rejected.upgrade().is_none());
        let diagnostics = diagnostics.borrow();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].get_message(),
            "Encountered 3 value(s) which could not be stored due to key overflow",
        );
    }

    /// Scenario: Int8 and UInt8 replacements append indexes at and beyond their limits while most original slots are unused.
    /// Guarantees: Stable live-value compaction preserves repeated replacements and unselected rows without false overflow warnings.
    #[test]
    fn value_updates_compact_unused_slots() {
        for (key_type, max_index) in [
            (DictionaryKeyType::Int8, i8::MAX as usize),
            (DictionaryKeyType::UInt8, u8::MAX as usize),
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let source = Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: key_type.clone(),
                        length: 5,
                        value_index: Some(0),
                    },
                    (0..max_index)
                        .map(|value| ValueOrRef::Integer(value as i64))
                        .collect::<Vec<_>>()
                        .into(),
                )
                .unwrap();
                let replacements = Dictionary::new(
                    Int16Array::from(vec![Some(0), Some(1), Some(1), Some(2), None]).into(),
                    vec![
                        ValueOrRef::Integer(max_index as i64),
                        ValueOrRef::Integer(max_index as i64 + 1),
                        ValueOrRef::Integer(7),
                    ]
                    .into(),
                )
                .unwrap();
                let output = source.with_values(
                    &receiver.bind(&expression),
                    Some(&RoaringBitmap::from_iter([0, 1, 2, 4])),
                    &replacements,
                );
                assert_eq!(output.keys().data_type(), key_type);
                assert_eq!(
                    output.get_value(0),
                    Ok(ValueOrRef::Integer(max_index as i64)),
                );
                assert_eq!(
                    output.get_value(1),
                    Ok(ValueOrRef::Integer(max_index as i64 + 1)),
                );
                assert_eq!(
                    output.get_value(2),
                    Ok(ValueOrRef::Integer(max_index as i64 + 1)),
                );
                assert_eq!(output.get_value(3), Ok(ValueOrRef::Integer(0)));
                assert_eq!(output.get_value(4), Ok(ValueOrRef::Null));
                assert!(diagnostics.borrow().is_empty());
            }
        }
    }

    /// Scenario: A scalar map is updated through a constant nested array path with scalar or unconvertible replacements.
    /// Guarantees: Broadcasts keep implicit keys, preserve source sharing, and report a failed replacement only once when warnings are enabled.
    #[test]
    fn path_updates_broadcast_canonical_scalars() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let rows = 512;
        let original = map_value(array_value(vec![
            ValueOrRef::Integer(1),
            ValueOrRef::Integer(2),
        ]));
        let path = [
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("x"),
            },
            ColumnarEngineSelectionPath::Index {
                expression: &expression,
                value: -1,
            },
        ];
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            for invalid in [false, true] {
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let source =
                    Dictionary::new_scalar(DictionaryKeyType::Int8, rows, original.clone());
                let replacement = Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int16,
                        length: rows + 1,
                        value_index: Some(0),
                    },
                    UInt64Array::from(vec![if invalid { u64::MAX } else { 7 }]).into(),
                )
                .unwrap();
                let output =
                    source
                        .clone()
                        .with_values_and_path(&receiver, None, &path, &replacement);
                assert!(matches!(
                    output.keys(),
                    DictionaryKeyArray::SingleValue { .. }
                ));
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(output.len(), rows);
                let expected = map_value(array_value(vec![
                    ValueOrRef::Integer(1),
                    if invalid {
                        ValueOrRef::Null
                    } else {
                        ValueOrRef::Integer(7)
                    },
                ]));
                for row in 0..rows {
                    assert_eq!(output.get_value(row), Ok(expected.clone()));
                    assert_eq!(source.get_value(row), Ok(original.clone()));
                }
                let diagnostics = diagnostics.borrow();
                assert_eq!(
                    diagnostics.len(),
                    usize::from(invalid && level == ColumnarEngineDiagnosticLevel::Warn),
                );
                if !diagnostics.is_empty() {
                    assert_eq!(
                        diagnostics[0].get_message(),
                        "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                    );
                    assert!(std::ptr::addr_eq(
                        diagnostics[0].get_expression(),
                        &expression as &dyn Expression,
                    ));
                }
            }
        }
    }

    /// Scenario: Scalar and indexed sources normalize to null while selectors and replacements can fail conversion.
    /// Guarantees: Source failures warn once, null outputs remain implicit, and unreachable update inputs stay silent.
    #[test]
    fn path_updates_broadcast_null_sources_without_reading_replacements() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        for invalid in [false, true] {
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let scalar = |value| {
                Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 512,
                        value_index: Some(0),
                    },
                    UInt64Array::from(vec![value]).into(),
                )
                .unwrap()
            };
            let source = scalar(invalid.then_some(u64::MAX));
            let replacement = scalar(Some(u64::MAX));
            for source in [
                source.clone(),
                Dictionary::new(
                    Int8Array::from(vec![0; 512]).into(),
                    source.values().clone(),
                )
                .unwrap(),
            ] {
                for dynamic in [false, true] {
                    let path = if dynamic {
                        ColumnarEngineSelectionPath::Dictionary {
                            expression: &expression,
                            value: replacement.clone(),
                        }
                    } else {
                        ColumnarEngineSelectionPath::Key {
                            expression: &expression,
                            value: StringValueOrRef::new_ref("x"),
                        }
                    };
                    let output =
                        source
                            .clone()
                            .with_values_and_path(&receiver, None, &[path], &replacement);
                    assert_eq!(output.len(), 512);
                    assert!(output.is_null_variant());
                    assert_eq!(output.get_value(511), Ok(ValueOrRef::Null));
                    let mut diagnostics = diagnostics.borrow_mut();
                    assert_eq!(diagnostics.len(), usize::from(invalid));
                    if invalid {
                        assert_eq!(
                            diagnostics[0].get_message(),
                            "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                        );
                    }
                    diagnostics.clear();
                }
            }
        }
    }

    /// Scenario: Scalar replacements have fewer rows than the source or apply only to a filtered subset.
    /// Guarantees: Short replacements delete missing map values, while filters preserve every unselected row instead of broadcasting.
    #[test]
    fn path_updates_bound_scalar_broadcasts_to_selected_rows() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let filter = RoaringBitmap::from_iter([1, 3]);
        let original = map_value(ValueOrRef::Integer(0));
        for (replacement_rows, filter) in [(2, None), (4, Some(&filter))] {
            let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 4, original.clone())
                .with_values_and_path(
                    &receiver,
                    filter,
                    &[ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    }],
                    &Dictionary::new_scalar(
                        DictionaryKeyType::Int8,
                        replacement_rows,
                        ValueOrRef::Integer(7),
                    ),
                );
            assert_eq!(output.len(), 4);
            for row in 0..4 {
                let expected = if filter.is_some_and(|filter| !filter.contains(row as u32)) {
                    original.clone()
                } else if row >= replacement_rows {
                    ValueOrRef::Map([].into())
                } else {
                    map_value(ValueOrRef::Integer(7))
                };
                assert_eq!(output.get_value(row), Ok(expected));
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Synthetic null sources retain unreferenced invalid values and use invalid selectors and replacements.
    /// Guarantees: Null rows remain implicit and produce no warnings because no update input is reachable.
    #[test]
    fn path_updates_skip_inputs_for_synthetic_nulls() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        for rows in [0, 512] {
            let invalid = Dictionary::new(
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length: rows,
                    value_index: Some(0),
                },
                UInt64Array::from(vec![u64::MAX]).into(),
            )
            .unwrap();
            let output = Dictionary::new(
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length: rows,
                    value_index: None,
                },
                UInt64Array::from(vec![u64::MAX]).into(),
            )
            .unwrap()
            .with_values_and_path(
                &receiver,
                None,
                &[ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: invalid.clone(),
                }],
                &invalid,
            );
            assert_eq!(output.len(), rows);
            assert!(output.is_null_variant());
            assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
            for row in 0..rows {
                assert_eq!(output.get_value(row), Ok(ValueOrRef::Null));
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Repeated map values use primitive, scalar, implicit, and Boolean keys with distinct replacements and a row filter.
    /// Guarantees: Caching respects each replacement, unselected rows and nulls survive, and all key representations agree.
    #[test]
    fn path_updates_preserve_rows_and_row_dependent_replacements() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let original = map_value(ValueOrRef::Integer(0));
        let sources = [
            Dictionary::new(
                Int8Array::from(vec![Some(0), Some(0), None, Some(0)]).into(),
                vec![original.clone()].into(),
            )
            .unwrap(),
            Dictionary::new_scalar(DictionaryKeyType::Int8, 4, original.clone()),
            Dictionary::new_unique_values(
                DictionaryKeyType::Int8,
                vec![original.clone(); 4].into(),
            ),
            Dictionary::new(
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![Some(false), Some(true), None, Some(false)]),
                },
                vec![original.clone(); 2].into(),
            )
            .unwrap(),
        ];
        let replacements = Dictionary::new_unique_values(
            DictionaryKeyType::Int8,
            vec![7, 8, 9, 7]
                .into_iter()
                .map(ValueOrRef::Integer)
                .collect::<Vec<_>>()
                .into(),
        );
        for source in sources {
            for filter in [
                RoaringBitmap::from_iter([0, 1, 3]),
                RoaringBitmap::from_iter([0, 1, 2, 3]),
            ] {
                let middle = match source.get_value(2).unwrap() {
                    ValueOrRef::Null => ValueOrRef::Null,
                    value if !filter.contains(2) => value,
                    _ => map_value(ValueOrRef::Integer(9)),
                };
                let output = source.clone().with_values_and_path(
                    &receiver,
                    Some(&filter),
                    &[ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    }],
                    &replacements,
                );
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                assert_eq!(
                    (0..output.len())
                        .map(|row| output.get_value(row).unwrap())
                        .collect::<Vec<_>>(),
                    vec![
                        map_value(ValueOrRef::Integer(7)),
                        map_value(ValueOrRef::Integer(8)),
                        middle,
                        map_value(ValueOrRef::Integer(7)),
                    ],
                );
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Repeated map or array sources and null rows use literal paths with one referenced scalar replacement entry.
    /// Guarantees: Source-indexed caches handle merged outputs and no-ops, ignore unused invalid replacements, and preserve warning counts.
    #[test]
    fn path_updates_cache_literal_paths_by_original_source_index() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let replacement = Dictionary::new(
            DictionaryKeyArray::SingleValue {
                data_type: DictionaryKeyType::Int8,
                length: 12,
                value_index: Some(1),
            },
            UInt64Array::from(vec![u64::MAX, 7]).into(),
        )
        .unwrap();
        for arrays in [false, true] {
            let make_value = |value| {
                if arrays {
                    array_value(vec![value])
                } else {
                    map_value(value)
                }
            };
            let originals = vec![
                make_value(ValueOrRef::Integer(0)),
                make_value(ValueOrRef::Integer(1)),
            ];
            let source = Dictionary::new(
                Int8Array::from(
                    [Some(0), Some(1), None]
                        .into_iter()
                        .cycle()
                        .take(12)
                        .collect::<Vec<_>>(),
                )
                .into(),
                originals.clone().into(),
            )
            .unwrap();
            for valid in [false, true] {
                let path = if arrays == valid {
                    ColumnarEngineSelectionPath::Index {
                        expression: &expression,
                        value: 0,
                    }
                } else {
                    ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    }
                };
                let output =
                    source
                        .clone()
                        .with_values_and_path(&receiver, None, &[path], &replacement);
                assert_eq!(output.len(), 12);
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                for row in 0..12 {
                    let expected = match row % 3 {
                        2 => ValueOrRef::Null,
                        index if !valid => originals[index].clone(),
                        _ => make_value(ValueOrRef::Integer(7)),
                    };
                    assert_eq!(output.get_value(row), Ok(expected));
                }
                let mut diagnostics = diagnostics.borrow_mut();
                assert_eq!(diagnostics.len(), if valid { 0 } else { 2 });
                assert!(diagnostics.iter().all(|diagnostic| std::ptr::addr_eq(
                    diagnostic.get_expression(),
                    &expression as &dyn Expression,
                )));
                diagnostics.clear();
            }
        }
    }

    /// Scenario: One-row and repeated scalar sources use constant dictionary suffixes that change a value, leave it unchanged, reject the path, or end before the batch.
    /// Guarantees: Successful full-span writes broadcast a scalar result; fallback preserves every row, narrow key types, warning counts, and attribution.
    #[test]
    fn constant_suffix_broadcasts_preserve_first_row_fallback() {
        let root_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let selector_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let updated = map_value(array_value(vec![ValueOrRef::Integer(7)]));
        for (rows, original) in [(1_usize, 0), (1, 7), (16, 0), (16, 7)] {
            let original = map_value(array_value(vec![ValueOrRef::Integer(original)]));
            for selector_rows in [rows - 1, rows, rows + 1] {
                for index in [0, 1] {
                    for level in [
                        ColumnarEngineDiagnosticLevel::Warn,
                        ColumnarEngineDiagnosticLevel::Error,
                    ] {
                        for key_type in [DictionaryKeyType::Int8, DictionaryKeyType::UInt8] {
                            let diagnostics = RefCell::new(vec![]);
                            let receiver =
                                ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                            let source = Dictionary::new_scalar(key_type, rows, original.clone());
                            let replacement = Dictionary::new_scalar(
                                source.keys().data_type(),
                                rows,
                                ValueOrRef::Integer(7),
                            );
                            let path = [
                                ColumnarEngineSelectionPath::Key {
                                    expression: &root_expression,
                                    value: StringValueOrRef::new_ref("x"),
                                },
                                ColumnarEngineSelectionPath::Dictionary {
                                    expression: &selector_expression,
                                    value: Dictionary::new_scalar(
                                        source.keys().data_type(),
                                        selector_rows,
                                        ValueOrRef::Integer(index),
                                    ),
                                },
                            ];
                            let output = source.clone().with_values_and_path(
                                &receiver,
                                None,
                                &path,
                                &replacement,
                            );
                            assert_eq!(output.len(), rows);
                            assert_eq!(output.keys().data_type(), source.keys().data_type());
                            for row in 0..rows {
                                assert_eq!(
                                    output.get_value(row),
                                    Ok(if index == 0 && row < selector_rows {
                                        updated.clone()
                                    } else {
                                        original.clone()
                                    })
                                );
                            }
                            if index == 0 && selector_rows >= rows {
                                assert!(matches!(
                                    output.keys(),
                                    DictionaryKeyArray::SingleValue {
                                        value_index: Some(0),
                                        ..
                                    }
                                ));
                                assert_eq!(output.values().len(), 1);
                            }
                            let expected_warnings = if level == ColumnarEngineDiagnosticLevel::Error
                            {
                                0
                            } else if index == 0 {
                                rows.saturating_sub(selector_rows)
                            } else {
                                rows
                            };
                            let diagnostics = diagnostics.borrow();
                            assert_eq!(diagnostics.len(), expected_warnings);
                            assert!(diagnostics.iter().all(|diagnostic| std::ptr::addr_eq(
                                diagnostic.get_expression(),
                                &selector_expression as &dyn Expression,
                            )));
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Constant dictionary suffixes mix successful writes with rejected array accesses, including filtered and null rows.
    /// Guarantees: Memoization preserves results, literal versus dictionary warning counts, and selector attribution.
    #[test]
    fn constant_suffix_updates_preserve_rejected_path_diagnostics() {
        let rows = 32;
        let root_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let selector_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let original = map_value(array_value(vec![ValueOrRef::Integer(0)]));
        let rejected = map_value(array_value(vec![]));
        let updated = map_value(array_value(vec![ValueOrRef::Integer(7)]));
        let source = Dictionary::new(
            Int8Array::from(
                (0..rows)
                    .map(|row| (row != rows - 1).then_some((row % 2) as i8))
                    .collect::<Vec<_>>(),
            )
            .into(),
            vec![original, rejected].into(),
        )
        .unwrap();
        let replacement =
            Dictionary::new_scalar(DictionaryKeyType::Int8, rows, ValueOrRef::Integer(7));
        let sparse = RoaringBitmap::from_iter([0, 1, 8, 9, 16, 17, 24, 25, u32::MAX]);
        let out_of_range = RoaringBitmap::from_iter([rows as u32, u32::MAX]);
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            for scalar_suffix in [false, true] {
                let suffix = if scalar_suffix {
                    ColumnarEngineSelectionPath::Dictionary {
                        expression: &selector_expression,
                        value: Dictionary::new_scalar(
                            DictionaryKeyType::Int8,
                            rows,
                            ValueOrRef::Integer(0),
                        ),
                    }
                } else {
                    ColumnarEngineSelectionPath::Index {
                        expression: &selector_expression,
                        value: 0,
                    }
                };
                let path = [
                    ColumnarEngineSelectionPath::Key {
                        expression: &root_expression,
                        value: StringValueOrRef::new_ref("x"),
                    },
                    suffix,
                ];
                for filter in [None, Some(&sparse), Some(&out_of_range)] {
                    let output =
                        source
                            .clone()
                            .with_values_and_path(&receiver, filter, &path, &replacement);
                    assert_eq!(output.len(), rows);
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    let mut rejected_rows = 0;
                    for row in 0..rows {
                        let selected = filter.is_none_or(|filter| filter.contains(row as u32));
                        let index = source.get_value_index(row);
                        let expected = if selected && index == Some(0) {
                            updated.clone()
                        } else {
                            source.get_value(row).unwrap()
                        };
                        rejected_rows += usize::from(selected && index == Some(1));
                        assert_eq!(output.get_value(row), Ok(expected));
                    }
                    let mut diagnostics = diagnostics.borrow_mut();
                    let warnings = if level != ColumnarEngineDiagnosticLevel::Warn {
                        0
                    } else if scalar_suffix {
                        rejected_rows
                    } else {
                        usize::from(rejected_rows != 0)
                    };
                    assert_eq!(diagnostics.len(), warnings);
                    for diagnostic in diagnostics.iter() {
                        assert_eq!(
                            diagnostic.get_message(),
                            "Array index '0' specified in accessor expression is invalid",
                        );
                        assert!(std::ptr::addr_eq(
                            diagnostic.get_expression(),
                            &selector_expression as &dyn Expression,
                        ));
                    }
                    diagnostics.clear();
                }
            }
        }
    }

    /// Scenario: Scalar accessors and timestamp replacements are short, unconvertible, or both inside a repeated nested path.
    /// Guarantees: Cached conversions respect row bounds, retain per-row null-accessor warnings, and attribute each stored failure once.
    #[test]
    fn path_updates_bound_cached_scalar_conversions_and_preserve_diagnostics() {
        let root_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let selector_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let timestamp = chrono::DateTime::from_timestamp(0, 0)
            .unwrap()
            .fixed_offset();
        let original = map_value(array_value(vec![ValueOrRef::Integer(0)]));
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            for (selector_rows, replacement_rows, bad_selector, bad_replacement) in [
                (2, 6, false, false),
                (6, 2, false, false),
                (6, 6, true, false),
                (6, 6, false, true),
                (2, 2, true, true),
            ] {
                let scalar = |rows, values| {
                    Dictionary::new(
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: rows,
                            value_index: Some(0),
                        },
                        values,
                    )
                    .unwrap()
                };
                let selector = scalar(
                    selector_rows,
                    UInt64Array::from(vec![if bad_selector { u64::MAX } else { 0 }]).into(),
                );
                let replacement = scalar(
                    replacement_rows,
                    TimestampSecondArray::from(vec![if bad_replacement { i64::MAX } else { 0 }])
                        .into(),
                );
                let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 6, original.clone())
                    .with_values_and_path(
                        &receiver,
                        None,
                        &[
                            ColumnarEngineSelectionPath::Key {
                                expression: &root_expression,
                                value: StringValueOrRef::new_ref("x"),
                            },
                            ColumnarEngineSelectionPath::Dictionary {
                                expression: &selector_expression,
                                value: selector,
                            },
                        ],
                        &replacement,
                    );
                assert_eq!(output.len(), 6);
                assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                for row in 0..6 {
                    let expected = if row >= selector_rows || bad_selector {
                        original.clone()
                    } else {
                        map_value(array_value(vec![
                            if row < replacement_rows && !bad_replacement {
                                ValueOrRef::DateTime(timestamp)
                            } else {
                                ValueOrRef::Null
                            },
                        ]))
                    };
                    assert_eq!(output.get_value(row), Ok(expected));
                }
                let mut diagnostics = diagnostics.borrow_mut();
                let enabled = level == ColumnarEngineDiagnosticLevel::Warn;
                let root_warnings = diagnostics
                    .iter()
                    .filter(|diagnostic| {
                        std::ptr::addr_eq(
                            diagnostic.get_expression(),
                            &root_expression as &dyn Expression,
                        )
                    })
                    .count();
                assert_eq!(root_warnings, usize::from(enabled && bad_replacement));
                let selector_warnings = if enabled {
                    6 - selector_rows + usize::from(bad_selector)
                } else {
                    0
                };
                assert_eq!(diagnostics.len(), root_warnings + selector_warnings);
                assert!(diagnostics.iter().all(|diagnostic| {
                    std::ptr::addr_eq(
                        diagnostic.get_expression(),
                        &root_expression as &dyn Expression,
                    ) || std::ptr::addr_eq(
                        diagnostic.get_expression(),
                        &selector_expression as &dyn Expression,
                    )
                }));
                diagnostics.clear();
            }
        }
    }

    /// Scenario: Identical source rows and replacements use alternating dictionary-selected map keys or array indexes.
    /// Guarantees: Cached writes distinguish target selectors and leave the shared source dictionary unchanged.
    #[test]
    fn path_updates_cache_dynamic_selectors_independently() {
        for (original, selectors, expected) in [
            (
                ValueOrRef::Map(
                    [
                        ("left".into(), ValueOrRef::Integer(0)),
                        ("right".into(), ValueOrRef::Integer(0)),
                    ]
                    .into(),
                ),
                vec![
                    ValueOrRef::String(StringValueOrRef::new_ref("left")),
                    ValueOrRef::String(StringValueOrRef::new_ref("right")),
                ],
                vec![
                    ValueOrRef::Map(
                        [
                            ("left".into(), ValueOrRef::Integer(7)),
                            ("right".into(), ValueOrRef::Integer(0)),
                        ]
                        .into(),
                    ),
                    ValueOrRef::Map(
                        [
                            ("left".into(), ValueOrRef::Integer(0)),
                            ("right".into(), ValueOrRef::Integer(7)),
                        ]
                        .into(),
                    ),
                ],
            ),
            (
                array_value(vec![ValueOrRef::Integer(0); 2]),
                vec![ValueOrRef::Integer(0), ValueOrRef::Integer(-1)],
                vec![
                    array_value(vec![ValueOrRef::Integer(7), ValueOrRef::Integer(0)]),
                    array_value(vec![ValueOrRef::Integer(0), ValueOrRef::Integer(7)]),
                ],
            ),
        ] {
            let expression = NullScalarExpression::new(QueryLocation::new_fake());
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let source = Dictionary::new_scalar(DictionaryKeyType::Int8, 4, original.clone());
            let output = source.clone().with_values_and_path(
                &receiver,
                None,
                &[ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: Dictionary::new(
                        Int8Array::from(vec![0, 1, 0, 1]).into(),
                        selectors.into(),
                    )
                    .unwrap(),
                }],
                &Dictionary::new_scalar(DictionaryKeyType::Int8, 4, ValueOrRef::Integer(7)),
            );
            assert_eq!(output.len(), 4);
            for row in 0..4 {
                assert_eq!(output.get_value(row), Ok(expected[row % 2].clone()));
                assert_eq!(source.get_value(row), Ok(original.clone()));
            }
            assert!(diagnostics.borrow().is_empty());
        }
    }

    /// Scenario: A missing intermediate map key precedes a dictionary selector containing repeated conversion failures.
    /// Guarantees: Unreachable selectors are not evaluated, so all source rows survive without conversion warnings.
    #[test]
    fn path_updates_skip_unreachable_selectors() {
        let outer_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let nested_expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let original = map_value(ValueOrRef::Integer(1));
        let path = [
            ColumnarEngineSelectionPath::Key {
                expression: &outer_expression,
                value: StringValueOrRef::new_ref("missing"),
            },
            ColumnarEngineSelectionPath::Dictionary {
                expression: &nested_expression,
                value: Dictionary::new(
                    Int8Array::from(vec![0, 0, 1]).into(),
                    UInt64Array::from(vec![u64::MAX; 2]).into(),
                )
                .unwrap(),
            },
        ];
        let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 3, original.clone())
            .with_values_and_path(
                &receiver,
                None,
                &path,
                &Dictionary::new_scalar(DictionaryKeyType::Int8, 3, ValueOrRef::Integer(7)),
            );
        assert_eq!(output.len(), 3);
        for row in 0..3 {
            assert_eq!(output.get_value(row), Ok(original.clone()));
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Different rows fail at two dictionary-selector depths, with repeated entries and an unreachable failed entry.
    /// Guarantees: Each depth counts only its distinct visited failures, attributes its own warning, and preserves output when warnings are disabled.
    #[test]
    fn path_updates_attribute_failures_to_selectors_at_each_depth() {
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let outer_expression = NullScalarExpression::new(QueryLocation::new_fake());
            let nested_expression = NullScalarExpression::new(QueryLocation::new_fake());
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            let original = array_value(vec![array_value(vec![ValueOrRef::Integer(0)])]);
            let path = [
                ColumnarEngineSelectionPath::Dictionary {
                    expression: &outer_expression,
                    value: Dictionary::new(
                        Int8Array::from(vec![0, 0, 1, 1, 1, 1]).into(),
                        UInt64Array::from(vec![u64::MAX, 0]).into(),
                    )
                    .unwrap(),
                },
                ColumnarEngineSelectionPath::Dictionary {
                    expression: &nested_expression,
                    value: Dictionary::new(
                        Int8Array::from(vec![3, 3, 0, 0, 1, 2]).into(),
                        UInt64Array::from(vec![u64::MAX, u64::MAX, 0, u64::MAX]).into(),
                    )
                    .unwrap(),
                },
            ];
            let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 6, original.clone())
                .with_values_and_path(
                    &receiver,
                    None,
                    &path,
                    &Dictionary::new_scalar(DictionaryKeyType::Int8, 6, ValueOrRef::Integer(7)),
                );
            assert_eq!(output.len(), 6);
            for row in 0..5 {
                assert_eq!(output.get_value(row), Ok(original.clone()));
            }
            assert_eq!(
                output.get_value(5),
                Ok(array_value(vec![array_value(vec![ValueOrRef::Integer(7)])])),
            );
            let diagnostics = diagnostics.borrow();
            if level == ColumnarEngineDiagnosticLevel::Error {
                assert!(diagnostics.is_empty());
                continue;
            }
            assert_eq!(diagnostics.len(), 2);
            for (expression, message) in [
                (
                    &outer_expression as &dyn Expression,
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                ),
                (
                    &nested_expression as &dyn Expression,
                    "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'",
                ),
            ] {
                let diagnostic = diagnostics
                    .iter()
                    .find(|diagnostic| std::ptr::addr_eq(diagnostic.get_expression(), expression))
                    .expect("warning identifies its selector expression");
                assert_eq!(diagnostic.get_message(), message);
            }
        }
    }

    /// Scenario: Shared maps contain arrays addressed by a different nested dictionary index in each row.
    /// Guarantees: Cached outer paths never hide row-dependent suffixes, and negative array indexes retain their meaning.
    #[test]
    fn path_updates_respect_row_dependent_nested_selectors() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let source = Dictionary::new_scalar(
            DictionaryKeyType::Int8,
            4,
            map_value(array_value(vec![ValueOrRef::Integer(0); 2])),
        );
        let path = [
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("x"),
            },
            ColumnarEngineSelectionPath::Dictionary {
                expression: &expression,
                value: Dictionary::new_unique_values(
                    DictionaryKeyType::Int8,
                    Int32Array::from(vec![0, -1, 0, -1]).into(),
                ),
            },
        ];
        let output = source.with_values_and_path(
            &receiver,
            None,
            &path,
            &Dictionary::new_scalar(DictionaryKeyType::Int8, 4, ValueOrRef::Integer(7)),
        );
        for row in 0..4 {
            let mut expected = vec![ValueOrRef::Integer(0); 2];
            expected[row % 2] = ValueOrRef::Integer(7);
            assert_eq!(output.get_value(row), Ok(map_value(array_value(expected))));
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Nested dictionary selectors repeatedly reference failed conversions alongside filtered and unused failures.
    /// Guarantees: Failed selectors preserve maps and arrays, warnings count distinct visited entries and identify the nested expression.
    #[test]
    fn path_updates_aggregate_nested_selector_conversion_failures() {
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            for original in [
                map_value(map_value(ValueOrRef::Integer(0))),
                array_value(vec![map_value(ValueOrRef::Integer(0))]),
            ] {
                let outer_expression = NullScalarExpression::new(QueryLocation::new_fake());
                let nested_expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let outer = match &original {
                    ValueOrRef::Map(_) => ColumnarEngineSelectionPath::Key {
                        expression: &outer_expression,
                        value: StringValueOrRef::new_ref("x"),
                    },
                    ValueOrRef::Array(_) => ColumnarEngineSelectionPath::Index {
                        expression: &outer_expression,
                        value: 0,
                    },
                    _ => unreachable!(),
                };
                let path = [
                    outer,
                    ColumnarEngineSelectionPath::Dictionary {
                        expression: &nested_expression,
                        value: Dictionary::new(
                            Int8Array::from(vec![0, 0, 1, 2]).into(),
                            UInt64Array::from(vec![u64::MAX; 4]).into(),
                        )
                        .unwrap(),
                    },
                ];
                let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 4, original.clone())
                    .with_values_and_path(
                        &receiver,
                        Some(&RoaringBitmap::from_iter([0, 1, 2])),
                        &path,
                        &Dictionary::new_scalar(DictionaryKeyType::Int8, 4, ValueOrRef::Integer(7)),
                    );
                for row in 0..4 {
                    assert_eq!(output.get_value(row), Ok(original.clone()));
                }
                let diagnostics = diagnostics.borrow();
                assert_eq!(
                    diagnostics.len(),
                    usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                );
                if level == ColumnarEngineDiagnosticLevel::Warn {
                    assert_eq!(
                        diagnostics[0].get_message(),
                        "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'",
                    );
                    assert!(std::ptr::addr_eq(
                        diagnostics[0].get_expression(),
                        &nested_expression as &dyn Expression,
                    ));
                }
            }
        }
    }

    /// Scenario: Narrow keys temporarily overflow during literal or scalar-dictionary suffix updates, including filtered dense-cache hits at its reuse threshold.
    /// Guarantees: Live-value compaction preserves every representable nested result, repeated updates, and unselected rows without false warnings.
    #[test]
    fn path_updates_compact_unused_slots() {
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            let source_length = 128;
            let row_count = source_length * 4;
            let expression = NullScalarExpression::new(QueryLocation::new_fake());
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
            let source = Dictionary::new(
                Int8Array::from(
                    (0..source_length)
                        .cycle()
                        .take(row_count)
                        .map(|index| index as i8)
                        .collect::<Vec<_>>(),
                )
                .into(),
                (0..source_length)
                    .map(|index| {
                        map_value(array_value(vec![
                            ValueOrRef::Integer(index as i64),
                            ValueOrRef::Integer(0),
                        ]))
                    })
                    .collect::<Vec<_>>()
                    .into(),
            )
            .unwrap();
            let replacement = Dictionary::new(
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length: row_count,
                    value_index: Some(0),
                },
                vec![ValueOrRef::Integer(7)].into(),
            )
            .unwrap();
            let full_filter = RoaringBitmap::from_iter((0..row_count as u32).chain([u32::MAX]));
            for suffix in [
                ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: -1,
                },
                ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: Dictionary::new_scalar(
                        DictionaryKeyType::Int8,
                        row_count,
                        ValueOrRef::Integer(-1),
                    ),
                },
            ] {
                let path = [
                    ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    },
                    suffix,
                ];
                for filter in [None, Some(&full_filter)] {
                    let output =
                        source
                            .clone()
                            .with_values_and_path(&receiver, filter, &path, &replacement);
                    assert_eq!(output.keys().data_type(), DictionaryKeyType::Int8);
                    assert_eq!(output.keys().len(), row_count);
                    for row in 0..row_count {
                        assert_eq!(
                            output.get_value(row),
                            Ok(map_value(array_value(vec![
                                ValueOrRef::Integer((row % source_length) as i64),
                                ValueOrRef::Integer(7),
                            ]))),
                        );
                    }
                    assert!(diagnostics.borrow().is_empty());
                }
            }
        }

        for (key_type, max_index) in [
            (DictionaryKeyType::Int8, i8::MAX as usize),
            (DictionaryKeyType::UInt8, u8::MAX as usize),
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let source = Dictionary::new(
                    DictionaryKeyArray::SingleValue {
                        data_type: key_type.clone(),
                        length: 4,
                        value_index: Some(0),
                    },
                    (0..max_index)
                        .map(|value| array_value(vec![ValueOrRef::Integer(value as i64)]))
                        .collect::<Vec<_>>()
                        .into(),
                )
                .unwrap();
                let replacements = Dictionary::new_unique_values(
                    DictionaryKeyType::Int8,
                    vec![
                        max_index as i64,
                        max_index as i64 + 1,
                        max_index as i64 + 1,
                        7,
                    ]
                    .into_iter()
                    .map(ValueOrRef::Integer)
                    .collect::<Vec<_>>()
                    .into(),
                );
                let output = source.with_values_and_path(
                    &receiver,
                    Some(&RoaringBitmap::from_iter([0, 1, 2])),
                    &[ColumnarEngineSelectionPath::Index {
                        expression: &expression,
                        value: -1,
                    }],
                    &replacements,
                );
                assert_eq!(output.keys().data_type(), key_type);
                assert_eq!(
                    output.get_value(0),
                    Ok(array_value(vec![ValueOrRef::Integer(max_index as i64)])),
                );
                for row in [1, 2] {
                    assert_eq!(
                        output.get_value(row),
                        Ok(array_value(vec![ValueOrRef::Integer(max_index as i64 + 1)])),
                    );
                }
                assert_eq!(
                    output.get_value(3),
                    Ok(array_value(vec![ValueOrRef::Integer(0)])),
                );
                assert!(diagnostics.borrow().is_empty());
            }
        }
    }

    /// Scenario: Arrow source tables contain referenced and unused conversion failures, including empty and implicit-prefix inputs.
    /// Guarantees: Failed sources become null, repeated references warn once per stored entry, and unused suffixes stay silent.
    #[test]
    fn path_updates_report_only_referenced_source_conversion_failures() {
        for (values, message) in [
            (
                DictionaryValueArray::from(UInt64Array::from(vec![
                    Some(u64::MAX),
                    None,
                    Some(u64::MAX),
                ])),
                "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                DictionaryValueArray::from(TimestampSecondArray::from(vec![
                    Some(i64::MAX),
                    None,
                    Some(i64::MAX),
                ])),
                "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ] {
            for (keys, has_failure) in [
                (
                    DictionaryKeyArray::from(Int8Array::from(vec![Some(0), None, Some(0)])),
                    true,
                ),
                (
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 0),
                    false,
                ),
                (
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 2),
                    true,
                ),
                (
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 2,
                        value_index: Some(1),
                    },
                    false,
                ),
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                    ColumnarEngineDiagnosticLevel::Warn,
                    &diagnostics,
                );
                let rows = keys.len();
                let output = Dictionary::new(keys, values.clone())
                    .unwrap()
                    .with_values_and_path(
                        &receiver,
                        None,
                        &[ColumnarEngineSelectionPath::Key {
                            expression: &expression,
                            value: StringValueOrRef::new_ref("x"),
                        }],
                        &Dictionary::new_null(DictionaryKeyType::Int8, rows),
                    );
                assert_eq!(output.len(), rows);
                for row in 0..rows {
                    assert_eq!(output.get_value(row), Ok(ValueOrRef::Null));
                }
                let diagnostics = diagnostics.borrow();
                assert_eq!(diagnostics.len(), usize::from(has_failure));
                if has_failure {
                    assert_eq!(diagnostics[0].get_message(), message);
                }
            }
        }
    }

    /// Scenario: Selected rows repeatedly reference an unconvertible selector or replacement while another failed entry is filtered out.
    /// Guarantees: Selectors preserve the source, replacements act as null, and enabled warnings count only distinct referenced failures.
    #[test]
    fn path_updates_track_selector_and_replacement_conversion_failures() {
        for failed_selector in [false, true] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let expression = NullScalarExpression::new(QueryLocation::new_fake());
                let diagnostics = RefCell::new(vec![]);
                let receiver = ColumnarEngineDiagnosticReceiverImpl::new(level, &diagnostics);
                let original = map_value(ValueOrRef::Integer(5));
                let invalid = Dictionary::new(
                    Int8Array::from(vec![0, 0, 1]).into(),
                    UInt64Array::from(vec![u64::MAX, u64::MAX]).into(),
                )
                .unwrap();
                let path = if failed_selector {
                    ColumnarEngineSelectionPath::Dictionary {
                        expression: &expression,
                        value: invalid.clone(),
                    }
                } else {
                    ColumnarEngineSelectionPath::Key {
                        expression: &expression,
                        value: StringValueOrRef::new_ref("x"),
                    }
                };
                let output = Dictionary::new_scalar(DictionaryKeyType::Int8, 3, original.clone())
                    .with_values_and_path(
                        &receiver,
                        Some(&RoaringBitmap::from_iter([0, 1])),
                        &[path],
                        &invalid,
                    );
                let expected = if failed_selector {
                    original.clone()
                } else {
                    ValueOrRef::Map(MapValueOrRef::Owned(OwnedMapValue::new().into()))
                };
                assert_eq!(output.get_value(0), Ok(expected.clone()));
                assert_eq!(output.get_value(1), Ok(expected));
                assert_eq!(output.get_value(2), Ok(original));
                let diagnostics = diagnostics.borrow();
                assert_eq!(
                    diagnostics.len(),
                    usize::from(level == ColumnarEngineDiagnosticLevel::Warn),
                );
                if level == ColumnarEngineDiagnosticLevel::Warn {
                    assert_eq!(
                        diagnostics[0].get_message(),
                        "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                    );
                }
            }
        }
    }

    /// Scenario: Dictionary keys include both null keys and keys that point to a null dictionary value.
    /// Guarantees: Row validity combines key and value validity, and value lookup returns Null for both cases.
    #[test]
    fn dictionary_combines_key_and_value_nulls() {
        let dictionary = Dictionary::new(
            DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(1), None, Some(0)])),
            DictionaryValueArray::from(vec![ValueOrRef::Integer(10), ValueOrRef::Null]),
        )
        .expect("valid");

        let nulls = dictionary.nulls().unwrap();
        assert_eq!(nulls.null_count(), 2);
        assert!(nulls.is_valid(0));
        assert!(nulls.is_null(1));
        assert!(nulls.is_null(2));
        assert!(nulls.is_valid(3));
        assert_eq!(dictionary.get_value(0), Ok(ValueOrRef::Integer(10)));
        assert_eq!(dictionary.get_value(1), Ok(ValueOrRef::Null));
        assert_eq!(dictionary.get_value(2), Ok(ValueOrRef::Null));
        assert_eq!(dictionary.get_value(4), Ok(ValueOrRef::Null));
    }

    /// Scenario: Nullable, implicit, and scalar keys reference only null slots or include a valid slot.
    /// Guarantees: Unreferenced valid slots do not make a dictionary non-null, and a referenced valid slot does.
    #[test]
    fn dictionary_is_null_checks_referenced_slots() {
        let null = ValueOrRef::Null;
        let valid = ValueOrRef::Integer(7);
        let cases = [
            (
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 0),
                true,
            ),
            (
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 1),
                true,
            ),
            (
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 2),
                false,
            ),
            (Int8Array::from(vec![None, Some(0), Some(0)]).into(), true),
            (Int8Array::from(vec![None, Some(0), Some(1)]).into(), false),
            (
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![None, Some(false)]),
                },
                true,
            ),
            (
                DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(vec![None, Some(true)]),
                },
                false,
            ),
            (
                DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length: 10,
                    value_index: Some(0),
                },
                true,
            ),
        ];
        let value_arrays: [DictionaryValueArray<'_>; 3] = [
            Int64Array::from(vec![None, Some(7)]).into(),
            vec![null.clone(), valid.clone()].into(),
            ValueOrRefSet::from_iter([null, valid]).into(),
        ];
        for values in value_arrays {
            for (keys, expected) in &cases {
                let dictionary = Dictionary::new(keys.clone(), values.clone()).unwrap();
                assert_eq!(dictionary.is_null(), *expected, "{dictionary:?}");
            }
        }
    }

    /// Scenario: A non-byte-aligned slice of nullable keys references one valid and one null dictionary value.
    /// Guarantees: Combined row validity preserves the sliced key bitmap offset and value-level nulls.
    #[test]
    fn dictionary_nulls_preserve_sliced_key_validity_offset() {
        let keys = Int8Array::from(vec![None, Some(0), None, Some(1)]).slice(1, 3);
        let dictionary = Dictionary::new(
            DictionaryKeyArray::from(&keys),
            DictionaryValueArray::from(vec![ValueOrRef::Integer(10), ValueOrRef::Null]),
        )
        .expect("valid");

        let nulls = dictionary.nulls().unwrap();
        assert_eq!(nulls.len(), 3);
        assert!(nulls.is_valid(0));
        assert!(nulls.is_null(1));
        assert!(nulls.is_null(2));
    }

    /// Scenario: Valid, oversized, negative, and null keys reference a value table with no intrinsic nulls.
    /// Guarantees: Invalid references resolve to Null but don't contribute to null row validity
    #[test]
    fn dictionary_handles_invalid_references_without_value_nulls() {
        assert!(
            Dictionary::new(
                DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(1), None])),
                DictionaryValueArray::from(vec![ValueOrRef::Integer(10)]),
            )
            .is_err()
        );

        assert!(
            Dictionary::new(
                DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(-1)])),
                DictionaryValueArray::from(vec![ValueOrRef::Integer(10)]),
            )
            .is_err()
        );

        let dictionary = unsafe {
            Dictionary::new_unvalidated(
                DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(1), Some(-1), None])),
                DictionaryValueArray::from(vec![ValueOrRef::Integer(10)]),
            )
        };

        let nulls = dictionary.nulls().unwrap();
        assert_eq!(nulls.null_count(), 1);
        assert!(nulls.is_valid(0));
        assert!(nulls.is_valid(1));
        assert!(nulls.is_valid(2));
        assert!(nulls.is_null(3));
        assert_eq!(dictionary.get_value(0), Ok(ValueOrRef::Integer(10)));
        assert_eq!(dictionary.get_value(1), Ok(ValueOrRef::Null));
        assert_eq!(dictionary.get_value(2), Ok(ValueOrRef::Null));
        assert_eq!(dictionary.get_value(3), Ok(ValueOrRef::Null));
    }

    /// Scenario: Dictionary keys reference a valid value, a null value, and an index beyond a nullable value table.
    /// Guarantees: Value nulls and invalid references are combined into one effective row-validity buffer.
    #[test]
    fn dictionary_combines_value_nulls_and_invalid_references() {
        assert!(
            Dictionary::new(
                DictionaryKeyArray::from(Int8Array::from(vec![0, 1, 2])),
                DictionaryValueArray::from(vec![ValueOrRef::Integer(10), ValueOrRef::Null]),
            )
            .is_err()
        );

        let dictionary = unsafe {
            Dictionary::new_unvalidated(
                DictionaryKeyArray::from(Int8Array::from(vec![0, 1, 2])),
                DictionaryValueArray::from(vec![ValueOrRef::Integer(10), ValueOrRef::Null]),
            )
        };

        let nulls = dictionary.nulls().unwrap();
        assert_eq!(nulls.null_count(), 2);
        assert!(nulls.is_valid(0));
        assert!(nulls.is_null(1));
        assert!(nulls.is_null(2));
    }

    /// Scenario: Dictionary rows reference only a null value while an unused non-null value remains in the value table.
    /// Guarantees: Nullness is computed from effective rows for repeated, mixed-null, non-null, and empty dictionaries.
    #[test]
    fn dictionary_is_null_uses_effective_row_validity() {
        let repeated_null = Dictionary::new(
            DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(0)])),
            DictionaryValueArray::from(vec![ValueOrRef::Null, ValueOrRef::Integer(10)]),
        )
        .expect("valid")
        .nulls()
        .expect("valid");
        assert_eq!(repeated_null.null_count(), 2);

        let key_and_value_null = Dictionary::new(
            DictionaryKeyArray::from(Int8Array::from(vec![Some(0), None])),
            DictionaryValueArray::from(vec![ValueOrRef::Null, ValueOrRef::Integer(10)]),
        )
        .expect("valid")
        .nulls()
        .expect("valid");
        assert_eq!(key_and_value_null.null_count(), 2);

        let includes_non_null = Dictionary::new(
            DictionaryKeyArray::from(Int8Array::from(vec![Some(0), Some(1)])),
            DictionaryValueArray::from(vec![ValueOrRef::Null, ValueOrRef::Integer(10)]),
        )
        .expect("valid")
        .nulls()
        .expect("valid");
        assert_eq!(includes_non_null.null_count(), 1);
    }

    /// Scenario: Scalar and null dictionaries are synthesized for a requested Arrow key type.
    /// Guarantees: Every row resolves to the scalar or Null and retains the requested key data type.
    #[test]
    fn scalar_and_null_dictionary_constructors_preserve_shape() {
        let scalar = Dictionary::new_scalar(DictionaryKeyType::UInt16, 3, ValueOrRef::Integer(42));
        assert_eq!(scalar.len(), 3);
        assert_eq!(scalar.keys().data_type(), DictionaryKeyType::UInt16);
        assert!(scalar.nulls().is_none());
        assert_eq!(scalar.get_value(2), Ok(ValueOrRef::Integer(42)));
        assert_eq!(scalar.get_value(3), Ok(ValueOrRef::Null));

        let null = Dictionary::new_null(DictionaryKeyType::Int32, 3);
        assert_eq!(null.len(), 3);
        assert_eq!(null.keys().data_type(), DictionaryKeyType::Int32);
        assert_eq!(null.nulls().unwrap().null_count(), 3);
        assert_eq!(null.get_value(0), Ok(ValueOrRef::Null));
    }

    /// Scenario: Row filtering applies a sliced, nullable mask to each dictionary key representation.
    /// Guarantees: Only true, valid mask entries survive in order, with original key types and null values preserved.
    #[test]
    fn filter_dictionary_rows_preserves_key_types_and_values() {
        use arrow::compute::FilterBuilder;

        let keep_rows = BooleanArray::new(
            BooleanBuffer::from(vec![false, false, true, true, true, true]),
            Some(NullBuffer::from(vec![true, true, true, false, true, true])),
        )
        .slice(1, 5);
        let predicate = FilterBuilder::new(&keep_rows).build();
        let keep_none = BooleanArray::from(vec![false; 3]);
        let empty_predicate = FilterBuilder::new(&keep_none).build();
        let cases = [
            (
                Dictionary::new(
                    Int16Array::from(vec![Some(0), Some(1), Some(1), Some(0), None]).into(),
                    vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                )
                .expect("valid keys"),
                [
                    ValueOrRef::Integer(20),
                    ValueOrRef::Integer(10),
                    ValueOrRef::Null,
                ],
            ),
            (
                Dictionary::new_unique_values(
                    DictionaryKeyType::UInt8,
                    Int64Array::from(vec![Some(10), Some(20), Some(30), Some(40), None]).into(),
                ),
                [
                    ValueOrRef::Integer(20),
                    ValueOrRef::Integer(40),
                    ValueOrRef::Null,
                ],
            ),
            (
                Dictionary::new_boolean(
                    DictionaryKeyType::UInt16,
                    BooleanArray::from(vec![
                        Some(true),
                        Some(false),
                        Some(false),
                        Some(true),
                        None,
                    ]),
                ),
                [
                    ValueOrRef::Boolean(false),
                    ValueOrRef::Boolean(true),
                    ValueOrRef::Null,
                ],
            ),
            (
                Dictionary::new_scalar(DictionaryKeyType::Int32, 5, ValueOrRef::Integer(42)),
                std::array::from_fn(|_| ValueOrRef::Integer(42)),
            ),
            (
                Dictionary::new_null(DictionaryKeyType::UInt16, 5),
                std::array::from_fn(|_| ValueOrRef::Null),
            ),
        ];

        for (mut dictionary, expected) in cases {
            let data_type = dictionary.keys().data_type();
            dictionary.filter_rows(&keep_rows, &predicate).unwrap();
            assert_eq!(dictionary.keys().data_type(), data_type);
            assert_eq!(dictionary.len(), expected.len());
            for (row, value) in expected.into_iter().enumerate() {
                assert_eq!(dictionary.get_value(row), Ok(value));
            }

            dictionary
                .filter_rows(&keep_none, &empty_predicate)
                .unwrap();
            assert!(dictionary.is_empty());
            assert_eq!(dictionary.keys().data_type(), data_type);
        }
    }

    /// Scenario: Boolean dictionary keys are paired with zero- or one-entry value tables.
    /// Guarantees: The checked constructor rejects both incomplete tables because Boolean keys can reference indexes zero and one.
    #[test]
    fn boolean_dictionary_rejects_incomplete_value_tables() {
        let keys = DictionaryKeyArray::BooleanArray {
            data_type: DictionaryKeyType::Int8,
            values: BooleanArray::from(vec![true]),
        };

        for values in [
            Vec::<ValueOrRef<'static>>::new(),
            vec![ValueOrRef::Boolean(false)],
        ] {
            assert_eq!(
                Dictionary::new(keys.clone(), values.into()),
                Err(DictionaryError::InvalidBooleanValues)
            );
        }
    }

    /// Scenario: A nullable Boolean array is encoded as a dictionary using a generic Arrow key type.
    /// Guarantees: Boolean values, key nulls, bounds, and the requested key data type are preserved.
    #[test]
    fn boolean_dictionary_constructor_preserves_values_and_shape() {
        let dictionary = Dictionary::new_boolean(
            DictionaryKeyType::UInt16,
            BooleanArray::from(vec![Some(false), Some(true), None]),
        );

        assert_eq!(dictionary.len(), 3);
        assert_eq!(dictionary.keys().data_type(), DictionaryKeyType::UInt16);

        let nulls = dictionary.nulls().expect("nullable Boolean keys");
        assert!(nulls.is_valid(0));
        assert!(nulls.is_valid(1));
        assert!(nulls.is_null(2));

        assert_eq!(dictionary.get_value(0), Ok(ValueOrRef::Boolean(false)));
        assert_eq!(dictionary.get_value(1), Ok(ValueOrRef::Boolean(true)));
        assert_eq!(dictionary.get_value(2), Ok(ValueOrRef::Null));
        assert_eq!(dictionary.get_value(3), Ok(ValueOrRef::Null));
    }

    /// Scenario: A primitive Arrow array is represented as a dictionary with one unique key per row.
    /// Guarantees: Row indexes map directly to source values and the first boundary index is rejected.
    #[test]
    fn primitive_array_dictionary_uses_unique_keys() {
        let values = Int32Array::from(vec![5, 8, 13]);
        let dictionary = Dictionary::new_unique_values(DictionaryKeyType::UInt8, values.into());

        assert_eq!(dictionary.len(), 3);
        assert_eq!(dictionary.keys().data_type(), DictionaryKeyType::UInt8);
        assert_eq!(dictionary.get_value_index(2), Some(2));
        assert_eq!(dictionary.get_value(2), Ok(ValueOrRef::Integer(13)));
        assert_eq!(dictionary.get_value_index(3), None);
        assert_eq!(dictionary.get_value(3), Ok(ValueOrRef::Null));
    }

    /// Scenario: Unique-value dictionaries are constructed at signed and unsigned boundaries with empty or nullable inputs.
    /// Guarantees: Key types widen only when required by implicit indexes, preserving every row and null without materializing keys.
    #[test]
    fn unique_value_dictionary_construction_widens_keys() {
        for (data_type, capacity, wider_type) in [
            (DictionaryKeyType::Int8, 128usize, DictionaryKeyType::Int16),
            (DictionaryKeyType::UInt8, 256, DictionaryKeyType::UInt16),
        ] {
            for length in [0, 1, capacity - 1, capacity, capacity + 1] {
                let values = (0..length)
                    .map(|row| match row {
                        1 => ValueOrRef::Null,
                        row => ValueOrRef::Integer(i64::try_from(row).expect("row fits")),
                    })
                    .collect::<Vec<_>>();
                let dictionary =
                    Dictionary::new_unique_values(data_type.clone(), values.clone().into());

                let expected_type = if length > capacity {
                    wider_type.clone()
                } else {
                    data_type.clone()
                };
                assert_eq!(dictionary.keys().data_type(), expected_type);
                assert!(matches!(
                    dictionary.keys(),
                    DictionaryKeyArray::UniqueValues(_)
                ));
                assert_eq!(dictionary.len(), length);
                for (row, value) in values.iter().enumerate() {
                    assert_eq!(dictionary.get_value(row).as_ref(), Ok(value));
                }
                assert_eq!(dictionary.get_value_index(length), None);
                if length > 1 {
                    let nulls = dictionary.nulls().expect("nullable input");
                    assert_eq!(nulls.null_count(), 1);
                    assert!(nulls.is_null(1));
                }
            }
        }
    }

    /// Scenario: A dictionary key resolves to an Arrow UInt64 value that cannot fit in the engine integer type.
    /// Guarantees: Dictionary lookup propagates the typed value-conversion error instead of replacing it with Null.
    #[test]
    fn dictionary_lookup_propagates_value_conversion_errors() {
        let dictionary = Dictionary::new(
            DictionaryKeyArray::from(Int8Array::from(vec![0])),
            DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX])),
        )
        .expect("valid");

        assert_eq!(
            dictionary.get_value(0),
            Err(DictionaryValueError::IntegerConversionFailure {
                original_value: u64::MAX,
            })
        );
    }
}
