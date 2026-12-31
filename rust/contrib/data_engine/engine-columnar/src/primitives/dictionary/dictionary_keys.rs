// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::marker::PhantomData;

use arrow::{
    array::*,
    buffer::{MutableBuffer, NullBuffer},
    compute::FilterPredicate,
    datatypes::*,
    error::ArrowError,
};

use crate::*;

#[derive(Debug, Clone, PartialEq)]
pub enum DictionaryKeyArray {
    KeyArray(DictionaryArrowKeyArray),
    BooleanArray {
        data_type: DictionaryKeyType,
        values: BooleanArray,
    },
    UniqueValues(UniqueValuesKeyArray),
    SingleValue {
        data_type: DictionaryKeyType,
        length: usize,
        value_index: Option<usize>,
    },
}

/// Implicit keys with private fields so their indexes always fit the declared type.
#[derive(Debug, Clone, PartialEq)]
pub struct UniqueValuesKeyArray {
    data_type: DictionaryKeyType,
    length: usize,
}

impl DictionaryKeyArray {
    /// Creates implicit row indexes, widening the requested key type only when needed.
    pub fn new_unique_values(data_type: DictionaryKeyType, length: usize) -> Self {
        Self::UniqueValues(UniqueValuesKeyArray {
            data_type: widen_result_key_type(data_type, length.saturating_sub(1)),
            length,
        })
    }

    pub fn len(&self) -> usize {
        match self {
            DictionaryKeyArray::KeyArray(a) => a.len(),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => values.len(),
            DictionaryKeyArray::UniqueValues(keys) => keys.length,
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index: _,
            } => *length,
        }
    }

    // The predicate must be built from keep_rows.
    pub(crate) fn filter_rows(
        &mut self,
        keep_rows: &BooleanArray,
        predicate: &FilterPredicate,
    ) -> Result<(), ArrowError> {
        if self.len() != keep_rows.len() {
            return Err(ArrowError::InvalidArgumentError(format!(
                "dictionary has {} rows, but the keep mask has {}",
                self.len(),
                keep_rows.len(),
            )));
        }
        if self.len() == predicate.count() {
            return Ok(());
        }

        match self {
            Self::SingleValue { length, .. } => *length = predicate.count(),
            Self::BooleanArray { values, .. } => {
                *values = predicate.filter(values)?.as_boolean().clone();
            }
            Self::KeyArray(_) | Self::UniqueValues(_) => {
                macro_rules! select {
                    ($ty:ty) => {
                        self.filter_primitive_keys::<$ty>(keep_rows, predicate)?
                            .into()
                    };
                }
                *self = match self.data_type() {
                    DictionaryKeyType::Int8 => select!(Int8Type),
                    DictionaryKeyType::Int16 => select!(Int16Type),
                    DictionaryKeyType::Int32 => select!(Int32Type),
                    DictionaryKeyType::Int64 => select!(Int64Type),
                    DictionaryKeyType::UInt8 => select!(UInt8Type),
                    DictionaryKeyType::UInt16 => select!(UInt16Type),
                    DictionaryKeyType::UInt32 => select!(UInt32Type),
                    DictionaryKeyType::UInt64 => select!(UInt64Type),
                };
            }
        }
        Ok(())
    }

    fn filter_primitive_keys<K: ArrowDictionaryKeyType>(
        &self,
        keep_rows: &BooleanArray,
        predicate: &FilterPredicate,
    ) -> Result<PrimitiveArray<K>, ArrowError> {
        if let Self::KeyArray(keys) = self {
            return Ok(predicate
                .filter(keys.as_array())?
                .as_primitive::<K>()
                .clone());
        }

        // Implicit keys become explicit original row indexes without materializing dropped keys.
        let mut builder = PrimitiveBuilder::<K>::with_capacity(predicate.count());
        for row in keep_rows.values().set_indices() {
            if keep_rows.is_valid(row) {
                builder.append_value(
                    K::Native::from_usize(row).expect("implicit indexes fit the declared key type"),
                );
            }
        }
        Ok(builder.finish())
    }

    pub fn is_empty(&self) -> bool {
        match self {
            DictionaryKeyArray::KeyArray(a) => a.is_empty(),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => values.is_empty(),
            DictionaryKeyArray::UniqueValues(keys) => keys.length == 0,
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index: _,
            } => *length == 0,
        }
    }

    pub fn is_null(&self) -> bool {
        match self {
            DictionaryKeyArray::KeyArray(array) => array.null_count() == array.len(),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => values.null_count() == values.len(),
            DictionaryKeyArray::UniqueValues(_) => false,
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length: _,
                value_index,
            } => value_index.is_none(),
        }
    }

    pub fn nulls(&self) -> Option<NullBuffer> {
        match self {
            DictionaryKeyArray::KeyArray(array) => array.nulls(),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => values.nulls().cloned(),
            DictionaryKeyArray::UniqueValues(_) => None,
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index,
            } => {
                if value_index.is_none() {
                    Some(NullBuffer::new_null(*length))
                } else {
                    None
                }
            }
        }
    }

    pub fn data_type(&self) -> DictionaryKeyType {
        match self {
            DictionaryKeyArray::KeyArray(a) => a.data_type(),
            DictionaryKeyArray::BooleanArray {
                data_type,
                values: _,
            } => data_type.clone(),
            DictionaryKeyArray::UniqueValues(keys) => keys.data_type.clone(),
            DictionaryKeyArray::SingleValue {
                data_type,
                length: _,
                value_index: _,
            } => data_type.clone(),
        }
    }

    pub fn get_value_index_for_key_index(&self, index: usize) -> Option<usize> {
        match self {
            DictionaryKeyArray::KeyArray(a) => a.get_value_index_for_key_index(index),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => get_bool_array_value_index_for_key_index(values, index),
            DictionaryKeyArray::UniqueValues(keys) => {
                if index >= keys.length {
                    None
                } else {
                    Some(index)
                }
            }
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index,
            } => {
                if index >= *length {
                    None
                } else {
                    *value_index
                }
            }
        }
    }

    /// Materializes remapped keys, replacing negative or unrepresentable indexes with nulls.
    /// Overflow warnings count rejected input and output rows, excluding null or missing lookup entries.
    ///
    /// # Panics
    ///
    /// Panics if the output key buffer's byte length overflows `usize`.
    pub fn into_key_array<
        'a,
        KOutput: ArrowDictionaryKeyType,
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        value_index_lookup: IndexLookup,
    ) -> PrimitiveArray<KOutput> {
        self.into_key_builder(diagnostic_receiver, value_index_lookup)
            .finish()
    }

    /// Copies unchanged indexes and validity, materializing implicit unique keys if necessary.
    /// The output type must match the source key type.
    pub(crate) fn copy_key_builder<KOutput: ArrowDictionaryKeyType>(
        &self,
    ) -> Option<DictionaryKeyArrayBuilder<KOutput>> {
        if let Self::UniqueValues(keys) = self {
            let mut builder = DictionaryKeyArrayBuilder::<KOutput>::new(keys.length);
            for (index, value) in builder
                .key_buffer
                .typed_data_mut::<KOutput::Native>()
                .iter_mut()
                .enumerate()
            {
                *value = KOutput::Native::from_usize(index)
                    .expect("implicit indexes fit the declared key type");
            }
            return Some(builder);
        }
        let Self::KeyArray(array) = self else {
            return None;
        };
        Some(match array {
            DictionaryArrowKeyArray::UInt8(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::UInt16(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::UInt32(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::UInt64(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::Int8(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::Int16(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::Int32(array) => copy_key_array::<_, KOutput>(array),
            DictionaryArrowKeyArray::Int64(array) => copy_key_array::<_, KOutput>(array),
        })
    }

    /// Uses the same checked key conversion and aggregated overflow warnings as transforms.
    pub(crate) fn into_key_builder<
        'a,
        KOutput: ArrowDictionaryKeyType,
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        value_index_lookup: IndexLookup,
    ) -> DictionaryKeyArrayBuilder<KOutput> {
        let lookup = value_index_lookup.as_deref();
        match self {
            DictionaryKeyArray::KeyArray(array) => {
                macro_rules! collect_keys {
                    ($array:expr) => {
                        key_array_into_key_builder(diagnostic_receiver, &$array, lookup)
                    };
                }
                match array {
                    DictionaryArrowKeyArray::UInt8(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::UInt16(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::UInt32(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::UInt64(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::Int8(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::Int16(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::Int32(array) => collect_keys!(array),
                    DictionaryArrowKeyArray::Int64(array) => collect_keys!(array),
                }
            }
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values,
            } => {
                let mut builder = DictionaryKeyArrayBuilder::<KOutput>::new(values.len());
                let mut writer = builder.get_writer();
                let mut key_overflows = 0;
                let mut overflowed = [false; 2];
                let [false_value_index, true_value_index] = [0, 1].map(|index| {
                    remap_key_index(index, lookup).and_then(|value_index| {
                        match DictionaryKeyArrayWriter::<'_, KOutput>::get_typed_value_index(
                            value_index,
                        ) {
                            Ok(value_index) => Some(value_index),
                            Err(_) => {
                                overflowed[index] = true;
                                None
                            }
                        }
                    })
                });

                for (key_index, v) in values.into_iter().enumerate() {
                    if let Some(value) = v {
                        if value {
                            if let Some(value_index) = true_value_index {
                                unsafe {
                                    writer.set_value_index_typed_unchecked(key_index, value_index)
                                };
                                continue;
                            }
                            key_overflows += usize::from(overflowed[1]);
                        } else {
                            if let Some(value_index) = false_value_index {
                                unsafe {
                                    writer.set_value_index_typed_unchecked(key_index, value_index)
                                };
                                continue;
                            }
                            key_overflows += usize::from(overflowed[0]);
                        }
                    }
                    unsafe { writer.set_null_unchecked(key_index) }
                }
                report_key_overflows(diagnostic_receiver, key_overflows);
                builder
            }
            DictionaryKeyArray::UniqueValues(array) => keys_into_key_builder(
                diagnostic_receiver,
                (0..array.length).map(|index| Ok(Some(index))),
                lookup,
            ),
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index,
            } => {
                if length == 0 {
                    return DictionaryKeyArrayBuilder::new(0);
                }
                if let Some(value_index) =
                    value_index.and_then(|index| remap_key_index(index, lookup))
                {
                    match DictionaryKeyArrayWriter::<'_, KOutput>::get_typed_value_index(
                        value_index,
                    ) {
                        Ok(value_index) => {
                            let mut builder = DictionaryKeyArrayBuilder::<KOutput>::new(length);
                            builder
                                .key_buffer
                                .typed_data_mut::<KOutput::Native>()
                                .fill(value_index);
                            return builder;
                        }
                        Err(_) => report_key_overflows(diagnostic_receiver, length),
                    }
                }
                DictionaryKeyArrayBuilder::<KOutput>::new_null(length)
            }
        }
    }
}

#[inline]
fn remap_key_index(value_index: usize, lookup: Option<&[Option<usize>]>) -> Option<usize> {
    lookup.map_or(Some(value_index), |lookup| {
        lookup.get(value_index).copied().flatten()
    })
}

fn key_array_into_key_builder<
    'a,
    KInput: ArrowDictionaryKeyType,
    KOutput: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: &PrimitiveArray<KInput>,
    lookup: Option<&[Option<usize>]>,
) -> DictionaryKeyArrayBuilder<KOutput> {
    // Unsigned identity copies fitting usize cannot overflow; signed keys need negative-index checks.
    if lookup.is_none()
        && KInput::DATA_TYPE == KOutput::DATA_TYPE
        && size_of::<KInput::Native>() <= size_of::<usize>()
        && matches!(
            KOutput::DATA_TYPE,
            DataType::UInt8 | DataType::UInt16 | DataType::UInt32 | DataType::UInt64
        )
    {
        return copy_key_array::<KInput, KOutput>(keys);
    }
    if keys.null_count() == 0 {
        keys_into_key_builder(
            diagnostic_receiver,
            keys.values()
                .iter()
                .map(|value| value.to_usize().ok_or(()).map(Some)),
            lookup,
        )
    } else {
        keys_into_key_builder(
            diagnostic_receiver,
            keys.iter()
                .map(|value| value.map(|value| value.to_usize().ok_or(())).transpose()),
            lookup,
        )
    }
}

fn copy_key_array<KInput: ArrowDictionaryKeyType, KOutput: ArrowDictionaryKeyType>(
    keys: &PrimitiveArray<KInput>,
) -> DictionaryKeyArrayBuilder<KOutput> {
    assert_eq!(KInput::DATA_TYPE, KOutput::DATA_TYPE);
    let values = keys.values().inner().as_slice();
    let mut buffer = MutableBuffer::new(values.len());
    buffer.extend_from_slice(values);
    let mut builder = DictionaryKeyArrayBuilder::<KOutput>::from_buffer(keys.len(), buffer);
    builder.null_buffer = keys.nulls().map(|nulls| {
        let validity = nulls.inner().sliced();
        let mut buffer = MutableBuffer::new(validity.len());
        buffer.extend_from_slice(validity.as_slice());
        buffer
    });
    builder
}

#[inline]
fn keys_into_key_builder<
    'a,
    KOutput: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: impl ExactSizeIterator<Item = Result<Option<usize>, ()>>,
    lookup: Option<&[Option<usize>]>,
) -> DictionaryKeyArrayBuilder<KOutput> {
    match lookup {
        Some(lookup) => collect_key_indexes(
            diagnostic_receiver,
            keys.map(|index| {
                index.map(|index| index.and_then(|index| lookup.get(index).copied().flatten()))
            }),
        ),
        None => collect_key_indexes(diagnostic_receiver, keys),
    }
}

#[inline]
pub(crate) fn collect_key_indexes<
    'a,
    KOutput: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: impl ExactSizeIterator<Item = Result<Option<usize>, ()>>,
) -> DictionaryKeyArrayBuilder<KOutput> {
    let mut builder = DictionaryKeyArrayBuilder::<KOutput>::new(keys.len());
    let mut writer = builder.get_writer();
    let mut key_overflows = 0;

    for (key_index, value_index) in keys.enumerate() {
        let value_index = match value_index {
            Ok(value_index) => value_index,
            Err(()) => {
                key_overflows += 1;
                None
            }
        };
        if let Some(value_index) = value_index {
            if unsafe {
                writer
                    .set_value_index_unchecked(key_index, value_index)
                    .is_ok()
            } {
                continue;
            }
            key_overflows += 1;
        }
        unsafe { writer.set_null_unchecked(key_index) };
    }
    report_key_overflows(diagnostic_receiver, key_overflows);
    builder
}

pub(crate) fn report_key_overflows<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    key_overflows: usize,
) {
    if key_overflows > 0 {
        diagnostic_receiver.add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
            format!(
                "Encountered {key_overflows} value(s) which could not be stored due to key overflow"
            )
        });
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DictionaryArrowKeyArray {
    Int8(PrimitiveArray<Int8Type>),
    Int16(PrimitiveArray<Int16Type>),
    Int32(PrimitiveArray<Int32Type>),
    Int64(PrimitiveArray<Int64Type>),

    UInt8(PrimitiveArray<UInt8Type>),
    UInt16(PrimitiveArray<UInt16Type>),
    UInt32(PrimitiveArray<UInt32Type>),
    UInt64(PrimitiveArray<UInt64Type>),
}

impl DictionaryArrowKeyArray {
    pub fn as_array(&self) -> &dyn Array {
        match self {
            DictionaryArrowKeyArray::Int8(a) => a,
            DictionaryArrowKeyArray::Int16(a) => a,
            DictionaryArrowKeyArray::Int32(a) => a,
            DictionaryArrowKeyArray::Int64(a) => a,
            DictionaryArrowKeyArray::UInt8(a) => a,
            DictionaryArrowKeyArray::UInt16(a) => a,
            DictionaryArrowKeyArray::UInt32(a) => a,
            DictionaryArrowKeyArray::UInt64(a) => a,
        }
    }

    pub fn len(&self) -> usize {
        self.as_array().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_array().is_empty()
    }

    pub fn is_null(&self, key_index: usize) -> bool {
        self.as_array().is_null(key_index)
    }

    pub fn null_count(&self) -> usize {
        self.as_array().null_count()
    }

    pub fn nulls(&self) -> Option<NullBuffer> {
        self.as_array().nulls().cloned()
    }

    pub fn data_type(&self) -> DictionaryKeyType {
        match self {
            DictionaryArrowKeyArray::Int8(_) => DictionaryKeyType::Int8,
            DictionaryArrowKeyArray::Int16(_) => DictionaryKeyType::Int16,
            DictionaryArrowKeyArray::Int32(_) => DictionaryKeyType::Int32,
            DictionaryArrowKeyArray::Int64(_) => DictionaryKeyType::Int64,
            DictionaryArrowKeyArray::UInt8(_) => DictionaryKeyType::UInt8,
            DictionaryArrowKeyArray::UInt16(_) => DictionaryKeyType::UInt16,
            DictionaryArrowKeyArray::UInt32(_) => DictionaryKeyType::UInt32,
            DictionaryArrowKeyArray::UInt64(_) => DictionaryKeyType::UInt64,
        }
    }

    fn get_value_index_for_key_index(&self, key_index: usize) -> Option<usize> {
        if key_index >= self.len() || self.is_null(key_index) {
            return None;
        }

        unsafe {
            Some(match self {
                DictionaryArrowKeyArray::Int8(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::Int16(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::Int32(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::Int64(array) => array.value_unchecked(key_index) as usize,

                DictionaryArrowKeyArray::UInt8(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::UInt16(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::UInt32(array) => array.value_unchecked(key_index) as usize,
                DictionaryArrowKeyArray::UInt64(array) => array.value_unchecked(key_index) as usize,
            })
        }
    }

    pub fn iter(&self) -> DictionaryArrowKeyArrayIter<'_> {
        match self {
            DictionaryArrowKeyArray::Int8(a) => DictionaryArrowKeyArrayIter::Int8(a.iter()),
            DictionaryArrowKeyArray::Int16(a) => DictionaryArrowKeyArrayIter::Int16(a.iter()),
            DictionaryArrowKeyArray::Int32(a) => DictionaryArrowKeyArrayIter::Int32(a.iter()),
            DictionaryArrowKeyArray::Int64(a) => DictionaryArrowKeyArrayIter::Int64(a.iter()),
            DictionaryArrowKeyArray::UInt8(a) => DictionaryArrowKeyArrayIter::UInt8(a.iter()),
            DictionaryArrowKeyArray::UInt16(a) => DictionaryArrowKeyArrayIter::UInt16(a.iter()),
            DictionaryArrowKeyArray::UInt32(a) => DictionaryArrowKeyArrayIter::UInt32(a.iter()),
            DictionaryArrowKeyArray::UInt64(a) => DictionaryArrowKeyArrayIter::UInt64(a.iter()),
        }
    }
}

macro_rules! impl_from_key_array {
    ($arrow_ty:ty, $variant:ident) => {
        impl From<PrimitiveArray<$arrow_ty>> for DictionaryKeyArray {
            fn from(value: PrimitiveArray<$arrow_ty>) -> DictionaryKeyArray {
                DictionaryKeyArray::KeyArray(DictionaryArrowKeyArray::$variant(value))
            }
        }

        impl<'a> From<&'a PrimitiveArray<$arrow_ty>> for DictionaryKeyArray {
            fn from(value: &'a PrimitiveArray<$arrow_ty>) -> DictionaryKeyArray {
                DictionaryKeyArray::KeyArray(DictionaryArrowKeyArray::$variant(value.clone()))
            }
        }
    };
}

impl_from_key_array!(Int8Type, Int8);
impl_from_key_array!(Int16Type, Int16);
impl_from_key_array!(Int32Type, Int32);
impl_from_key_array!(Int64Type, Int64);
impl_from_key_array!(UInt8Type, UInt8);
impl_from_key_array!(UInt16Type, UInt16);
impl_from_key_array!(UInt32Type, UInt32);
impl_from_key_array!(UInt64Type, UInt64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DictionaryKeyType {
    Int8,
    Int16,
    Int32,
    Int64,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
}

pub(crate) fn widen_result_key_type(
    mut key_type: DictionaryKeyType,
    max_value_index: usize,
) -> DictionaryKeyType {
    loop {
        key_type = match key_type {
            DictionaryKeyType::Int8 if i8::try_from(max_value_index).is_err() => {
                DictionaryKeyType::Int16
            }
            DictionaryKeyType::Int16 if i16::try_from(max_value_index).is_err() => {
                DictionaryKeyType::Int32
            }
            DictionaryKeyType::Int32 if i32::try_from(max_value_index).is_err() => {
                DictionaryKeyType::Int64
            }
            DictionaryKeyType::Int64 if i64::try_from(max_value_index).is_err() => {
                DictionaryKeyType::UInt64
            }
            DictionaryKeyType::UInt8 if u8::try_from(max_value_index).is_err() => {
                DictionaryKeyType::UInt16
            }
            DictionaryKeyType::UInt16 if u16::try_from(max_value_index).is_err() => {
                DictionaryKeyType::UInt32
            }
            DictionaryKeyType::UInt32 if u32::try_from(max_value_index).is_err() => {
                DictionaryKeyType::UInt64
            }
            _ => return key_type,
        };
    }
}

pub enum DictionaryArrowKeyArrayIter<'a> {
    Int8(PrimitiveIter<'a, Int8Type>),
    Int16(PrimitiveIter<'a, Int16Type>),
    Int32(PrimitiveIter<'a, Int32Type>),
    Int64(PrimitiveIter<'a, Int64Type>),

    UInt8(PrimitiveIter<'a, UInt8Type>),
    UInt16(PrimitiveIter<'a, UInt16Type>),
    UInt32(PrimitiveIter<'a, UInt32Type>),
    UInt64(PrimitiveIter<'a, UInt64Type>),
}

impl<'a> Iterator for DictionaryArrowKeyArrayIter<'a> {
    type Item = Option<usize>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            DictionaryArrowKeyArrayIter::Int8(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::Int16(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::Int32(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::Int64(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::UInt8(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::UInt16(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::UInt32(i) => i.next().map(|v| v.map(|v| v as usize)),
            DictionaryArrowKeyArrayIter::UInt64(i) => i.next().map(|v| v.map(|v| v as usize)),
        }
    }
}

fn get_bool_array_value_index_for_key_index(
    array: &BooleanArray,
    key_index: usize,
) -> Option<usize> {
    (key_index < array.len() && !array.is_null(key_index))
        .then(|| unsafe { array.value_unchecked(key_index) })
        .map(|b| b as usize)
}

pub(crate) struct DictionaryKeyArrayBuilder<K: ArrowDictionaryKeyType> {
    key_length: usize,
    key_bit_length: usize,
    key_buffer: MutableBuffer,
    null_buffer: Option<MutableBuffer>,
    marker: PhantomData<K>,
}

impl<K: ArrowDictionaryKeyType> DictionaryKeyArrayBuilder<K> {
    pub fn new(key_length: usize) -> DictionaryKeyArrayBuilder<K> {
        let key_byte_length = size_of::<K::Native>()
            .checked_mul(key_length)
            .expect("dictionary key buffer size overflow");
        Self::from_buffer(key_length, MutableBuffer::from_len_zeroed(key_byte_length))
    }

    fn from_buffer(key_length: usize, key_buffer: MutableBuffer) -> Self {
        debug_assert_eq!(key_buffer.len(), key_length * size_of::<K::Native>());
        Self {
            key_length,
            key_bit_length: arrow::util::bit_util::ceil(key_length, 8),
            key_buffer,
            null_buffer: None,
            marker: Default::default(),
        }
    }

    pub fn new_null(key_length: usize) -> DictionaryKeyArrayBuilder<K> {
        let mut builder = Self::new(key_length);
        builder.null_buffer = Some(MutableBuffer::from_len_zeroed(builder.key_bit_length));
        builder
    }

    pub fn get_writer(&mut self) -> DictionaryKeyArrayWriter<'_, K> {
        DictionaryKeyArrayWriter {
            key_bit_length: self.key_bit_length,
            key_builder: self.key_buffer.typed_data_mut::<K::Native>().as_mut_ptr(),
            null_buffer: &mut self.null_buffer,
        }
    }

    pub fn has_nulls(&self) -> bool {
        // Sparse replacements can fill every null in a copied bitmap.
        self.null_buffer.as_ref().is_some_and(|buffer| {
            arrow::util::bit_chunk_iterator::UnalignedBitChunk::new(
                buffer.as_slice(),
                0,
                self.key_length,
            )
            .count_ones()
                != self.key_length
        })
    }

    pub fn finish(self) -> PrimitiveArray<K> {
        PrimitiveArray::<K>::new(
            self.key_buffer.into(),
            self.null_buffer
                .and_then(|v| NullBufferBuilder::new_from_buffer(v, self.key_length).build()),
        )
    }
}

pub(crate) struct DictionaryKeyArrayWriter<'a, K: ArrowDictionaryKeyType> {
    key_bit_length: usize,
    key_builder: *mut K::Native,
    null_buffer: &'a mut Option<MutableBuffer>,
}

impl<K: ArrowDictionaryKeyType> DictionaryKeyArrayWriter<'_, K> {
    #[inline]
    pub fn get_typed_value_index(value_index: usize) -> Result<K::Native, DictionaryValueError> {
        <K as ArrowPrimitiveType>::Native::from_usize(value_index).ok_or(
            DictionaryValueError::KeyOverflow {
                value_index,
                key_data_type: K::DATA_TYPE,
            },
        )
    }

    /// Returns an error if the value index cannot be represented by the key type.
    ///
    /// # Safety
    ///
    /// Calling this method with an out-of-bounds index is *[undefined behavior]*.
    #[inline]
    pub unsafe fn set_value_index_unchecked(
        &mut self,
        key_index: usize,
        value_index: usize,
    ) -> Result<(), DictionaryValueError> {
        let value_index = Self::get_typed_value_index(value_index)?;

        unsafe { self.set_value_index_typed_unchecked(key_index, value_index) };
        Ok(())
    }

    /// # Safety
    ///
    /// Calling this method with an out-of-bounds index is *[undefined behavior]*.
    pub unsafe fn set_value_index_typed_unchecked(
        &mut self,
        key_index: usize,
        value_index: K::Native,
    ) {
        unsafe { *self.key_builder.add(key_index) = value_index }
    }

    /// Marks an existing copied key as valid after assigning its new index.
    ///
    /// # Safety
    ///
    /// Calling this method with an out-of-bounds index is *[undefined behavior]*.
    pub unsafe fn set_valid_unchecked(&mut self, key_index: usize) {
        if let Some(buffer) = self.null_buffer {
            let ptr = buffer.typed_data_mut::<u8>().as_mut_ptr();
            unsafe { *ptr.add(key_index / 8) |= 1 << (key_index % 8) };
        }
    }

    /// # Safety
    ///
    /// Calling this method with an out-of-bounds index is *[undefined behavior]*.
    pub unsafe fn set_null_unchecked(&mut self, key_index: usize) {
        unsafe {
            ensure_null_buffer_and_push_null(self.null_buffer, key_index, self.key_bit_length)
        }
    }
}

pub(crate) unsafe fn ensure_null_buffer_and_push_null(
    null_buffer: &mut Option<MutableBuffer>,
    index: usize,
    key_bit_length: usize,
) {
    if let Some(buffer) = null_buffer {
        let ptr = buffer.typed_data_mut::<u8>().as_mut_ptr();

        let i = index / 8;
        let b = 1 << (index % 8);

        unsafe { *ptr.add(i) &= !b };
    } else {
        let mut buffer = MutableBuffer::new(key_bit_length).with_bitset(key_bit_length, true);

        let ptr = buffer.typed_data_mut::<u8>().as_mut_ptr();

        let i = index / 8;
        let b = 1 << (index % 8);

        unsafe { *ptr.add(i) &= !b };

        *null_buffer = Some(buffer);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_helpers::{run_bound_diagnostic_test, run_bound_diagnostic_test_with_level};

    /// Scenario: Every primitive input width supplies sliced nullable keys for copying or identity and short, nullable remapping tables.
    /// Guarantees: Copies retain initialized bytes, and materialization preserves row order and nulls without unexpected overflow warnings.
    #[test]
    fn key_builder_preserves_primitive_remaps_and_sliced_nulls() {
        fn check<K: ArrowDictionaryKeyType>()
        where
            DictionaryKeyArray: From<PrimitiveArray<K>>,
        {
            run_bound_diagnostic_test(
                |receiver| {
                    let input = PrimitiveArray::<K>::from_iter(
                        [Some(99), Some(3), None, Some(0), Some(1), Some(4)].map(|value| {
                            value.map(|value| K::Native::from_usize(value).expect("fits"))
                        }),
                    )
                    .slice(1, 5);
                    let copied = DictionaryKeyArray::from(input.clone())
                        .copy_key_builder::<K>()
                        .expect("materialized keys support copying")
                        .finish();
                    assert_eq!(copied, input);
                    assert_eq!(copied.values(), input.values());
                    for (lookup, expected) in [
                        (None, vec![Some(3), None, Some(0), Some(1), Some(4)]),
                        (
                            Some(vec![Some(7), None, Some(8), Some(9)]),
                            vec![Some(9), None, Some(7), None, None],
                        ),
                        (Some(vec![]), vec![None; 5]),
                    ] {
                        let output = DictionaryKeyArray::from(input.clone())
                            .into_key_array::<UInt16Type, _>(receiver, lookup);
                        assert_eq!(output.iter().collect::<Vec<_>>(), expected);
                    }
                },
                |diagnostics| assert!(diagnostics.is_empty()),
            );
        }
        check::<Int8Type>();
        check::<Int16Type>();
        check::<Int32Type>();
        check::<Int64Type>();
        check::<UInt8Type>();
        check::<UInt16Type>();
        check::<UInt32Type>();
        check::<UInt64Type>();
    }

    /// Scenario: Narrow output types receive invalid signed keys and repeated overflows through primitive, Boolean, unique, and scalar keys.
    /// Guarantees: Boundary indexes survive, only overflowing rows become null, and one expression-bound warning counts affected rows even for cached indexes.
    #[test]
    fn key_builder_reports_overflows_for_each_referenced_row() {
        fn check<K: ArrowDictionaryKeyType>(max: usize) {
            let overflow = max + 1;
            let cases = [
                (
                    DictionaryKeyArray::from(UInt64Array::from(vec![
                        Some(max as u64),
                        Some(overflow as u64),
                        None,
                        Some(overflow as u64),
                    ])),
                    None,
                    vec![Some(max), None, None, None],
                    2,
                ),
                (
                    DictionaryKeyArray::from(Int8Array::from(vec![
                        Some(0),
                        Some(1),
                        Some(1),
                        None,
                        Some(2),
                        Some(-1),
                        Some(99),
                    ])),
                    Some(vec![Some(max), Some(overflow), None]),
                    vec![Some(max), None, None, None, None, None, None],
                    3,
                ),
                (
                    DictionaryKeyArray::BooleanArray {
                        data_type: DictionaryKeyType::Int8,
                        values: BooleanArray::from(vec![Some(false), Some(true), None, Some(true)]),
                    },
                    Some(vec![Some(max), Some(overflow)]),
                    vec![Some(max), None, None, None],
                    2,
                ),
                (
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 6),
                    Some(vec![Some(max), Some(overflow), None]),
                    vec![Some(max), None, None, None, None, None],
                    1,
                ),
                (
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 3,
                        value_index: Some(1),
                    },
                    Some(vec![Some(max), Some(overflow)]),
                    vec![None; 3],
                    3,
                ),
            ];
            for (keys, lookup, expected, overflows) in cases {
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let output = keys
                                .clone()
                                .into_key_array::<K, _>(receiver, lookup.clone());
                            assert_eq!(
                                output
                                    .iter()
                                    .map(|value| value.map(|value| value.as_usize()))
                                    .collect::<Vec<_>>(),
                                expected,
                            );
                        },
                        |diagnostics| {
                            let enabled = level == ColumnarEngineDiagnosticLevel::Warn;
                            assert_eq!(diagnostics.len(), usize::from(enabled));
                            if enabled {
                                assert_eq!(
                                    diagnostics[0].get_diagnostic_level(),
                                    ColumnarEngineDiagnosticLevel::Warn
                                );
                                assert_eq!(
                                    diagnostics[0].get_message(),
                                    format!(
                                        "Encountered {overflows} value(s) which could not be stored due to key overflow"
                                    ),
                                );
                            }
                        },
                    );
                }
            }
        }
        check::<Int8Type>(i8::MAX as usize);
        check::<UInt8Type>(u8::MAX as usize);
        check::<Int16Type>(i16::MAX as usize);
        check::<UInt16Type>(u16::MAX as usize);
        if usize::BITS > 32 {
            check::<Int32Type>(i32::MAX as usize);
            check::<UInt32Type>(u32::MAX as usize);
            check::<Int64Type>(i64::MAX as usize);
        }
    }

    /// Scenario: Sliced signed keys of every width contain repeated negatives, with and without nulls or enabled warnings.
    /// Guarantees: Negative keys become null even for UInt64 output, valid keys survive, and one warning counts only rejected non-null rows.
    #[test]
    fn key_builder_rejects_negative_input_keys() {
        fn check<K: ArrowDictionaryKeyType>()
        where
            K::Native: From<i8>,
            DictionaryKeyArray: From<PrimitiveArray<K>>,
        {
            for nullable in [false, true] {
                let mut values = vec![Some(-1_i8), Some(-1), Some(0), Some(1), Some(-1)];
                let mut expected = vec![None, Some(0), Some(1), None];
                if nullable {
                    values.push(None);
                    expected.push(None);
                }
                let input = PrimitiveArray::<K>::from_iter(
                    values.into_iter().map(|value| value.map(K::Native::from)),
                );
                let input = input.slice(1, input.len() - 1);
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let output = DictionaryKeyArray::from(input.clone())
                                .into_key_array::<UInt64Type, _>(receiver, None);
                            assert_eq!(output.iter().collect::<Vec<_>>(), expected);
                        },
                        |diagnostics| {
                            let enabled = level == ColumnarEngineDiagnosticLevel::Warn;
                            assert_eq!(diagnostics.len(), usize::from(enabled));
                            if enabled {
                                assert_eq!(
                                    diagnostics[0].get_message(),
                                    "Encountered 2 value(s) which could not be stored due to key overflow",
                                );
                            }
                        },
                    );
                }
            }
        }
        check::<Int8Type>();
        check::<Int16Type>();
        check::<Int32Type>();
        check::<Int64Type>();
    }

    /// Scenario: UInt64 keys exceed a 32-bit index range, with and without nulls or remapping.
    /// Guarantees: Keys fitting usize retain existing behavior, while oversized input indexes become null and warn even on the unsigned identity path.
    #[test]
    fn key_builder_checks_input_index_capacity() {
        for nullable in [false, true] {
            let mut input = vec![Some(u64::MAX), Some(0), Some(u64::MAX)];
            if nullable {
                input.push(None);
            }
            for lookup in [None, Some(vec![Some(7)])] {
                let fits = usize::try_from(u64::MAX).is_ok();
                let mut expected = if lookup.is_some() {
                    vec![None, Some(7), None]
                } else {
                    vec![fits.then_some(u64::MAX), Some(0), fits.then_some(u64::MAX)]
                };
                if nullable {
                    expected.push(None);
                }
                run_bound_diagnostic_test(
                    |receiver| {
                        let output = DictionaryKeyArray::from(UInt64Array::from(input.clone()))
                            .into_key_array::<UInt64Type, _>(receiver, lookup);
                        assert_eq!(output.iter().collect::<Vec<_>>(), expected);
                    },
                    |diagnostics| {
                        assert_eq!(diagnostics.len(), usize::from(!fits));
                        if !fits {
                            assert_eq!(
                                diagnostics[0].get_message(),
                                "Encountered 2 value(s) which could not be stored due to key overflow",
                            );
                        }
                    },
                );
            }
        }
    }

    /// Scenario: Implicit indexes cross a narrow output boundary without a lookup table.
    /// Guarantees: Materialization writes the largest representable key and nulls every later overflowing row instead of leaving valid zero keys.
    #[test]
    fn key_builder_checks_implicit_index_capacity() {
        run_bound_diagnostic_test(
            |receiver| {
                let keys = DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt16, 258);
                let output = keys.into_key_array::<UInt8Type, _>(receiver, None);
                assert_eq!(
                    output.iter().collect::<Vec<_>>(),
                    (0..258)
                        .map(|index| u8::try_from(index).ok())
                        .collect::<Vec<_>>(),
                );
            },
            |diagnostics| {
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(
                    diagnostics[0].get_message(),
                    "Encountered 2 value(s) which could not be stored due to key overflow",
                );
            },
        );
    }

    /// Scenario: Implicit unique keys would overflow the UInt64 output buffer's byte length.
    /// Guarantees: Materialization panics before allocation or unchecked writes, even without overflow checks enabled.
    #[test]
    #[should_panic(expected = "dictionary key buffer size overflow")]
    fn key_builder_rejects_overflowing_unique_allocation() {
        run_bound_diagnostic_test(
            |receiver| {
                let length = usize::MAX / size_of::<u64>() + 1;
                let keys = DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt64, length);
                keys.into_key_array::<UInt64Type, _>(receiver, None);
            },
            |_| {},
        );
    }

    /// Scenario: A null-only scalar would overflow the UInt64 output buffer's byte length.
    /// Guarantees: The null builder rejects oversized allocations before allocating either keys or validity.
    #[test]
    #[should_panic(expected = "dictionary key buffer size overflow")]
    fn key_builder_rejects_overflowing_null_allocation() {
        run_bound_diagnostic_test(
            |receiver| {
                let keys = DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::UInt64,
                    length: usize::MAX / size_of::<u64>() + 1,
                    value_index: None,
                };
                keys.into_key_array::<UInt64Type, _>(receiver, None);
            },
            |_| {},
        );
    }

    /// Scenario: Synthetic keys are empty, scalar, null, or reference only the valid half of a Boolean lookup containing an overflow.
    /// Guarantees: Empty and unused mappings never warn, and valid synthetic keys preserve their exact length, values, and nulls.
    #[test]
    fn key_builder_preserves_synthetic_keys_and_ignores_unused_overflows() {
        run_bound_diagnostic_test(
            |receiver| {
                let boolean = |values| DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(values),
                };
                let scalar = |length, value_index| DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length,
                    value_index,
                };
                let cases = [
                    (
                        boolean(vec![Some(false), Some(true), None]),
                        None,
                        vec![Some(0), Some(1), None],
                    ),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 3),
                        None,
                        vec![Some(0), Some(1), Some(2)],
                    ),
                    (scalar(3, Some(1)), None, vec![Some(1); 3]),
                    (scalar(3, Some(1)), Some(vec![Some(9)]), vec![None; 3]),
                    (scalar(3, None), Some(vec![Some(256)]), vec![None; 3]),
                    (scalar(0, Some(1)), Some(vec![Some(0), Some(256)]), vec![]),
                    (boolean(vec![]), Some(vec![Some(256), Some(256)]), vec![]),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 0),
                        Some(vec![Some(256)]),
                        vec![],
                    ),
                    (
                        DictionaryKeyArray::from(UInt8Array::from(Vec::<u8>::new())),
                        Some(vec![Some(256)]),
                        vec![],
                    ),
                    (
                        boolean(vec![Some(false), None, Some(false)]),
                        Some(vec![Some(7), Some(256)]),
                        vec![Some(7), None, Some(7)],
                    ),
                    (
                        boolean(vec![Some(true), Some(false)]),
                        Some(vec![Some(7)]),
                        vec![None, Some(7)],
                    ),
                ];
                for (keys, lookup, expected) in cases {
                    let output = keys.into_key_array::<UInt8Type, _>(receiver, lookup);
                    assert_eq!(output.iter().collect::<Vec<_>>(), expected);
                }
                let output =
                    scalar(1, Some(usize::MAX)).into_key_array::<UInt64Type, _>(receiver, None);
                assert_eq!(output.value(0), usize::MAX as u64);
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Implicit keys are constructed below, at, and above each signed and unsigned key capacity.
    /// Guarantees: Construction preserves sufficient types, widens at the first unrepresentable index, and handles empty or huge lengths without buffers.
    #[test]
    fn unique_value_keys_widen_at_capacity() {
        for (data_type, capacity, wider_type) in [
            (DictionaryKeyType::Int8, 1u64 << 7, DictionaryKeyType::Int16),
            (DictionaryKeyType::UInt8, 1 << 8, DictionaryKeyType::UInt16),
            (DictionaryKeyType::Int16, 1 << 15, DictionaryKeyType::Int32),
            (
                DictionaryKeyType::UInt16,
                1 << 16,
                DictionaryKeyType::UInt32,
            ),
            (DictionaryKeyType::Int32, 1 << 31, DictionaryKeyType::Int64),
            (
                DictionaryKeyType::UInt32,
                1 << 32,
                DictionaryKeyType::UInt64,
            ),
            (DictionaryKeyType::Int64, 1 << 63, DictionaryKeyType::UInt64),
        ] {
            if let Ok(capacity) = usize::try_from(capacity) {
                for length in [capacity - 1, capacity, capacity + 1] {
                    let keys = DictionaryKeyArray::new_unique_values(data_type.clone(), length);
                    let expected_type = if length > capacity {
                        wider_type.clone()
                    } else {
                        data_type.clone()
                    };
                    assert_eq!(keys.data_type(), expected_type);
                    assert_eq!(keys.len(), length);
                    assert_eq!(
                        keys.get_value_index_for_key_index(length - 1),
                        Some(length - 1)
                    );
                    assert_eq!(keys.get_value_index_for_key_index(length), None);
                }
            }
        }

        for data_type in [
            DictionaryKeyType::Int8,
            DictionaryKeyType::Int16,
            DictionaryKeyType::Int32,
            DictionaryKeyType::Int64,
            DictionaryKeyType::UInt8,
            DictionaryKeyType::UInt16,
            DictionaryKeyType::UInt32,
            DictionaryKeyType::UInt64,
        ] {
            for length in [0, 1] {
                let keys = DictionaryKeyArray::new_unique_values(data_type.clone(), length);
                assert_eq!(keys.data_type(), data_type);
                assert_eq!(keys.len(), length);
                assert_eq!(keys.get_value_index_for_key_index(length), None);
            }
        }

        let keys = DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt64, usize::MAX);
        assert_eq!(keys.data_type(), DictionaryKeyType::UInt64);
        assert_eq!(
            keys.get_value_index_for_key_index(usize::MAX - 1),
            Some(usize::MAX - 1),
        );
    }

    /// Scenario: Primitive and Boolean key arrays contain valid keys, null keys, and boundary indexes.
    /// Guarantees: Key lookup maps valid values, preserves nulls, and safely rejects the first out-of-range index.
    #[test]
    fn key_arrays_map_values_and_enforce_bounds() {
        let primitive = DictionaryKeyArray::from(Int16Array::from(vec![Some(2), None, Some(0)]));
        assert_eq!(primitive.get_value_index_for_key_index(0), Some(2));
        assert_eq!(primitive.get_value_index_for_key_index(1), None);
        assert_eq!(primitive.get_value_index_for_key_index(3), None);

        let boolean = DictionaryKeyArray::BooleanArray {
            data_type: DictionaryKeyType::Int8,
            values: BooleanArray::from(vec![Some(false), Some(true), None]),
        };
        assert_eq!(boolean.get_value_index_for_key_index(0), Some(0));
        assert_eq!(boolean.get_value_index_for_key_index(1), Some(1));
        assert_eq!(boolean.get_value_index_for_key_index(2), None);
        assert_eq!(boolean.get_value_index_for_key_index(3), None);
    }

    /// Scenario: Synthetic unique, scalar, and null key layouts represent dictionary columns without Arrow buffers.
    /// Guarantees: Metadata, validity, and boundary lookup are correct for every synthetic layout.
    #[test]
    fn synthetic_key_arrays_report_metadata_and_validity() {
        let unique = DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt16, 2);
        assert_eq!(unique.len(), 2);
        assert!(!unique.is_empty());
        assert!(!unique.is_null());
        assert!(unique.nulls().is_none());
        assert_eq!(unique.data_type(), DictionaryKeyType::UInt16);
        assert_eq!(unique.get_value_index_for_key_index(1), Some(1));
        assert_eq!(unique.get_value_index_for_key_index(2), None);

        let null = DictionaryKeyArray::SingleValue {
            data_type: DictionaryKeyType::Int32,
            length: 2,
            value_index: None,
        };
        assert!(null.is_null());
        assert_eq!(null.nulls().unwrap().null_count(), 2);
        assert_eq!(null.get_value_index_for_key_index(2), None);
    }
}
