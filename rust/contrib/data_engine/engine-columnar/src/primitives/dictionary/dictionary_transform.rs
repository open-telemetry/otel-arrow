// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(unused)]

use std::{fmt::Display, hash::Hash};

use ahash::AHashMap;
use arrow::{array::*, buffer::*, datatypes::*};
use otel_arrow_contrib_data_engine_expressions::ExpressionError;

use crate::*;

const SPARSE_COMPARISON_VALUE_RATIO: usize = 4;

pub(crate) enum BooleanArrayOrValue {
    Value(bool),
    Array(BooleanArray),
}

impl<'a> Dictionary<'a> {
    /// Transforms values, reusing keys and validity buffers when indexes and null keys are unchanged.
    /// Empty value sets and non-null single-value outputs are normalized to null or scalar dictionaries.
    /// Implicit keys retain their original type when remapped.
    /// Unconvertible inputs are transformed as null; unrepresentable materialized keys remain null.
    /// Callbacks must not emit diagnostics for potentially unreferenced values.
    /// Use `evaluate_into_any` for fallible callbacks.
    #[inline]
    pub(crate) fn transform_into_any<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FTransform,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        transform: FTransform,
    ) -> Dictionary<'a>
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> ValueOrRef<'a>,
    {
        self.evaluate_into_any(diagnostic_receiver, transform)
    }

    /// Transforms value tables eagerly, deferring failures until their source indexes are known to be referenced.
    /// Failure-free transforms and disabled diagnostics need no diagnostic key scan or reference bitmap.
    /// Empty inputs and implicit prefixes never visit retained suffix values; callback errors produce null.
    /// Newly inserted null replacements rejected by key overflow are not retained.
    /// Callbacks can return compact errors implementing `Display`; only enabled, referenced failures are formatted.
    pub(crate) fn evaluate_into_any<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FTransform,
        TResult,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        mut transform: FTransform,
    ) -> Dictionary<'a>
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
        TResult: ValueEvaluationResult<'a>,
    {
        if self.is_empty() {
            return Dictionary::new_null(self.keys().data_type(), 0);
        }
        let (keys, values) = self.into_parts();

        match keys {
            DictionaryKeyArray::KeyArray(key_array) => transform_primitive_array_into_any(
                diagnostic_receiver,
                key_array,
                values,
                transform,
            ),
            DictionaryKeyArray::BooleanArray {
                data_type,
                values: key_array,
            } => match data_type {
                DictionaryKeyType::Int8 => {
                    transform_boolean_array_into_any_typed::<Int8Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::Int16 => {
                    transform_boolean_array_into_any_typed::<Int16Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::Int32 => {
                    transform_boolean_array_into_any_typed::<Int32Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::Int64 => {
                    transform_boolean_array_into_any_typed::<Int64Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }

                DictionaryKeyType::UInt8 => {
                    transform_boolean_array_into_any_typed::<UInt8Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::UInt16 => {
                    transform_boolean_array_into_any_typed::<UInt16Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::UInt32 => {
                    transform_boolean_array_into_any_typed::<UInt32Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
                DictionaryKeyType::UInt64 => {
                    transform_boolean_array_into_any_typed::<UInt64Type, _, _, _>(
                        diagnostic_receiver,
                        data_type,
                        key_array,
                        values,
                        transform,
                    )
                }
            },
            keys @ DictionaryKeyArray::UniqueValues(_) => {
                transform_unique_values_into_any(diagnostic_receiver, keys, values, transform)
            }
            DictionaryKeyArray::SingleValue {
                ref data_type,
                length,
                value_index,
            } => {
                let value = match value_index {
                    None => ValueOrRef::Null,
                    Some(value_index) => match values.get_value_at(value_index) {
                        Ok(v) => v,
                        Err(e) => {
                            diagnostic_receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                || e.to_string(),
                            );
                            if !TResult::EVALUATE_FAILED_CONVERSIONS {
                                return Dictionary::new_null(data_type.clone(), length);
                            }
                            ValueOrRef::Null
                        }
                    },
                };

                match transform_any_value(diagnostic_receiver, &value, &mut transform) {
                    ValueOrRef::Null => Dictionary::new_null(data_type.clone(), length),
                    v => Dictionary::new_scalar(data_type.clone(), length, v),
                }
            }
        }
    }

    /// Uses typed eager comparison for compact tables and lazy memoization for sparse slices.
    /// Only referenced failures emit diagnostics; disabled warnings skip diagnostic key scans.
    /// Eager comparison may still visit unused values.
    /// Stored values are compared once; failures retain their original value indexes.
    /// Empty inputs and implicit prefixes never visit retained suffix values.
    #[inline]
    pub(crate) fn compare_into_boolean<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FCompare,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        compare: FCompare,
    ) -> BooleanArrayOrValue
    where
        FCompare: FnMut(&ValueOrRef<'a>) -> Result<bool, ExpressionError>,
    {
        self.evaluate_into_boolean(diagnostic_receiver, compare)
    }

    /// Evaluates comparisons or nullable logical casts using the same hybrid traversal.
    /// Callbacks return errors instead of emitting diagnostics for potentially unused values.
    /// Failed comparisons become false; failed logical casts remain null.
    pub(crate) fn evaluate_into_boolean<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FCompare,
        TResult: BooleanEvaluationResult,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        mut compare: FCompare,
    ) -> BooleanArrayOrValue
    where
        FCompare: FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
    {
        if self.is_empty() {
            return BooleanArrayOrValue::Array(BooleanArray::new_null(0));
        }
        let (keys, values) = self.into_parts();
        if keys.is_null() || matches!(keys, DictionaryKeyArray::SingleValue { .. }) {
            let mut failures = Vec::new();
            let result = compare_dictionary_value(
                &values,
                keys.get_value_index_for_key_index(0),
                &mut compare,
                &mut failures,
            );
            report_comparison_failures(diagnostic_receiver, failures);
            return match result.into_nullable() {
                Some(value) => BooleanArrayOrValue::Value(value),
                None => BooleanArrayOrValue::Array(BooleanArray::new_null(keys.len())),
            };
        }
        match keys {
            keys @ DictionaryKeyArray::UniqueValues(_) => BooleanArrayOrValue::Array(
                values.evaluate_prefix_into_boolean(diagnostic_receiver, keys.len(), compare),
            ),
            DictionaryKeyArray::BooleanArray { values: keys, .. } => {
                let outcome = values.evaluate_into_boolean(&mut compare);
                report_referenced_comparison_failures(
                    diagnostic_receiver,
                    keys.iter().map(|key| key.map(usize::from)),
                    values.len(),
                    outcome.failures,
                );
                let results = outcome.output;
                let mut failures = Vec::new();
                let mut null_value = None;
                if results.null_count() == 0 && !results.value(0) && results.value(1) {
                    if keys.null_count() > 0 {
                        null_value = Some(
                            record_comparison_result(compare(&ValueOrRef::Null), &mut failures)
                                .into_nullable(),
                        );
                    }
                    if null_value.is_none_or(|value| value.is_none()) {
                        report_comparison_failures(diagnostic_receiver, failures);
                        return BooleanArrayOrValue::Array(keys);
                    }
                }
                let result = transform_keys_into_boolean(
                    keys.iter().map(|key| key.map(usize::from)),
                    keys.null_count() > 0,
                    results,
                    || {
                        null_value.unwrap_or_else(|| {
                            record_comparison_result(compare(&ValueOrRef::Null), &mut failures)
                                .into_nullable()
                        })
                    },
                );
                report_comparison_failures(diagnostic_receiver, failures);
                result
            }
            DictionaryKeyArray::KeyArray(keys) => {
                macro_rules! compare_keys {
                    ($keys:expr) => {
                        compare_primitive_keys(diagnostic_receiver, $keys, values, compare)
                    };
                }
                match keys {
                    DictionaryArrowKeyArray::Int8(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::Int16(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::Int32(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::Int64(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::UInt8(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::UInt16(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::UInt32(keys) => compare_keys!(keys),
                    DictionaryArrowKeyArray::UInt64(keys) => compare_keys!(keys),
                }
            }
            DictionaryKeyArray::SingleValue { .. } => {
                unreachable!("single-value keys handled above")
            }
        }
    }

    /// Transforms each stored value once and maps the results back to rows.
    /// Original null keys share one callback result; produced nulls are not transformed again.
    /// Conversion failures are transformed as null and emit aggregated warnings.
    pub(crate) fn transform_into_boolean<
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FTransform,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        mut transform: FTransform,
    ) -> BooleanArrayOrValue
    where
        FTransform: FnMut(&ValueOrRef<'a>) -> Option<bool>,
    {
        let (keys, values) = self.into_parts();

        match keys {
            DictionaryKeyArray::KeyArray(key_array) => transform_primitive_array_into_boolean(
                diagnostic_receiver,
                key_array,
                values,
                transform,
            ),
            DictionaryKeyArray::BooleanArray {
                data_type: _,
                values: key_array,
            } => {
                let transformed_values =
                    values.transform_into_boolean(diagnostic_receiver, &mut transform);
                let mut null_value = None;
                if transformed_values.null_count() == 0
                    && !transformed_values.value(0)
                    && transformed_values.value(1)
                {
                    if key_array.null_count() > 0 {
                        null_value = Some(transform(&ValueOrRef::Null));
                    }
                    if null_value.is_none_or(|value| value.is_none()) {
                        return BooleanArrayOrValue::Array(key_array);
                    }
                }
                transform_keys_into_boolean(
                    key_array.iter().map(|value| value.map(usize::from)),
                    key_array.null_count() > 0,
                    transformed_values,
                    || null_value.unwrap_or_else(|| transform(&ValueOrRef::Null)),
                )
            }
            keys @ DictionaryKeyArray::UniqueValues(_) => {
                let length = keys.len();
                // Implicit keys may address only a prefix of the stored values,
                // so slice the output to preserve the dictionary's row count.
                BooleanArrayOrValue::Array(
                    values
                        .transform_into_boolean(diagnostic_receiver, transform)
                        .slice(0, length),
                )
            }
            DictionaryKeyArray::SingleValue {
                data_type: _,
                length,
                value_index,
            } => {
                let value = match value_index {
                    None => ValueOrRef::Null,
                    Some(value_index) => match values.get_value_at(value_index) {
                        Ok(v) => v,
                        Err(e) => {
                            diagnostic_receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                || e.to_string(),
                            );
                            ValueOrRef::Null
                        }
                    },
                };

                match transform(&value) {
                    None => BooleanArrayOrValue::Array(BooleanArray::new_null(length)),
                    Some(v) => BooleanArrayOrValue::Value(v),
                }
            }
        }
    }

    /// Materializes one primitive output element per row, returning `None` for empty or all-null output.
    /// Matching Arrow storage is reused for implicit keys, limited to the referenced prefix,
    /// only when conversion to the engine value representation is infallible.
    /// Output uses `T::DATA_TYPE`; timestamp timezone metadata is not retained.
    /// `resolve` is a side-effect-free conversion fallback, not a value transformation.
    /// It must preserve already-compatible values; its invocation count is unspecified.
    /// Nulls and failed input conversions produce null output without invoking `resolve`.
    /// A resolver result of `None` represents an unconvertible output value.
    /// Input-conversion warnings count distinct referenced entries; disabled warnings skip failure tracking.
    pub fn into_primitive_array<
        T: ArrowPrimitiveType,
        TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
        FResolve,
    >(
        self,
        diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
        resolve: FResolve,
    ) -> Option<PrimitiveArray<T>>
    where
        FResolve: Fn(ValueOrRef) -> Option<T::Native>,
    {
        let (keys, values) = self.into_parts();
        let key_length = keys.len();

        if keys.is_empty() || keys.is_null() {
            return None;
        } else if matches!(keys, DictionaryKeyArray::UniqueValues(_))
            && let DictionaryValueArray::Array(array) = &values
            && !array.is_fallible_conversion()
            && let Some(array) = array.as_array().as_primitive_opt()
        {
            let array = array.slice(0, key_length);
            return (array.null_count() < key_length).then(|| array.with_data_type(T::DATA_TYPE));
        }

        let mut builder = PrimitiveBuilder::<T>::with_capacity(key_length);

        let track_failures =
            diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn);
        let mut failures: AHashMap<usize, DictionaryComparisonFailure> = AHashMap::new();

        for key_index in 0..key_length {
            if let Some(value_index) = keys.get_value_index_for_key_index(key_index) {
                let value = recover_value_conversion(values.get_value_at(value_index), |error| {
                    if track_failures {
                        failures
                            .entry(value_index)
                            .or_insert(DictionaryComparisonFailure::Conversion(error));
                    }
                });
                if !matches!(value, ValueOrRef::Null) {
                    builder.append_option(resolve(value));
                    continue;
                }
            }

            builder.append_null();
        }

        report_comparison_failures(diagnostic_receiver, failures.into_values());

        let array = builder.finish();
        (array.null_count() < key_length).then_some(array)
    }
}

fn compare_primitive_keys<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TResult: BooleanEvaluationResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: PrimitiveArray<K>,
    values: DictionaryValueArray<'a>,
    mut compare: impl FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
) -> BooleanArrayOrValue {
    let indexes = || keys.iter().map(|key| key.map(|key| key.as_usize()));
    // Near-dense tables benefit from typed streaming rather than per-row hashing.
    if values.len() > keys.len().saturating_mul(SPARSE_COMPARISON_VALUE_RATIO) {
        return compare_keys_lazily(diagnostic_receiver, indexes(), &values, compare);
    }

    let outcome = values.evaluate_into_boolean(&mut compare);
    report_referenced_comparison_failures(
        diagnostic_receiver,
        indexes(),
        values.len(),
        outcome.failures,
    );
    let mut failures = Vec::new();
    let result =
        transform_keys_into_boolean(indexes(), keys.null_count() > 0, outcome.output, || {
            record_comparison_result(compare(&ValueOrRef::Null), &mut failures).into_nullable()
        });
    report_comparison_failures(diagnostic_receiver, failures);
    result
}

fn compare_keys_lazily<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TResult: BooleanEvaluationResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: impl ExactSizeIterator<Item = Option<usize>>,
    values: &DictionaryValueArray<'a>,
    mut compare: impl FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
) -> BooleanArrayOrValue {
    let mut lookup = AHashMap::with_capacity(keys.len().min(values.len()));
    let mut null_value = None;
    let mut failures = Vec::new();
    let results = TResult::collect_boolean_iter(keys.map(|index| match index {
        Some(index) => *lookup.entry(index).or_insert_with(|| {
            compare_dictionary_value(values, Some(index), &mut compare, &mut failures)
        }),
        None => *null_value.get_or_insert_with(|| {
            record_comparison_result(compare(&ValueOrRef::Null), &mut failures)
        }),
    }));
    report_comparison_failures(diagnostic_receiver, failures);
    let true_count = results.true_count();
    if true_count == results.len() {
        BooleanArrayOrValue::Value(true)
    } else if true_count == 0 && results.null_count() == 0 {
        BooleanArrayOrValue::Value(false)
    } else {
        BooleanArrayOrValue::Array(results)
    }
}

fn compare_dictionary_value<'a, TResult: Default>(
    values: &DictionaryValueArray<'a>,
    index: Option<usize>,
    compare: &mut impl FnMut(&ValueOrRef<'a>) -> Result<TResult, ExpressionError>,
    failures: &mut Vec<DictionaryComparisonFailure>,
) -> TResult {
    let value = index.map_or(ValueOrRef::Null, |index| {
        recover_value_conversion(values.get_value_at(index), |error| {
            failures.push(DictionaryComparisonFailure::Conversion(error));
        })
    });
    record_comparison_result(compare(&value), failures)
}

fn record_comparison_result<TResult: Default>(
    result: Result<TResult, ExpressionError>,
    failures: &mut Vec<DictionaryComparisonFailure>,
) -> TResult {
    result.unwrap_or_else(|error| {
        failures.push(DictionaryComparisonFailure::Comparison(error));
        TResult::default()
    })
}

pub(crate) fn report_referenced_comparison_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TError: Display,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: impl Iterator<Item = Option<usize>>,
    value_count: usize,
    failures: Vec<IndexedFailure<TError>>,
) {
    if !diagnostic_receiver.is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn) {
        return;
    }
    report_referenced_evaluation_failures(
        diagnostic_receiver,
        keys,
        value_count,
        failures,
        ColumnarEngineDiagnosticLevel::Warn,
        |_| ColumnarEngineDiagnosticLevel::Warn,
    );
}

fn report_referenced_evaluation_failures<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TError: Display,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: impl Iterator<Item = Option<usize>>,
    value_count: usize,
    failures: Vec<IndexedFailure<TError>>,
    max_diagnostic_level: ColumnarEngineDiagnosticLevel,
    diagnostic_level: impl Fn(&TError) -> ColumnarEngineDiagnosticLevel,
) {
    if failures.is_empty() || !diagnostic_receiver.is_diagnostic_level_enabled(max_diagnostic_level)
    {
        return;
    }
    if let [failure] = failures.as_slice() {
        if keys.flatten().any(|index| index == failure.source_index) {
            report_evaluation_failures(
                diagnostic_receiver,
                failures.into_iter().map(|failure| failure.error),
                diagnostic_level,
            );
        }
        return;
    }
    let mut referenced = BooleanBufferBuilder::new(value_count);
    referenced.append_n(value_count, false);
    for index in keys.flatten() {
        referenced.set_bit(index, true);
    }
    report_evaluation_failures(
        diagnostic_receiver,
        failures
            .into_iter()
            .filter(|failure| referenced.get_bit(failure.source_index))
            .map(|failure| failure.error),
        diagnostic_level,
    );
}

fn transform_primitive_array_into_any<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
    TResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: DictionaryArrowKeyArray,
    values: DictionaryValueArray<'a>,
    transform: FTransform,
) -> Dictionary<'a>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
    TResult: ValueEvaluationResult<'a>,
{
    let key_data_type = keys.data_type();

    match keys {
        DictionaryArrowKeyArray::Int8(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int16(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int32(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int64(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),

        DictionaryArrowKeyArray::UInt8(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt16(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt32(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt64(keys) => transform_primitive_array_into_any_typed(
            diagnostic_receiver,
            key_data_type,
            keys,
            values,
            transform,
        ),
    }
}

fn transform_primitive_array_into_any_typed<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
    TResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    key_data_type: DictionaryKeyType,
    keys: PrimitiveArray<K>,
    values: DictionaryValueArray<'a>,
    mut transform: FTransform,
) -> Dictionary<'a>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
    TResult: ValueEvaluationResult<'a>,
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_length = keys.len();

    let value_count = values.len();
    let outcome = values.evaluate_into_set(
        diagnostic_receiver.is_diagnostic_level_enabled(TResult::MAX_DIAGNOSTIC_LEVEL),
        &mut transform,
    );
    report_referenced_evaluation_failures(
        diagnostic_receiver,
        keys.iter().map(|key| key.map(|key| key.as_usize())),
        value_count,
        outcome.failures,
        TResult::MAX_DIAGNOSTIC_LEVEL,
        TResult::diagnostic_level,
    );
    let (mut transformed_values, value_index_lookup) = outcome.output;

    let mut null_value = None;
    if value_index_lookup.is_none() {
        if keys.null_count() > 0 {
            null_value = Some(transform_any_value(
                diagnostic_receiver,
                &ValueOrRef::Null,
                &mut transform,
            ));
        }
        if null_value
            .as_ref()
            .is_none_or(|value| matches!(value, ValueOrRef::Null))
        {
            return dictionary_with_unchanged_keys(keys.into(), transformed_values);
        }
    }

    if transformed_values.is_empty() && keys.null_count() == 0 {
        return Dictionary::new_null(key_data_type, key_length);
    }

    let mut key_builder = DictionaryKeyArrayBuilder::<K>::new(key_length);
    let mut key_writer = key_builder.get_writer();
    let mut null_index = None;

    let mut key_overflows = 0;

    for (key_index, value_index) in keys.into_iter().enumerate() {
        if let Some(value_index) = value_index.map(<K as ArrowPrimitiveType>::Native::as_usize) {
            if let Some(value_index_lookup) = value_index_lookup.as_ref() {
                if let Some(Some(transformed_value_index)) = value_index_lookup.get(value_index) {
                    if unsafe {
                        key_writer
                            .set_value_index_unchecked(key_index, *transformed_value_index)
                            .is_ok()
                    } {
                        continue;
                    }
                    key_overflows += 1;
                } else {
                    unsafe { key_writer.set_null_unchecked(key_index) };
                    continue;
                }
            } else {
                if unsafe {
                    key_writer
                        .set_value_index_unchecked(key_index, value_index)
                        .is_ok()
                } {
                    continue;
                }
                key_overflows += 1;
            }
        }

        let (has_value_index, value_index) = match null_index {
            Some(v) => v,
            None => {
                let v = match null_value.take().unwrap_or_else(|| {
                    transform_any_value(diagnostic_receiver, &ValueOrRef::Null, &mut transform)
                }) {
                    ValueOrRef::Null => (
                        false,
                        <K as ArrowPrimitiveType>::Native::from_usize(0).unwrap(),
                    ),
                    v => {
                        if let Some(typed_value_index) =
                            try_intern_null_replacement::<K>(&mut transformed_values, v)
                        {
                            (true, typed_value_index)
                        } else {
                            key_overflows += 1;
                            (
                                false,
                                <K as ArrowPrimitiveType>::Native::from_usize(0).unwrap(),
                            )
                        }
                    }
                };
                null_index = Some(v);
                v
            }
        };

        if has_value_index {
            unsafe { key_writer.set_value_index_typed_unchecked(key_index, value_index) };
            continue;
        }

        unsafe { key_writer.set_null_unchecked(key_index) };
    }

    report_key_overflows(diagnostic_receiver, key_overflows);

    if transformed_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    } else if transformed_values.len() == 1 && !key_builder.has_nulls() {
        return Dictionary::new_scalar(
            key_data_type,
            key_length,
            transformed_values.into_iter().next().expect("has value"),
        );
    }

    unsafe { Dictionary::new_unvalidated(key_builder.finish().into(), transformed_values.into()) }
}

fn transform_boolean_array_into_any_typed<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
    TResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    key_data_type: DictionaryKeyType,
    keys: BooleanArray,
    values: DictionaryValueArray<'a>,
    mut transform: FTransform,
) -> Dictionary<'a>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
    TResult: ValueEvaluationResult<'a>,
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_length = keys.len();

    let value_count = values.len();
    let outcome = values.evaluate_into_set(
        diagnostic_receiver.is_diagnostic_level_enabled(TResult::MAX_DIAGNOSTIC_LEVEL),
        &mut transform,
    );
    report_referenced_evaluation_failures(
        diagnostic_receiver,
        keys.iter().map(|key| key.map(usize::from)),
        value_count,
        outcome.failures,
        TResult::MAX_DIAGNOSTIC_LEVEL,
        TResult::diagnostic_level,
    );
    let (mut transformed_values, value_index_lookup) = outcome.output;

    let mut null_value = None;
    if value_index_lookup.is_none() {
        if keys.null_count() > 0 {
            null_value = Some(transform_any_value(
                diagnostic_receiver,
                &ValueOrRef::Null,
                &mut transform,
            ));
        }
        if null_value
            .as_ref()
            .is_none_or(|value| matches!(value, ValueOrRef::Null))
        {
            return dictionary_with_unchanged_keys(
                DictionaryKeyArray::BooleanArray {
                    data_type: key_data_type,
                    values: keys,
                },
                transformed_values,
            );
        }
    }

    if transformed_values.is_empty() && keys.null_count() == 0 {
        return Dictionary::new_null(key_data_type, key_length);
    }

    let mut key_builder = DictionaryKeyArrayBuilder::<K>::new(key_length);
    let mut key_writer = key_builder.get_writer();
    let mut null_index = None;

    let mut key_overflows = 0;

    for (key_index, value_index) in keys.into_iter().enumerate() {
        if let Some(value_index) = value_index.map(|v| if v { 1 } else { 0 }) {
            if let Some(value_index_lookup) = value_index_lookup.as_ref() {
                if let Some(Some(transformed_value_index)) = value_index_lookup.get(value_index) {
                    if unsafe {
                        key_writer
                            .set_value_index_unchecked(key_index, *transformed_value_index)
                            .is_ok()
                    } {
                        continue;
                    }
                    key_overflows += 1;
                } else {
                    unsafe { key_writer.set_null_unchecked(key_index) };
                    continue;
                }
            } else {
                if unsafe {
                    key_writer
                        .set_value_index_unchecked(key_index, value_index)
                        .is_ok()
                } {
                    continue;
                }
                key_overflows += 1;
            }
        }

        let (has_value_index, value_index) = match null_index {
            Some(v) => v,
            None => {
                let v = match null_value.take().unwrap_or_else(|| {
                    transform_any_value(diagnostic_receiver, &ValueOrRef::Null, &mut transform)
                }) {
                    ValueOrRef::Null => (
                        false,
                        <K as ArrowPrimitiveType>::Native::from_usize(0).unwrap(),
                    ),
                    v => {
                        if let Some(typed_value_index) =
                            try_intern_null_replacement::<K>(&mut transformed_values, v)
                        {
                            (true, typed_value_index)
                        } else {
                            key_overflows += 1;
                            (
                                false,
                                <K as ArrowPrimitiveType>::Native::from_usize(0).unwrap(),
                            )
                        }
                    }
                };
                null_index = Some(v);
                v
            }
        };

        if has_value_index {
            unsafe { key_writer.set_value_index_typed_unchecked(key_index, value_index) };
            continue;
        }

        unsafe { key_writer.set_null_unchecked(key_index) };
    }

    report_key_overflows(diagnostic_receiver, key_overflows);

    if transformed_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    } else if transformed_values.len() == 1 && !key_builder.has_nulls() {
        return Dictionary::new_scalar(
            key_data_type,
            key_length,
            transformed_values.into_iter().next().expect("has value"),
        );
    }

    unsafe { Dictionary::new_unvalidated(key_builder.finish().into(), transformed_values.into()) }
}

// Keep null-value interning and rollback out of the row kernels' stack frames.
#[inline(never)]
fn try_intern_null_replacement<'a, K: ArrowDictionaryKeyType>(
    values: &mut ValueOrRefSet<'a>,
    value: ValueOrRef<'a>,
) -> Option<K::Native> {
    let (value_index, inserted) = values.insert_full(value);
    let typed_value_index =
        DictionaryKeyArrayWriter::<'_, K>::get_typed_value_index(value_index).ok();
    // Only a newly appended entry is ours to roll back.
    if typed_value_index.is_none() && inserted {
        values.pop();
    }
    typed_value_index
}

fn transform_unique_values_into_any<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
    TResult,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: DictionaryKeyArray,
    values: DictionaryValueArray<'a>,
    transform: FTransform,
) -> Dictionary<'a>
where
    FTransform: FnMut(&ValueOrRef<'a>) -> TResult,
    TResult: ValueEvaluationResult<'a>,
{
    let (transformed_values, value_index_lookup) =
        values.evaluate_prefix_into_set(diagnostic_receiver, keys.len(), transform);

    let value_index_lookup = match value_index_lookup {
        None => {
            // Note: Reaching here means nothing was remapped so we can skip
            // building a new key array.
            return dictionary_with_unchanged_keys(keys, transformed_values);
        }
        Some(lookup) => lookup,
    };

    let key_data_type = keys.data_type();
    let key_length = keys.len();
    if transformed_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    }

    match key_data_type {
        DictionaryKeyType::Int8 => transform_unique_values_into_any_typed::<Int8Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::Int16 => transform_unique_values_into_any_typed::<Int16Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::Int32 => transform_unique_values_into_any_typed::<Int32Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::Int64 => transform_unique_values_into_any_typed::<Int64Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::UInt8 => transform_unique_values_into_any_typed::<UInt8Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::UInt16 => transform_unique_values_into_any_typed::<UInt16Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::UInt32 => transform_unique_values_into_any_typed::<UInt32Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
        DictionaryKeyType::UInt64 => transform_unique_values_into_any_typed::<UInt64Type>(
            key_data_type,
            key_length,
            transformed_values,
            value_index_lookup,
        ),
    }
}

#[inline]
fn transform_any_value<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    TResult: ValueEvaluationResult<'a>,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    value: &ValueOrRef<'a>,
    transform: &mut impl FnMut(&ValueOrRef<'a>) -> TResult,
) -> ValueOrRef<'a> {
    transform(value).into_value(|error| {
        diagnostic_receiver
            .add_diagnostic_if_enabled(TResult::diagnostic_level(&error), || error.to_string());
    })
}

fn transform_unique_values_into_any_typed<'a, K: ArrowDictionaryKeyType>(
    key_data_type: DictionaryKeyType,
    key_length: usize,
    transformed_values: ValueOrRefSet<'a>,
    value_index_lookup: Vec<Option<usize>>,
) -> Dictionary<'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let mut key_builder = DictionaryKeyArrayBuilder::<K>::new(key_length);
    let mut key_writer = key_builder.get_writer();

    // Remapping can only decrease the indexes addressed by implicit keys.
    for key_index in 0..key_length {
        if let Some(Some(transformed_value_index)) = value_index_lookup.get(key_index) {
            unsafe {
                key_writer
                    .set_value_index_unchecked(key_index, *transformed_value_index)
                    .expect("remapped implicit value index fits the input key type");
            }
            continue;
        }

        unsafe { key_writer.set_null_unchecked(key_index) };
    }

    if transformed_values.is_empty() {
        return Dictionary::new_null(key_data_type, key_length);
    } else if transformed_values.len() == 1 && !key_builder.has_nulls() {
        return Dictionary::new_scalar(
            key_data_type,
            key_length,
            transformed_values.into_iter().next().expect("has value"),
        );
    }

    unsafe { Dictionary::new_unvalidated(key_builder.finish().into(), transformed_values.into()) }
}

fn transform_primitive_array_into_boolean<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: DictionaryArrowKeyArray,
    values: DictionaryValueArray<'a>,
    transform: FTransform,
) -> BooleanArrayOrValue
where
    FTransform: FnMut(&ValueOrRef<'a>) -> Option<bool>,
{
    match keys {
        DictionaryArrowKeyArray::Int8(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int16(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int32(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::Int64(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),

        DictionaryArrowKeyArray::UInt8(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt16(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt32(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
        DictionaryArrowKeyArray::UInt64(keys) => transform_primitive_array_into_boolean_typed(
            diagnostic_receiver,
            keys,
            values,
            transform,
        ),
    }
}

fn transform_primitive_array_into_boolean_typed<
    'a,
    K: ArrowDictionaryKeyType,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
    FTransform,
>(
    diagnostic_receiver: &ColumnarEngineBoundDiagnosticReceiver<'a, '_, TDiagnostics>,
    keys: PrimitiveArray<K>,
    values: DictionaryValueArray<'a>,
    mut transform: FTransform,
) -> BooleanArrayOrValue
where
    FTransform: FnMut(&ValueOrRef<'a>) -> Option<bool>,
{
    let transformed_values = values.transform_into_boolean(diagnostic_receiver, &mut transform);
    transform_keys_into_boolean(
        keys.iter()
            .map(|value| value.map(<K as ArrowPrimitiveType>::Native::as_usize)),
        keys.null_count() > 0,
        transformed_values,
        || transform(&ValueOrRef::Null),
    )
}

fn transform_keys_into_boolean(
    keys: impl ExactSizeIterator<Item = Option<usize>>,
    has_null_keys: bool,
    values: BooleanArray,
    mut transform_null: impl FnMut() -> Option<bool>,
) -> BooleanArrayOrValue {
    if !has_null_keys && !values.is_empty() {
        let null_count = values.null_count();
        if null_count == values.len() {
            return BooleanArrayOrValue::Array(BooleanArray::new_null(keys.len()));
        }
        if null_count == 0 {
            let true_count = values.true_count();
            if true_count == values.len() {
                return BooleanArrayOrValue::Value(true);
            } else if true_count == 0 {
                return BooleanArrayOrValue::Value(false);
            }
        }
    }

    let mut null_value = None;
    if values.null_count() == 0 {
        let null_result = if has_null_keys {
            let result = transform_null();
            null_value = Some(result);
            result
        } else {
            // Without null keys, the fallback bit is never read.
            Some(false)
        };
        if let Some(null_result) = null_result {
            let mut keys = keys;
            return BooleanArrayOrValue::Array(BooleanArray::new(
                BooleanBuffer::collect_bool(keys.len(), |_| {
                    keys.next()
                        .expect("exact-size dictionary key iterator")
                        .map_or(null_result, |index| values.value(index))
                }),
                None,
            ));
        }
    }

    BooleanArrayOrValue::Array(
        keys.map(|value_index| match value_index {
            Some(value_index) => {
                if values.is_null(value_index) {
                    None
                } else {
                    Some(values.value(value_index))
                }
            }
            None => *null_value.get_or_insert_with(&mut transform_null),
        })
        .collect(),
    )
}

pub(crate) fn dictionary_with_unchanged_keys<'a>(
    keys: DictionaryKeyArray,
    values: ValueOrRefSet<'a>,
) -> Dictionary<'a> {
    let key_data_type = keys.data_type();
    let key_length = keys.len();
    match values.len() {
        0 => Dictionary::new_null(key_data_type, key_length),
        1 if keys.nulls().is_none_or(|nulls| nulls.null_count() == 0) => Dictionary::new_scalar(
            key_data_type,
            key_length,
            values.into_iter().next().expect("has value"),
        ),
        // Callers preserve value indexes and leave null keys unchanged.
        _ => unsafe { Dictionary::new_unvalidated(keys, values.into()) },
    }
}

#[cfg(test)]
mod tests {
    use crate::test_helpers::{run_bound_diagnostic_test, run_bound_diagnostic_test_with_level};
    use chrono::{TimeZone, Utc};
    use half::f16;
    use otel_arrow_contrib_data_engine_expressions::QueryLocation;

    use super::*;

    fn primitive_keys(length: usize) -> Vec<DictionaryKeyArray> {
        macro_rules! keys {
            ($array:ty) => {
                DictionaryKeyArray::from(
                    <$array>::from(vec![Some(0), Some(1), Some(0), None, None]).slice(0, length),
                )
            };
        }

        vec![
            keys!(Int8Array),
            keys!(Int16Array),
            keys!(Int32Array),
            keys!(Int64Array),
            keys!(UInt8Array),
            keys!(UInt16Array),
            keys!(UInt32Array),
            keys!(UInt64Array),
        ]
    }

    fn dictionaries() -> Vec<Dictionary<'static>> {
        primitive_keys(5)
            .into_iter()
            .flat_map(|keys| {
                let data_type = keys.data_type();
                [
                    Dictionary::new(keys, DictionaryValueArray::Boolean).expect("valid"),
                    Dictionary::new_boolean(
                        data_type.clone(),
                        BooleanArray::from(vec![Some(false), Some(true), Some(false), None, None]),
                    ),
                    Dictionary::new_unique_values(
                        data_type,
                        vec![
                            ValueOrRef::Boolean(false),
                            ValueOrRef::Boolean(true),
                            ValueOrRef::Boolean(false),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ]
                        .into(),
                    ),
                ]
            })
            .collect()
    }

    fn assert_rows(dictionary: &Dictionary<'_>, expected: &[ValueOrRef<'_>]) {
        assert_eq!(dictionary.len(), expected.len());
        let nulls = dictionary.nulls();
        for (index, value) in expected.iter().enumerate() {
            assert_eq!(
                dictionary.get_value(index).as_ref(),
                Ok(value),
                "row {index}"
            );
            assert_eq!(
                nulls.as_ref().is_some_and(|nulls| nulls.is_null(index)),
                matches!(value, ValueOrRef::Null),
                "row {index} validity"
            );
        }
    }

    fn assert_warning(diagnostics: &[ColumnarEngineDiagnostic<'_>], message: &str) {
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].get_diagnostic_level(),
            ColumnarEngineDiagnosticLevel::Warn
        );
        assert_eq!(diagnostics[0].get_message(), message);
        assert!(diagnostics[0].get_nested_diagnostics().is_none());
    }

    fn assert_boolean_rows(actual: BooleanArrayOrValue, expected: &[Option<bool>]) {
        match actual {
            BooleanArrayOrValue::Value(value) => {
                assert!(expected.iter().all(|expected| *expected == Some(value)));
            }
            BooleanArrayOrValue::Array(values) => {
                assert_eq!(values.iter().collect::<Vec<_>>(), expected);
            }
        }
    }

    /// Scenario: Implicit keys address empty, all-null, or mixed prefixes of a sliced matching Arrow array.
    /// Guarantees: Empty and all-null prefixes return None; mixed prefixes retain row count and share storage without invoking the resolver.
    #[test]
    fn primitive_output_fast_path_respects_implicit_prefixes() {
        let values = Int64Array::from(vec![Some(99), None, Some(7), None, Some(10)]).slice(1, 4);
        for length in [0, 1, 2, 4] {
            run_bound_diagnostic_test(
                |receiver| {
                    let dictionary = Dictionary::new(
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length),
                        values.clone().into(),
                    )
                    .expect("valid implicit prefix");
                    let output = dictionary
                        .into_primitive_array::<Int64Type, _, _>(receiver, |_| {
                            panic!("matching Arrow storage must bypass the callback")
                        });
                    if length <= 1 {
                        assert!(output.is_none());
                        return;
                    }
                    let output = output.expect("prefix contains a value");
                    assert_eq!(
                        output.iter().collect::<Vec<_>>(),
                        [None, Some(7), None, Some(10)][..length],
                    );
                    assert_eq!(output.values().as_ptr(), values.values().as_ptr());
                },
                |diagnostics| assert!(diagnostics.is_empty()),
            );
        }
    }

    /// Scenario: Matching nanosecond timestamp output contains both signed extremes and a null.
    /// Guarantees: Infallible timestamp input retains zero-copy output without invoking the resolver.
    #[test]
    fn primitive_output_nanoseconds_reuses_storage_at_signed_extremes() {
        let expected = vec![Some(i64::MIN), None, Some(i64::MAX)];
        let values = TimestampNanosecondArray::from(expected.clone());
        run_bound_diagnostic_test(
            |receiver| {
                let output = Dictionary::new(
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, values.len()),
                    values.clone().into(),
                )
                .unwrap()
                .into_primitive_array::<TimestampNanosecondType, _, _>(receiver, |_| {
                    panic!("matching nanosecond storage must bypass the resolver")
                })
                .expect("output contains values");
                assert_eq!(output.iter().collect::<Vec<_>>(), expected);
                assert_eq!(output.values().as_ptr(), values.values().as_ptr());
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Sliced nanosecond timestamp storage has absent, UTC, or non-UTC timezone metadata and implicit or explicit prefix keys.
    /// Guarantees: Both key representations produce the same timezone-free schema, values, and nulls while implicit output retains shared buffers.
    #[test]
    fn primitive_output_timestamp_timezone_matches_key_representations() {
        let expected = [Some(0), None, Some(7), Some(-7)];
        for timezone in [None, Some("UTC"), Some("+02:00")] {
            let values =
                TimestampNanosecondArray::from(vec![Some(99), Some(0), None, Some(7), Some(-7)])
                    .with_timezone_opt(timezone)
                    .slice(1, 4);
            for length in 0..=expected.len() {
                run_bound_diagnostic_test(
                    |receiver| {
                        let explicit = Dictionary::new(
                            Int8Array::from(vec![0, 1, 2, 3]).slice(0, length).into(),
                            values.clone().into(),
                        )
                        .unwrap()
                        .into_primitive_array::<TimestampNanosecondType, _, _>(receiver, |value| {
                            match value {
                                ValueOrRef::DateTime(value) => value.timestamp_nanos_opt(),
                                value => panic!("expected a non-null timestamp, got {value:?}"),
                            }
                        });
                        let implicit = Dictionary::new(
                            DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length),
                            values.clone().into(),
                        )
                        .unwrap()
                        .into_primitive_array::<TimestampNanosecondType, _, _>(receiver, |_| {
                            panic!("matching nanosecond storage must bypass the resolver")
                        });
                        if length == 0 {
                            assert!(explicit.is_none());
                            assert!(implicit.is_none());
                            return;
                        }
                        let explicit = explicit.expect("prefix contains a timestamp");
                        let implicit = implicit.expect("prefix contains a timestamp");
                        assert_eq!(explicit.data_type(), &TimestampNanosecondType::DATA_TYPE);
                        assert_eq!(implicit.data_type(), explicit.data_type());
                        assert_eq!(explicit.iter().collect::<Vec<_>>(), expected[..length]);
                        assert_eq!(implicit.iter().collect::<Vec<_>>(), expected[..length]);
                        assert_eq!(implicit.values().as_ptr(), values.values().as_ptr());
                        if let Some(nulls) = implicit.nulls() {
                            assert_eq!(
                                nulls.buffer().as_ptr(),
                                values.nulls().unwrap().buffer().as_ptr(),
                            );
                        }
                    },
                    |diagnostics| assert!(diagnostics.is_empty()),
                );
            }
        }
    }

    /// Scenario: Equivalent sliced Arrow, vector, and interned dictionaries use implicit or materialized keys with nulls and repeated values.
    /// Guarantees: Output conversion preserves values, nulls, and prefix lengths across representations without passing nulls to the resolver.
    #[test]
    fn primitive_output_resolves_equivalent_storage_representations() {
        let expected = [Some(7), None, Some(9), Some(7)];
        let arrow_values: DictionaryValueArray<'_> =
            Int64Array::from(vec![Some(99), Some(7), None, Some(9), Some(7)])
                .slice(1, 4)
                .into();
        let unsigned_values: DictionaryValueArray<'_> = UInt64Array::from(
            expected
                .map(|value| value.map(|value| value as u64))
                .to_vec(),
        )
        .into();
        let vector_values: DictionaryValueArray<'_> = expected
            .map(|value| value.map_or(ValueOrRef::Null, ValueOrRef::Integer))
            .to_vec()
            .into();
        let interned_values: DictionaryValueArray<'_> =
            [ValueOrRef::Integer(7), ValueOrRef::Integer(9)]
                .into_iter()
                .collect::<ValueOrRefSet<'_>>()
                .into();
        for length in [0, 1, 2, 4] {
            let implicit = DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length);
            for dictionary in [
                Dictionary::new(implicit.clone(), arrow_values.clone()).unwrap(),
                Dictionary::new(
                    Int8Array::from(vec![0, 1, 2, 3]).slice(0, length).into(),
                    arrow_values.clone(),
                )
                .unwrap(),
                Dictionary::new(implicit.clone(), unsigned_values.clone()).unwrap(),
                Dictionary::new(implicit, vector_values.clone()).unwrap(),
                Dictionary::new(
                    Int8Array::from(vec![Some(0), None, Some(1), Some(0)])
                        .slice(0, length)
                        .into(),
                    interned_values.clone(),
                )
                .unwrap(),
            ] {
                run_bound_diagnostic_test(
                    |receiver| {
                        let output =
                            dictionary.into_primitive_array::<Int64Type, _, _>(receiver, |value| {
                                match value {
                                    ValueOrRef::Integer(value) => Some(value),
                                    value => panic!("expected a non-null integer, got {value:?}"),
                                }
                            });
                        assert_eq!(
                            output.map(|array| array.iter().collect::<Vec<_>>()),
                            (length != 0).then(|| expected[..length].to_vec()),
                        );
                    },
                    |diagnostics| assert!(diagnostics.is_empty()),
                );
            }
        }
    }

    fn assert_matching_primitive_output_range<T: ArrowPrimitiveType>(
        valid: [T::Native; 2],
        invalid: [T::Native; 2],
        warning_suffix: &str,
        resolve: impl Fn(ValueOrRef) -> Option<T::Native>,
    ) where
        PrimitiveArray<T>: Into<DictionaryValueArray<'static>>,
    {
        let values: DictionaryValueArray<'static> = [
            Some(invalid[0]),
            Some(valid[0]),
            Some(valid[1]),
            None,
            Some(invalid[0]),
            Some(invalid[1]),
            Some(invalid[1]),
        ]
        .into_iter()
        .collect::<PrimitiveArray<T>>()
        .slice(1, 6)
        .into();
        let expected = [Some(valid[0]), Some(valid[1]), None, None, None, None];
        let mut cases = Vec::new();
        for length in 0..=expected.len() {
            for keys in [
                DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length),
                Int8Array::from(vec![0, 1, 2, 3, 4, 5])
                    .slice(0, length)
                    .into(),
            ] {
                cases.push((keys, expected[..length].to_vec(), length.saturating_sub(3)));
            }
        }
        cases.push((
            Int8Array::from(vec![Some(0), Some(3), Some(3), None, Some(4), Some(4)]).into(),
            vec![Some(valid[0]), None, None, None, None, None],
            2,
        ));

        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            for (keys, expected, failure_count) in &cases {
                run_bound_diagnostic_test_with_level(
                    level,
                    |receiver| {
                        let output = Dictionary::new(keys.clone(), values.clone())
                            .unwrap()
                            .into_primitive_array::<T, _, _>(receiver, &resolve);
                        assert_eq!(
                            output.map(|array| array.iter().collect::<Vec<_>>()),
                            (!expected.is_empty()).then(|| expected.clone()),
                        );
                    },
                    |diagnostics| {
                        if *failure_count > 0 && level == ColumnarEngineDiagnosticLevel::Warn {
                            assert_warning(
                                diagnostics,
                                &format!("Encountered {failure_count} {warning_suffix}"),
                            );
                        } else {
                            assert!(diagnostics.is_empty());
                        }
                    },
                );
            }
        }
    }

    /// Scenario: Matching UInt64 output references engine integer boundaries and larger values using implicit or explicit keys.
    /// Guarantees: Both representations preserve valid values and nulls, reject invalid inputs, and report only distinct referenced failures.
    #[test]
    fn primitive_output_uint64_enforces_engine_range() {
        assert_matching_primitive_output_range::<UInt64Type>(
            [0, i64::MAX as u64],
            [i64::MAX as u64 + 1, u64::MAX],
            "UInt64 value(s) which could not be converted into 'Integer'",
            |value| match value {
                ValueOrRef::Integer(value) => u64::try_from(value).ok(),
                value => panic!("expected a non-null integer, got {value:?}"),
            },
        );
    }

    /// Scenario: Matching second timestamp output references exact Chrono boundaries and adjacent invalid values with either key representation.
    /// Guarantees: Values, nulls, prefix selection, and enabled or disabled conversion warnings agree across key representations.
    #[test]
    fn primitive_output_seconds_enforces_engine_range() {
        let min = chrono::DateTime::<Utc>::MIN_UTC.timestamp();
        let max = chrono::DateTime::<Utc>::MAX_UTC.timestamp();
        assert_matching_primitive_output_range::<TimestampSecondType>(
            [min, max],
            [min - 1, max + 1],
            "Timestamp value(s) which could not be converted into 'DateTime'",
            |value| match value {
                ValueOrRef::DateTime(value) => Some(value.timestamp()),
                value => panic!("expected a non-null timestamp, got {value:?}"),
            },
        );
    }

    /// Scenario: Matching millisecond timestamp output references exact Chrono boundaries and adjacent invalid values with either key representation.
    /// Guarantees: Values, nulls, prefix selection, and enabled or disabled conversion warnings agree across key representations.
    #[test]
    fn primitive_output_milliseconds_enforces_engine_range() {
        let min = chrono::DateTime::<Utc>::MIN_UTC.timestamp_millis();
        let max = chrono::DateTime::<Utc>::MAX_UTC.timestamp_millis();
        assert_matching_primitive_output_range::<TimestampMillisecondType>(
            [min, max],
            [min - 1, max + 1],
            "Timestamp value(s) which could not be converted into 'DateTime'",
            |value| match value {
                ValueOrRef::DateTime(value) => Some(value.timestamp_millis()),
                value => panic!("expected a non-null timestamp, got {value:?}"),
            },
        );
    }

    /// Scenario: Matching microsecond timestamp output references exact Chrono boundaries and adjacent invalid values with either key representation.
    /// Guarantees: Values, nulls, prefix selection, and enabled or disabled conversion warnings agree across key representations.
    #[test]
    fn primitive_output_microseconds_enforces_engine_range() {
        let min = chrono::DateTime::<Utc>::MIN_UTC.timestamp_micros();
        let max = chrono::DateTime::<Utc>::MAX_UTC.timestamp_micros();
        assert_matching_primitive_output_range::<TimestampMicrosecondType>(
            [min, max],
            [min - 1, max + 1],
            "Timestamp value(s) which could not be converted into 'DateTime'",
            |value| match value {
                ValueOrRef::DateTime(value) => Some(value.timestamp_micros()),
                value => panic!("expected a non-null timestamp, got {value:?}"),
            },
        );
    }

    /// Scenario: Primitive, scalar, null, and implicit keys reference repeated UInt64 or timestamp conversion failures with unused suffixes.
    /// Guarantees: Empty and all-null results return None, but enabled warnings still count distinct referenced conversion failures.
    #[test]
    fn primitive_output_reports_distinct_referenced_conversion_failures() {
        for (values, message_suffix) in [
            (
                DictionaryValueArray::from(UInt64Array::from(vec![
                    u64::MAX,
                    7,
                    u64::MAX,
                    u64::MAX,
                ])),
                "UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                DictionaryValueArray::from(TimestampSecondArray::from(vec![
                    i64::MAX,
                    7,
                    i64::MAX,
                    i64::MAX,
                ])),
                "Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                for (keys, expected, failure_count) in [
                    (
                        DictionaryKeyArray::from(Int8Array::from(vec![
                            Some(0),
                            Some(0),
                            Some(1),
                            None,
                            Some(2),
                        ])),
                        vec![None, None, Some(7), None, None],
                        2,
                    ),
                    (
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: 3,
                            value_index: Some(0),
                        },
                        vec![None; 3],
                        1,
                    ),
                    (
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: 3,
                            value_index: None,
                        },
                        vec![None; 3],
                        0,
                    ),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 0),
                        vec![],
                        0,
                    ),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 3),
                        vec![None, Some(7), None],
                        2,
                    ),
                ] {
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let output = Dictionary::new(keys, values.clone())
                                .expect("valid keys")
                                .into_primitive_array::<Int64Type, _, _>(receiver, |value| {
                                    match value {
                                        ValueOrRef::Integer(value) => Some(value),
                                        ValueOrRef::DateTime(value) => Some(value.timestamp()),
                                        ValueOrRef::Null => None,
                                        value => panic!("unexpected source value: {value:?}"),
                                    }
                                });
                            assert_eq!(
                                output.map(|array| array.iter().collect::<Vec<_>>()),
                                expected.iter().any(Option::is_some).then_some(expected),
                            );
                        },
                        |diagnostics| {
                            if failure_count > 0 && level == ColumnarEngineDiagnosticLevel::Warn {
                                assert_warning(
                                    diagnostics,
                                    &format!("Encountered {failure_count} {message_suffix}"),
                                );
                            } else {
                                assert!(diagnostics.is_empty());
                            }
                        },
                    );
                }
            }
        }
    }

    /// Scenario: Null keys, stored nulls, repeated invalid UInt64 entries, and out-of-range integers are materialized as Int8 output.
    /// Guarantees: Nulls bypass the resolver, input failures warn once per referenced entry, and native conversion failures remain null without affecting valid values.
    #[test]
    fn primitive_output_preserves_nulls_for_failed_conversions() {
        run_bound_diagnostic_test(
            |receiver| {
                let dictionary = Dictionary::new(
                    Int8Array::from(vec![
                        Some(0),
                        Some(0),
                        None,
                        Some(1),
                        Some(2),
                        Some(2),
                        Some(3),
                    ])
                    .into(),
                    UInt64Array::from(vec![Some(u64::MAX), None, Some(7), Some(128)]).into(),
                )
                .expect("valid keys");
                let output = dictionary
                    .into_primitive_array::<Int8Type, _, _>(receiver, |value| match value {
                        ValueOrRef::Integer(value) => i8::try_from(value).ok(),
                        value => panic!("expected a non-null integer, got {value:?}"),
                    })
                    .expect("output contains valid integers");
                assert_eq!(
                    output.iter().collect::<Vec<_>>(),
                    [None, None, None, None, Some(7), Some(7), None],
                );
            },
            |diagnostics| {
                assert_warning(
                    diagnostics,
                    "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                );
            },
        );
    }

    /// Scenario: All referenced integers are rejected by the Int8 resolver.
    /// Guarantees: A nonempty dictionary with no representable output returns None without a source conversion warning.
    #[test]
    fn primitive_output_omits_all_resolver_rejections() {
        run_bound_diagnostic_test(
            |receiver| {
                let dictionary =
                    Dictionary::new_scalar(DictionaryKeyType::Int8, 2, ValueOrRef::Integer(128));
                let output = dictionary
                    .into_primitive_array::<Int8Type, _, _>(receiver, |value| value.to_int::<i8>());
                assert!(output.is_none());
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Shared logical/general failure reporting receives repeated and null keys at every diagnostic level.
    /// Guarantees: Disabled warnings and empty failures never scan keys; enabled warnings scan once and exclude unused failures.
    #[test]
    fn referenced_failure_reporting_skips_disabled_work() {
        for level in [
            ColumnarEngineDiagnosticLevel::Verbose,
            ColumnarEngineDiagnosticLevel::Info,
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            for has_failures in [false, true] {
                let visited = std::cell::Cell::new(0);
                let enabled = has_failures && level <= ColumnarEngineDiagnosticLevel::Warn;
                run_bound_diagnostic_test_with_level(
                    level,
                    |receiver| {
                        let failures = if has_failures {
                            [0, 1]
                                .into_iter()
                                .map(|source_index| IndexedFailure {
                                    source_index,
                                    error: DictionaryComparisonFailure::Comparison(
                                        ExpressionError::ValidationFailure(
                                            QueryLocation::new_fake(),
                                            "referenced failure".into(),
                                        ),
                                    ),
                                })
                                .collect()
                        } else {
                            Vec::new()
                        };
                        let keys = [Some(0), None, Some(0)].into_iter().inspect(|_| {
                            visited.set(visited.get() + 1);
                        });
                        report_referenced_comparison_failures(receiver, keys, 2, failures);
                        assert_eq!(visited.get(), if enabled { 3 } else { 0 });
                    },
                    |diagnostics| {
                        if enabled {
                            assert_warning(diagnostics, "referenced failure");
                        } else {
                            assert!(diagnostics.is_empty(), "{diagnostics:?}");
                        }
                    },
                );
            }
        }
    }

    /// Scenario: One stored failure is referenced early, late, or never among repeated and null row keys.
    /// Guarantees: Reporting stops at the first matching reference and never warns for an unused failing entry.
    #[test]
    fn referenced_failure_reporting_short_circuits_single_failures() {
        for (source_index, expected_visits, expected_warning) in
            [(0, 2, true), (1, 4, true), (2, 4, false)]
        {
            let visited = std::cell::Cell::new(0);
            run_bound_diagnostic_test_with_level(
                ColumnarEngineDiagnosticLevel::Warn,
                |receiver| {
                    let keys = [None, Some(0), Some(0), Some(1)].into_iter().inspect(|_| {
                        visited.set(visited.get() + 1);
                    });
                    report_referenced_comparison_failures(
                        receiver,
                        keys,
                        3,
                        vec![IndexedFailure {
                            source_index,
                            error: DictionaryComparisonFailure::Comparison(
                                ExpressionError::ValidationFailure(
                                    QueryLocation::new_fake(),
                                    "referenced failure".into(),
                                ),
                            ),
                        }],
                    );
                    assert_eq!(visited.get(), expected_visits);
                },
                |diagnostics| {
                    if expected_warning {
                        assert_warning(diagnostics, "referenced failure");
                    } else {
                        assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    }
                },
            );
        }
    }

    /// Scenario: Empty, sliced, and word-boundary dictionaries produce nulls, with optional replacement of original null keys.
    /// Guarantees: General transforms skip empty inputs and implicit suffixes, replace original null keys once, and preserve row counts and key types.
    #[test]
    fn general_null_outputs_preserve_stored_and_null_key_callbacks() {
        for length in [0, 1, 63, 64, 65] {
            for nullable in [false, true] {
                let indexes = (0..=length)
                    .map(|row| {
                        if nullable && row % 4 == 0 {
                            None
                        } else {
                            Some((row % 2) as u8)
                        }
                    })
                    .collect::<Vec<_>>();
                let dictionaries = [
                    Dictionary::new(
                        UInt8Array::from(indexes.clone()).slice(1, length).into(),
                        DictionaryValueArray::Boolean,
                    )
                    .expect("valid primitive keys"),
                    Dictionary::new(
                        UInt64Array::from(
                            indexes
                                .iter()
                                .map(|index| index.map(u64::from))
                                .collect::<Vec<_>>(),
                        )
                        .slice(1, length)
                        .into(),
                        DictionaryValueArray::Boolean,
                    )
                    .expect("valid wide primitive keys"),
                    Dictionary::new_boolean(
                        DictionaryKeyType::Int8,
                        BooleanArray::from(
                            indexes
                                .iter()
                                .map(|index| index.map(|index| index != 0))
                                .collect::<Vec<_>>(),
                        )
                        .slice(1, length),
                    ),
                    Dictionary::new(
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int16, length),
                        DictionaryValueArray::from(&Int64Array::from((0..128).collect::<Vec<_>>())),
                    )
                    .expect("valid retained implicit values"),
                ];
                for dictionary in dictionaries {
                    for replace_null in [false, true] {
                        run_bound_diagnostic_test(
                            |receiver| {
                                let stored = dictionary.values().len();
                                let any_stored = if length == 0 {
                                    0
                                } else if matches!(
                                    dictionary.keys(),
                                    DictionaryKeyArray::UniqueValues(_)
                                ) {
                                    length
                                } else {
                                    stored
                                };
                                let has_null_keys = (0..length)
                                    .any(|row| dictionary.get_value_index(row).is_none());
                                let mut calls = 0;
                                let any = dictionary.clone().transform_into_any(receiver, |_| {
                                    calls += 1;
                                    if replace_null && calls > any_stored {
                                        ValueOrRef::Integer(7)
                                    } else {
                                        ValueOrRef::Null
                                    }
                                });
                                let expected = (0..length)
                                    .map(|row| {
                                        if replace_null && dictionary.get_value_index(row).is_none()
                                        {
                                            ValueOrRef::Integer(7)
                                        } else {
                                            ValueOrRef::Null
                                        }
                                    })
                                    .collect::<Vec<_>>();
                                assert_rows(&any, &expected);
                                assert_eq!(any.keys().data_type(), dictionary.keys().data_type());
                                assert_eq!(calls, any_stored + usize::from(has_null_keys));
                                calls = 0;
                                let boolean =
                                    dictionary.clone().transform_into_boolean(receiver, |_| {
                                        calls += 1;
                                        (replace_null && calls > stored).then_some(true)
                                    });
                                assert!(matches!(boolean, BooleanArrayOrValue::Array(_)));
                                assert_boolean_rows(
                                    boolean,
                                    &expected
                                        .iter()
                                        .map(|value| match value {
                                            ValueOrRef::Null => None,
                                            _ => Some(true),
                                        })
                                        .collect::<Vec<_>>(),
                                );
                                assert_eq!(calls, stored + usize::from(has_null_keys));
                            },
                            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
                        );
                    }
                }
            }
        }
    }

    /// Scenario: Compact callback errors occur in referenced or unused values with warnings enabled or disabled.
    /// Guarantees: Only referenced, enabled warnings format their message, once per stored failure rather than once per referencing row.
    #[test]
    fn evaluate_into_any_formats_only_reported_failures() {
        struct Failure<'a>(&'a std::cell::Cell<usize>);

        impl Display for Failure<'_> {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.set(self.0.get() + 1);
                formatter.write_str("invalid transform input")
            }
        }

        for referenced in [false, true] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                let formatted = std::cell::Cell::new(0);
                let expected_warnings =
                    usize::from(referenced && level == ColumnarEngineDiagnosticLevel::Warn);
                run_bound_diagnostic_test_with_level(
                    level,
                    |receiver| {
                        let keys = Int8Array::from(vec![i8::from(referenced); 3]);
                        let actual = Dictionary::new(
                            keys.into(),
                            vec![ValueOrRef::Integer(7), ValueOrRef::Integer(9)].into(),
                        )
                        .expect("valid retained values")
                        .evaluate_into_any(receiver, |value| {
                            if matches!(value, ValueOrRef::Integer(9)) {
                                Err(Failure(&formatted))
                            } else {
                                Ok(value.clone())
                            }
                        });
                        let expected = if referenced {
                            ValueOrRef::Null
                        } else {
                            ValueOrRef::Integer(7)
                        };
                        assert_rows(&actual, &[expected.clone(), expected.clone(), expected]);
                    },
                    |diagnostics| {
                        assert_eq!(diagnostics.len(), expected_warnings);
                        if expected_warnings > 0 {
                            assert_warning(diagnostics, "invalid transform input");
                        }
                    },
                );
                assert_eq!(formatted.get(), expected_warnings);
            }
        }
    }

    /// Scenario: Compact and sparse retained tables contain referenced or unused conversion and callback failures.
    /// Guarantees: Every key width preserves rows and null replacements, and only referenced source failures warn once regardless of remapping or repeated keys.
    #[test]
    fn evaluate_into_any_reports_only_referenced_failures() {
        for stored in [4, 32] {
            for fail_referenced in [false, true] {
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    for keys in primitive_keys(5) {
                        run_bound_diagnostic_test_with_level(
                            level,
                            |receiver| {
                                let mut values = if fail_referenced {
                                    vec![9, u64::MAX, 8, u64::MAX]
                                } else {
                                    vec![7, 8, u64::MAX, 9]
                                };
                                values.resize(stored, 7);
                                let data_type = keys.data_type();
                                let dictionary = Dictionary::new(
                                    keys,
                                    DictionaryValueArray::from(&UInt64Array::from(values)),
                                )
                                .expect("valid retained values");
                                let actual =
                                    dictionary.evaluate_into_any(receiver, |value| match value {
                                        ValueOrRef::Integer(9) => {
                                            Err(ExpressionError::TypeMismatch(
                                                QueryLocation::new_fake(),
                                                "invalid transform input".into(),
                                            ))
                                        }
                                        ValueOrRef::Null => Ok(ValueOrRef::Integer(99)),
                                        value => Ok(value.clone()),
                                    });
                                let expected = if fail_referenced {
                                    vec![
                                        ValueOrRef::Null,
                                        ValueOrRef::Integer(99),
                                        ValueOrRef::Null,
                                        ValueOrRef::Integer(99),
                                        ValueOrRef::Integer(99),
                                    ]
                                } else {
                                    vec![
                                        ValueOrRef::Integer(7),
                                        ValueOrRef::Integer(8),
                                        ValueOrRef::Integer(7),
                                        ValueOrRef::Integer(99),
                                        ValueOrRef::Integer(99),
                                    ]
                                };
                                assert_rows(&actual, &expected);
                                assert_eq!(actual.keys().data_type(), data_type);
                            },
                            |diagnostics| {
                                let mut expected = if fail_referenced
                                    && level == ColumnarEngineDiagnosticLevel::Warn
                                {
                                    vec![
                                        "invalid transform input",
                                        "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                                    ]
                                } else {
                                    vec![]
                                };
                                let mut actual = diagnostics
                                    .iter()
                                    .map(|diagnostic| {
                                        assert_eq!(
                                            diagnostic.get_diagnostic_level(),
                                            ColumnarEngineDiagnosticLevel::Warn,
                                        );
                                        diagnostic.get_message()
                                    })
                                    .collect::<Vec<_>>();
                                expected.sort_unstable();
                                actual.sort_unstable();
                                assert_eq!(actual, expected);
                            },
                        );
                    }
                }
            }
        }
    }

    /// Scenario: Packed, implicit-prefix, and scalar keys retain an invalid unreferenced UInt64 value.
    /// Guarantees: Stored failures are ignored when unused, prefixes and scalars stay bounded, and real null keys emit their own warning only once.
    #[test]
    fn evaluate_into_any_filters_retained_and_null_key_failures() {
        for nullable in [false, true] {
            let packed_keys =
                BooleanArray::from(vec![Some(false), (!nullable).then_some(false), Some(false)]);
            for (keys, calls_expected) in [
                (
                    DictionaryKeyArray::BooleanArray {
                        data_type: DictionaryKeyType::Int8,
                        values: packed_keys,
                    },
                    2 + usize::from(nullable),
                ),
                (
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 1),
                    1,
                ),
                (
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 3,
                        value_index: nullable.then_some(0),
                    },
                    1,
                ),
            ] {
                let expected = (0..keys.len())
                    .map(|row| {
                        keys.get_value_index_for_key_index(row)
                            .map_or(ValueOrRef::Null, |_| ValueOrRef::Integer(7))
                    })
                    .collect::<Vec<_>>();
                let has_nulls = expected
                    .iter()
                    .any(|value| matches!(value, ValueOrRef::Null));
                run_bound_diagnostic_test(
                    |receiver| {
                        let dictionary = Dictionary::new(
                            keys,
                            DictionaryValueArray::from(&UInt64Array::from(vec![7, u64::MAX])),
                        )
                        .expect("valid retained values");
                        let mut calls = 0;
                        let actual = dictionary.evaluate_into_any(receiver, |value| {
                            calls += 1;
                            match value {
                                ValueOrRef::Null => Err(ExpressionError::TypeMismatch(
                                    QueryLocation::new_fake(),
                                    "null transform input".into(),
                                )),
                                value => Ok(value.clone()),
                            }
                        });
                        assert_rows(&actual, &expected);
                        assert_eq!(calls, calls_expected);
                    },
                    |diagnostics| {
                        if has_nulls {
                            assert_warning(diagnostics, "null transform input");
                        } else {
                            assert!(diagnostics.is_empty(), "{diagnostics:?}");
                        }
                    },
                );
            }
        }
    }

    /// Scenario: Every integer key width compares repeated and null rows with value tables at and around the eager/lazy cutoff.
    /// Guarantees: Compact tables retain eager traversal, sparse tables memoize referenced indexes, and each null-key result is evaluated once.
    #[test]
    fn hybrid_comparison_preserves_eager_and_sparse_evaluation() {
        run_bound_diagnostic_test(
            |receiver| {
                for value_count in [2, 20, 21, 128] {
                    let stored = (0..value_count)
                        .map(|value| ValueOrRef::Integer(value as i64))
                        .collect::<Vec<_>>();
                    let array = Int64Array::from(
                        (0..value_count)
                            .map(|value| value as i64)
                            .collect::<Vec<_>>(),
                    );
                    for values in [
                        DictionaryValueArray::from(&array),
                        stored.clone().into(),
                        stored.into_iter().collect::<ValueOrRefSet<'_>>().into(),
                    ] {
                        for keys in primitive_keys(5) {
                            let mut calls = Vec::new();
                            let result = Dictionary::new(keys, values.clone())
                                .expect("valid hybrid comparison")
                                .compare_into_boolean(receiver, |value| {
                                    let value = match value {
                                        ValueOrRef::Integer(value) => Some(*value),
                                        ValueOrRef::Null => None,
                                        other => panic!("unexpected comparison input: {other:?}"),
                                    };
                                    calls.push(value);
                                    Ok(value == Some(1))
                                });
                            assert_boolean_rows(
                                result,
                                &[
                                    Some(false),
                                    Some(true),
                                    Some(false),
                                    Some(false),
                                    Some(false),
                                ],
                            );
                            let mut expected = if value_count <= 20 {
                                (0..value_count)
                                    .map(|value| Some(value as i64))
                                    .collect::<Vec<_>>()
                            } else {
                                vec![Some(0), Some(1)]
                            };
                            expected.push(None);
                            assert_eq!(calls, expected);
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
        );
    }

    /// Scenario: Sparse comparisons and nullable casts map sliced keys across empty, single-row, and bitmap-word boundaries.
    /// Guarantees: Packed and nullable outputs preserve tail rows, and repeated source indexes and null keys invoke their callbacks only once.
    #[test]
    fn hybrid_comparison_preserves_sparse_bitmap_boundaries() {
        run_bound_diagnostic_test(
            |receiver| {
                for length in [0, 1, 63, 64, 65] {
                    for nullable in [false, true] {
                        let keys = UInt8Array::from(
                            (0..=length)
                                .map(|row| {
                                    (row % 4 != 0)
                                        .then(|| u8::try_from(row % 2).expect("fixture key fits"))
                                })
                                .collect::<Vec<_>>(),
                        )
                        .slice(1, length);
                        let values = Int64Array::from((0..1024).collect::<Vec<i64>>());
                        let dictionary =
                            Dictionary::new(keys.into(), DictionaryValueArray::from(&values))
                                .expect("valid sparse fixture");
                        let mut calls = Vec::new();
                        let mut compare = |value: &ValueOrRef<'_>| {
                            let value = match value {
                                ValueOrRef::Integer(value) => Some(*value),
                                ValueOrRef::Null => None,
                                other => panic!("unexpected comparison input: {other:?}"),
                            };
                            calls.push(value);
                            value.map(|value| value == 1)
                        };
                        let result = if nullable {
                            dictionary.evaluate_into_boolean(receiver, |value| Ok(compare(value)))
                        } else {
                            dictionary.compare_into_boolean(receiver, |value| {
                                Ok(compare(value).unwrap_or(false))
                            })
                        };
                        let expected = (1..=length)
                            .map(|row| {
                                if row % 4 == 0 && nullable {
                                    None
                                } else {
                                    Some(row % 2 != 0)
                                }
                            })
                            .collect::<Vec<_>>();
                        assert_boolean_rows(result, &expected);
                        let expected_calls = match length {
                            0 => vec![],
                            1 => vec![Some(1)],
                            _ => vec![Some(1), Some(0), None],
                        };
                        assert_eq!(calls, expected_calls);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
        );
    }

    /// Scenario: Eager or sparse comparisons encounter a referenced invalid conversion, repeated null keys, and invalid unused entries.
    /// Guarantees: Entries are never retried, and only referenced conversion, comparison, and null-key failures warn once each, including uniform results.
    #[test]
    fn hybrid_comparison_reports_only_referenced_failures() {
        for timestamp in [false, true] {
            for value_count in [3, 21] {
                for uniform in [false, true] {
                    run_bound_diagnostic_test_with_level(
                        ColumnarEngineDiagnosticLevel::Warn,
                        |receiver| {
                            let values = if timestamp {
                                let mut values = vec![i64::MAX; value_count];
                                values[2] = 0;
                                DictionaryValueArray::from(&TimestampSecondArray::from(values))
                            } else {
                                let mut values = vec![u64::MAX; value_count];
                                values[2] = 3;
                                DictionaryValueArray::from(&UInt64Array::from(values))
                            };
                            let mut calls = Vec::new();
                            let result = Dictionary::new(
                                Int8Array::from(vec![Some(0), Some(0), Some(2), None, None]).into(),
                                values,
                            )
                            .expect("valid retained conversion failures")
                            .compare_into_boolean(receiver, |value| {
                                calls.push(matches!(value, ValueOrRef::Null));
                                if matches!(value, ValueOrRef::Null) {
                                    Err(ExpressionError::TypeMismatch(
                                        QueryLocation::new_fake(),
                                        "comparison failed".into(),
                                    ))
                                } else {
                                    Ok(!uniform)
                                }
                            });
                            assert_eq!(
                                calls,
                                if value_count == 3 {
                                    vec![true, true, false, true]
                                } else {
                                    vec![true, false, true]
                                }
                            );
                            assert_boolean_rows(
                                result,
                                &[
                                    Some(false),
                                    Some(false),
                                    Some(!uniform),
                                    Some(false),
                                    Some(false),
                                ],
                            );
                        },
                        |diagnostics| {
                            assert_eq!(diagnostics.len(), 3);
                            assert!(
                                diagnostics
                                    .iter()
                                    .all(|diagnostic| diagnostic.get_diagnostic_level()
                                        == ColumnarEngineDiagnosticLevel::Warn)
                            );
                            let (source, target) = if timestamp {
                                ("Timestamp", "DateTime")
                            } else {
                                ("UInt64", "Integer")
                            };
                            let conversion = format!(
                                "Encountered 1 {source} value(s) which could not be converted into '{target}'"
                            );
                            assert_eq!(
                                diagnostics
                                    .iter()
                                    .filter(|diagnostic| diagnostic.get_message() == conversion)
                                    .count(),
                                1
                            );
                            assert_eq!(
                                diagnostics
                                    .iter()
                                    .filter(|diagnostic| diagnostic.get_message()
                                        == "comparison failed")
                                    .count(),
                                2
                            );
                        },
                    );
                }
            }
        }
    }

    /// Scenario: Non-null primitive keys reference either a successful value or a failed conversion while all comparison results are false.
    /// Guarantees: Constant scalar normalization does not bypass referenced warnings or report failures from unused entries.
    #[test]
    fn hybrid_comparison_filters_failures_before_constant_result() {
        for use_failure in [false, true] {
            run_bound_diagnostic_test_with_level(
                ColumnarEngineDiagnosticLevel::Warn,
                |receiver| {
                    let result = Dictionary::new(
                        Int8Array::from(vec![i8::from(use_failure); 5]).into(),
                        DictionaryValueArray::from(&UInt64Array::from(vec![0, u64::MAX])),
                    )
                    .expect("valid uniform comparison")
                    .compare_into_boolean(receiver, |_| Ok(false));
                    assert!(matches!(result, BooleanArrayOrValue::Value(false)));
                },
                |diagnostics| {
                    if use_failure {
                        assert_warning(
                            diagnostics,
                            "Encountered 1 UInt64 value(s) which could not be converted into 'Integer'",
                        );
                    } else {
                        assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    }
                },
            );
        }
    }

    /// Scenario: Empty, implicit-prefix, single-value, all-null, and one-sided Boolean keys retain invalid unused values.
    /// Guarantees: Empty inputs do no work, scalar/prefix paths stay bounded, and speculative Boolean failures produce no unused warnings.
    #[test]
    fn hybrid_comparison_handles_fast_path_references() {
        run_bound_diagnostic_test_with_level(
            ColumnarEngineDiagnosticLevel::Warn,
            |receiver| {
                let boolean_keys = |values| DictionaryKeyArray::BooleanArray {
                    data_type: DictionaryKeyType::Int8,
                    values: BooleanArray::from(values),
                };
                let single_keys = |length, value_index| DictionaryKeyArray::SingleValue {
                    data_type: DictionaryKeyType::Int8,
                    length,
                    value_index,
                };
                for (keys, values, expected_calls) in [
                    (Int8Array::from(Vec::<i8>::new()).into(), vec![u64::MAX], 0),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 0),
                        vec![u64::MAX],
                        0,
                    ),
                    (single_keys(0, Some(0)), vec![u64::MAX], 0),
                    (
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 1),
                        vec![3, u64::MAX],
                        1,
                    ),
                    (single_keys(3, Some(1)), vec![u64::MAX, 3], 1),
                    (single_keys(3, None), vec![u64::MAX], 1),
                    (
                        Int8Array::from(vec![None, None, None]).into(),
                        vec![u64::MAX],
                        1,
                    ),
                    (
                        boolean_keys(vec![Some(false), None, Some(false)]),
                        vec![3, u64::MAX],
                        3,
                    ),
                    (
                        boolean_keys(vec![Some(true), None, Some(true)]),
                        vec![u64::MAX, 3],
                        3,
                    ),
                    (boolean_keys(vec![None, None]), vec![u64::MAX; 2], 1),
                    (boolean_keys(vec![]), vec![u64::MAX; 2], 0),
                ] {
                    let length = keys.len();
                    let mut calls = 0;
                    let result = Dictionary::new(
                        keys,
                        DictionaryValueArray::from(&UInt64Array::from(values)),
                    )
                    .expect("valid fast-path input")
                    .compare_into_boolean(receiver, |_| {
                        calls += 1;
                        Ok(false)
                    });
                    assert_eq!(calls, expected_calls);
                    if length == 0 {
                        assert!(matches!(result, BooleanArrayOrValue::Array(_)));
                    }
                    assert_boolean_rows(result, &vec![Some(false); length]);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty(), "{diagnostics:?}"),
        );
    }

    /// Scenario: Sliced Boolean keys address non-Boolean values with every combination of false, true, and null comparison outcomes.
    /// Guarantees: Row alignment, filled null keys, constant outputs, and zero-copy non-null identity mapping remain unchanged.
    #[test]
    fn hybrid_comparison_preserves_boolean_mappings() {
        run_bound_diagnostic_test(
            |receiver| {
                for keys in [
                    BooleanArray::from(vec![true, false, true, false]).slice(1, 3),
                    BooleanArray::from(vec![
                        None,
                        Some(false),
                        Some(true),
                        None,
                        Some(false),
                        None,
                    ])
                    .slice(1, 5),
                ] {
                    for results in 0..8 {
                        let result_for = |key| match key {
                            Some(false) => results & 1 != 0,
                            Some(true) => results & 2 != 0,
                            None => results & 4 != 0,
                        };
                        let original = DictionaryKeyArray::BooleanArray {
                            data_type: DictionaryKeyType::Int8,
                            values: keys.clone(),
                        };
                        let expected = keys
                            .iter()
                            .map(|key| Some(result_for(key)))
                            .collect::<Vec<_>>();
                        let result = Dictionary::new(
                            original.clone(),
                            vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                        )
                        .expect("valid Boolean indexes")
                        .compare_into_boolean(receiver, |value| {
                            Ok(result_for(match value {
                                ValueOrRef::Integer(10) => Some(false),
                                ValueOrRef::Integer(20) => Some(true),
                                ValueOrRef::Null => None,
                                other => panic!("unexpected comparison input: {other:?}"),
                            }))
                        });
                        if keys.null_count() == 0 && results & 3 == 2 {
                            let BooleanArrayOrValue::Array(values) = &result else {
                                panic!("expected reused identity array");
                            };
                            assert_key_buffers_reused(
                                &original,
                                &DictionaryKeyArray::BooleanArray {
                                    data_type: DictionaryKeyType::Int8,
                                    values: values.clone(),
                                },
                            );
                        }
                        assert_boolean_rows(result, &expected);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Sliced value bitmaps and 65 sliced keys combine nullable results with every null-key replacement.
    /// Guarantees: Row values and validity cross bitmap boundaries correctly, and only original null keys evaluate their replacement once.
    #[test]
    fn boolean_row_mapping_preserves_validity_and_null_callback_count() {
        for nullable_values in [false, true] {
            let expected_values = [Some(false), Some(true), (!nullable_values).then_some(false)];
            let values = BooleanArray::from(vec![
                Some(true),
                expected_values[0],
                expected_values[1],
                expected_values[2],
            ])
            .slice(1, 3);
            for nullable_keys in [false, true] {
                let keys = Int32Array::from(
                    (0..66)
                        .map(|row| {
                            if nullable_keys && row % 5 == 0 {
                                None
                            } else {
                                Some(row % 3)
                            }
                        })
                        .collect::<Vec<_>>(),
                )
                .slice(1, 65);
                for null_result in [Some(false), Some(true), None] {
                    let expected = keys
                        .iter()
                        .map(|key| key.map_or(null_result, |index| expected_values[index as usize]))
                        .collect::<Vec<_>>();
                    let mut calls = 0;
                    let actual = transform_keys_into_boolean(
                        keys.iter().map(|key| key.map(|index| index as usize)),
                        nullable_keys,
                        values.clone(),
                        || {
                            calls += 1;
                            null_result
                        },
                    );
                    assert_boolean_rows(actual, &expected);
                    assert_eq!(calls, usize::from(nullable_keys));
                }
            }
        }
    }

    /// Scenario: Every integer key type uses primitive, Boolean, or implicit keys with repeated and null rows.
    /// Guarantees: Boolean callbacks apply to stored values and original nulls, while produced nulls are not transformed again.
    #[test]
    fn transform_into_boolean_preserves_callback_and_null_semantics() {
        run_bound_diagnostic_test(
            |receiver| {
                for (false_value, true_value, null_value) in [
                    (Some(true), Some(false), None),
                    (None, Some(false), Some(true)),
                    (Some(true), Some(true), Some(false)),
                ] {
                    for dictionary in dictionaries() {
                        let implicit =
                            matches!(dictionary.keys(), DictionaryKeyArray::UniqueValues(_));
                        let mut calls = Vec::new();
                        let transformed =
                            dictionary.transform_into_boolean(receiver, |value| match value {
                                ValueOrRef::Boolean(value) => {
                                    calls.push(Some(*value));
                                    if *value { true_value } else { false_value }
                                }
                                ValueOrRef::Null => {
                                    calls.push(None);
                                    null_value
                                }
                                other => panic!("unexpected value: {other:?}"),
                            });
                        assert_boolean_rows(
                            transformed,
                            &[false_value, true_value, false_value, null_value, null_value],
                        );
                        let expected_calls = if implicit {
                            vec![Some(false), Some(true), Some(false), None, None]
                        } else {
                            vec![Some(false), Some(true), None]
                        };
                        assert_eq!(calls, expected_calls);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Nullable primitive and Boolean keys are sliced at a non-byte-aligned offset across a bitmap boundary.
    /// Guarantees: Boolean transformation preserves sliced row order and both retained and produced nulls.
    #[test]
    fn transform_into_boolean_preserves_sliced_rows() {
        run_bound_diagnostic_test(
            |receiver| {
                macro_rules! keys {
                    ($array:ty) => {
                        DictionaryKeyArray::from(
                            <$array>::from(vec![
                                Some(1),
                                Some(0),
                                None,
                                Some(1),
                                Some(0),
                                None,
                                Some(1),
                                Some(0),
                                Some(1),
                                None,
                                Some(0),
                            ])
                            .slice(1, 10),
                        )
                    };
                }
                let mut dictionaries = vec![
                    keys!(Int8Array),
                    keys!(Int16Array),
                    keys!(Int32Array),
                    keys!(Int64Array),
                    keys!(UInt8Array),
                    keys!(UInt16Array),
                    keys!(UInt32Array),
                    keys!(UInt64Array),
                ]
                .into_iter()
                .map(|keys| Dictionary::new(keys, DictionaryValueArray::Boolean).expect("valid"))
                .collect::<Vec<_>>();
                dictionaries.push(
                    Dictionary::new(
                        DictionaryKeyArray::BooleanArray {
                            data_type: DictionaryKeyType::Int8,
                            values: BooleanArray::from(vec![
                                Some(true),
                                Some(false),
                                None,
                                Some(true),
                                Some(false),
                                None,
                                Some(true),
                                Some(false),
                                Some(true),
                                None,
                                Some(false),
                            ])
                            .slice(1, 10),
                        },
                        vec![ValueOrRef::Integer(10), ValueOrRef::Integer(20)].into(),
                    )
                    .expect("valid Boolean keys with non-Boolean values"),
                );
                for dictionary in dictionaries {
                    let transformed =
                        dictionary.transform_into_boolean(receiver, |value| match value {
                            ValueOrRef::Boolean(false) | ValueOrRef::Integer(10) => Some(true),
                            ValueOrRef::Boolean(true) | ValueOrRef::Integer(20) => None,
                            ValueOrRef::Null => Some(false),
                            other => panic!("unexpected value: {other:?}"),
                        });
                    assert_boolean_rows(
                        transformed,
                        &[
                            Some(true),
                            Some(false),
                            None,
                            Some(true),
                            Some(false),
                            None,
                            Some(true),
                            None,
                            Some(false),
                            Some(true),
                        ],
                    );
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Non-null primitive keys reference values transformed into false/null, true/null, or only nulls.
    /// Guarantees: Every key width preserves produced nulls and row order instead of incorrectly normalizing the output to a scalar.
    #[test]
    fn transform_into_boolean_preserves_null_results_without_null_keys() {
        run_bound_diagnostic_test(
            |receiver| {
                for (false_value, true_value) in
                    [(Some(false), None), (None, Some(true)), (None, None)]
                {
                    for keys in primitive_keys(3) {
                        let mut calls = Vec::new();
                        let transformed = Dictionary::new(keys, DictionaryValueArray::Boolean)
                            .expect("valid non-null keys")
                            .transform_into_boolean(receiver, |value| match value {
                                ValueOrRef::Boolean(value) => {
                                    calls.push(*value);
                                    if *value { true_value } else { false_value }
                                }
                                other => panic!("unexpected input: {other:?}"),
                            });
                        assert!(matches!(transformed, BooleanArrayOrValue::Array(_)));
                        assert_boolean_rows(transformed, &[false_value, true_value, false_value]);
                        assert_eq!(calls, [false, true]);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Scalar and null dictionaries transform once, constant primitive values normalize, and implicit keys address only a prefix or no rows.
    /// Guarantees: Scalar outputs are retained, empty arrays stay empty, and extra stored values do not change the implicit row count.
    #[test]
    fn transform_into_boolean_handles_scalars_empty_arrays_and_unique_prefixes() {
        run_bound_diagnostic_test(
            |receiver| {
                for input in [Some(false), Some(true), None] {
                    for output in [Some(false), Some(true), None] {
                        let dictionary = match input {
                            Some(value) => Dictionary::new_scalar(
                                DictionaryKeyType::Int8,
                                3,
                                ValueOrRef::Boolean(value),
                            ),
                            None => Dictionary::new_null(DictionaryKeyType::Int8, 3),
                        };
                        let mut calls = 0;
                        let transformed = dictionary.transform_into_boolean(receiver, |_| {
                            calls += 1;
                            output
                        });
                        assert_eq!(calls, 1);
                        match (&transformed, output) {
                            (BooleanArrayOrValue::Value(actual), Some(expected)) => {
                                assert_eq!(*actual, expected);
                            }
                            (BooleanArrayOrValue::Array(actual), None) => {
                                assert_eq!(actual.null_count(), 3);
                            }
                            _ => panic!("unexpected scalar output"),
                        }
                        assert_boolean_rows(transformed, &[output; 3]);
                    }
                }
                for value in [false, true] {
                    let transformed = Dictionary::new(
                        UInt8Array::from(vec![0, 0, 0]).into(),
                        vec![ValueOrRef::Integer(10)].into(),
                    )
                    .expect("valid")
                    .transform_into_boolean(receiver, |_| Some(value));
                    assert!(matches!(transformed, BooleanArrayOrValue::Value(v) if v == value));
                }
                for length in [0, 2] {
                    let transformed = Dictionary::new(
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, length),
                        vec![
                            ValueOrRef::Boolean(false),
                            ValueOrRef::Null,
                            ValueOrRef::Boolean(true),
                        ]
                        .into(),
                    )
                    .expect("valid implicit prefix")
                    .transform_into_boolean(receiver, |value| match value {
                        ValueOrRef::Boolean(value) => Some(!value),
                        ValueOrRef::Null => None,
                        other => panic!("unexpected value: {other:?}"),
                    });
                    assert!(matches!(transformed, BooleanArrayOrValue::Array(_)));
                    assert_boolean_rows(transformed, &[Some(true), None][..length]);
                }
                let empty =
                    Dictionary::new(UInt8Array::from(Vec::<u8>::new()).into(), vec![].into())
                        .expect("valid empty dictionary")
                        .transform_into_boolean(receiver, |_| {
                            panic!("no stored values or null keys")
                        });
                assert!(matches!(empty, BooleanArrayOrValue::Array(_)));
                assert_boolean_rows(empty, &[]);
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: An identity Boolean transform has either non-null rows or sliced rows whose nulls remain null.
    /// Guarantees: Both value and validity buffers are reused, and null keys share one callback invocation.
    #[test]
    fn transform_into_boolean_reuses_identity_boolean_buffers() {
        run_bound_diagnostic_test(
            |receiver| {
                for values in [
                    BooleanArray::from(vec![false, true, false]),
                    BooleanArray::from(vec![
                        None,
                        Some(false),
                        Some(true),
                        None,
                        Some(false),
                        None,
                    ])
                    .slice(1, 5),
                ] {
                    let dictionary = Dictionary::new_boolean(DictionaryKeyType::Int8, values);
                    let original_keys = dictionary.keys().clone();
                    let expected_calls = 2 + usize::from(dictionary.nulls().is_some());
                    let mut calls = 0;
                    let transformed = dictionary.transform_into_boolean(receiver, |value| {
                        calls += 1;
                        match value {
                            ValueOrRef::Boolean(value) => Some(*value),
                            ValueOrRef::Null => None,
                            other => panic!("unexpected value: {other:?}"),
                        }
                    });
                    let BooleanArrayOrValue::Array(values) = transformed else {
                        panic!("expected reused Boolean array");
                    };
                    assert_key_buffers_reused(
                        &original_keys,
                        &DictionaryKeyArray::BooleanArray {
                            data_type: DictionaryKeyType::Int8,
                            values,
                        },
                    );
                    assert_eq!(calls, expected_calls);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Sliced Boolean keys retain false and true while original nulls transform into either false or true.
    /// Guarantees: The identity-buffer reuse fallback fills null rows, transforms null once, and leaves the source array unchanged.
    #[test]
    fn transform_into_boolean_replaces_nulls_after_identity_mapping() {
        run_bound_diagnostic_test(
            |receiver| {
                let original = BooleanArray::from(vec![
                    None,
                    Some(false),
                    Some(true),
                    None,
                    Some(false),
                    None,
                ])
                .slice(1, 5);
                for replacement in [false, true] {
                    let mut calls = Vec::new();
                    let transformed =
                        Dictionary::new_boolean(DictionaryKeyType::Int8, original.clone())
                            .transform_into_boolean(receiver, |value| match value {
                                ValueOrRef::Boolean(value) => {
                                    calls.push(Some(*value));
                                    Some(*value)
                                }
                                ValueOrRef::Null => {
                                    calls.push(None);
                                    Some(replacement)
                                }
                                other => panic!("unexpected input: {other:?}"),
                            });
                    assert!(matches!(transformed, BooleanArrayOrValue::Array(_)));
                    assert_boolean_rows(
                        transformed,
                        &[
                            Some(false),
                            Some(true),
                            Some(replacement),
                            Some(false),
                            Some(replacement),
                        ],
                    );
                    assert_eq!(calls, [Some(false), Some(true), None]);
                    assert_eq!(
                        original.iter().collect::<Vec<_>>(),
                        [Some(false), Some(true), None, Some(false), None],
                    );
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Primitive, implicit, and scalar keys reference UInt64 and timestamp values with repeated conversion failures.
    /// Guarantees: Failures are transformed as null, valid later values survive, and attributed warnings count stored failures rather than rows.
    #[test]
    fn transform_into_boolean_recovers_conversion_errors() {
        let invalid = i64::MAX;
        for (values, error, message) in [
            (
                DictionaryValueArray::from(&UInt64Array::from(vec![
                    Some(0),
                    Some(u64::MAX),
                    None,
                    Some(u64::MAX),
                    Some(1),
                ])),
                DictionaryValueError::IntegerConversionFailure {
                    original_value: u64::MAX,
                },
                "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'",
            ),
            (
                DictionaryValueArray::from(&TimestampSecondArray::from(vec![
                    Some(0),
                    Some(invalid),
                    None,
                    Some(invalid),
                    Some(1),
                ])),
                DictionaryValueError::TimestampConversionFailure {
                    original_value: invalid,
                    time_unit: TimeUnit::Second,
                },
                "Encountered 2 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
            (
                DictionaryValueArray::from(&TimestampMillisecondArray::from(vec![
                    Some(0),
                    Some(invalid),
                    None,
                    Some(invalid),
                    Some(1),
                ])),
                DictionaryValueError::TimestampConversionFailure {
                    original_value: invalid,
                    time_unit: TimeUnit::Millisecond,
                },
                "Encountered 2 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
            (
                DictionaryValueArray::from(&TimestampMicrosecondArray::from(vec![
                    Some(0),
                    Some(invalid),
                    None,
                    Some(invalid),
                    Some(1),
                ])),
                DictionaryValueError::TimestampConversionFailure {
                    original_value: invalid,
                    time_unit: TimeUnit::Microsecond,
                },
                "Encountered 2 Timestamp value(s) which could not be converted into 'DateTime'",
            ),
        ] {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                for replacement in [None, Some(false)] {
                    for keys in [
                        DictionaryKeyArray::from(Int8Array::from(vec![
                            Some(0),
                            Some(1),
                            Some(2),
                            Some(3),
                            Some(4),
                            Some(1),
                            None,
                        ])),
                        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 5),
                        DictionaryKeyArray::SingleValue {
                            data_type: DictionaryKeyType::Int8,
                            length: 3,
                            value_index: Some(1),
                        },
                    ] {
                        let scalar = matches!(keys, DictionaryKeyArray::SingleValue { .. });
                        let primitive = matches!(keys, DictionaryKeyArray::KeyArray(_));
                        run_bound_diagnostic_test_with_level(
                            level,
                            |receiver| {
                                let expected = (0..keys.len())
                                    .map(|index| match keys.get_value_index_for_key_index(index) {
                                        Some(0 | 4) => Some(true),
                                        _ => replacement,
                                    })
                                    .collect::<Vec<_>>();
                                let mut null_calls = 0;
                                let transformed = Dictionary::new(keys, values.clone())
                                    .expect("valid")
                                    .transform_into_boolean(receiver, |value| match value {
                                        ValueOrRef::Null => {
                                            null_calls += 1;
                                            replacement
                                        }
                                        _ => Some(true),
                                    });
                                assert_boolean_rows(transformed, &expected);
                                assert_eq!(
                                    null_calls,
                                    if scalar {
                                        1
                                    } else {
                                        3 + usize::from(primitive)
                                    }
                                );
                            },
                            |diagnostics| {
                                if level == ColumnarEngineDiagnosticLevel::Warn {
                                    assert_warning(
                                        diagnostics,
                                        &if scalar {
                                            error.to_string()
                                        } else {
                                            message.into()
                                        },
                                    );
                                } else {
                                    assert!(diagnostics.is_empty());
                                }
                            },
                        );
                    }
                }
            }
        }
    }

    fn assert_key_buffers_reused(original: &DictionaryKeyArray, actual: &DictionaryKeyArray) {
        let array_data = |keys: &DictionaryKeyArray| match keys {
            DictionaryKeyArray::KeyArray(keys) => keys.as_array().to_data(),
            DictionaryKeyArray::BooleanArray { values, .. } => values.to_data(),
            other => panic!("expected array keys: {other:?}"),
        };
        assert_eq!(original.data_type(), actual.data_type());
        let original = array_data(original);
        let actual = array_data(actual);
        assert_eq!(original.data_type(), actual.data_type());
        assert_eq!(original.len(), actual.len());
        assert_eq!(original.offset(), actual.offset());
        assert_eq!(original.buffers().len(), actual.buffers().len());
        for (original, actual) in original.buffers().iter().zip(actual.buffers()) {
            assert_eq!(original.as_ptr(), actual.as_ptr());
            assert_eq!(original.len(), actual.len());
        }
        match (original.nulls(), actual.nulls()) {
            (Some(original), Some(actual)) => {
                assert_eq!(
                    original.inner().values().as_ptr(),
                    actual.inner().values().as_ptr()
                );
                assert_eq!(original.offset(), actual.offset());
                assert_eq!(original.len(), actual.len());
            }
            (None, None) => {}
            other => panic!("validity buffers differ: {other:?}"),
        }
    }

    /// Scenario: Primitive and Boolean keys have either no null rows or null rows that remain null after an injective transform.
    /// Guarantees: Every key type reuses its key and validity buffers, and the callback runs once per value and at most once for null keys.
    #[test]
    fn transform_into_any_reuses_unchanged_key_buffers() {
        run_bound_diagnostic_test(
            |receiver| {
                for length in [3, 5] {
                    for keys in primitive_keys(length) {
                        let data_type = keys.data_type();
                        for dictionary in [
                            Dictionary::new(keys, DictionaryValueArray::Boolean).expect("valid"),
                            Dictionary::new_boolean(
                                data_type,
                                BooleanArray::from(vec![
                                    Some(false),
                                    Some(true),
                                    Some(false),
                                    None,
                                    None,
                                ])
                                .slice(0, length),
                            ),
                        ] {
                            let original_keys = dictionary.keys().clone();
                            let mut calls = Vec::new();
                            let transformed = dictionary.transform_into_any(receiver, |value| {
                                calls.push(value.clone());
                                match value {
                                    ValueOrRef::Boolean(false) => ValueOrRef::Integer(10),
                                    ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                                    ValueOrRef::Null => ValueOrRef::Null,
                                    other => panic!("unexpected value: {other:?}"),
                                }
                            });
                            assert_key_buffers_reused(&original_keys, transformed.keys());
                            let expected = [
                                ValueOrRef::Integer(10),
                                ValueOrRef::Integer(20),
                                ValueOrRef::Integer(10),
                                ValueOrRef::Null,
                                ValueOrRef::Null,
                            ];
                            assert_rows(&transformed, &expected[..length]);
                            let mut expected_calls =
                                vec![ValueOrRef::Boolean(false), ValueOrRef::Boolean(true)];
                            if length == 5 {
                                expected_calls.push(ValueOrRef::Null);
                            }
                            assert_eq!(calls, expected_calls);
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Primitive keys need no remapping and reference either no values or one non-null value.
    /// Guarantees: The buffer-reuse fast path retains null and scalar normalization instead of returning redundant key arrays.
    #[test]
    fn transform_into_any_normalizes_unchanged_key_outputs() {
        run_bound_diagnostic_test(
            |receiver| {
                let null =
                    Dictionary::new(UInt8Array::from(vec![None, None]).into(), vec![].into())
                        .expect("valid null keys")
                        .transform_into_any(receiver, Clone::clone);
                assert_eq!(null, Dictionary::new_null(DictionaryKeyType::UInt8, 2));

                let scalar = Dictionary::new(
                    UInt8Array::from(vec![0, 0]).into(),
                    vec![ValueOrRef::Integer(10)].into(),
                )
                .expect("valid scalar keys")
                .transform_into_any(receiver, Clone::clone);
                assert_eq!(
                    scalar,
                    Dictionary::new_scalar(DictionaryKeyType::UInt8, 2, ValueOrRef::Integer(10))
                );
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Every integer key type uses primitive, Boolean, or unique-value keys with repeated and null rows.
    /// Guarantees: Heterogeneous transformed values retain row order, key type, nulls, and shared value indexes.
    #[test]
    fn transform_into_any_preserves_rows_and_key_types() {
        run_bound_diagnostic_test(
            |receiver| {
                let text = ValueOrRef::String(StringValueOrRef::new_ref("true"));
                for dictionary in dictionaries() {
                    let data_type = dictionary.keys().data_type();
                    let transformed =
                        dictionary.transform_into_any(receiver, |value| match value {
                            ValueOrRef::Boolean(false) => ValueOrRef::Integer(10),
                            ValueOrRef::Boolean(true) => text.clone(),
                            ValueOrRef::Null => ValueOrRef::Null,
                            other => panic!("unexpected value: {other:?}"),
                        });

                    assert_eq!(transformed.keys().data_type(), data_type);
                    assert_rows(
                        &transformed,
                        &[
                            ValueOrRef::Integer(10),
                            text.clone(),
                            ValueOrRef::Integer(10),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ],
                    );
                    assert_eq!(transformed.values().len(), 2);
                    assert_eq!(transformed.get_value_index(0), Some(0));
                    assert_eq!(transformed.get_value_index(1), Some(1));
                    assert_eq!(transformed.get_value_index(2), Some(0));
                    assert_eq!(transformed.get_value_index(3), None);
                    assert_eq!(transformed.get_value_index(4), None);
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Null rows transform into either a new value or one already produced by a non-null value.
    /// Guarantees: Nulls become valid keys and replacement values are inserted once or reuse an existing index.
    #[test]
    fn transform_into_any_replaces_nulls_and_deduplicates_replacements() {
        run_bound_diagnostic_test(
            |receiver| {
                for replacement in [10, 30] {
                    for dictionary in dictionaries() {
                        let data_type = dictionary.keys().data_type();
                        let transformed =
                            dictionary.transform_into_any(receiver, |value| match value {
                                ValueOrRef::Boolean(false) => ValueOrRef::Integer(10),
                                ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                                ValueOrRef::Null => ValueOrRef::Integer(replacement),
                                other => panic!("unexpected value: {other:?}"),
                            });

                        assert_eq!(transformed.keys().data_type(), data_type);
                        assert_rows(
                            &transformed,
                            &[10, 20, 10, replacement, replacement].map(ValueOrRef::Integer),
                        );
                        assert_eq!(
                            transformed.values().len(),
                            if replacement == 10 { 2 } else { 3 }
                        );
                        assert_eq!(
                            transformed.get_value_index(3),
                            transformed.get_value_index(4)
                        );
                        if replacement == 10 {
                            assert_eq!(
                                transformed.get_value_index(0),
                                transformed.get_value_index(3)
                            );
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: One transform maps false to Null, true to an integer, and original nulls to a replacement.
    /// Guarantees: Produced nulls stay null while only original nulls receive the replacement value.
    #[test]
    fn transform_into_any_preserves_produced_nulls_and_replaces_original_nulls() {
        run_bound_diagnostic_test(
            |receiver| {
                for dictionary in dictionaries() {
                    let data_type = dictionary.keys().data_type();
                    let transformed =
                        dictionary.transform_into_any(receiver, |value| match value {
                            ValueOrRef::Boolean(false) => ValueOrRef::Null,
                            ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                            ValueOrRef::Null => ValueOrRef::Integer(99),
                            other => panic!("unexpected value: {other:?}"),
                        });

                    assert_eq!(transformed.keys().data_type(), data_type);
                    assert_rows(
                        &transformed,
                        &[
                            ValueOrRef::Null,
                            ValueOrRef::Integer(20),
                            ValueOrRef::Null,
                            ValueOrRef::Integer(99),
                            ValueOrRef::Integer(99),
                        ],
                    );
                    assert_eq!(transformed.values().len(), 2);
                    for index in [0, 2] {
                        assert_eq!(transformed.get_value_index(index), None);
                    }
                    for index in [3, 4] {
                        assert_eq!(transformed.get_value_index(index), Some(1));
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Equivalent scalar, primitive, Boolean, and unique-value rows transform false to Null and Null to 99.
    /// Guarantees: Every representation agrees and produced nulls never cause an extra callback invocation.
    #[test]
    fn transform_into_any_matches_scalar_null_semantics() {
        run_bound_diagnostic_test(
            |receiver| {
                fn transform<'a>(value: &ValueOrRef<'a>) -> ValueOrRef<'a> {
                    match value {
                        ValueOrRef::Boolean(false) => ValueOrRef::Null,
                        ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                        ValueOrRef::Null => ValueOrRef::Integer(99),
                        other => panic!("unexpected value: {other:?}"),
                    }
                }

                for keys in primitive_keys(3) {
                    let data_type = keys.data_type();
                    for input in [Some(false), Some(true), None] {
                        let value = input.map_or(ValueOrRef::Null, ValueOrRef::Boolean);
                        let scalar = Dictionary::new_scalar(data_type.clone(), 3, value.clone())
                            .transform_into_any(receiver, transform);
                        assert_rows(&scalar, &vec![transform(&value); 3]);

                        for dictionary in [
                            Dictionary::new(keys.clone(), vec![value.clone(); 2].into())
                                .expect("valid"),
                            Dictionary::new_boolean(
                                data_type.clone(),
                                BooleanArray::from(vec![input; 3]),
                            ),
                            Dictionary::new_unique_values(
                                data_type.clone(),
                                vec![value.clone(); 3].into(),
                            ),
                        ] {
                            let expected_null_calls = if input.is_none() {
                                match dictionary.keys() {
                                    DictionaryKeyArray::BooleanArray { .. } => 1,
                                    _ => dictionary.values().len(),
                                }
                            } else {
                                0
                            };
                            let mut null_calls = 0;
                            let transformed = dictionary.transform_into_any(receiver, |value| {
                                if matches!(value, ValueOrRef::Null) {
                                    null_calls += 1;
                                }
                                transform(value)
                            });
                            assert_eq!(transformed.keys().data_type(), data_type);
                            assert_rows(&transformed, &vec![transform(&value); 3]);
                            for index in 0..3 {
                                assert_eq!(transformed.get_value(index), scalar.get_value(index));
                            }
                            assert_eq!(null_calls, expected_null_calls);
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Nullable primitive and Boolean keys are sliced at offset three for seventeen rows.
    /// Guarantees: Transformation preserves sliced values and reuses key and validity buffers across multiple bitmap byte boundaries.
    #[test]
    fn transform_into_any_preserves_sliced_key_values_and_validity() {
        run_bound_diagnostic_test(
            |receiver| {
                let input = vec![
                    Some(true),
                    None,
                    Some(false),
                    Some(false),
                    Some(true),
                    None,
                    Some(false),
                    None,
                    Some(true),
                    Some(true),
                    None,
                    Some(false),
                    Some(true),
                    None,
                    Some(false),
                    Some(true),
                    None,
                    Some(false),
                    None,
                    Some(true),
                    None,
                    Some(false),
                ];
                macro_rules! sliced_keys {
                    ($array:ty) => {
                        DictionaryKeyArray::from(
                            <$array>::from_iter(
                                input
                                    .iter()
                                    .map(|value| value.map(|value| if value { 1 } else { 0 })),
                            )
                            .slice(3, 17),
                        )
                    };
                }
                let expected = [
                    Some(10),
                    Some(20),
                    None,
                    Some(10),
                    None,
                    Some(20),
                    Some(20),
                    None,
                    Some(10),
                    Some(20),
                    None,
                    Some(10),
                    Some(20),
                    None,
                    Some(10),
                    None,
                    Some(20),
                ]
                .map(|value| value.map_or(ValueOrRef::Null, ValueOrRef::Integer));

                for keys in [
                    sliced_keys!(Int8Array),
                    sliced_keys!(Int16Array),
                    sliced_keys!(Int32Array),
                    sliced_keys!(Int64Array),
                    sliced_keys!(UInt8Array),
                    sliced_keys!(UInt16Array),
                    sliced_keys!(UInt32Array),
                    sliced_keys!(UInt64Array),
                ] {
                    let data_type = keys.data_type();
                    for dictionary in [
                        Dictionary::new(keys, DictionaryValueArray::Boolean).expect("valid"),
                        Dictionary::new_boolean(
                            data_type.clone(),
                            BooleanArray::from(input.clone()).slice(3, 17),
                        ),
                    ] {
                        let original_keys = dictionary.keys().clone();
                        let transformed =
                            dictionary.transform_into_any(receiver, |value| match value {
                                ValueOrRef::Boolean(false) => ValueOrRef::Integer(10),
                                ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                                ValueOrRef::Null => ValueOrRef::Null,
                                other => panic!("unexpected value: {other:?}"),
                            });

                        assert_eq!(transformed.keys().data_type(), data_type);
                        assert_key_buffers_reused(&original_keys, transformed.keys());
                        assert_rows(&transformed, &expected);
                        assert_eq!(transformed.values().len(), 2);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Multiple values merge, a value is removed, or every row becomes null or the same scalar.
    /// Guarantees: Remapped keys preserve nullable rows and only all-valid single-valued output becomes a scalar.
    #[test]
    fn transform_into_any_normalizes_null_and_scalar_outputs() {
        run_bound_diagnostic_test(
            |receiver| {
                for dictionary in dictionaries() {
                    let data_type = dictionary.keys().data_type();
                    let nullable =
                        dictionary
                            .clone()
                            .transform_into_any(receiver, |value| match value {
                                ValueOrRef::Null => ValueOrRef::Null,
                                _ => ValueOrRef::Integer(7),
                            });
                    assert_rows(
                        &nullable,
                        &[
                            ValueOrRef::Integer(7),
                            ValueOrRef::Integer(7),
                            ValueOrRef::Integer(7),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ],
                    );
                    assert_eq!(nullable.values().len(), 1);
                    assert!(matches!(nullable.keys(), DictionaryKeyArray::KeyArray(_)));

                    let removed =
                        dictionary
                            .clone()
                            .transform_into_any(receiver, |value| match value {
                                ValueOrRef::Boolean(true) => ValueOrRef::Integer(20),
                                _ => ValueOrRef::Null,
                            });
                    assert_rows(
                        &removed,
                        &[
                            ValueOrRef::Null,
                            ValueOrRef::Integer(20),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                        ],
                    );
                    assert_eq!(removed.values().len(), 1);

                    let scalar = dictionary
                        .clone()
                        .transform_into_any(receiver, |_| ValueOrRef::Integer(7));
                    assert_eq!(
                        scalar,
                        Dictionary::new_scalar(data_type.clone(), 5, ValueOrRef::Integer(7))
                    );

                    let null = dictionary.transform_into_any(receiver, |_| ValueOrRef::Null);
                    assert_eq!(null, Dictionary::new_null(data_type, 5));
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Primitive keys reference Arrow, Vec, and Set values containing duplicates or an intrinsic null.
    /// Guarantees: Each value storage variant remaps duplicate indexes and preserves value-level and key-level nulls.
    #[test]
    fn transform_into_any_supports_value_storage_variants() {
        run_bound_diagnostic_test(
            |receiver| {
                let values = vec![
                    ValueOrRef::Integer(10),
                    ValueOrRef::Integer(20),
                    ValueOrRef::Integer(10),
                    ValueOrRef::Null,
                ];
                let set: ValueOrRefSet<'_> = values.iter().cloned().collect();
                for values in [
                    DictionaryValueArray::from(&Int32Array::from(vec![
                        Some(10),
                        Some(20),
                        Some(10),
                        None,
                    ])),
                    values.into(),
                    set.into(),
                ] {
                    let last_index = values.len() - 1;
                    let dictionary = Dictionary::new(
                        UInt64Array::from(vec![
                            Some(1),
                            Some(0),
                            Some(last_index as u64),
                            None,
                            Some(0),
                        ])
                        .into(),
                        values,
                    )
                    .expect("valid");
                    let transformed = dictionary.transform_into_any(receiver, Clone::clone);
                    assert_rows(
                        &transformed,
                        &[
                            ValueOrRef::Integer(20),
                            ValueOrRef::Integer(10),
                            ValueOrRef::Null,
                            ValueOrRef::Null,
                            ValueOrRef::Integer(10),
                        ],
                    );
                    assert_eq!(transformed.values().len(), 2);
                    assert_eq!(transformed.get_value_index(0), Some(1));
                    assert_eq!(transformed.get_value_index(1), Some(0));
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Repeated primitive and Boolean keys contain multiple null keys and a stateful transform.
    /// Guarantees: The callback runs once per dictionary value and once for null keys, not once per row.
    #[test]
    fn transform_into_any_caches_null_key_transformation() {
        run_bound_diagnostic_test(
            |receiver| {
                for dictionary in dictionaries().into_iter().filter(|dictionary| {
                    !matches!(dictionary.keys(), DictionaryKeyArray::UniqueValues(_))
                }) {
                    let mut calls = Vec::new();
                    let transformed = dictionary.transform_into_any(receiver, |value| {
                        calls.push(value.clone());
                        ValueOrRef::Integer(calls.len() as i64)
                    });
                    assert_eq!(
                        calls,
                        vec![
                            ValueOrRef::Boolean(false),
                            ValueOrRef::Boolean(true),
                            ValueOrRef::Null
                        ]
                    );
                    assert_rows(&transformed, &[1, 2, 1, 3, 3].map(ValueOrRef::Integer));
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Scalar and null dictionaries of every key type transform to either a scalar or null.
    /// Guarantees: The callback receives the logical scalar once and output preserves the key type and row count.
    #[test]
    fn transform_into_any_transforms_single_values() {
        run_bound_diagnostic_test(
            |receiver| {
                for keys in primitive_keys(5) {
                    let data_type = keys.data_type();
                    for value in [ValueOrRef::Integer(42), ValueOrRef::Null] {
                        let dictionary = if matches!(value, ValueOrRef::Null) {
                            Dictionary::new_null(data_type.clone(), 4)
                        } else {
                            Dictionary::new_scalar(data_type.clone(), 4, value.clone())
                        };
                        for replacement in [ValueOrRef::Boolean(true), ValueOrRef::Null] {
                            let mut calls = 0;
                            let transformed =
                                dictionary.clone().transform_into_any(receiver, |input| {
                                    calls += 1;
                                    assert_eq!(input, &value);
                                    replacement.clone()
                                });
                            assert_eq!(calls, 1);
                            let expected = if matches!(replacement, ValueOrRef::Null) {
                                Dictionary::new_null(data_type.clone(), 4)
                            } else {
                                Dictionary::new_scalar(data_type.clone(), 4, replacement)
                            };
                            assert_eq!(transformed, expected);
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Primitive, Boolean, unique-value, scalar, and null dictionaries have zero rows.
    /// Guarantees: Transformation preserves empty length and key type without visiting retained values or emitting warnings.
    #[test]
    fn transform_into_any_preserves_empty_dictionaries() {
        run_bound_diagnostic_test(
            |receiver| {
                for keys in primitive_keys(0) {
                    let data_type = keys.data_type();
                    for dictionary in [
                        Dictionary::new(
                            keys,
                            DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX])),
                        )
                        .expect("valid"),
                        Dictionary::new_boolean(
                            data_type.clone(),
                            BooleanArray::from(Vec::<bool>::new()),
                        ),
                        Dictionary::new(
                            DictionaryKeyArray::new_unique_values(data_type.clone(), 0),
                            DictionaryValueArray::from(&UInt64Array::from(vec![u64::MAX])),
                        )
                        .expect("valid retained implicit values"),
                        Dictionary::new_scalar(data_type.clone(), 0, ValueOrRef::Integer(7)),
                        Dictionary::new_null(data_type.clone(), 0),
                    ] {
                        let transformed = dictionary.transform_into_any(receiver, |_| {
                            panic!("empty dictionaries must not evaluate retained values")
                        });
                        assert!(transformed.is_empty());
                        assert_eq!(transformed.keys().data_type(), data_type);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Null replacement adds or reuses a value at the capacity of signed and unsigned integer keys.
    /// Guarantees: The largest index succeeds; overflowing replacements leave only affected rows null and emit one warning for the cached replacement.
    #[test]
    fn transform_into_any_checks_null_replacement_key_capacity() {
        fn check<K: ArrowDictionaryKeyType>(capacity: usize)
        where
            DictionaryKeyArray: From<PrimitiveArray<K>>,
        {
            for value_count in [capacity - 1, capacity] {
                let keys = PrimitiveArray::<K>::from_iter([
                    Some(K::Native::from_usize(value_count - 1).expect("index fits")),
                    None,
                    None,
                ]);
                let values = (0..value_count)
                    .map(|index| ValueOrRef::Integer(index as i64))
                    .collect::<Vec<_>>();
                let dictionary = Dictionary::new(keys.into(), values.into()).expect("valid");
                let data_type = dictionary.keys().data_type();

                run_bound_diagnostic_test(
                    |receiver| {
                        let unchanged = dictionary
                            .clone()
                            .transform_into_any(receiver, Clone::clone);
                        assert_rows(
                            &unchanged,
                            &[
                                ValueOrRef::Integer((value_count - 1) as i64),
                                ValueOrRef::Null,
                                ValueOrRef::Null,
                            ],
                        );
                        assert_eq!(unchanged.keys().data_type(), data_type);

                        let reused =
                            dictionary
                                .clone()
                                .transform_into_any(receiver, |value| match value {
                                    ValueOrRef::Null => ValueOrRef::Integer(0),
                                    value => value.clone(),
                                });
                        assert_rows(
                            &reused,
                            &[(value_count - 1) as i64, 0, 0].map(ValueOrRef::Integer),
                        );
                        assert_eq!(reused.values().len(), value_count);
                        assert_eq!(reused.get_value_index(1), Some(0));
                        assert_eq!(reused.get_value_index(2), Some(0));
                    },
                    |diagnostics| assert!(diagnostics.is_empty()),
                );

                run_bound_diagnostic_test(
                    |receiver| {
                        let mut null_calls = 0;
                        let added = dictionary.transform_into_any(receiver, |value| match value {
                            ValueOrRef::Null => {
                                null_calls += 1;
                                ValueOrRef::Integer(-1)
                            }
                            value => value.clone(),
                        });
                        assert_eq!(null_calls, 1);
                        assert_eq!(added.keys().data_type(), data_type);
                        if value_count == capacity {
                            assert_rows(
                                &added,
                                &[
                                    ValueOrRef::Integer((capacity - 1) as i64),
                                    ValueOrRef::Null,
                                    ValueOrRef::Null,
                                ],
                            );
                            assert_eq!(added.get_value_index(0), Some(capacity - 1));
                            assert_eq!(added.get_value_index(1), None);
                            assert_eq!(added.get_value_index(2), None);
                            assert_eq!(added.values().len(), capacity);
                        } else {
                            assert_rows(
                                &added,
                                &[(value_count - 1) as i64, -1, -1].map(ValueOrRef::Integer),
                            );
                            assert_eq!(added.keys().data_type(), data_type);
                            assert_eq!(added.values().len(), capacity);
                            assert_eq!(added.get_value_index(1), Some(capacity - 1));
                            assert_eq!(added.get_value_index(2), Some(capacity - 1));
                        }
                    },
                    |diagnostics| {
                        if value_count == capacity {
                            assert_warning(
                                diagnostics,
                                "Encountered 1 value(s) which could not be stored due to key overflow",
                            );
                        } else {
                            assert!(diagnostics.is_empty());
                        }
                    },
                );
            }
        }

        check::<Int8Type>(128);
        check::<UInt8Type>(256);
        check::<Int16Type>(32_768);
        check::<UInt16Type>(65_536);
    }

    /// Scenario: Repeated transforms replace nulls with fresh maps at Int8/UInt8 capacity, including sliced keys and deduplicated sources.
    /// Guarantees: Rejected maps are released, stored-value counts stay bounded, and rows and cached-overflow diagnostics remain unchanged.
    #[test]
    fn transform_into_any_releases_overflowing_null_replacements() {
        fn check<K: ArrowDictionaryKeyType>(capacity: usize)
        where
            DictionaryKeyArray: From<PrimitiveArray<K>>,
        {
            for level in [
                ColumnarEngineDiagnosticLevel::Warn,
                ColumnarEngineDiagnosticLevel::Error,
            ] {
                for (interned, duplicate) in [(false, false), (true, false), (false, true)] {
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let wrap = |value| {
                                ValueOrRef::Map([("x".into(), ValueOrRef::Integer(value))].into())
                            };
                            let mut values = (0..capacity)
                                .map(|index| wrap(index as i64))
                                .collect::<Vec<_>>();
                            if duplicate {
                                values.push(values[0].clone());
                            }
                            let values = if interned {
                                values.into_iter().collect::<ValueOrRefSet<'_>>().into()
                            } else {
                                values.into()
                            };
                            let keys = PrimitiveArray::<K>::from_iter(
                                [Some(K::Native::from_usize(0).expect("zero fits")), None]
                                    .into_iter()
                                    .chain((0..capacity).map(K::Native::from_usize))
                                    .chain([None]),
                            )
                            .slice(1, capacity + 2);
                            let mut dictionary = Dictionary::new(keys.into(), values)
                                .expect("valid capacity fixture");
                            let key_type = dictionary.keys().data_type();
                            let expected = [ValueOrRef::Null]
                                .into_iter()
                                .chain((0..capacity).map(|index| wrap(index as i64)))
                                .chain([ValueOrRef::Null])
                                .collect::<Vec<_>>();
                            for generation in 1..=4 {
                                let mut rejected = None;
                                let mut null_calls = 0;
                                dictionary = dictionary.transform_into_any(receiver, |value| {
                                    if matches!(value, ValueOrRef::Null) {
                                        null_calls += 1;
                                        let value = wrap(-generation);
                                        let ValueOrRef::Map(MapValueOrRef::Owned(map)) = &value
                                        else {
                                            panic!("fixture must own its map");
                                        };
                                        rejected = Some(std::rc::Rc::downgrade(map));
                                        value
                                    } else {
                                        value.clone()
                                    }
                                });
                                assert_eq!(null_calls, 1);
                                assert!(
                                    rejected
                                        .expect("null replacement evaluated")
                                        .upgrade()
                                        .is_none()
                                );
                                assert_eq!(dictionary.values().len(), capacity);
                                assert_eq!(dictionary.keys().data_type(), key_type);
                                assert_rows(&dictionary, &expected);
                            }
                        },
                        |diagnostics| {
                            if level == ColumnarEngineDiagnosticLevel::Warn {
                                assert_eq!(diagnostics.len(), 4);
                                for diagnostic in diagnostics {
                                    assert_warning(
                                        std::slice::from_ref(diagnostic),
                                        "Encountered 1 value(s) which could not be stored due to key overflow",
                                    );
                                }
                            } else {
                                assert!(diagnostics.is_empty());
                            }
                        },
                    );
                }
            }
        }

        check::<Int8Type>(128);
        check::<UInt8Type>(256);
    }

    /// Scenario: A null replacement already exists beyond Int8 key capacity in an oversized source table.
    /// Guarantees: Rejecting its key does not remove that existing value or a different trailing entry.
    #[test]
    fn transform_into_any_preserves_existing_values_on_null_replacement_overflow() {
        run_bound_diagnostic_test(
            |receiver| {
                let keys = Int8Array::from(vec![Some(0), None, None]);
                let dictionary = Dictionary::new(
                    keys.clone().into(),
                    (0..130)
                        .map(ValueOrRef::Integer)
                        .collect::<ValueOrRefSet<'_>>()
                        .into(),
                )
                .expect("valid oversized table");
                let transformed = dictionary.transform_into_any(receiver, |value| match value {
                    ValueOrRef::Null => ValueOrRef::Integer(128),
                    value => value.clone(),
                });
                assert_eq!(transformed.keys(), &DictionaryKeyArray::from(keys));
                assert_eq!(transformed.values().len(), 130);
                assert_eq!(
                    transformed.values().get_value_at(128),
                    Ok(ValueOrRef::Integer(128)),
                );
                assert_eq!(
                    transformed.values().get_value_at(129),
                    Ok(ValueOrRef::Integer(129)),
                );
            },
            |diagnostics| {
                assert_warning(
                    diagnostics,
                    "Encountered 1 value(s) which could not be stored due to key overflow",
                );
            },
        );
    }

    /// Scenario: Unique-value columns of every key type transform 300 distinct values without changing indexes.
    /// Guarantees: Identity and injective transforms preserve all rows and the valid implicit keys chosen during construction.
    #[test]
    fn transform_into_any_preserves_implicit_unique_value_keys() {
        run_bound_diagnostic_test(
            |receiver| {
                for data_type in [
                    DictionaryKeyType::Int8,
                    DictionaryKeyType::UInt8,
                    DictionaryKeyType::Int16,
                    DictionaryKeyType::UInt16,
                    DictionaryKeyType::Int32,
                    DictionaryKeyType::UInt32,
                    DictionaryKeyType::Int64,
                    DictionaryKeyType::UInt64,
                ] {
                    for offset in [0, 1000] {
                        let values = (0..300).map(ValueOrRef::Integer).collect::<Vec<_>>();
                        let dictionary =
                            Dictionary::new_unique_values(data_type.clone(), values.into());
                        let expected_keys = dictionary.keys().clone();
                        let transformed =
                            dictionary.transform_into_any(receiver, |value| match value {
                                ValueOrRef::Integer(value) => ValueOrRef::Integer(value + offset),
                                other => panic!("unexpected value: {other:?}"),
                            });

                        assert_eq!(transformed.keys(), &expected_keys);
                        let expected = (0..300)
                            .map(|index| ValueOrRef::Integer(index + offset))
                            .collect::<Vec<_>>();
                        assert_rows(&transformed, &expected);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Implicit keys address a short prefix of a backing array larger than their key range, with or without duplicates.
    /// Guarantees: Transformations preserve prefix row count and key width; unchanged mappings remain implicit.
    #[test]
    fn transform_into_any_preserves_implicit_unique_value_key_length() {
        run_bound_diagnostic_test(
            |receiver| {
                for remap in [false, true] {
                    let keys = DictionaryKeyArray::new_unique_values(DictionaryKeyType::UInt8, 2);
                    let mut values = (0..300).map(ValueOrRef::Integer).collect::<Vec<_>>();
                    if remap {
                        values[1] = ValueOrRef::Integer(0);
                    }
                    let expected = values[..2].to_vec();
                    let transformed = Dictionary::new(keys.clone(), values.into())
                        .expect("valid prefix")
                        .transform_into_any(receiver, Clone::clone);

                    assert_rows(&transformed, &expected);
                    assert_eq!(transformed.keys().data_type(), DictionaryKeyType::UInt8);
                    if !remap {
                        assert_eq!(transformed.keys(), &keys);
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Unique-value inputs cross requested key capacities before identity, merging, and null-producing transforms.
    /// Guarantees: Construction selects valid types that transforms preserve without losing values, and callbacks run once per stored value.
    #[test]
    fn transform_into_any_preserves_unique_value_key_capacity() {
        for (data_type, capacity, wider_type) in [
            (DictionaryKeyType::Int8, 128, DictionaryKeyType::Int16),
            (DictionaryKeyType::UInt8, 256, DictionaryKeyType::UInt16),
            (DictionaryKeyType::Int16, 32_768, DictionaryKeyType::Int32),
            (DictionaryKeyType::UInt16, 65_536, DictionaryKeyType::UInt32),
        ] {
            let values = (0..=capacity)
                .map(|index| ValueOrRef::Integer(index as i64))
                .collect::<Vec<_>>();
            run_bound_diagnostic_test(
                |receiver| {
                    for length in [capacity - 1, capacity, capacity + 1] {
                        let transformed = Dictionary::new_unique_values(
                            data_type.clone(),
                            values[..length].to_vec().into(),
                        )
                        .transform_into_any(receiver, Clone::clone);
                        let expected_type = if length > capacity {
                            wider_type.clone()
                        } else {
                            data_type.clone()
                        };
                        assert_eq!(
                            transformed.keys(),
                            &DictionaryKeyArray::new_unique_values(expected_type, length)
                        );
                        assert_rows(&transformed, &values[..length]);
                    }

                    let collapsed =
                        Dictionary::new_unique_values(data_type.clone(), values.clone().into())
                            .transform_into_any(receiver, |value| match value {
                                ValueOrRef::Integer(value) => ValueOrRef::Integer(value % 2),
                                other => panic!("unexpected value: {other:?}"),
                            });
                    let expected = (0..=capacity)
                        .map(|index| ValueOrRef::Integer((index % 2) as i64))
                        .collect::<Vec<_>>();
                    assert_rows(&collapsed, &expected);
                    assert_eq!(collapsed.keys().data_type(), wider_type);
                    assert_eq!(collapsed.values().len(), 2);

                    let mut original_null = values[..capacity].to_vec();
                    original_null.push(ValueOrRef::Null);

                    let replaced =
                        Dictionary::new_unique_values(data_type.clone(), original_null.into())
                            .transform_into_any(receiver, |value| match value {
                                ValueOrRef::Null => ValueOrRef::Integer(-1),
                                value => value.clone(),
                            });
                    let mut expected = values[..capacity].to_vec();
                    expected.push(ValueOrRef::Integer(-1));
                    assert_rows(&replaced, &expected);
                    assert_eq!(
                        replaced.keys(),
                        &DictionaryKeyArray::new_unique_values(wider_type.clone(), capacity + 1)
                    );
                },
                |diagnostics| assert!(diagnostics.is_empty()),
            );

            let mut duplicates = vec![ValueOrRef::Integer(0)];
            duplicates.extend(values.iter().cloned());
            duplicates.extend(vec![ValueOrRef::Integer(capacity as i64); 3]);
            duplicates.push(ValueOrRef::Integer(7));
            let expected = duplicates.clone();
            let dictionary = Dictionary::new_unique_values(data_type.clone(), duplicates.into());
            run_bound_diagnostic_test(
                |receiver| {
                    let mut calls = 0;
                    let transformed = dictionary.transform_into_any(receiver, |value| {
                        calls += 1;
                        value.clone()
                    });
                    assert_eq!(calls, expected.len());
                    assert_rows(&transformed, &expected);
                    assert_eq!(transformed.keys().data_type(), wider_type);
                    assert_eq!(transformed.get_value_index(capacity), Some(capacity - 1));
                    for row in capacity + 1..capacity + 5 {
                        assert_eq!(transformed.get_value_index(row), Some(capacity));
                    }
                    assert_eq!(transformed.get_value_index(capacity + 5), Some(7));
                },
                |diagnostics| assert!(diagnostics.is_empty()),
            );

            let mut produced_null = values[..capacity].to_vec();
            produced_null.push(ValueOrRef::Boolean(false));
            run_bound_diagnostic_test(
                |receiver| {
                    let transformed =
                        Dictionary::new_unique_values(data_type.clone(), produced_null.into())
                            .transform_into_any(receiver, |value| match value {
                                ValueOrRef::Boolean(false) => ValueOrRef::Null,
                                ValueOrRef::Null => panic!("produced null must not be transformed"),
                                value => value.clone(),
                            });
                    assert_eq!(transformed.len(), capacity + 1);
                    for index in 0..capacity {
                        assert_eq!(
                            transformed.get_value(index),
                            Ok(ValueOrRef::Integer(index as i64))
                        );
                    }
                    assert_eq!(transformed.get_value(capacity), Ok(ValueOrRef::Null));
                    let nulls = transformed.nulls().expect("produced null is tracked");
                    assert_eq!(nulls.null_count(), 1);
                    assert!(nulls.is_null(capacity));
                    assert_eq!(transformed.keys().data_type(), wider_type);
                    assert_eq!(transformed.values().len(), capacity);
                },
                |diagnostics| assert!(diagnostics.is_empty()),
            );
        }
    }

    /// Scenario: Every Arrow value type transforms nullable values with repeated inputs and merging outputs.
    /// Guarantees: Callbacks receive exact converted values, duplicates share indexes, and remapped rows preserve values and validity.
    #[test]
    fn transform_into_any_supports_all_arrow_value_types() {
        run_bound_diagnostic_test(
            |receiver| {
                let mut cases = Vec::new();
                macro_rules! case {
                    ($array:ty, $first:expr, $second:expr, $expected_first:expr, $expected_second:expr) => {{
                        let first = $expected_first;
                        let second = $expected_second;
                        cases.push((
                            DictionaryValueArray::from(&<$array>::from(vec![
                                Some($first),
                                None,
                                Some($second),
                                Some($first),
                            ])),
                            vec![first.clone(), ValueOrRef::Null, second, first],
                        ));
                    }};
                }
                macro_rules! integer_case {
                    ($array:ty, $first:expr) => {
                        case!(
                            $array,
                            $first,
                            9,
                            ValueOrRef::Integer($first),
                            ValueOrRef::Integer(9)
                        );
                    };
                }
                integer_case!(Int8Array, -7);
                integer_case!(Int16Array, -7);
                integer_case!(Int32Array, -7);
                integer_case!(Int64Array, -7);
                integer_case!(UInt8Array, 7);
                integer_case!(UInt16Array, 7);
                integer_case!(UInt32Array, 7);
                integer_case!(UInt64Array, 7);
                case!(
                    Float16Array,
                    f16::from_f32(-1.5),
                    f16::from_f32(2.25),
                    ValueOrRef::Double(-1.5),
                    ValueOrRef::Double(2.25)
                );
                case!(
                    Float32Array,
                    -1.5,
                    2.25,
                    ValueOrRef::Double(-1.5),
                    ValueOrRef::Double(2.25)
                );
                case!(
                    Float64Array,
                    -1.5,
                    2.25,
                    ValueOrRef::Double(-1.5),
                    ValueOrRef::Double(2.25)
                );
                case!(
                    StringArray,
                    "\u{e9}\u{65e5}",
                    "",
                    ValueOrRef::String(StringValueOrRef::new_ref("\u{e9}\u{65e5}")),
                    ValueOrRef::String(StringValueOrRef::new_ref(""))
                );
                case!(
                    LargeStringArray,
                    "\u{e9}\u{65e5}",
                    "",
                    ValueOrRef::String(StringValueOrRef::new_ref("\u{e9}\u{65e5}")),
                    ValueOrRef::String(StringValueOrRef::new_ref(""))
                );
                let before_epoch = ValueOrRef::DateTime(
                    Utc.timestamp_opt(-2, 0)
                        .single()
                        .expect("valid timestamp")
                        .into(),
                );
                let after_epoch = ValueOrRef::DateTime(
                    Utc.timestamp_opt(3, 0)
                        .single()
                        .expect("valid timestamp")
                        .into(),
                );
                case!(
                    TimestampSecondArray,
                    -2,
                    3,
                    before_epoch.clone(),
                    after_epoch.clone()
                );
                case!(
                    TimestampMillisecondArray,
                    -2_000,
                    3_000,
                    before_epoch.clone(),
                    after_epoch.clone()
                );
                case!(
                    TimestampMicrosecondArray,
                    -2_000_000,
                    3_000_000,
                    before_epoch.clone(),
                    after_epoch.clone()
                );
                case!(
                    TimestampNanosecondArray,
                    -2_000_000_000,
                    3_000_000_000,
                    before_epoch,
                    after_epoch
                );
                let mut binary = FixedSizeBinaryBuilder::new(3);
                binary.append_value(b"\0\x80\xff").expect("valid width");
                binary.append_null();
                binary.append_value(b"abc").expect("valid width");
                binary.append_value(b"\0\x80\xff").expect("valid width");
                let first = ValueOrRef::Array(ArrayValueOrRef::from(
                    (*b"\0\x80\xff").map(|byte| ValueOrRef::Integer(i64::from(byte))),
                ));
                let second = ValueOrRef::Array(ArrayValueOrRef::from(
                    (*b"abc").map(|byte| ValueOrRef::Integer(i64::from(byte))),
                ));
                cases.push((
                    DictionaryValueArray::from(&binary.finish()),
                    vec![first.clone(), ValueOrRef::Null, second, first],
                ));

                for (values, expected_inputs) in cases {
                    let dictionary =
                        Dictionary::new(UInt32Array::from(vec![2, 0, 3, 1, 0]).into(), values)
                            .expect("valid keys");
                    for merge in [false, true] {
                        let mut inputs = Vec::new();
                        let transformed =
                            dictionary.clone().transform_into_any(receiver, |value| {
                                inputs.push(value.clone());
                                if merge {
                                    ValueOrRef::Integer(if matches!(value, ValueOrRef::Null) {
                                        99
                                    } else {
                                        42
                                    })
                                } else {
                                    value.clone()
                                }
                            });
                        assert_eq!(inputs, expected_inputs);
                        assert_eq!(transformed.keys().data_type(), DictionaryKeyType::UInt32);
                        let expected_rows = if merge {
                            [42, 42, 42, 99, 42].map(ValueOrRef::Integer)
                        } else {
                            [
                                expected_inputs[2].clone(),
                                expected_inputs[0].clone(),
                                expected_inputs[0].clone(),
                                ValueOrRef::Null,
                                expected_inputs[0].clone(),
                            ]
                        };
                        assert_rows(&transformed, &expected_rows);
                        assert_eq!(transformed.values().len(), 2);
                        let expected_indexes = if merge {
                            [Some(0), Some(0), Some(0), Some(1), Some(0)]
                        } else {
                            [Some(1), Some(0), Some(0), None, Some(0)]
                        };
                        for (row, expected) in expected_indexes.into_iter().enumerate() {
                            assert_eq!(transformed.get_value_index(row), expected);
                        }
                    }
                }
            },
            |diagnostics| assert!(diagnostics.is_empty()),
        );
    }

    /// Scenario: Timestamp arrays in second, millisecond, and microsecond units mix valid, null, and repeatedly invalid values.
    /// Guarantees: All key representations transform invalid inputs as null, preserve later valid values, and aggregate or filter attributed warnings.
    #[test]
    fn transform_into_any_recovers_timestamp_conversion_errors() {
        for invalid in [i64::MIN, i64::MAX] {
            let input = vec![Some(0), Some(invalid), None, Some(invalid), Some(1)];
            for (values, time_unit) in [
                (
                    DictionaryValueArray::from(&TimestampSecondArray::from(input.clone())),
                    TimeUnit::Second,
                ),
                (
                    DictionaryValueArray::from(&TimestampMillisecondArray::from(input.clone())),
                    TimeUnit::Millisecond,
                ),
                (
                    DictionaryValueArray::from(&TimestampMicrosecondArray::from(input.clone())),
                    TimeUnit::Microsecond,
                ),
            ] {
                let epoch =
                    ValueOrRef::DateTime(Utc.timestamp_opt(0, 0).single().expect("epoch").into());
                let (seconds, nanos) = match time_unit {
                    TimeUnit::Second => (1, 0),
                    TimeUnit::Millisecond => (0, 1_000_000),
                    TimeUnit::Microsecond => (0, 1_000),
                    _ => unreachable!("only fallible timestamp units"),
                };
                let later = ValueOrRef::DateTime(
                    Utc.timestamp_opt(seconds, nanos)
                        .single()
                        .expect("later timestamp")
                        .into(),
                );
                for level in [
                    ColumnarEngineDiagnosticLevel::Warn,
                    ColumnarEngineDiagnosticLevel::Error,
                ] {
                    for replacement in [ValueOrRef::Null, ValueOrRef::Integer(99)] {
                        for keys in [
                            DictionaryKeyArray::from(Int8Array::from(vec![
                                Some(0),
                                Some(1),
                                Some(2),
                                Some(3),
                                Some(4),
                                Some(1),
                                None,
                            ])),
                            DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 5),
                            DictionaryKeyArray::SingleValue {
                                data_type: DictionaryKeyType::Int8,
                                length: 3,
                                value_index: Some(1),
                            },
                        ] {
                            let scalar = matches!(keys, DictionaryKeyArray::SingleValue { .. });
                            let primitive = matches!(keys, DictionaryKeyArray::KeyArray(_));
                            run_bound_diagnostic_test_with_level(
                                level,
                                |receiver| {
                                    let converted = vec![
                                        epoch.clone(),
                                        ValueOrRef::Null,
                                        ValueOrRef::Null,
                                        ValueOrRef::Null,
                                        later.clone(),
                                    ];
                                    let expected_rows = match &keys {
                                        DictionaryKeyArray::KeyArray(_) => vec![
                                            epoch.clone(),
                                            replacement.clone(),
                                            replacement.clone(),
                                            replacement.clone(),
                                            later.clone(),
                                            replacement.clone(),
                                            replacement.clone(),
                                        ],
                                        DictionaryKeyArray::UniqueValues(_) => converted
                                            .iter()
                                            .map(|v| match v {
                                                ValueOrRef::Null => replacement.clone(),
                                                v => v.clone(),
                                            })
                                            .collect(),
                                        _ => vec![replacement.clone(); 3],
                                    };
                                    let dictionary =
                                        Dictionary::new(keys, values.clone()).expect("valid keys");
                                    let mut inputs = Vec::new();
                                    let transformed =
                                        dictionary.transform_into_any(receiver, |value| {
                                            inputs.push(value.clone());
                                            match value {
                                                ValueOrRef::Null => replacement.clone(),
                                                value => value.clone(),
                                            }
                                        });
                                    assert_rows(&transformed, &expected_rows);
                                    assert_eq!(
                                        transformed.keys().data_type(),
                                        DictionaryKeyType::Int8
                                    );
                                    let mut expected_inputs = if scalar {
                                        vec![ValueOrRef::Null]
                                    } else {
                                        converted
                                    };
                                    if primitive {
                                        expected_inputs.push(ValueOrRef::Null);
                                    }
                                    assert_eq!(inputs, expected_inputs);
                                },
                                |diagnostics| {
                                    if level == ColumnarEngineDiagnosticLevel::Warn {
                                        let message = if scalar {
                                            DictionaryValueError::TimestampConversionFailure {
                                                original_value: invalid,
                                                time_unit,
                                            }
                                            .to_string()
                                        } else {
                                            "Encountered 2 Timestamp value(s) which could not be converted into 'DateTime'".into()
                                        };
                                        assert_warning(diagnostics, &message);
                                    } else {
                                        assert!(diagnostics.is_empty());
                                    }
                                },
                            );
                        }
                    }
                }
            }
        }
    }

    /// Scenario: Primitive, unique-value, and scalar keys reference UInt64 arrays with valid boundaries, nulls, and multiple values above i64::MAX.
    /// Guarantees: Good values survive, invalid inputs follow null replacement semantics, and warnings count invalid entries rather than referencing rows.
    #[test]
    fn transform_into_any_recovers_integer_conversion_errors() {
        let values = DictionaryValueArray::from(&UInt64Array::from(vec![
            Some(0),
            Some(i64::MAX as u64),
            Some(u64::MAX),
            None,
            Some(i64::MAX as u64 + 1),
            Some(1),
        ]));
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            for replacement in [ValueOrRef::Null, ValueOrRef::Integer(99)] {
                for keys in [
                    DictionaryKeyArray::from(Int8Array::from(vec![
                        Some(0),
                        Some(1),
                        Some(2),
                        Some(3),
                        Some(4),
                        Some(5),
                        Some(2),
                        None,
                    ])),
                    DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int8, 6),
                    DictionaryKeyArray::SingleValue {
                        data_type: DictionaryKeyType::Int8,
                        length: 3,
                        value_index: Some(2),
                    },
                ] {
                    let scalar = matches!(keys, DictionaryKeyArray::SingleValue { .. });
                    let primitive = matches!(keys, DictionaryKeyArray::KeyArray(_));
                    run_bound_diagnostic_test_with_level(
                        level,
                        |receiver| {
                            let converted = vec![
                                ValueOrRef::Integer(0),
                                ValueOrRef::Integer(i64::MAX),
                                ValueOrRef::Null,
                                ValueOrRef::Null,
                                ValueOrRef::Null,
                                ValueOrRef::Integer(1),
                            ];
                            let mut expected_rows = if scalar {
                                vec![replacement.clone(); 3]
                            } else {
                                converted
                                    .iter()
                                    .map(|v| match v {
                                        ValueOrRef::Null => replacement.clone(),
                                        v => v.clone(),
                                    })
                                    .collect::<Vec<_>>()
                            };
                            if primitive {
                                expected_rows.extend([replacement.clone(), replacement.clone()]);
                            }
                            let dictionary =
                                Dictionary::new(keys, values.clone()).expect("valid keys");
                            let mut inputs = Vec::new();
                            let transformed = dictionary.transform_into_any(receiver, |value| {
                                inputs.push(value.clone());
                                match value {
                                    ValueOrRef::Null => replacement.clone(),
                                    value => value.clone(),
                                }
                            });
                            assert_rows(&transformed, &expected_rows);
                            assert_eq!(transformed.keys().data_type(), DictionaryKeyType::Int8);
                            let mut expected_inputs = if scalar {
                                vec![ValueOrRef::Null]
                            } else {
                                converted
                            };
                            if primitive {
                                expected_inputs.push(ValueOrRef::Null);
                            }
                            assert_eq!(inputs, expected_inputs);
                        },
                        |diagnostics| {
                            if level == ColumnarEngineDiagnosticLevel::Warn {
                                let message = if scalar {
                                    DictionaryValueError::IntegerConversionFailure {
                                        original_value: u64::MAX,
                                    }
                                    .to_string()
                                } else {
                                    "Encountered 2 UInt64 value(s) which could not be converted into 'Integer'".into()
                                };
                                assert_warning(diagnostics, &message);
                            } else {
                                assert!(diagnostics.is_empty());
                            }
                        },
                    );
                }
            }
        }
    }

    /// Scenario: A unique-value UInt64 column requests Int8 keys but has duplicates and invalid inputs beyond Int8 capacity.
    /// Guarantees: Construction widens keys; replacements survive, conversion warnings retain exact counts, and filtering changes no results.
    #[test]
    fn transform_into_any_preserves_unique_value_conversion_replacements() {
        for level in [
            ColumnarEngineDiagnosticLevel::Warn,
            ColumnarEngineDiagnosticLevel::Error,
        ] {
            run_bound_diagnostic_test_with_level(
                level,
                |receiver| {
                    let mut values = (0..128).collect::<Vec<u64>>();
                    values.extend([0, u64::MAX, u64::MAX, u64::MAX, 7]);
                    let values = DictionaryValueArray::from(&UInt64Array::from(values));
                    let dictionary = Dictionary::new_unique_values(DictionaryKeyType::Int8, values);
                    let mut null_calls = 0;
                    let transformed =
                        dictionary.transform_into_any(receiver, |value| match value {
                            ValueOrRef::Null => {
                                null_calls += 1;
                                ValueOrRef::Integer(999)
                            }
                            value => value.clone(),
                        });
                    assert_eq!(null_calls, 3);
                    let mut expected = (0..128).map(ValueOrRef::Integer).collect::<Vec<_>>();
                    expected.extend([
                        ValueOrRef::Integer(0),
                        ValueOrRef::Integer(999),
                        ValueOrRef::Integer(999),
                        ValueOrRef::Integer(999),
                        ValueOrRef::Integer(7),
                    ]);
                    assert_rows(&transformed, &expected);
                    assert_eq!(transformed.keys().data_type(), DictionaryKeyType::Int16);
                },
                |diagnostics| {
                    if level == ColumnarEngineDiagnosticLevel::Warn {
                        assert_warning(
                            diagnostics,
                            "Encountered 3 UInt64 value(s) which could not be converted into 'Integer'",
                        );
                    } else {
                        assert!(diagnostics.is_empty());
                    }
                },
            );
        }
    }
}
