// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::hash_map::Entry;

use ahash::{AHashMap, RandomState};
use arrow::{array::PrimitiveArray, datatypes::*};
use indexmap::IndexSet;
use otel_arrow_contrib_data_engine_expressions::*;

use crate::{
    execution_context::ExecutionContext, resolved_value::*, scalars::execute_scalar_expression, *,
};

#[derive(Debug, thiserror::Error)]
enum SelectionError<'a> {
    #[error(
        "Could not search for map key '{key}' specified in accessor expression because current node is a '{value_type}' value"
    )]
    NotMap { key: &'a str, value_type: ValueType },
    #[error(
        "Could not search for array index '{index}' specified in accessor expression because current node is a '{value_type}' value"
    )]
    NotArray { index: i64, value_type: ValueType },
    #[error("Array index '{0}' specified in accessor expression is invalid")]
    InvalidIndex(i64),
}

pub fn select_from_record_table<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &ExecutionContext<'a, 'pipeline, TRecords>,
    root: &'a dyn RecordTable<'pipeline>,
    selectors: &'pipeline [ScalarExpression],
) -> ResolvedScalarValue<'pipeline, 'a> {
    let current = ResolvedScalarValue::Table(root);

    select(execution_context, current, selectors)
}

pub fn select<'a, 'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &ExecutionContext<'a, 'pipeline, TRecords>,
    mut current: ResolvedScalarValue<'pipeline, 'a>,
    selectors: &'pipeline [ScalarExpression],
) -> ResolvedScalarValue<'pipeline, 'a> {
    for selector in selectors {
        let next = execute_scalar_expression(execution_context, selector).map_into_with_state(
            current,
            |current, s| match s {
                ValueOrRef::String(key) => match current {
                    ResolvedScalarValue::Table(t) => match t.get_values(key.get_value()) {
                        Some(RecordTableValue::Table(t)) => Some(ResolvedScalarValue::Table(t)),
                        Some(RecordTableValue::Dictionary(d)) => Some(ResolvedScalarValue::Dictionary(d)),
                        None => None,
                    }
                    ResolvedScalarValue::Dictionary(d) => {
                        Some(ResolvedScalarValue::Dictionary(d.evaluate_into_any(&execution_context.get_diagnostic_receiver().bind(selector), |v| {
                            if let ValueOrRef::Map(m) = v {
                                Ok(match m {
                                    MapValueOrRef::Ref(m) => m.get(key.get_value()).map_or(ValueOrRef::Null, |v| v.to_value().into()),
                                    MapValueOrRef::Owned(m) => m.get_values().get(key.get_value()).map_or(ValueOrRef::Null, |v| v.clone())
                                })
                            } else {
                                Err(SelectionError::NotMap {
                                    key: key.get_value(),
                                    value_type: v.get_value_type(),
                                })
                            }
                        })))
                    }
                    ResolvedScalarValue::Single(s) => match s {
                        ValueOrRef::Map(m) => {
                            Some(ResolvedScalarValue::Single(match m {
                                MapValueOrRef::Ref(m) => m.get(key.get_value()).map_or(ValueOrRef::Null, |v| v.to_value().into()),
                                MapValueOrRef::Owned(m) => m.get_values().get(key.get_value()).map_or(ValueOrRef::Null, |v| v.clone())
                            }))
                        }
                        v => {
                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                selector,
                                || format!("Could not search for map key '{}' specified in accessor expression because current node is a '{}' value", key.get_value(), v.get_value_type()),
                            );
                            None
                        }
                    }
                },
                ValueOrRef::Integer(index) => match current {
                    ResolvedScalarValue::Dictionary(d) => {
                        Some(ResolvedScalarValue::Dictionary(d.evaluate_into_any(&execution_context.get_diagnostic_receiver().bind(selector), |v| {
                            if let ValueOrRef::Array(a) = v {
                                let len = a.len();
                                let mut index = index.get_value();
                                if index < 0 {
                                    index += len as i64;
                                }
                                if index < 0 || index >= len as i64 {
                                    Err(SelectionError::InvalidIndex(index))
                                } else {
                                    Ok(a.get(index as usize))
                                }
                            } else {
                                Err(SelectionError::NotArray {
                                    index: index.get_value(),
                                    value_type: v.get_value_type(),
                                })
                            }
                        })))
                    }
                    ResolvedScalarValue::Single(s) => match s {
                        ValueOrRef::Array(a) => {
                            let len = a.len();
                            let mut index = index.get_value();
                            if index < 0 {
                                index += len as i64;
                            }
                            if index < 0 || index >= len as i64 {
                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Warn,
                                    selector,
                                    || format!("Array index '{index}' specified in accessor expression is invalid"),
                                );
                                None
                            } else {
                                Some(ResolvedScalarValue::Single(a.get(index as usize)))
                            }
                        }
                        v => {
                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                selector,
                                || format!("Could not search for array index '{}' specified in accessor expression because current node is a '{}' value", index.get_value(), v.get_value_type()),
                            );
                            None
                        }
                    }
                    ResolvedScalarValue::Table(_) => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            selector,
                            || format!("Could not search for array index '{}' specified in accessor expression because current node is a 'Map' value", index.get_value()),
                        );
                        None
                    }
                }
                v => {
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        selector,
                        || format!("Unexpected scalar expression with '{}' value type encountered in accessor expression", v.get_value_type()),
                    );
                    None
                }
            },
            |current, dictionary| {
                // Every row can select a distinct value even when the selector repeats one value.
                let result_key_type = widen_result_key_type(
                    dictionary.keys().data_type(),
                    dictionary.len().saturating_sub(1),
                );
                Some(match result_key_type {
                    DictionaryKeyType::UInt8 => select_using_dictionary::<UInt8Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::UInt16 => select_using_dictionary::<UInt16Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::UInt32 => select_using_dictionary::<UInt32Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::UInt64 => select_using_dictionary::<UInt64Type, TRecords>(execution_context, current, selector, dictionary),

                    DictionaryKeyType::Int8 => select_using_dictionary::<Int8Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::Int16 => select_using_dictionary::<Int16Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::Int32 => select_using_dictionary::<Int32Type, TRecords>(execution_context, current, selector, dictionary),
                    DictionaryKeyType::Int64 => select_using_dictionary::<Int64Type, TRecords>(execution_context, current, selector, dictionary),
                })
            },
            |_, _| {
                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    selector,
                    || "Unexpected scalar expression with Map value type encountered in accessor expression".into(),
                );
                None
            }
        );

        match next {
            None => {
                current = ResolvedScalarValue::new_null();
                break;
            }
            Some(v) => current = v,
        }
    }

    current
}

pub fn capture_selector_values<'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &ExecutionContext<'_, 'pipeline, TRecords>,
    selectors: &'pipeline [ScalarExpression],
) -> Result<Vec<ColumnarEngineSelectionPath<'pipeline>>, ()> {
    let mut path = match selectors.iter().size_hint() {
        (_, Some(len)) => Vec::with_capacity(len),
        _ => Vec::new(),
    };

    for selector in selectors {
        let ret = execute_scalar_expression(execution_context, selector).map_into_with_state(
            &mut path,
            |path, single| match single {
                ValueOrRef::String(key) => {
                    path.push(ColumnarEngineSelectionPath::Key{ expression: selector, value: key });
                    Ok(())
                }
                ValueOrRef::Integer(index) => {
                    path.push(ColumnarEngineSelectionPath::Index{ expression: selector, value: index });
                    Ok(())
                }
                v => {
                    execution_context.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        selector,
                        || format!("Unexpected scalar expression with '{}' value type encountered in accessor expression", v.get_value_type()),
                    );
                    Err(())
                }
            },
            |path, dictionary| {
                path.push(ColumnarEngineSelectionPath::Dictionary{ expression: selector, value: dictionary });
                Ok(())
            },
            |_, _| {
                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    selector,
                    || "Unexpected scalar expression with Map value type encountered in accessor expression".into(),
                );
                Err(())
            });

        if ret.is_err() {
            return Err(());
        }
    }

    Ok(path)
}

fn select_using_dictionary<
    'a,
    'pipeline,
    K: ArrowDictionaryKeyType,
    TRecords: ColumnarRecords<'pipeline>,
>(
    execution_context: &ExecutionContext<'a, 'pipeline, TRecords>,
    mut current: ResolvedScalarValue<'pipeline, 'a>,
    selector_expression: &'pipeline dyn Expression,
    selector: Dictionary<'pipeline>,
) -> ResolvedScalarValue<'pipeline, 'a>
where
    DictionaryKeyArray: From<PrimitiveArray<K>>,
{
    let key_count = selector.len();

    let mut key_builder = DictionaryKeyArrayBuilder::<K>::new(key_count);
    let mut key_writer = key_builder.get_writer();

    let mut values = IndexSet::with_hasher(RandomState::new());

    let mut conversion_failures = 0;
    let mut key_overflows = 0;

    if let ResolvedScalarValue::Single(value) = current {
        current = ResolvedScalarValue::Dictionary(
            value.into_dictionary(selector.keys().data_type(), selector.len()),
        );
    }

    for key_index in 0..key_count {
        match selector
            .get_value(key_index)
            .unwrap_or_else(|_| {
                conversion_failures += 1;
                ValueOrRef::Null
            })
            .to_value()
        {
            Value::String(key) => {
                let value = match current {
                    ResolvedScalarValue::Table(t) => match t.get_values(key.get_value()) {
                        Some(RecordTableValue::Dictionary(d)) => {
                            d.get_value(key_index).unwrap_or_else(|_| {
                                conversion_failures += 1;
                                ValueOrRef::Null
                            })
                        }
                        Some(RecordTableValue::Table(_)) => {
                            execution_context.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                selector_expression,
                                || "Selecting nested tables with row-dependent keys is not supported".into(),
                            );
                            ValueOrRef::Null
                        }
                        None => ValueOrRef::Null,
                    },
                    ResolvedScalarValue::Dictionary(ref d) => {
                        match d.get_value(key_index).unwrap_or_else(|_| {
                            conversion_failures += 1;
                            ValueOrRef::Null
                        }) {
                            ValueOrRef::Map(m) => match m {
                                MapValueOrRef::Ref(m) => m
                                    .get(key.get_value())
                                    .map_or(ValueOrRef::Null, |v| v.to_value().into()),
                                MapValueOrRef::Owned(m) => m
                                    .get_values()
                                    .get(key.get_value())
                                    .map_or(ValueOrRef::Null, |v| v.clone()),
                            },
                            v => {
                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Warn,
                                    selector_expression,
                                    || format!("Could not search for map key '{}' specified in accessor expression because current node is a '{}' value", key.get_value(), v.get_value_type()),
                                );
                                ValueOrRef::Null
                            }
                        }
                    }
                    ResolvedScalarValue::Single(_) => {
                        unreachable!("Single should be converted to dictionary by this point")
                    }
                };
                if let ValueOrRef::Null = value {
                    unsafe { key_writer.set_null_unchecked(key_index) }
                } else {
                    let (index, _) = values.insert_full(value);
                    if !unsafe {
                        key_writer
                            .set_value_index_unchecked(key_index, index)
                            .is_ok()
                    } {
                        key_overflows += 1;
                        unsafe { key_writer.set_null_unchecked(key_index) }
                    }
                }
            }
            Value::Integer(index) => {
                let value = match current {
                    ResolvedScalarValue::Table(_) => {
                        execution_context.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            selector_expression,
                            || format!("Could not search for array index '{}' specified in accessor expression because current node is a 'Map' value", index.get_value()),
                        );
                        ValueOrRef::Null
                    }
                    ResolvedScalarValue::Dictionary(ref d) => {
                        match d.get_value(key_index).unwrap_or_else(|_| {
                            conversion_failures += 1;
                            ValueOrRef::Null
                        }) {
                            ValueOrRef::Array(a) => {
                                let len = a.len();
                                let mut index = index.get_value();
                                if index < 0 {
                                    index += len as i64;
                                }
                                if index < 0 || index >= len as i64 {
                                    execution_context.add_diagnostic_if_enabled(
                                        ColumnarEngineDiagnosticLevel::Warn,
                                        selector_expression,
                                        || format!("Array index '{index}' specified in accessor expression is invalid"),
                                    );
                                    ValueOrRef::Null
                                } else {
                                    a.get(index as usize)
                                }
                            }
                            v => {
                                execution_context.add_diagnostic_if_enabled(
                                    ColumnarEngineDiagnosticLevel::Warn,
                                    selector_expression,
                                    || format!("Could not search for array index '{}' specified in accessor expression because current node is a '{}' value", index.get_value(), v.get_value_type()),
                                );
                                ValueOrRef::Null
                            }
                        }
                    }
                    ResolvedScalarValue::Single(_) => {
                        unreachable!("Single should be converted to dictionary by this point")
                    }
                };
                if let ValueOrRef::Null = value {
                    unsafe { key_writer.set_null_unchecked(key_index) };
                } else {
                    let (index, _) = values.insert_full(value);
                    if !unsafe {
                        key_writer
                            .set_value_index_unchecked(key_index, index)
                            .is_ok()
                    } {
                        key_overflows += 1;
                        unsafe { key_writer.set_null_unchecked(key_index) }
                    }
                }
            }
            Value::Null => {
                unsafe { key_writer.set_null_unchecked(key_index) };
            }
            v => {
                execution_context.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    selector_expression,
                    || format!("Unexpected scalar expression with '{}' value type encountered in accessor expression", v.get_value_type()),
                );
                unsafe { key_writer.set_null_unchecked(key_index) };
            }
        }
    }

    if conversion_failures > 0 {
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            selector_expression,
            || format!("Encountered {conversion_failures} value(s) which could not be converted into accessor types"));
    }
    if key_overflows > 0 {
        execution_context.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            selector_expression,
            || format!("Encountered {key_overflows} value(s) which could not be stored due to key overflow"));
    }

    unsafe {
        ResolvedScalarValue::Dictionary(Dictionary::new_unvalidated(
            key_builder.finish().into(),
            values.into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: Result indexes require preserving or widening signed and unsigned dictionary keys.
    /// Guarantees: Sufficient types never narrow, and widening covers large indexes without truncation.
    #[test]
    fn test_widen_result_key_type_preserves_and_promotes_widths() {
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
            assert_eq!(key_type, widen_result_key_type(key_type.clone(), 0));
        }

        for (key_type, max_value_index, expected) in [
            (DictionaryKeyType::Int8, 128, DictionaryKeyType::Int16),
            (DictionaryKeyType::Int8, 32_768, DictionaryKeyType::Int32),
            (DictionaryKeyType::Int16, 32_767, DictionaryKeyType::Int16),
            (DictionaryKeyType::Int16, 32_768, DictionaryKeyType::Int32),
            (DictionaryKeyType::UInt8, 256, DictionaryKeyType::UInt16),
            (DictionaryKeyType::UInt8, 65_536, DictionaryKeyType::UInt32),
            (DictionaryKeyType::UInt16, 65_535, DictionaryKeyType::UInt16),
            (DictionaryKeyType::UInt16, 65_536, DictionaryKeyType::UInt32),
        ] {
            assert_eq!(expected, widen_result_key_type(key_type, max_value_index));
        }

        for (key_type, max_value_index, expected) in [
            (
                DictionaryKeyType::Int32,
                (1u64 << 31) - 1,
                DictionaryKeyType::Int32,
            ),
            (
                DictionaryKeyType::Int32,
                1u64 << 31,
                DictionaryKeyType::Int64,
            ),
            (
                DictionaryKeyType::UInt32,
                (1u64 << 32) - 1,
                DictionaryKeyType::UInt32,
            ),
            (
                DictionaryKeyType::UInt32,
                1u64 << 32,
                DictionaryKeyType::UInt64,
            ),
            (
                DictionaryKeyType::UInt8,
                1u64 << 32,
                DictionaryKeyType::UInt64,
            ),
            (
                DictionaryKeyType::Int64,
                (1u64 << 63) - 1,
                DictionaryKeyType::Int64,
            ),
            (
                DictionaryKeyType::Int64,
                1u64 << 63,
                DictionaryKeyType::UInt64,
            ),
            (
                DictionaryKeyType::Int8,
                1u64 << 63,
                DictionaryKeyType::UInt64,
            ),
            (
                DictionaryKeyType::UInt64,
                u64::MAX,
                DictionaryKeyType::UInt64,
            ),
        ] {
            if let Ok(max_value_index) = usize::try_from(max_value_index) {
                assert_eq!(expected, widen_result_key_type(key_type, max_value_index));
            }
        }
    }
}

pub(crate) fn update_map_value_for_path<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &TDiagnostics,
    key_index: Option<usize>,
    map: &mut AHashMap<Box<str>, ValueOrRef<'a>>,
    current_key: &str,
    remaining_path: &[ColumnarEngineSelectionPath<'a>],
    value: ValueOrRef<'a>,
) {
    if let Some(current_path) = remaining_path.first() {
        let (expression, path_value) = match current_path {
            ColumnarEngineSelectionPath::Key { expression, value } => {
                (expression, ValueOrRef::String(value.clone()))
            }
            ColumnarEngineSelectionPath::Index { expression, value } => {
                (expression, ValueOrRef::Integer(*value))
            }
            ColumnarEngineSelectionPath::Dictionary { expression, value } => {
                match key_index {
                    None => {
                        // todo: Is this reachable? Could call value.into_dictionary()
                        // and then jump into dictionary.with_values_and_path if so.
                        todo!("single value cannot currently be indexed by dictionary");
                    }
                    Some(key_index) => match value.get_value(key_index) {
                        Ok(v) => (expression, v),
                        Err(e) => {
                            diagnostic_receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                *expression,
                                || e.to_string(),
                            );
                            return;
                        }
                    },
                }
            }
        };

        if let Entry::Occupied(mut o) = map.entry(current_key.into()) {
            let value_for_key = o.insert(ValueOrRef::Null);

            o.insert(update_any_value_for_path(
                diagnostic_receiver,
                *expression,
                key_index,
                value_for_key,
                path_value,
                remaining_path,
                value,
            ));
        }
    } else {
        match value {
            ValueOrRef::Null => {
                map.remove(current_key);
            }
            v => {
                map.insert(current_key.into(), v);
            }
        }
    }
}

pub(crate) fn update_array_value_for_path<
    'a,
    TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>,
>(
    diagnostic_receiver: &TDiagnostics,
    expression: &'a dyn Expression,
    key_index: Option<usize>,
    array: &mut [ValueOrRef<'a>],
    mut current_index: i64,
    remaining_path: &[ColumnarEngineSelectionPath<'a>],
    value: ValueOrRef<'a>,
) {
    let len = array.len();

    if current_index < 0 {
        current_index += len as i64;
    }
    if current_index < 0 || current_index >= len as i64 {
        diagnostic_receiver.add_diagnostic_if_enabled(
            ColumnarEngineDiagnosticLevel::Warn,
            expression,
            || format!("Array index '{current_index}' specified in accessor expression is invalid"),
        );
        return;
    }

    if let Some(current_path) = remaining_path.first() {
        let (expression, path_value) = match current_path {
            ColumnarEngineSelectionPath::Key { expression, value } => {
                (expression, ValueOrRef::String(value.clone()))
            }
            ColumnarEngineSelectionPath::Index { expression, value } => {
                (expression, ValueOrRef::Integer(*value))
            }
            ColumnarEngineSelectionPath::Dictionary { expression, value } => {
                match key_index {
                    None => {
                        // todo: Is this reachable? Could call value.into_dictionary()
                        // and then jump into dictionary.with_values_and_path if so.
                        todo!("single value cannot currently be indexed by dictionary");
                    }
                    Some(key_index) => match value.get_value(key_index) {
                        Ok(v) => (expression, v),
                        Err(e) => {
                            diagnostic_receiver.add_diagnostic_if_enabled(
                                ColumnarEngineDiagnosticLevel::Warn,
                                *expression,
                                || e.to_string(),
                            );
                            return;
                        }
                    },
                }
            }
        };

        let value_for_index =
            std::mem::replace(&mut array[current_index as usize], ValueOrRef::Null);

        array[current_index as usize] = update_any_value_for_path(
            diagnostic_receiver,
            *expression,
            key_index,
            value_for_index,
            path_value,
            remaining_path,
            value,
        );
    } else {
        array[current_index as usize] = value
    }
}

pub(crate) fn update_any_value_for_path<'a, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
    diagnostic_receiver: &TDiagnostics,
    expression: &'a dyn Expression,
    key_index: Option<usize>,
    any_value: ValueOrRef<'a>,
    current_path: ValueOrRef<'a>,
    remaining_path: &[ColumnarEngineSelectionPath<'a>],
    value: ValueOrRef<'a>,
) -> ValueOrRef<'a> {
    match current_path {
        ValueOrRef::String(path_key) => {
            if let ValueOrRef::Map(m) = any_value {
                let mut inner_map: OwnedMapValue = m.into();
                update_map_value_for_path(
                    diagnostic_receiver,
                    key_index,
                    inner_map.get_values_mut(),
                    path_key.get_value(),
                    &remaining_path[1..],
                    value,
                );
                ValueOrRef::Map(MapValueOrRef::Owned(inner_map.into()))
            } else {
                diagnostic_receiver.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    expression,
                    || format!("Could not search for map key '{}' specified in accessor expression because current node is a '{}' value", path_key.get_value(), any_value.get_value_type()));
                any_value
            }
        }
        ValueOrRef::Integer(index) => {
            if let ValueOrRef::Array(a) = any_value {
                let mut inner_array: OwnedArrayValue = a.into();
                update_array_value_for_path(
                    diagnostic_receiver,
                    expression,
                    key_index,
                    inner_array.get_values_mut(),
                    index,
                    &remaining_path[1..],
                    value,
                );
                ValueOrRef::Array(ArrayValueOrRef::Owned(inner_array.into()))
            } else {
                diagnostic_receiver.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    expression,
                    || format!("Could not search for array index '{index}' specified in accessor expression because current node is a '{}' value", any_value.get_value_type()));
                any_value
            }
        }
        v => {
            diagnostic_receiver.add_diagnostic_if_enabled(
                ColumnarEngineDiagnosticLevel::Warn,
                expression,
                || format!("Unexpected scalar expression with '{}' value type encountered in accessor expression", v.get_value_type()),);
            any_value
        }
    }
}
