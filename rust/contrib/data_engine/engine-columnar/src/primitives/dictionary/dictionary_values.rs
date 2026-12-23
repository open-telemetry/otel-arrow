// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::{borrow::Borrow, fmt::Display, hash::Hash, marker::PhantomData, rc::Rc};

use arrow::buffer::BooleanBuffer;

use ahash::RandomState;
use arrow::{array::*, buffer::*, datatypes::*};
use chrono::{DateTime, TimeZone, Utc};
use indexmap::IndexSet;
use otel_arrow_contrib_data_engine_expressions::ExpressionError;
use thiserror::Error;

use crate::*;

pub(crate) type ValueOrRefSet<'a> = GenericSet<ValueOrRef<'a>>;
pub(crate) type GenericSet<T> = IndexSet<T, RandomState>;
/// Dense source-index remapping, allocated only after the first null or duplicate.
pub(crate) type IndexLookup = Option<Vec<Option<usize>>>;
pub(crate) type SetWithLookup<T> = (GenericSet<T>, IndexLookup);

pub(crate) struct TransformOutcome<T, TFailures = Vec<IndexedFailure>> {
    pub output: T,
    pub failures: TFailures,
}

pub(crate) struct IndexedFailure<TError = ExpressionError> {
    pub source_index: usize,
    pub error: DictionaryComparisonFailure<TError>,
}

pub(crate) type ValueEvaluationOutcome<'a, TError> =
    TransformOutcome<SetWithLookup<ValueOrRef<'a>>, Vec<IndexedFailure<TError>>>;

// Infallible transforms only need category totals.
#[derive(Default)]
pub(crate) struct ConversionFailures {
    integer: usize,
    datetime: usize,
    other: Vec<DictionaryValueError>,
}

#[derive(Debug, Clone)]
pub enum DictionaryValueArray<'a> {
    Array(DictionaryArrowValueArray),
    Vec(Rc<Vec<ValueOrRef<'a>>>),
    Set(Rc<ValueOrRefSet<'a>>),
    Boolean,
}

impl DictionaryValueArray<'_> {
    pub fn len(&self) -> usize {
        match self {
            DictionaryValueArray::Array(a) => a.len(),
            DictionaryValueArray::Vec(a) => a.len(),
            DictionaryValueArray::Set(a) => a.len(),
            DictionaryValueArray::Boolean => 2,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            DictionaryValueArray::Array(a) => a.is_empty(),
            DictionaryValueArray::Vec(a) => a.is_empty(),
            DictionaryValueArray::Set(a) => a.is_empty(),
            DictionaryValueArray::Boolean => false,
        }
    }

    pub fn is_null(&self) -> bool {
        match self {
            DictionaryValueArray::Array(a) => a.null_count() == a.len(),
            DictionaryValueArray::Vec(a) => a.iter().all(|v| matches!(v, ValueOrRef::Null)),
            DictionaryValueArray::Set(a) => a.iter().all(|v| matches!(v, ValueOrRef::Null)),
            DictionaryValueArray::Boolean => false,
        }
    }

    pub fn nulls(&self) -> Option<NullBuffer> {
        match self {
            DictionaryValueArray::Array(a) => a.nulls(),
            DictionaryValueArray::Vec(a) => {
                build_null_buffer(a.iter().map(|value| matches!(value, ValueOrRef::Null)))
            }
            DictionaryValueArray::Set(a) => {
                build_null_buffer(a.iter().map(|value| matches!(value, ValueOrRef::Null)))
            }
            DictionaryValueArray::Boolean => None,
        }
    }
}

impl<'a> DictionaryValueArray<'a> {
    /// Reuses UTF-8 storage or deduplicates string conversions, preserving nulls via the lookup.
    pub fn into_string_array<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    ) -> (StringArray, IndexLookup) {
        self.transform_into_array(
            diagnostic_receiver,
            |a| match a {
                DictionaryArrowValueArray::Utf8(s) => Ok(s),
                a => Err(a),
            },
            |v| match v {
                ValueOrRef::Null => None,
                v => Some(v.to_string()),
            },
            StringArray::from_iter_values,
        )
    }

    pub fn get_value_at(&self, index: usize) -> Result<ValueOrRef<'a>, DictionaryValueError> {
        match self {
            DictionaryValueArray::Array(a) => a.get_value_at(index),
            DictionaryValueArray::Vec(a) => Ok(a.get(index).cloned().unwrap_or(ValueOrRef::Null)),
            DictionaryValueArray::Set(a) => {
                Ok(a.get_index(index).cloned().unwrap_or(ValueOrRef::Null))
            }
            DictionaryValueArray::Boolean => Ok(match index {
                0 => ValueOrRef::Boolean(false),
                1 => ValueOrRef::Boolean(true),
                _ => ValueOrRef::Null,
            }),
        }
    }

    /// Deduplicates non-null values, retaining source-indexed failures only when requested.
    pub(crate) fn into_set(
        self,
        track_failures: bool,
    ) -> ValueEvaluationOutcome<'a, ExpressionError> {
        let output = match self {
            DictionaryValueArray::Vec(a) => match Rc::try_unwrap(a) {
                Ok(a) => iter_into_set(a.into_iter()),
                Err(a) => iter_into_set(a.iter().cloned()),
            },
            DictionaryValueArray::Set(a) if !a.contains(&ValueOrRef::Null) => {
                (Rc::unwrap_or_clone(a), None)
            }
            values => return values.evaluate_into_set(track_failures, Clone::clone),
        };

        TransformOutcome {
            output,
            failures: Vec::new(),
        }
    }

    /// Transforms each stored value, treating conversion failures as null inputs.
    /// Conversion warnings are aggregated by category and count stored entries, not referencing rows.
    pub fn transform_into_set<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>, FTransform>(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        transform: FTransform,
    ) -> (ValueOrRefSet<'a>, IndexLookup)
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> ValueOrRef<'a>,
    {
        let outcome = self.evaluate_into_set(
            diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn),
            transform,
        );
        report_comparison_failures(
            diagnostic_receiver,
            outcome.failures.into_iter().map(|failure| failure.error),
        );
        outcome.output
    }

    pub(crate) fn evaluate_into_set<FTransform, TResult>(
        self,
        track_failures: bool,
        transform: FTransform,
    ) -> ValueEvaluationOutcome<'a, TResult::Error>
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
        TResult: ValueEvaluationResult<'a>,
    {
        self.collect_values(SetValueCollector {
            transform,
            track_failures,
        })
    }

    pub(crate) fn evaluate_prefix_into_set<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FTransform,
        TResult,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        length: usize,
        transform: FTransform,
    ) -> SetWithLookup<ValueOrRef<'a>>
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
        TResult: ValueEvaluationResult<'a>,
    {
        debug_assert!(length <= self.len());
        let collector = SetValueCollector {
            transform,
            track_failures: diagnostic_receiver
                .is_diagnostic_level_enabled(TResult::MAX_DIAGNOSTIC_LEVEL),
        };
        let outcome = if length == self.len() {
            self.collect_values(collector)
        } else {
            self.collect_values(PrefixValueCollector(collector, length))
        };
        report_evaluation_failures(
            diagnostic_receiver,
            outcome.failures.into_iter().map(|failure| failure.error),
            TResult::diagnostic_level,
        );
        outcome.output
    }

    /// Transforms each stored value without deduplicating results or dropping nulls.
    /// Conversion failures and warning aggregation follow `transform_into_set`.
    pub fn transform_into_boolean<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>, FTransform>(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        transform: FTransform,
    ) -> BooleanArray
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> Option<bool>,
    {
        let outcome = self.collect_values(BooleanValueCollector(transform));
        outcome.failures.report(diagnostic_receiver);
        outcome.output
    }

    /// Evaluates Boolean outcomes once, returning failures indexed before any remapping.
    /// Failure storage remains allocation-free until the first error.
    pub(crate) fn evaluate_into_boolean<FCompare, TResult>(
        &self,
        compare: FCompare,
    ) -> TransformOutcome<BooleanArray>
    where
        FCompare: FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
        TResult: BooleanEvaluationResult,
    {
        let mut collector = ComparisonValueCollector(compare);
        match self {
            Self::Array(array) => collect_array_values(collector, array),
            Self::Vec(values) => collector.collect_infallible(values.iter()),
            Self::Set(values) => collector.collect_infallible(values.iter()),
            Self::Boolean => collector
                .collect_infallible([ValueOrRef::Boolean(false), ValueOrRef::Boolean(true)].iter()),
        }
    }

    pub(crate) fn evaluate_prefix_into_boolean<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FCompare,
        TResult: BooleanEvaluationResult,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        length: usize,
        compare: FCompare,
    ) -> BooleanArray
    where
        FCompare: FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
    {
        debug_assert!(length <= self.len());
        let outcome = if length == self.len() {
            self.collect_values(ComparisonValueCollector(compare))
        } else {
            self.collect_values(PrefixValueCollector(
                ComparisonValueCollector(compare),
                length,
            ))
        };
        report_comparison_failures(
            diagnostic_receiver,
            outcome.failures.into_iter().map(|failure| failure.error),
        );
        outcome.output
    }

    /// Reuses matching Arrow storage, otherwise transforms and deduplicates stored values.
    /// Conversion failures and warning aggregation follow `transform_into_set`.
    pub fn transform_into_array<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        TArray: Array,
        T: Hash + Eq,
        FAsArray,
        FTransform,
        FBuild,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        as_array: FAsArray,
        transform: FTransform,
        build: FBuild,
    ) -> (TArray, IndexLookup)
    where
        FAsArray: FnOnce(DictionaryArrowValueArray) -> Result<TArray, DictionaryArrowValueArray>,
        FTransform: FnMut(&ValueOrRef<'a>) -> Option<T>,
        FBuild: FnOnce(indexmap::set::IntoIter<T>) -> TArray,
    {
        let values = match self {
            Self::Array(array) => match as_array(array) {
                Ok(array) => return (array, None),
                Err(array) => Self::Array(array),
            },
            values => values,
        };
        let outcome = values.collect_values(GenericSetValueCollector(transform));
        outcome.failures.report(diagnostic_receiver);
        let (values, lookup) = outcome.output;
        (build(values.into_iter()), lookup)
    }

    fn collect_values<TCollector>(self, mut collector: TCollector) -> TCollector::Output
    where
        TCollector: DictionaryValueCollector<'a>,
    {
        match self {
            DictionaryValueArray::Array(a) => collect_array_values(collector, &a),
            DictionaryValueArray::Vec(a) => collector.collect_infallible(a.iter()),
            DictionaryValueArray::Set(a) => collector.collect_infallible(a.iter()),
            DictionaryValueArray::Boolean => collector
                .collect_infallible([ValueOrRef::Boolean(false), ValueOrRef::Boolean(true)].iter()),
        }
    }
}

impl PartialEq for DictionaryValueArray<'_> {
    fn eq(&self, other: &Self) -> bool {
        let length = self.len();

        if length != other.len() {
            return false;
        }

        for index in 0..length {
            let left = self.get_value_at(index);
            let right = other.get_value_at(index);
            if !match (left, right) {
                (Ok(left), Ok(right)) => left == right,
                (Err(left), Err(right)) => left == right,
                _ => false,
            } {
                return false;
            }
        }

        true
    }
}

#[derive(Debug, Clone)]
pub enum DictionaryArrowValueArray {
    Int8(PrimitiveArray<Int8Type>),
    Int16(PrimitiveArray<Int16Type>),
    Int32(PrimitiveArray<Int32Type>),
    Int64(PrimitiveArray<Int64Type>),

    UInt8(PrimitiveArray<UInt8Type>),
    UInt16(PrimitiveArray<UInt16Type>),
    UInt32(PrimitiveArray<UInt32Type>),
    UInt64(PrimitiveArray<UInt64Type>),

    Float16(PrimitiveArray<Float16Type>),
    Float32(PrimitiveArray<Float32Type>),
    Float64(PrimitiveArray<Float64Type>),

    Utf8(StringArray),
    LargeUtf8(LargeStringArray),

    FixedSizeBinary(FixedSizeBinaryArray),

    TimestampSecond(PrimitiveArray<TimestampSecondType>),
    TimestampMillisecond(PrimitiveArray<TimestampMillisecondType>),
    TimestampMicrosecond(PrimitiveArray<TimestampMicrosecondType>),
    TimestampNanosecond(PrimitiveArray<TimestampNanosecondType>),
}

impl DictionaryArrowValueArray {
    /// Whether converting a stored non-null value to the engine representation can fail.
    pub fn is_fallible_conversion(&self) -> bool {
        match self {
            DictionaryArrowValueArray::UInt64(_)
            | DictionaryArrowValueArray::TimestampSecond(_)
            | DictionaryArrowValueArray::TimestampMillisecond(_)
            | DictionaryArrowValueArray::TimestampMicrosecond(_) => true,
            DictionaryArrowValueArray::Int8(_)
            | DictionaryArrowValueArray::Int16(_)
            | DictionaryArrowValueArray::Int32(_)
            | DictionaryArrowValueArray::Int64(_)
            | DictionaryArrowValueArray::UInt8(_)
            | DictionaryArrowValueArray::UInt16(_)
            | DictionaryArrowValueArray::UInt32(_)
            | DictionaryArrowValueArray::Float16(_)
            | DictionaryArrowValueArray::Float32(_)
            | DictionaryArrowValueArray::Float64(_)
            | DictionaryArrowValueArray::Utf8(_)
            | DictionaryArrowValueArray::LargeUtf8(_)
            | DictionaryArrowValueArray::FixedSizeBinary(_)
            | DictionaryArrowValueArray::TimestampNanosecond(_) => false,
        }
    }

    pub fn as_array(&self) -> &dyn Array {
        match self {
            DictionaryArrowValueArray::Int8(a) => a,
            DictionaryArrowValueArray::Int16(a) => a,
            DictionaryArrowValueArray::Int32(a) => a,
            DictionaryArrowValueArray::Int64(a) => a,
            DictionaryArrowValueArray::UInt8(a) => a,
            DictionaryArrowValueArray::UInt16(a) => a,
            DictionaryArrowValueArray::UInt32(a) => a,
            DictionaryArrowValueArray::UInt64(a) => a,
            DictionaryArrowValueArray::Float16(a) => a,
            DictionaryArrowValueArray::Float32(a) => a,
            DictionaryArrowValueArray::Float64(a) => a,
            DictionaryArrowValueArray::Utf8(a) => a,
            DictionaryArrowValueArray::LargeUtf8(a) => a,
            DictionaryArrowValueArray::FixedSizeBinary(a) => a,
            DictionaryArrowValueArray::TimestampSecond(a) => a,
            DictionaryArrowValueArray::TimestampMillisecond(a) => a,
            DictionaryArrowValueArray::TimestampMicrosecond(a) => a,
            DictionaryArrowValueArray::TimestampNanosecond(a) => a,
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

    fn get_value_at(&self, index: usize) -> Result<ValueOrRef<'static>, DictionaryValueError> {
        if index >= self.len() || self.is_null(index) {
            return Ok(ValueOrRef::Null);
        }

        unsafe {
            match self {
                DictionaryArrowValueArray::Int8(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::Int16(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::Int32(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::Int64(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index)))
                }

                DictionaryArrowValueArray::UInt8(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::UInt16(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::UInt32(array) => {
                    Ok(ValueOrRef::Integer(array.value_unchecked(index) as i64))
                }
                DictionaryArrowValueArray::UInt64(array) => {
                    convert_uint64_value(array.value_unchecked(index))
                }
                DictionaryArrowValueArray::Float16(array) => {
                    Ok(ValueOrRef::Double(array.value_unchecked(index).into()))
                }
                DictionaryArrowValueArray::Float32(array) => {
                    Ok(ValueOrRef::Double(array.value_unchecked(index) as f64))
                }
                DictionaryArrowValueArray::Float64(array) => {
                    Ok(ValueOrRef::Double(array.value_unchecked(index)))
                }

                DictionaryArrowValueArray::Utf8(strings) => Ok(ValueOrRef::String(
                    StringValueOrRef::new_utf8_unvalidated({
                        let offsets = strings.value_offsets();
                        let end = *offsets.get_unchecked(index + 1) as usize;
                        let start = *offsets.get_unchecked(index) as usize;
                        strings.values().slice_with_length(start, end - start)
                    }),
                )),
                DictionaryArrowValueArray::LargeUtf8(strings) => Ok(ValueOrRef::String(
                    StringValueOrRef::new_utf8_unvalidated({
                        let offsets = strings.value_offsets();
                        let end = *offsets.get_unchecked(index + 1) as usize;
                        let start = *offsets.get_unchecked(index) as usize;
                        strings.values().slice_with_length(start, end - start)
                    }),
                )),

                DictionaryArrowValueArray::TimestampSecond(array) => {
                    let value = array.value_unchecked(index);
                    finalize_date_time_conversion(
                        value,
                        TimeUnit::Second,
                        Utc.timestamp_opt(value, 0).single(),
                    )
                }
                DictionaryArrowValueArray::TimestampMillisecond(array) => {
                    let value = array.value_unchecked(index);
                    finalize_date_time_conversion(
                        value,
                        TimeUnit::Millisecond,
                        Utc.timestamp_millis_opt(value).single(),
                    )
                }
                DictionaryArrowValueArray::TimestampMicrosecond(array) => {
                    let value = array.value_unchecked(index);
                    finalize_date_time_conversion(
                        value,
                        TimeUnit::Microsecond,
                        Utc.timestamp_micros(value).single(),
                    )
                }
                DictionaryArrowValueArray::TimestampNanosecond(array) => {
                    let value = array.value_unchecked(index);
                    finalize_date_time_conversion(
                        value,
                        TimeUnit::Nanosecond,
                        Some(Utc.timestamp_nanos(value)),
                    )
                }

                DictionaryArrowValueArray::FixedSizeBinary(bytes) => {
                    Ok(ValueOrRef::Array(ArrayValueOrRef::Buffer({
                        let start = bytes.value_offset(index) as usize;
                        let buffer = bytes
                            .values()
                            .slice_with_length(start, bytes.value_length() as usize)
                            .clone();
                        BufferArray::new_u8(buffer)
                    })))
                }
            }
        }
    }
}

/// Treats a failed stored-value conversion as null after notifying the caller.
#[inline]
pub(crate) fn recover_value_conversion<'a>(
    value: Result<ValueOrRef<'a>, DictionaryValueError>,
    on_error: impl FnOnce(DictionaryValueError),
) -> ValueOrRef<'a> {
    match value {
        Ok(value) => value,
        Err(error) => {
            on_error(error);
            ValueOrRef::Null
        }
    }
}

#[inline]
fn convert_uint64_value<'a>(original_value: u64) -> Result<ValueOrRef<'a>, DictionaryValueError> {
    i64::try_from(original_value)
        .map(ValueOrRef::Integer)
        .map_err(|_| DictionaryValueError::IntegerConversionFailure { original_value })
}

fn finalize_date_time_conversion<'a>(
    original_value: i64,
    time_unit: TimeUnit,
    value: Option<DateTime<Utc>>,
) -> Result<ValueOrRef<'a>, DictionaryValueError> {
    value.map(|value| ValueOrRef::DateTime(value.into())).ok_or(
        DictionaryValueError::TimestampConversionFailure {
            original_value,
            time_unit,
        },
    )
}

macro_rules! impl_from_value_array {
    ($arrow_ty:ty, $variant:ident) => {
        impl From<$arrow_ty> for DictionaryValueArray<'static> {
            fn from(value: $arrow_ty) -> DictionaryValueArray<'static> {
                DictionaryValueArray::Array(DictionaryArrowValueArray::$variant(value))
            }
        }

        impl From<&$arrow_ty> for DictionaryValueArray<'static> {
            fn from(value: &$arrow_ty) -> DictionaryValueArray<'static> {
                DictionaryValueArray::Array(DictionaryArrowValueArray::$variant(value.clone()))
            }
        }
    };
}

impl_from_value_array!(PrimitiveArray<Int8Type>, Int8);
impl_from_value_array!(PrimitiveArray<Int16Type>, Int16);
impl_from_value_array!(PrimitiveArray<Int32Type>, Int32);
impl_from_value_array!(PrimitiveArray<Int64Type>, Int64);
impl_from_value_array!(PrimitiveArray<UInt8Type>, UInt8);
impl_from_value_array!(PrimitiveArray<UInt16Type>, UInt16);
impl_from_value_array!(PrimitiveArray<UInt32Type>, UInt32);
impl_from_value_array!(PrimitiveArray<UInt64Type>, UInt64);
impl_from_value_array!(PrimitiveArray<Float16Type>, Float16);
impl_from_value_array!(PrimitiveArray<Float32Type>, Float32);
impl_from_value_array!(PrimitiveArray<Float64Type>, Float64);
impl_from_value_array!(PrimitiveArray<TimestampSecondType>, TimestampSecond);
impl_from_value_array!(
    PrimitiveArray<TimestampMillisecondType>,
    TimestampMillisecond
);
impl_from_value_array!(
    PrimitiveArray<TimestampMicrosecondType>,
    TimestampMicrosecond
);
impl_from_value_array!(PrimitiveArray<TimestampNanosecondType>, TimestampNanosecond);
impl_from_value_array!(FixedSizeBinaryArray, FixedSizeBinary);
impl_from_value_array!(StringArray, Utf8);
impl_from_value_array!(LargeStringArray, LargeUtf8);

impl<'a> From<ValueOrRefSet<'a>> for DictionaryValueArray<'a> {
    fn from(value: ValueOrRefSet<'a>) -> DictionaryValueArray<'a> {
        DictionaryValueArray::Set(value.into())
    }
}

impl<'a> From<Vec<ValueOrRef<'a>>> for DictionaryValueArray<'a> {
    fn from(value: Vec<ValueOrRef<'a>>) -> DictionaryValueArray<'a> {
        DictionaryValueArray::Vec(value.into())
    }
}

#[derive(Error, Debug, PartialEq)]
pub enum DictionaryValueError {
    #[error(
        "Dictionary value index '{value_index}' cannot be represented by key type '{key_data_type:?}'"
    )]
    KeyOverflow {
        value_index: usize,
        key_data_type: DataType,
    },
    #[error("UInt64 value '{original_value}' could not be converted into 'Integer'")]
    IntegerConversionFailure { original_value: u64 },
    #[error(
        "Timestamp value '{original_value}' with unit '{time_unit:?}' could not be converted into 'DateTime'"
    )]
    TimestampConversionFailure {
        original_value: i64,
        time_unit: TimeUnit,
    },
}

pub(crate) enum DictionaryComparisonFailure<TError = ExpressionError> {
    Conversion(DictionaryValueError),
    Comparison(TError),
}

fn build_null_buffer(nulls: impl ExactSizeIterator<Item = bool>) -> Option<NullBuffer> {
    let len = nulls.len();
    let mut builder = None;

    for (index, is_null) in nulls.enumerate() {
        if is_null {
            let builder = builder.get_or_insert_with(|| {
                let mut builder = BooleanBufferBuilder::new(len);
                builder.append_n(index, true);
                builder
            });
            builder.append(false);
        } else if let Some(builder) = builder.as_mut() {
            builder.append(true);
        }
    }

    builder.map(|builder| NullBuffer::new(builder.build()))
}

// Separate infallible streams keep error bookkeeping out of ordinary transformations.
trait DictionaryValueCollector<'a> {
    type Output;

    fn collect<I>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator;

    fn collect_infallible<I, TValue>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>;
}

struct SetValueCollector<FTransform> {
    transform: FTransform,
    track_failures: bool,
}

pub(crate) trait ValueEvaluationResult<'a> {
    type Error: Display;

    /// Highest severity an evaluator can report; controls whether to retain failures.
    const MAX_DIAGNOSTIC_LEVEL: ColumnarEngineDiagnosticLevel = ColumnarEngineDiagnosticLevel::Warn;
    /// Whether a failed Arrow read should be evaluated as an ordinary null input.
    const EVALUATE_FAILED_CONVERSIONS: bool = true;

    fn diagnostic_level(_error: &Self::Error) -> ColumnarEngineDiagnosticLevel {
        ColumnarEngineDiagnosticLevel::Warn
    }

    fn into_value(self, on_error: impl FnOnce(Self::Error)) -> ValueOrRef<'a>;

    fn collect_set<I, TValue, FTransform>(
        values: I,
        mut transform: FTransform,
        track_failures: bool,
    ) -> ValueEvaluationOutcome<'a, Self::Error>
    where
        Self: Sized,
        I: ExactSizeIterator<Item = TValue>,
        TValue: Borrow<ValueOrRef<'a>>,
        FTransform: FnMut(&ValueOrRef<'a>) -> Self,
    {
        let mut failures = Vec::new();
        let output = iter_into_set(values.enumerate().map(|(index, value)| {
            record_value_result(
                transform(value.borrow()),
                index,
                &mut failures,
                track_failures,
            )
        }));
        TransformOutcome { output, failures }
    }
}

impl<'a> ValueEvaluationResult<'a> for ValueOrRef<'a> {
    type Error = ExpressionError;

    #[inline]
    fn into_value(self, _on_error: impl FnOnce(ExpressionError)) -> ValueOrRef<'a> {
        self
    }

    // Keep infallible streams free of per-value failure indexing.
    fn collect_set<I, TValue, FTransform>(
        values: I,
        mut transform: FTransform,
        _track_failures: bool,
    ) -> ValueEvaluationOutcome<'a, Self::Error>
    where
        I: ExactSizeIterator<Item = TValue>,
        TValue: Borrow<ValueOrRef<'a>>,
        FTransform: FnMut(&ValueOrRef<'a>) -> Self,
    {
        TransformOutcome {
            output: iter_into_set(values.map(|value| transform(value.borrow()))),
            failures: Vec::new(),
        }
    }
}

impl<'a, TError: Display> ValueEvaluationResult<'a> for Result<ValueOrRef<'a>, TError> {
    type Error = TError;

    #[inline]
    fn into_value(self, on_error: impl FnOnce(TError)) -> ValueOrRef<'a> {
        self.unwrap_or_else(|error| {
            on_error(error);
            ValueOrRef::Null
        })
    }
}

impl<'a, FTransform, TResult> DictionaryValueCollector<'a> for SetValueCollector<FTransform>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
    TResult: ValueEvaluationResult<'a>,
{
    type Output = ValueEvaluationOutcome<'a, TResult::Error>;

    fn collect<I>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator,
    {
        let mut failures = Vec::new();
        let output = iter_into_set(values.enumerate().map(|(index, value)| {
            let value = match value {
                Ok(value) => value,
                Err(error) => {
                    if self.track_failures {
                        record_indexed_failure(
                            &mut failures,
                            IndexedFailure {
                                source_index: index,
                                error: DictionaryComparisonFailure::Conversion(error),
                            },
                        );
                    }
                    if !TResult::EVALUATE_FAILED_CONVERSIONS {
                        return ValueOrRef::Null;
                    }
                    ValueOrRef::Null
                }
            };
            record_value_result(
                (self.transform)(&value),
                index,
                &mut failures,
                self.track_failures,
            )
        }));
        TransformOutcome { output, failures }
    }

    fn collect_infallible<I, TValue>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>,
    {
        TResult::collect_set(values, &mut self.transform, self.track_failures)
    }
}

struct GenericSetValueCollector<FTransform>(FTransform);

impl<'a, T: Hash + Eq, FTransform> DictionaryValueCollector<'a>
    for GenericSetValueCollector<FTransform>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> Option<T>,
{
    type Output = TransformOutcome<SetWithLookup<T>, ConversionFailures>;

    fn collect<I>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator,
    {
        let mut failures = ConversionFailures::default();
        let output = iter_into_generic_set(values.map(|value| {
            let value = recover_value_conversion(value, |error| failures.record(error));
            (self.0)(&value)
        }));
        TransformOutcome { output, failures }
    }

    fn collect_infallible<I, TValue>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>,
    {
        TransformOutcome {
            output: iter_into_generic_set(values.map(|value| (self.0)(value.borrow()))),
            failures: ConversionFailures::default(),
        }
    }
}

struct BooleanValueCollector<FTransform>(FTransform);

impl<'a, FTransform> DictionaryValueCollector<'a> for BooleanValueCollector<FTransform>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> Option<bool>,
{
    type Output = TransformOutcome<BooleanArray, ConversionFailures>;

    fn collect<I>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator,
    {
        let mut failures = ConversionFailures::default();
        let output = iter_into_boolean_array(values.map(|value| {
            let value = recover_value_conversion(value, |error| failures.record(error));
            (self.0)(&value)
        }));
        TransformOutcome { output, failures }
    }

    fn collect_infallible<I, TValue>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>,
    {
        TransformOutcome {
            output: iter_into_boolean_array(values.map(|value| (self.0)(value.borrow()))),
            failures: ConversionFailures::default(),
        }
    }
}

// Comparisons retain packed non-null output; logical casts also preserve validity.
pub(crate) trait BooleanEvaluationResult: Copy + Default {
    fn into_nullable(self) -> Option<bool>;

    fn collect_boolean<F: FnMut(usize) -> Self>(length: usize, value: F) -> BooleanArray;

    fn collect_boolean_iter<I: ExactSizeIterator<Item = Self>>(mut values: I) -> BooleanArray {
        Self::collect_boolean(values.len(), |_| {
            values.next().expect("exact-size Boolean result iterator")
        })
    }
}

impl BooleanEvaluationResult for bool {
    fn into_nullable(self) -> Option<bool> {
        Some(self)
    }

    fn collect_boolean<F: FnMut(usize) -> Self>(length: usize, value: F) -> BooleanArray {
        BooleanArray::new(BooleanBuffer::collect_bool(length, value), None)
    }
}

impl BooleanEvaluationResult for Option<bool> {
    fn into_nullable(self) -> Option<bool> {
        self
    }

    fn collect_boolean<F: FnMut(usize) -> Self>(length: usize, value: F) -> BooleanArray {
        (0..length).map(value).collect()
    }

    fn collect_boolean_iter<I: ExactSizeIterator<Item = Self>>(values: I) -> BooleanArray {
        // Nullable streams need no indexed iterator bookkeeping.
        values.collect()
    }
}

struct ComparisonValueCollector<FCompare>(FCompare);

impl<'a, FCompare, TResult> DictionaryValueCollector<'a> for ComparisonValueCollector<FCompare>
where
    FCompare: FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
    TResult: BooleanEvaluationResult,
{
    type Output = TransformOutcome<BooleanArray>;

    fn collect<I>(&mut self, mut values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator,
    {
        let mut failures = Vec::new();
        let output = TResult::collect_boolean(values.len(), |index| {
            let value = values.next().expect("exact-size dictionary value iterator");
            let value = recover_value_conversion(value, |error| {
                record_indexed_failure(
                    &mut failures,
                    IndexedFailure {
                        source_index: index,
                        error: DictionaryComparisonFailure::Conversion(error),
                    },
                );
            });
            record_evaluation_result((self.0)(&value), index, &mut failures, TResult::default())
        });
        TransformOutcome { output, failures }
    }

    fn collect_infallible<I, TValue>(&mut self, mut values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>,
    {
        let mut failures = Vec::new();
        let output = TResult::collect_boolean(values.len(), |index| {
            let value = values.next().expect("exact-size dictionary value iterator");
            record_evaluation_result(
                (self.0)(value.borrow()),
                index,
                &mut failures,
                TResult::default(),
            )
        });
        TransformOutcome { output, failures }
    }
}

struct PrefixValueCollector<TCollector>(TCollector, usize);

impl<'a, TCollector: DictionaryValueCollector<'a>> DictionaryValueCollector<'a>
    for PrefixValueCollector<TCollector>
{
    type Output = TCollector::Output;

    fn collect<I>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = Result<ValueOrRef<'a>, DictionaryValueError>> + ExactSizeIterator,
    {
        self.0.collect(values.take(self.1))
    }

    fn collect_infallible<I, TValue>(&mut self, values: I) -> Self::Output
    where
        I: Iterator<Item = TValue> + ExactSizeIterator,
        TValue: Borrow<ValueOrRef<'a>>,
    {
        self.0.collect_infallible(values.take(self.1))
    }
}

fn collect_array_values<'a, TCollector: DictionaryValueCollector<'a>>(
    mut collector: TCollector,
    value: &DictionaryArrowValueArray,
) -> TCollector::Output {
    match value {
        DictionaryArrowValueArray::Int8(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::Int16(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::Int32(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::Int64(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, ValueOrRef::Integer)),
        ),

        DictionaryArrowValueArray::UInt8(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::UInt16(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::UInt32(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Integer(v as i64))),
        ),
        DictionaryArrowValueArray::UInt64(array) => collector.collect(
            array
                .into_iter()
                .map(|v| v.map_or(Ok(ValueOrRef::Null), convert_uint64_value)),
        ),

        DictionaryArrowValueArray::Float16(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Double(f64::from(v)))),
        ),
        DictionaryArrowValueArray::Float32(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, |v| ValueOrRef::Double(v as f64))),
        ),
        DictionaryArrowValueArray::Float64(array) => collector.collect_infallible(
            array
                .into_iter()
                .map(|v| v.map_or(ValueOrRef::Null, ValueOrRef::Double)),
        ),

        DictionaryArrowValueArray::Utf8(array) => {
            collector.collect_infallible(StringArrayIter::new(array))
        }
        DictionaryArrowValueArray::LargeUtf8(array) => {
            collector.collect_infallible(StringArrayIter::new(array))
        }

        DictionaryArrowValueArray::TimestampSecond(array) => {
            collector.collect(array.into_iter().map(|v| {
                v.map_or(Ok(ValueOrRef::Null), |secs| {
                    finalize_date_time_conversion(
                        secs,
                        TimeUnit::Second,
                        Utc.timestamp_opt(secs, 0).single(),
                    )
                })
            }))
        }
        DictionaryArrowValueArray::TimestampMillisecond(array) => {
            collector.collect(array.into_iter().map(|v| {
                v.map_or(Ok(ValueOrRef::Null), |millis| {
                    finalize_date_time_conversion(
                        millis,
                        TimeUnit::Millisecond,
                        Utc.timestamp_millis_opt(millis).single(),
                    )
                })
            }))
        }
        DictionaryArrowValueArray::TimestampMicrosecond(array) => {
            collector.collect(array.into_iter().map(|v| {
                v.map_or(Ok(ValueOrRef::Null), |micros| {
                    finalize_date_time_conversion(
                        micros,
                        TimeUnit::Microsecond,
                        Utc.timestamp_micros(micros).single(),
                    )
                })
            }))
        }
        DictionaryArrowValueArray::TimestampNanosecond(array) => {
            collector.collect(array.into_iter().map(|v| {
                v.map_or(Ok(ValueOrRef::Null), |nanos| {
                    finalize_date_time_conversion(
                        nanos,
                        TimeUnit::Nanosecond,
                        Some(Utc.timestamp_nanos(nanos)),
                    )
                })
            }))
        }

        DictionaryArrowValueArray::FixedSizeBinary(array) => {
            collector.collect_infallible(FixedSizeBinaryArrayIter::new(array))
        }
    }
}

#[inline]
fn record_value_result<'a, TResult: ValueEvaluationResult<'a>>(
    result: TResult,
    source_index: usize,
    failures: &mut Vec<IndexedFailure<TResult::Error>>,
    track_failures: bool,
) -> ValueOrRef<'a> {
    result.into_value(|error| {
        if track_failures {
            record_indexed_failure(
                failures,
                IndexedFailure {
                    source_index,
                    error: DictionaryComparisonFailure::Comparison(error),
                },
            );
        }
    })
}

#[inline]
fn record_evaluation_result<TResult>(
    result: Result<TResult, ExpressionError>,
    source_index: usize,
    failures: &mut Vec<IndexedFailure>,
    fallback: TResult,
) -> TResult {
    result.unwrap_or_else(|error| {
        record_indexed_failure(
            failures,
            IndexedFailure {
                source_index,
                error: DictionaryComparisonFailure::Comparison(error),
            },
        );
        fallback
    })
}

impl ConversionFailures {
    #[cold]
    pub(crate) fn record(&mut self, error: DictionaryValueError) {
        match error {
            DictionaryValueError::IntegerConversionFailure { .. } => self.integer += 1,
            DictionaryValueError::TimestampConversionFailure { .. } => self.datetime += 1,
            error => self.other.push(error),
        }
    }

    pub(crate) fn report<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    ) {
        for error in self.other {
            diagnostic_receiver
                .add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
                    error.to_string()
                });
        }
        report_value_conversion_failures(diagnostic_receiver, self.integer, self.datetime);
    }
}

#[cold]
fn record_indexed_failure<TError>(
    failures: &mut Vec<IndexedFailure<TError>>,
    failure: IndexedFailure<TError>,
) {
    failures.push(failure);
}

pub(crate) fn report_comparison_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TError: Display,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    failures: impl IntoIterator<Item = DictionaryComparisonFailure<TError>>,
) {
    report_evaluation_failures(diagnostic_receiver, failures, |_| {
        ColumnarEngineDiagnosticLevel::Warn
    });
}

pub(crate) fn report_evaluation_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TError: Display,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    failures: impl IntoIterator<Item = DictionaryComparisonFailure<TError>>,
    diagnostic_level: impl Fn(&TError) -> ColumnarEngineDiagnosticLevel,
) {
    let mut integer_conversion_failures = 0;
    let mut datetime_conversion_failures = 0;
    for failure in failures {
        match failure {
            DictionaryComparisonFailure::Conversion(
                DictionaryValueError::IntegerConversionFailure { .. },
            ) => integer_conversion_failures += 1,
            DictionaryComparisonFailure::Conversion(
                DictionaryValueError::TimestampConversionFailure { .. },
            ) => datetime_conversion_failures += 1,
            DictionaryComparisonFailure::Conversion(error) => diagnostic_receiver
                .add_diagnostic_if_enabled(ColumnarEngineDiagnosticLevel::Warn, || {
                    error.to_string()
                }),
            DictionaryComparisonFailure::Comparison(error) => diagnostic_receiver
                .add_diagnostic_if_enabled(diagnostic_level(&error), || error.to_string()),
        }
    }
    report_value_conversion_failures(
        diagnostic_receiver,
        integer_conversion_failures,
        datetime_conversion_failures,
    );
}

pub(crate) fn report_value_conversion_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    integer_conversion_failures: usize,
    datetime_conversion_failures: usize,
) {
    if integer_conversion_failures > 0 {
        diagnostic_receiver.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            || format!("Encountered {integer_conversion_failures} UInt64 value(s) which could not be converted into 'Integer'"));
    }
    if datetime_conversion_failures > 0 {
        diagnostic_receiver.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            || format!("Encountered {datetime_conversion_failures} Timestamp value(s) which could not be converted into 'DateTime'"));
    }
}

fn init_lookup(capacity: usize, fill_count: usize) -> Vec<Option<usize>> {
    let mut lookup = Vec::with_capacity(capacity);
    lookup.extend((0..fill_count).map(Some));
    lookup
}

fn iter_into_set<'a, I>(values: I) -> SetWithLookup<ValueOrRef<'a>>
where
    I: Iterator<Item = ValueOrRef<'a>> + ExactSizeIterator,
{
    iter_into_generic_set(values.map(|value| match value {
        ValueOrRef::Null => None,
        value => Some(value),
    }))
}

fn iter_into_boolean_array<TIterator>(values: TIterator) -> BooleanArray
where
    TIterator: Iterator<Item = Option<bool>> + ExactSizeIterator,
{
    values.collect()
}

fn iter_into_generic_set<T: Hash + Eq, I>(values: I) -> SetWithLookup<T>
where
    I: Iterator<Item = Option<T>> + ExactSizeIterator,
{
    let capacity = values.len();
    let mut set = IndexSet::with_capacity_and_hasher(capacity, RandomState::new());
    let mut lookup = None;

    for (value_index, value) in values.enumerate() {
        if let Some(value) = value {
            let (index, inserted) = set.insert_full(value);

            if !inserted {
                lookup
                    .get_or_insert_with(|| init_lookup(capacity, value_index))
                    .push(Some(index));
            } else if let Some(lookup) = lookup.as_mut() {
                lookup.push(Some(index));
            }
        } else {
            lookup
                .get_or_insert_with(|| init_lookup(capacity, value_index))
                .push(None);
        }
    }

    (set, lookup)
}

struct StringArrayIter<'a, 'b, T: OffsetSizeTrait> {
    length: usize,
    nulls: Option<&'b NullBuffer>,
    offsets: &'b [T],
    values: &'b Buffer,
    marker: PhantomData<&'a T>,
    current: usize,
}

impl<'a, 'b, T: OffsetSizeTrait> StringArrayIter<'a, 'b, T> {
    pub fn new(values: &'b GenericByteArray<GenericStringType<T>>) -> StringArrayIter<'a, 'b, T> {
        Self {
            length: values.len(),
            nulls: values.nulls(),
            offsets: values.offsets(),
            values: values.values(),
            marker: Default::default(),
            current: 0,
        }
    }
}

impl<'a, T: OffsetSizeTrait> Iterator for StringArrayIter<'a, '_, T> {
    type Item = ValueOrRef<'a>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }

    fn next(&mut self) -> Option<Self::Item> {
        let current = self.current;

        if current >= self.length {
            return None;
        }

        let ret = if let Some(nulls) = self.nulls
            && nulls.is_null(current)
        {
            ValueOrRef::Null
        } else {
            let offsets = self.offsets;
            let end = T::as_usize(unsafe { *offsets.get_unchecked(current + 1) });
            let start = T::as_usize(unsafe { *offsets.get_unchecked(current) });
            ValueOrRef::String(unsafe {
                StringValueOrRef::new_utf8_unvalidated(
                    self.values.slice_with_length(start, end - start),
                )
            })
        };

        self.current = current + 1;

        Some(ret)
    }
}

impl<T: OffsetSizeTrait> ExactSizeIterator for StringArrayIter<'_, '_, T> {
    fn len(&self) -> usize {
        self.length - self.current
    }
}

struct FixedSizeBinaryArrayIter<'a, 'b> {
    values: &'b FixedSizeBinaryArray,
    marker: PhantomData<&'a FixedSizeBinaryArray>,
    current: usize,
}

impl<'a, 'b> FixedSizeBinaryArrayIter<'a, 'b> {
    pub fn new(values: &'b FixedSizeBinaryArray) -> FixedSizeBinaryArrayIter<'a, 'b> {
        Self {
            values,
            marker: Default::default(),
            current: 0,
        }
    }
}

impl<'a> Iterator for FixedSizeBinaryArrayIter<'a, '_> {
    type Item = ValueOrRef<'a>;

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }

    fn next(&mut self) -> Option<Self::Item> {
        let values = self.values;

        let current = self.current;

        if current >= values.len() {
            return None;
        }

        let ret = if let Some(nulls) = values.nulls()
            && nulls.is_null(current)
        {
            ValueOrRef::Null
        } else {
            let start = values.value_offset(current) as usize;
            let buffer = values
                .values()
                .slice_with_length(start, values.value_length() as usize)
                .clone();
            ValueOrRef::Array(ArrayValueOrRef::Buffer(BufferArray::new_u8(buffer)))
        };

        self.current = current + 1;

        Some(ret)
    }
}

impl ExactSizeIterator for FixedSizeBinaryArrayIter<'_, '_> {
    fn len(&self) -> usize {
        self.values.len() - self.current
    }
}

#[cfg(test)]
mod tests {
    use arrow::array::{
        FixedSizeBinaryArray, Float16Array, Float32Array, Float64Array, Int32Array,
        LargeStringArray, StringArray, TimestampMicrosecondArray, TimestampMillisecondArray,
        TimestampNanosecondArray, TimestampSecondArray, UInt64Array,
    };
    use chrono::DateTime;
    use half::f16;

    use super::*;
    use crate::test_helpers::{run_bound_diagnostic_test, run_bound_diagnostic_test_with_level};

    fn assert_exact_remaining<'a>(
        mut iter: impl ExactSizeIterator<Item = ValueOrRef<'a>>,
        expected: &[ValueOrRef<'a>],
    ) {
        for (index, value) in expected.iter().enumerate() {
            let remaining = expected.len() - index;
            assert_eq!(iter.len(), remaining);
            assert_eq!(iter.size_hint(), (remaining, Some(remaining)));
            assert_eq!(iter.next(), Some(value.clone()));
        }
        for _ in 0..3 {
            assert_eq!(iter.len(), 0);
            assert_eq!(iter.size_hint(), (0, Some(0)));
            assert!(iter.next().is_none());
        }
    }

    /// Scenario: A sliced UTF-8 array already matches the requested string output and contains duplicates and a null.
    /// Guarantees: The fast path retains the original buffers, values, and nulls without creating a lookup.
    #[test]
    fn transform_into_array_reuses_matching_arrow_storage() {
        run_bound_diagnostic_test(
            |receiver| {
                let source =
                    StringArray::from(vec![Some("prefix"), Some("a"), None, Some("a")]).slice(1, 3);
                let (output, lookup) =
                    DictionaryValueArray::from(&source).into_string_array(receiver);
                assert_eq!(output, source);
                assert_eq!(output.values().as_ptr(), source.values().as_ptr());
                assert_eq!(output.value_offsets(), source.value_offsets());
                assert_eq!(lookup, None);
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: LargeUtf8, vector, and set storage contain both null and empty-string entries.
    /// Guarantees: String materialization keeps null rows distinct from empty strings through its value lookup.
    #[test]
    fn into_string_array_preserves_fallback_nulls() {
        run_bound_diagnostic_test(
            |receiver| {
                let entries = vec![
                    ValueOrRef::Null,
                    ValueOrRef::String(StringValueOrRef::new_ref("")),
                    ValueOrRef::String(StringValueOrRef::new_ref("value")),
                ];
                let cases = [
                    DictionaryValueArray::from(
                        LargeStringArray::from(vec![Some("prefix"), None, Some(""), Some("value")])
                            .slice(1, 3),
                    ),
                    entries.clone().into(),
                    entries.into_iter().collect::<ValueOrRefSet<'_>>().into(),
                ];
                for values in cases {
                    let length = values.len();
                    let (output, lookup) = values.into_string_array(receiver);
                    assert_eq!(output, StringArray::from(vec!["", "value"]));
                    assert_eq!(lookup, Some(vec![None, Some(0), Some(1)]));
                    let keys =
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt8, length)
                            .into_key_array::<UInt8Type, _>(receiver, lookup);
                    let rows = keys
                        .iter()
                        .map(|index| index.map(|index| output.value(usize::from(index))))
                        .collect::<Vec<_>>();
                    assert_eq!(rows, vec![None, Some(""), Some("value")]);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Array, vector, set, and Boolean storage transform to typed integers with empty, unique, duplicate, and null results.
    /// Guarantees: Stateful callbacks visit every stored entry and remaps preserve source order while dropping nulls and deduplicating results.
    #[test]
    fn transform_into_array_builds_complete_lookup_only_when_needed() {
        run_bound_diagnostic_test(
            |receiver| {
                let cases = [
                    (
                        DictionaryValueArray::from(Int64Array::from(Vec::<i64>::new())),
                        vec![],
                        None,
                    ),
                    (
                        DictionaryValueArray::from(Int64Array::from(vec![10, 20, 30])),
                        vec![10, 20, 30],
                        None,
                    ),
                    (
                        DictionaryValueArray::from(
                            Int64Array::from(vec![
                                Some(99),
                                Some(10),
                                None,
                                Some(-10),
                                Some(20),
                                Some(10),
                            ])
                            .slice(1, 5),
                        ),
                        vec![10, 20],
                        Some(vec![Some(0), None, Some(0), Some(1), Some(0)]),
                    ),
                    (
                        vec![
                            ValueOrRef::Null,
                            ValueOrRef::Integer(10),
                            ValueOrRef::Integer(-10),
                            ValueOrRef::Null,
                            ValueOrRef::Integer(20),
                        ]
                        .into(),
                        vec![10, 20],
                        Some(vec![None, Some(0), Some(0), None, Some(1)]),
                    ),
                    (
                        [
                            ValueOrRef::Integer(10),
                            ValueOrRef::Integer(-10),
                            ValueOrRef::Null,
                            ValueOrRef::Integer(20),
                        ]
                        .into_iter()
                        .collect::<ValueOrRefSet<'_>>()
                        .into(),
                        vec![10, 20],
                        Some(vec![Some(0), Some(0), None, Some(1)]),
                    ),
                    (DictionaryValueArray::Boolean, vec![0, 1], None),
                    (
                        DictionaryValueArray::from(Int64Array::from(vec![None, None])),
                        vec![],
                        Some(vec![None, None]),
                    ),
                ];
                for (values, expected_values, expected_lookup) in cases {
                    let length = values.len();
                    let mut calls = 0;
                    let (output, lookup) = values.transform_into_array(
                        receiver,
                        Err,
                        |value| {
                            calls += 1;
                            match value {
                                ValueOrRef::Integer(value) => Some(value.abs()),
                                ValueOrRef::Boolean(value) => Some(i64::from(*value)),
                                ValueOrRef::Null => None,
                                _ => panic!("unexpected input: {value:?}"),
                            }
                        },
                        Int64Array::from_iter_values,
                    );
                    assert_eq!(calls, length);
                    assert_eq!(output, Int64Array::from(expected_values));
                    assert_eq!(lookup, expected_lookup);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Sliced timestamps in all four units contain negative and positive instants, nulls, duplicates, and timezone metadata.
    /// Guarantees: Array transforms receive exact DateTime instants and compact them with the same null and duplicate remapping.
    #[test]
    fn transform_into_array_converts_all_timestamp_units() {
        run_bound_diagnostic_test(
            |receiver| {
                let cases = [
                    (
                        DictionaryValueArray::from(
                            TimestampSecondArray::from(vec![
                                Some(99),
                                Some(-2),
                                Some(-1),
                                None,
                                Some(1),
                                Some(-1),
                            ])
                            .with_timezone("+05:30")
                            .slice(1, 5),
                        ),
                        vec![-2_000_000_000, -1_000_000_000, 1_000_000_000],
                    ),
                    (
                        DictionaryValueArray::from(
                            TimestampMillisecondArray::from(vec![
                                Some(99),
                                Some(-2_000),
                                Some(-1_500),
                                None,
                                Some(1_500),
                                Some(-1_500),
                            ])
                            .slice(1, 5),
                        ),
                        vec![-2_000_000_000, -1_500_000_000, 1_500_000_000],
                    ),
                    (
                        DictionaryValueArray::from(
                            TimestampMicrosecondArray::from(vec![
                                Some(99),
                                Some(-2_000_000),
                                Some(-1_500_001),
                                None,
                                Some(1_500_001),
                                Some(-1_500_001),
                            ])
                            .slice(1, 5),
                        ),
                        vec![-2_000_000_000, -1_500_001_000, 1_500_001_000],
                    ),
                    (
                        DictionaryValueArray::from(
                            TimestampNanosecondArray::from(vec![
                                Some(99),
                                Some(-2_000_000_000),
                                Some(-1_500_001_001),
                                None,
                                Some(1_500_001_001),
                                Some(-1_500_001_001),
                            ])
                            .slice(1, 5),
                        ),
                        vec![-2_000_000_000, -1_500_001_001, 1_500_001_001],
                    ),
                ];
                for (values, expected) in cases {
                    let (output, lookup) = values.transform_into_array(
                        receiver,
                        Err,
                        |value| match value {
                            ValueOrRef::DateTime(value) => Some(
                                value
                                    .timestamp_nanos_opt()
                                    .expect("instant fits nanoseconds"),
                            ),
                            ValueOrRef::Null => None,
                            _ => panic!("unexpected input: {value:?}"),
                        },
                        Int64Array::from_iter_values,
                    );
                    assert_eq!(output, Int64Array::from(expected));
                    assert_eq!(lookup, Some(vec![Some(0), Some(1), None, Some(2), Some(1)]));
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: UInt64 and timestamp conversions fail repeatedly before all outputs deduplicate, with warnings enabled or disabled.
    /// Guarantees: Each failed conversion supplies a null callback input and enabled warnings count failing source entries and retain their expression.
    #[test]
    fn transform_into_array_reports_conversion_failures_before_deduplication() {
        let cases = [
            (
                DictionaryValueArray::from(UInt64Array::from(vec![
                    Some(i64::MAX as u64),
                    Some(i64::MAX as u64 + 1),
                    Some(u64::MAX),
                    None,
                    Some(u64::MAX),
                ])),
                "Encountered 3 UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                DictionaryValueArray::from(TimestampSecondArray::from(vec![
                    Some(0),
                    Some(i64::MIN),
                    Some(i64::MAX),
                    None,
                    Some(i64::MAX),
                ])),
                "Encountered 3 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
            (
                DictionaryValueArray::from(TimestampMillisecondArray::from(vec![
                    Some(0),
                    Some(i64::MIN),
                    Some(i64::MAX),
                    None,
                    Some(i64::MAX),
                ])),
                "Encountered 3 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
            (
                DictionaryValueArray::from(TimestampMicrosecondArray::from(vec![
                    Some(0),
                    Some(i64::MIN),
                    Some(i64::MAX),
                    None,
                    Some(i64::MAX),
                ])),
                "Encountered 3 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ];
        for (values, message) in cases {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                run_bound_diagnostic_test_with_level(
                    level,
                    |receiver| {
                        let mut inputs = Vec::new();
                        let (output, lookup) = values.clone().transform_into_array(
                            receiver,
                            Err,
                            |value| {
                                inputs.push(value.clone());
                                Some(7_i64)
                            },
                            Int64Array::from_iter_values,
                        );
                        match &inputs[0] {
                            ValueOrRef::Integer(value) => assert_eq!(*value, i64::MAX),
                            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp(), 0),
                            value => panic!("unexpected input: {value:?}"),
                        }
                        assert_eq!(&inputs[1..], &[const { ValueOrRef::Null }; 4]);
                        assert_eq!(output, Int64Array::from(vec![7]));
                        assert_eq!(lookup, Some(vec![Some(0); 5]));
                    },
                    |diagnostics| {
                        let enabled = level == ColumnarEngineDiagnosticLevel::Warn;
                        assert_eq!(diagnostics.len(), usize::from(enabled));
                        if enabled {
                            assert_eq!(
                                diagnostics[0].get_diagnostic_level(),
                                ColumnarEngineDiagnosticLevel::Warn,
                            );
                            assert_eq!(diagnostics[0].get_message(), message);
                        }
                    },
                );
            }
        }
    }

    /// Scenario: Every value storage type supplies sliced Arrow values or owned entries with duplicates and nulls.
    /// Guarantees: Boolean callbacks receive the same primitives as value lookup and preserve entry order, cardinality, and produced nulls.
    #[test]
    fn transform_into_boolean_preserves_value_conversion_and_entry_order() {
        run_bound_diagnostic_test(
            |receiver| {
                macro_rules! values {
                    ($array:ty, $first:expr, $second:expr) => {
                        DictionaryValueArray::from(
                            &<$array>::from(vec![
                                Some($first),
                                Some($first),
                                None,
                                Some($second),
                                Some($first),
                            ])
                            .slice(1, 4),
                        )
                    };
                }
                let owned = vec![
                    ValueOrRef::Integer(10),
                    ValueOrRef::Null,
                    ValueOrRef::Integer(20),
                    ValueOrRef::Integer(10),
                ];
                let mut cases = vec![
                    values!(Int8Array, -1, 2),
                    values!(Int16Array, -1, 2),
                    values!(Int32Array, -1, 2),
                    values!(Int64Array, -1, 2),
                    values!(UInt8Array, 1, 2),
                    values!(UInt16Array, 1, 2),
                    values!(UInt32Array, 1, 2),
                    values!(UInt64Array, 1, 2),
                    values!(Float16Array, f16::from_f32(-1.5), f16::from_f32(2.25)),
                    values!(Float32Array, -1.5, 2.25),
                    values!(Float64Array, -1.5, 2.25),
                    values!(StringArray, "\u{e9}", ""),
                    values!(LargeStringArray, "\u{e9}", ""),
                    values!(TimestampSecondArray, -1, 2),
                    values!(TimestampMillisecondArray, -1, 2),
                    values!(TimestampMicrosecondArray, -1, 2),
                    values!(TimestampNanosecondArray, -1, 2),
                    owned.clone().into(),
                    owned.into_iter().collect::<ValueOrRefSet<'_>>().into(),
                    DictionaryValueArray::Boolean,
                ];
                let mut binary = FixedSizeBinaryBuilder::new(3);
                binary.append_value(b"pad").expect("valid width");
                binary.append_value(b"\0\x80\xff").expect("valid width");
                binary.append_null();
                binary.append_value(b"abc").expect("valid width");
                binary.append_value(b"\0\x80\xff").expect("valid width");
                cases.push(DictionaryValueArray::from(&binary.finish().slice(1, 4)));

                for values in cases {
                    let expected_inputs = (0..values.len())
                        .map(|index| values.get_value_at(index).expect("convertible"))
                        .collect::<Vec<_>>();
                    let expected = expected_inputs
                        .iter()
                        .map(|value| match value {
                            ValueOrRef::Null => Some(false),
                            value if value == &expected_inputs[0] => None,
                            _ => Some(true),
                        })
                        .collect::<Vec<_>>();
                    let mut inputs = Vec::new();
                    let transformed = values.transform_into_boolean(receiver, |value| {
                        inputs.push(value.clone());
                        match value {
                            ValueOrRef::Null => Some(false),
                            value if value == &expected_inputs[0] => None,
                            _ => Some(true),
                        }
                    });
                    assert_eq!(inputs, expected_inputs);
                    assert_eq!(transformed.iter().collect::<Vec<_>>(), expected);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: UTF-8 iterators with both offset widths consume empty, nullable, and sliced arrays.
    /// Guarantees: Exact UTF-8 values and nulls are preserved while length and size hints track remaining items through exhaustion.
    #[test]
    fn string_array_iterator_reports_remaining() {
        let input = vec![Some("prefix"), Some("\u{e9}"), None, Some("")];
        let strings = StringArray::from(input.clone());
        let large_strings = LargeStringArray::from(input.clone());
        let expected = input
            .into_iter()
            .map(|value| {
                value.map_or(ValueOrRef::Null, |value| {
                    ValueOrRef::String(StringValueOrRef::new_ref(value))
                })
            })
            .collect::<Vec<_>>();

        for offset in [0, 1] {
            for length in 0..=strings.len() - offset {
                let strings = strings.slice(offset, length);
                assert_exact_remaining(
                    StringArrayIter::new(&strings),
                    &expected[offset..offset + length],
                );
                let large_strings = large_strings.slice(offset, length);
                assert_exact_remaining(
                    StringArrayIter::new(&large_strings),
                    &expected[offset..offset + length],
                );
            }
        }
    }

    /// Scenario: Fixed-size binary iterators consume empty, nullable, and sliced arrays.
    /// Guarantees: Exact byte sequences and nulls are preserved while length and size hints track remaining items through exhaustion.
    #[test]
    fn fixed_size_binary_array_iterator_reports_remaining() {
        let mut builder = FixedSizeBinaryBuilder::new(3);
        builder.append_value(b"abc").expect("valid width");
        builder.append_null();
        builder.append_value(b"def").expect("valid width");
        let values = builder.finish();
        let expected = [
            ValueOrRef::Array(ArrayValueOrRef::from(
                (*b"abc").map(|byte| ValueOrRef::Integer(i64::from(byte))),
            )),
            ValueOrRef::Null,
            ValueOrRef::Array(ArrayValueOrRef::from(
                (*b"def").map(|byte| ValueOrRef::Integer(i64::from(byte))),
            )),
        ];

        for offset in [0, 1] {
            for length in 0..=values.len() - offset {
                let values = values.slice(offset, length);
                assert_exact_remaining(
                    FixedSizeBinaryArrayIter::new(&values),
                    &expected[offset..offset + length],
                );
            }
        }
    }

    /// Scenario: Sliced string and binary iterator outputs outlive their source arrays and iterators.
    /// Guarantees: Collected values retain readable UTF-8 and byte buffers, including empty strings and nulls.
    #[test]
    fn arrow_iterator_outputs_retain_buffers_after_sources_drop() {
        let (strings, large_strings, binary) = {
            let input = vec![Some("prefix"), Some("\u{e9}\u{65e5}"), None, Some("")];
            let strings = StringArray::from(input.clone()).slice(1, 3);
            let large_strings = LargeStringArray::from(input).slice(1, 3);
            let mut builder = FixedSizeBinaryBuilder::new(3);
            builder.append_value(b"abc").expect("valid width");
            builder.append_value(b"\0\x80\xff").expect("valid width");
            builder.append_null();
            let binary = builder.finish().slice(1, 2);

            (
                StringArrayIter::new(&strings).collect::<Vec<_>>(),
                StringArrayIter::new(&large_strings).collect::<Vec<_>>(),
                FixedSizeBinaryArrayIter::new(&binary).collect::<Vec<_>>(),
            )
        };

        let expected = vec![
            ValueOrRef::String(StringValueOrRef::new_ref("\u{e9}\u{65e5}")),
            ValueOrRef::Null,
            ValueOrRef::String(StringValueOrRef::new_ref("")),
        ];
        assert_eq!(strings, expected);
        assert_eq!(large_strings, expected);
        assert_eq!(
            binary,
            vec![
                ValueOrRef::Array(ArrayValueOrRef::from(
                    (*b"\0\x80\xff").map(|byte| ValueOrRef::Integer(i64::from(byte))),
                )),
                ValueOrRef::Null,
            ]
        );
    }

    /// Scenario: Repeated failed UInt64 conversions and valid entries all transform to the same deduplicated value.
    /// Guarantees: Failure counts reflect source entries rather than deduplicated outputs, and every failed conversion supplies one null callback input.
    #[test]
    fn set_collector_counts_failures_before_deduplication() {
        let DictionaryValueArray::Array(values) =
            DictionaryValueArray::from(&UInt64Array::from(vec![1, u64::MAX, 2, u64::MAX]))
        else {
            panic!("expected Arrow storage");
        };
        let mut calls = Vec::new();
        let outcome = collect_array_values(
            SetValueCollector {
                transform: |value: &ValueOrRef<'_>| {
                    calls.push(matches!(value, ValueOrRef::Null));
                    ValueOrRef::Integer(7)
                },
                track_failures: true,
            },
            &values,
        );
        assert_eq!(calls, vec![false, true, false, true]);
        assert_eq!(
            outcome.output.0.into_iter().collect::<Vec<_>>(),
            vec![ValueOrRef::Integer(7)]
        );
        assert_eq!(outcome.output.1, Some(vec![Some(0); 4]));
        assert_eq!(
            outcome
                .failures
                .iter()
                .map(|failure| failure.source_index)
                .collect::<Vec<_>>(),
            vec![1, 3],
        );
        assert!(outcome.failures.iter().all(|failure| matches!(
            failure.error,
            DictionaryComparisonFailure::Conversion(
                DictionaryValueError::IntegerConversionFailure { .. }
            ),
        )));
    }

    /// Scenario: Arrow and vector inputs produce both conversion and callback failures with failure tracking enabled or disabled.
    /// Guarantees: Disabled tracking allocates no failure buffer while preserving callback order, null recovery, output values, and remapping.
    #[test]
    fn set_collection_discards_disabled_failures() {
        let inputs = vec![
            ValueOrRef::Integer(7),
            ValueOrRef::Null,
            ValueOrRef::Null,
            ValueOrRef::Integer(9),
        ];
        for values in [
            DictionaryValueArray::from(UInt64Array::from(vec![
                Some(7),
                Some(u64::MAX),
                None,
                Some(9),
            ])),
            inputs.clone().into(),
        ] {
            let arrow = matches!(&values, DictionaryValueArray::Array(_));
            for track_failures in [false, true] {
                let mut calls = Vec::new();
                let outcome = values.clone().evaluate_into_set(track_failures, |value| {
                    calls.push(value.clone());
                    match value {
                        ValueOrRef::Integer(9) => Err("rejected input"),
                        ValueOrRef::Null => Ok(ValueOrRef::Integer(5)),
                        value => Ok(value.clone()),
                    }
                });
                assert_eq!(calls, inputs);
                assert_eq!(
                    outcome.output.0.into_iter().collect::<Vec<_>>(),
                    vec![ValueOrRef::Integer(7), ValueOrRef::Integer(5)],
                );
                assert_eq!(
                    outcome.output.1,
                    Some(vec![Some(0), Some(1), Some(1), None]),
                );
                if track_failures {
                    assert_eq!(
                        outcome
                            .failures
                            .iter()
                            .map(|failure| failure.source_index)
                            .collect::<Vec<_>>(),
                        if arrow { vec![1, 3] } else { vec![3] },
                    );
                } else {
                    assert!(outcome.failures.is_empty());
                    assert_eq!(outcome.failures.capacity(), 0);
                }
            }
        }
    }

    /// Scenario: A general collector encounters repeated integer failures, a timestamp failure, and an unexpected conversion error.
    /// Guarantees: Callbacks still see null for every failed conversion, category totals count source entries, and unexpected errors remain attributed warnings.
    #[test]
    fn general_collector_preserves_mixed_conversion_diagnostics() {
        let unexpected = DictionaryValueError::KeyOverflow {
            value_index: 256,
            key_data_type: DataType::Int8,
        };
        let unexpected_message = unexpected.to_string();
        run_bound_diagnostic_test(
            |receiver| {
                let values = [
                    Ok(ValueOrRef::Integer(3)),
                    Err(DictionaryValueError::IntegerConversionFailure {
                        original_value: u64::MAX,
                    }),
                    Err(DictionaryValueError::IntegerConversionFailure {
                        original_value: u64::MAX - 1,
                    }),
                    Err(DictionaryValueError::TimestampConversionFailure {
                        original_value: i64::MAX,
                        time_unit: TimeUnit::Second,
                    }),
                    Err(unexpected),
                    Ok(ValueOrRef::Null),
                ];
                let mut calls = Vec::new();
                let outcome = SetValueCollector {
                    transform: |value: &ValueOrRef<'_>| {
                        calls.push(matches!(value, ValueOrRef::Null));
                        ValueOrRef::Integer(7)
                    },
                    track_failures: true,
                }
                .collect(values.into_iter());
                assert_eq!(calls, vec![false, true, true, true, true, true]);
                assert_eq!(
                    outcome.output.0.into_iter().collect::<Vec<_>>(),
                    vec![ValueOrRef::Integer(7)]
                );
                report_comparison_failures(
                    receiver,
                    outcome.failures.into_iter().map(|failure| failure.error),
                );
            },
            |diagnostics| {
                assert_eq!(diagnostics.len(), 3);
                for message in [
                    unexpected_message.as_str(),
                    "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'",
                    "Encountered 1 Timestamp value(s) which could not be converted into 'DateTime'",
                ] {
                    assert!(diagnostics.iter().any(|diagnostic| {
                        diagnostic.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Warn
                            && diagnostic.get_message() == message
                    }));
                }
            },
        );
    }

    /// Scenario: Arrow conversions fail among duplicates and nulls while owned and shared sets contain null entries.
    /// Guarantees: Identity collection preserves source-indexed failures and complete remaps without retaining null in the set.
    #[test]
    fn into_set_tracks_conversion_failures_and_removes_set_nulls() {
        let outcome = DictionaryValueArray::from(UInt64Array::from(vec![
            Some(7),
            Some(u64::MAX),
            Some(7),
            None,
            Some(9),
        ]))
        .into_set(true);
        assert_eq!(
            outcome.output.0.into_iter().collect::<Vec<_>>(),
            vec![ValueOrRef::Integer(7), ValueOrRef::Integer(9)],
        );
        assert_eq!(
            outcome.output.1,
            Some(vec![Some(0), None, Some(0), None, Some(1)]),
        );
        assert_eq!(outcome.failures.len(), 1);
        assert_eq!(outcome.failures[0].source_index, 1);
        assert!(matches!(
            outcome.failures[0].error,
            DictionaryComparisonFailure::Conversion(
                DictionaryValueError::IntegerConversionFailure { .. }
            )
        ));

        let set = ValueOrRefSet::from_iter([
            ValueOrRef::Integer(7),
            ValueOrRef::Null,
            ValueOrRef::Integer(9),
        ]);
        let shared = DictionaryValueArray::from(set.clone());
        for values in [DictionaryValueArray::from(set), shared.clone(), shared] {
            let outcome = values.into_set(true);
            assert_eq!(
                outcome.output.0.into_iter().collect::<Vec<_>>(),
                vec![ValueOrRef::Integer(7), ValueOrRef::Integer(9)],
            );
            assert_eq!(outcome.output.1, Some(vec![Some(0), None, Some(1)]));
            assert!(outcome.failures.is_empty());
        }
        let outcome = DictionaryValueArray::Boolean.into_set(true);
        assert_eq!(
            outcome.output.0.into_iter().collect::<Vec<_>>(),
            vec![ValueOrRef::Boolean(false), ValueOrRef::Boolean(true)],
        );
        assert!(outcome.output.1.is_none());
        assert!(outcome.failures.is_empty());
    }

    /// Scenario: Arrow and owned values are empty, unique, or introduce duplicates and nulls at different source positions.
    /// Guarantees: Remaps are absent when unnecessary and otherwise contain every original index with exact compacted indexes.
    #[test]
    fn transform_into_set_builds_complete_lookup_only_when_needed() {
        run_bound_diagnostic_test(
            |receiver| {
                let cases = [
                    (vec![], vec![], None),
                    (vec![Some(10), Some(20), Some(30)], vec![10, 20, 30], None),
                    (
                        vec![Some(10), Some(20), Some(10), Some(30), Some(20)],
                        vec![10, 20, 30],
                        Some(vec![Some(0), Some(1), Some(0), Some(2), Some(1)]),
                    ),
                    (
                        vec![Some(10), Some(20), None, Some(30), Some(10), None],
                        vec![10, 20, 30],
                        Some(vec![Some(0), Some(1), None, Some(2), Some(0), None]),
                    ),
                    (
                        vec![None, Some(10), Some(10), Some(20)],
                        vec![10, 20],
                        Some(vec![None, Some(0), Some(0), Some(1)]),
                    ),
                    (
                        vec![Some(10), Some(20), Some(30), Some(10)],
                        vec![10, 20, 30],
                        Some(vec![Some(0), Some(1), Some(2), Some(0)]),
                    ),
                    (
                        vec![Some(10), Some(20), Some(30), None],
                        vec![10, 20, 30],
                        Some(vec![Some(0), Some(1), Some(2), None]),
                    ),
                    (vec![None, None], vec![], Some(vec![None, None])),
                ];
                for (input, expected_values, expected_lookup) in cases {
                    let expected_values = expected_values
                        .into_iter()
                        .map(|value| ValueOrRef::Integer(i64::from(value)))
                        .collect::<Vec<_>>();
                    for values in [
                        DictionaryValueArray::from(&Int32Array::from(input.clone())),
                        input
                            .into_iter()
                            .map(|value| {
                                value.map_or(ValueOrRef::Null, |value| {
                                    ValueOrRef::Integer(i64::from(value))
                                })
                            })
                            .collect::<Vec<_>>()
                            .into(),
                    ] {
                        let (values, lookup) = values.transform_into_set(receiver, Clone::clone);
                        assert_eq!(values.into_iter().collect::<Vec<_>>(), expected_values);
                        assert_eq!(lookup, expected_lookup);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Arrow numeric and string arrays contain ordinary values, nulls, and boundary indexes.
    /// Guarantees: Values are converted to engine primitives while null and out-of-range access returns Null.
    #[test]
    fn arrow_values_convert_numbers_strings_and_nulls() {
        let integers = DictionaryValueArray::from(&Int32Array::from(vec![Some(-7), None, Some(9)]));
        assert_eq!(integers.get_value_at(0), Ok(ValueOrRef::Integer(-7)));
        assert_eq!(integers.get_value_at(1), Ok(ValueOrRef::Null));
        assert_eq!(integers.get_value_at(3), Ok(ValueOrRef::Null));

        let strings = DictionaryValueArray::from(&StringArray::from(vec![
            Some("alpha"),
            None,
            Some("omega"),
        ]));
        assert_eq!(
            strings.get_value_at(0),
            Ok(ValueOrRef::String(StringValueOrRef::new_ref("alpha")))
        );
        assert_eq!(strings.get_value_at(1), Ok(ValueOrRef::Null));
        assert_eq!(strings.get_value_at(3), Ok(ValueOrRef::Null));
    }

    /// Scenario: Values are accessed from Arrow, Vec, Set, and Boolean dictionary storage at valid, null, and invalid indexes.
    /// Guarantees: Every storage variant returns values and Null consistently.
    #[test]
    fn dictionary_value_storage_variants_share_result_contract() {
        let array = DictionaryValueArray::from(&Int32Array::from(vec![Some(7), None, Some(9)]));
        assert_eq!(array.get_value_at(0), Ok(ValueOrRef::Integer(7)));
        assert_eq!(array.get_value_at(1), Ok(ValueOrRef::Null));
        assert_eq!(array.get_value_at(3), Ok(ValueOrRef::Null));

        let values = DictionaryValueArray::from(vec![
            ValueOrRef::Integer(7),
            ValueOrRef::Null,
            ValueOrRef::Integer(9),
        ]);
        assert_eq!(values.get_value_at(0), Ok(ValueOrRef::Integer(7)));
        assert_eq!(values.get_value_at(1), Ok(ValueOrRef::Null));
        assert_eq!(values.get_value_at(3), Ok(ValueOrRef::Null));

        let mut set = ValueOrRefSet::default();
        set.insert(ValueOrRef::Integer(7));
        set.insert(ValueOrRef::Null);
        let set = DictionaryValueArray::from(set);
        assert_eq!(set.get_value_at(0), Ok(ValueOrRef::Integer(7)));
        assert_eq!(set.get_value_at(1), Ok(ValueOrRef::Null));
        assert_eq!(set.get_value_at(2), Ok(ValueOrRef::Null));

        let boolean = DictionaryValueArray::Boolean;
        assert_eq!(boolean.get_value_at(0), Ok(ValueOrRef::Boolean(false)));
        assert_eq!(boolean.get_value_at(1), Ok(ValueOrRef::Boolean(true)));
        assert_eq!(boolean.get_value_at(2), Ok(ValueOrRef::Null));
    }

    /// Scenario: Arrow UInt64 values straddle the largest value representable by the engine's i64 integer type.
    /// Guarantees: Representable values are preserved while larger values, including u64::MAX, return conversion errors without wrapping.
    #[test]
    fn uint64_values_outside_i64_range_return_errors() {
        let values = DictionaryValueArray::from(&UInt64Array::from(vec![
            Some(0),
            Some(i64::MAX as u64),
            Some(i64::MAX as u64 + 1),
            Some(u64::MAX),
            None,
        ]));

        assert_eq!(values.get_value_at(0), Ok(ValueOrRef::Integer(0)));
        assert_eq!(values.get_value_at(1), Ok(ValueOrRef::Integer(i64::MAX)));
        assert_eq!(
            values.get_value_at(2),
            Err(DictionaryValueError::IntegerConversionFailure {
                original_value: i64::MAX as u64 + 1,
            })
        );
        assert_eq!(
            values.get_value_at(3),
            Err(DictionaryValueError::IntegerConversionFailure {
                original_value: u64::MAX,
            })
        );
        assert_eq!(values.get_value_at(4), Ok(ValueOrRef::Null));
    }

    /// Scenario: Dictionary arrays produce matching errors, different integer errors, different timestamp-unit errors, and Null.
    /// Guarantees: Equality compares typed conversion failures exactly and never equates a conversion failure with Null.
    #[test]
    fn dictionary_value_equality_distinguishes_conversion_failures() {
        let integer_error =
            DictionaryValueArray::from(&UInt64Array::from(vec![i64::MAX as u64 + 1]));
        let same_integer_error =
            DictionaryValueArray::from(&UInt64Array::from(vec![i64::MAX as u64 + 1]));
        let different_integer_error =
            DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX]));
        let second_error = DictionaryValueArray::from(&TimestampSecondArray::from(vec![i64::MAX]));
        let millisecond_error =
            DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![i64::MAX]));
        let null = DictionaryValueArray::from(&UInt64Array::from(vec![None]));

        assert_eq!(integer_error, same_integer_error);
        assert_ne!(integer_error, different_integer_error);
        assert_ne!(second_error, millisecond_error);
        assert_ne!(integer_error, null);
    }

    /// Scenario: Arrow Float16, Float32, and Float64 arrays contain finite values, infinities, negative zero, NaN, and null.
    /// Guarantees: Every width converts to f64 without losing special-value semantics or changing null handling.
    #[test]
    fn arrow_float_values_preserve_special_values() {
        let float16 = DictionaryValueArray::from(&Float16Array::from(vec![
            Some(f16::from_f32(1.5)),
            Some(f16::NEG_INFINITY),
            None,
        ]));
        assert_eq!(float16.get_value_at(0), Ok(ValueOrRef::Double(1.5)));
        assert_eq!(
            float16.get_value_at(1),
            Ok(ValueOrRef::Double(f64::NEG_INFINITY))
        );
        assert_eq!(float16.get_value_at(2), Ok(ValueOrRef::Null));

        let float32_nan = f32::from_bits(0x7fc0_0001);
        let float32 =
            DictionaryValueArray::from(&Float32Array::from(vec![Some(-0.0), Some(float32_nan)]));
        assert_eq!(float32.get_value_at(0), Ok(ValueOrRef::Double(-0.0)));
        assert_eq!(
            float32.get_value_at(1),
            Ok(ValueOrRef::Double(float32_nan as f64))
        );

        let float64_nan = f64::from_bits(0x7ff8_0000_0000_0001);
        let float64 = DictionaryValueArray::from(&Float64Array::from(vec![
            Some(f64::INFINITY),
            Some(float64_nan),
        ]));
        assert_eq!(
            float64.get_value_at(0),
            Ok(ValueOrRef::Double(f64::INFINITY))
        );
        assert_eq!(float64.get_value_at(1), Ok(ValueOrRef::Double(float64_nan)));
    }

    /// Scenario: A LargeUtf8 Arrow array contains adjacent ASCII and multibyte strings with an intervening null.
    /// Guarantees: Large offsets select exactly each value's UTF-8 bytes and preserve null entries.
    #[test]
    fn large_utf8_values_preserve_offsets_and_multibyte_text() {
        let values = DictionaryValueArray::from(&LargeStringArray::from(vec![
            Some("prefix"),
            Some("\u{e9}\u{65e5}"),
            None,
            Some("suffix"),
        ]));

        assert_eq!(
            values.get_value_at(0),
            Ok(ValueOrRef::String(StringValueOrRef::new_ref("prefix")))
        );
        assert_eq!(
            values.get_value_at(1),
            Ok(ValueOrRef::String(StringValueOrRef::new_ref(
                "\u{e9}\u{65e5}"
            )))
        );
        assert_eq!(values.get_value_at(2), Ok(ValueOrRef::Null));
        assert_eq!(
            values.get_value_at(3),
            Ok(ValueOrRef::String(StringValueOrRef::new_ref("suffix")))
        );
    }

    /// Scenario: Arrow timestamps use second, millisecond, microsecond, and nanosecond units with negative, positive, and null values.
    /// Guarantees: Every unit converts to the same instant represented by its source integer and Arrow nulls remain Null.
    #[test]
    fn arrow_timestamp_units_preserve_instants_and_nulls() {
        let seconds =
            DictionaryValueArray::from(&TimestampSecondArray::from(vec![Some(-1), None, Some(1)]));
        match seconds.get_value_at(0).unwrap() {
            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp(), -1),
            value => panic!("expected datetime, got {value:?}"),
        }
        assert_eq!(seconds.get_value_at(1), Ok(ValueOrRef::Null));
        match seconds.get_value_at(2).unwrap() {
            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp(), 1),
            value => panic!("expected datetime, got {value:?}"),
        }

        let milliseconds =
            DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![-1_500]));
        match milliseconds.get_value_at(0).unwrap() {
            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp_millis(), -1_500),
            value => panic!("expected datetime, got {value:?}"),
        }

        let microseconds =
            DictionaryValueArray::from(&TimestampMicrosecondArray::from(vec![1_500_001]));
        match microseconds.get_value_at(0).unwrap() {
            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp_micros(), 1_500_001),
            value => panic!("expected datetime, got {value:?}"),
        }

        let nanoseconds =
            DictionaryValueArray::from(&TimestampNanosecondArray::from(vec![i64::MIN, i64::MAX]));
        match nanoseconds.get_value_at(0).unwrap() {
            ValueOrRef::DateTime(value) => {
                assert_eq!(value.timestamp_nanos_opt(), Some(i64::MIN))
            }
            value => panic!("expected datetime, got {value:?}"),
        }
        match nanoseconds.get_value_at(1).unwrap() {
            ValueOrRef::DateTime(value) => {
                assert_eq!(value.timestamp_nanos_opt(), Some(i64::MAX))
            }
            value => panic!("expected datetime, got {value:?}"),
        }
    }

    /// Scenario: Second, millisecond, and microsecond Arrow timestamps exceed Chrono's representable calendar range.
    /// Guarantees: Both signed extremes return typed conversion errors instead of panicking or changing the timestamp.
    #[test]
    fn out_of_range_arrow_timestamps_return_conversion_errors() {
        let seconds =
            DictionaryValueArray::from(&TimestampSecondArray::from(vec![i64::MIN, i64::MAX]));
        let milliseconds =
            DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![i64::MIN, i64::MAX]));
        let microseconds =
            DictionaryValueArray::from(&TimestampMicrosecondArray::from(vec![i64::MIN, i64::MAX]));

        for (values, time_unit) in [
            (seconds, TimeUnit::Second),
            (milliseconds, TimeUnit::Millisecond),
            (microseconds, TimeUnit::Microsecond),
        ] {
            assert_eq!(
                values.get_value_at(0),
                Err(DictionaryValueError::TimestampConversionFailure {
                    original_value: i64::MIN,
                    time_unit,
                })
            );
            assert_eq!(
                values.get_value_at(1),
                Err(DictionaryValueError::TimestampConversionFailure {
                    original_value: i64::MAX,
                    time_unit,
                })
            );
        }
    }

    /// Scenario: Timestamp values sit at and immediately beyond Chrono's exact second, millisecond, and microsecond limits.
    /// Guarantees: The final representable values succeed while their adjacent out-of-range values return typed errors.
    #[test]
    fn arrow_timestamps_enforce_exact_chrono_boundaries() {
        let min = DateTime::<Utc>::MIN_UTC;
        let max = DateTime::<Utc>::MAX_UTC;

        let cases = [
            (
                DictionaryValueArray::from(&TimestampSecondArray::from(vec![
                    min.timestamp(),
                    min.timestamp() - 1,
                    max.timestamp(),
                    max.timestamp() + 1,
                ])),
                TimeUnit::Second,
                min.timestamp() - 1,
                max.timestamp() + 1,
            ),
            (
                DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![
                    min.timestamp_millis(),
                    min.timestamp_millis() - 1,
                    max.timestamp_millis(),
                    max.timestamp_millis() + 1,
                ])),
                TimeUnit::Millisecond,
                min.timestamp_millis() - 1,
                max.timestamp_millis() + 1,
            ),
            (
                DictionaryValueArray::from(&TimestampMicrosecondArray::from(vec![
                    min.timestamp_micros(),
                    min.timestamp_micros() - 1,
                    max.timestamp_micros(),
                    max.timestamp_micros() + 1,
                ])),
                TimeUnit::Microsecond,
                min.timestamp_micros() - 1,
                max.timestamp_micros() + 1,
            ),
        ];

        for (values, time_unit, below_min, above_max) in cases {
            assert!(matches!(
                values.get_value_at(0),
                Ok(ValueOrRef::DateTime(_))
            ));
            assert_eq!(
                values.get_value_at(1),
                Err(DictionaryValueError::TimestampConversionFailure {
                    original_value: below_min,
                    time_unit,
                })
            );
            assert!(matches!(
                values.get_value_at(2),
                Ok(ValueOrRef::DateTime(_))
            ));
            assert_eq!(
                values.get_value_at(3),
                Err(DictionaryValueError::TimestampConversionFailure {
                    original_value: above_max,
                    time_unit,
                })
            );
        }
    }

    /// Scenario: Equal Arrow timestamp values carry no timezone, UTC, and a non-UTC timezone metadata string.
    /// Guarantees: Timezone metadata does not alter the represented instant during conversion to the engine DateTime value.
    #[test]
    fn arrow_timestamp_timezone_metadata_preserves_instant() {
        let without_timezone = DictionaryValueArray::from(&TimestampSecondArray::from(vec![1_500]));
        let utc = DictionaryValueArray::from(
            &TimestampSecondArray::from(vec![1_500]).with_timezone("UTC"),
        );
        let offset = DictionaryValueArray::from(
            &TimestampSecondArray::from(vec![1_500]).with_timezone("+02:00"),
        );

        let expected = without_timezone.get_value_at(0).unwrap();
        assert_eq!(utc.get_value_at(0), Ok(expected.clone()));
        assert_eq!(offset.get_value_at(0), Ok(expected));
    }

    /// Scenario: Arrow timestamp and fixed-size binary arrays are used as dictionary values.
    /// Guarantees: Time units and binary byte sequences are preserved by conversion.
    #[test]
    fn arrow_values_convert_timestamps_and_fixed_binary() {
        let timestamps =
            DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![1_500_i64]));
        let timestamp = timestamps.get_value_at(0).unwrap();
        match timestamp {
            ValueOrRef::DateTime(value) => assert_eq!(value.timestamp_millis(), 1_500),
            value => panic!("expected datetime, got {value:?}"),
        }

        let binary =
            FixedSizeBinaryArray::try_from_iter([b"abc".as_slice(), b"def".as_slice()].into_iter())
                .unwrap();
        let values = DictionaryValueArray::from(&binary);
        assert_eq!(
            values.get_value_at(1),
            Ok(ValueOrRef::Array(ArrayValueOrRef::from([
                ValueOrRef::Integer(b'd' as i64),
                ValueOrRef::Integer(b'e' as i64),
                ValueOrRef::Integer(b'f' as i64),
            ])))
        );
    }

    /// Scenario: Engine-owned and Boolean dictionary values are queried for validity and bounds.
    /// Guarantees: Validity marks only Null entries and Boolean lookup returns Null for indexes outside its two-value domain.
    #[test]
    fn owned_and_boolean_values_report_nulls_and_bounds() {
        let values = DictionaryValueArray::from(vec![
            ValueOrRef::Null,
            ValueOrRef::Integer(1),
            ValueOrRef::Null,
            ValueOrRef::Integer(3),
        ]);
        let nulls = values.nulls().unwrap();
        assert_eq!(nulls.null_count(), 2);
        assert!(nulls.is_null(0));
        assert!(nulls.is_valid(1));
        assert!(nulls.is_null(2));
        assert!(nulls.is_valid(3));

        let mut set = ValueOrRefSet::default();
        set.insert(ValueOrRef::Integer(1));
        set.insert(ValueOrRef::Null);
        set.insert(ValueOrRef::Integer(3));
        let set = DictionaryValueArray::from(set);
        let nulls = set.nulls().unwrap();
        assert_eq!(nulls.null_count(), 1);
        assert!(nulls.is_valid(0));
        assert!(nulls.is_null(1));
        assert!(nulls.is_valid(2));

        let boolean = DictionaryValueArray::Boolean;
        assert_eq!(boolean.get_value_at(0), Ok(ValueOrRef::Boolean(false)));
        assert_eq!(boolean.get_value_at(1), Ok(ValueOrRef::Boolean(true)));
        assert_eq!(boolean.get_value_at(2), Ok(ValueOrRef::Null));
    }
}
