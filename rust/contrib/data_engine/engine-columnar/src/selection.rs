// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::rc::Rc;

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

pub(crate) struct CapturedSelectionPath<'pipeline> {
    pub path: Vec<ColumnarEngineSelectionPath<'pipeline>>,
    pub first_dictionary_key_info: Option<(DictionaryKeyType, usize)>,
}

/// Captures the path and the key type and row count of its first dictionary selector.
pub(crate) fn capture_selector_values<'pipeline, TRecords: ColumnarRecords<'pipeline>>(
    execution_context: &ExecutionContext<'_, 'pipeline, TRecords>,
    selectors: &'pipeline [ScalarExpression],
) -> Result<CapturedSelectionPath<'pipeline>, ()> {
    let mut path = Vec::with_capacity(selectors.len());
    let mut first_dictionary_key_info = None;

    for selector in selectors {
        execute_scalar_expression(execution_context, selector).map_into_with_state(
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
                first_dictionary_key_info.get_or_insert_with(|| {
                    (dictionary.keys().data_type(), dictionary.len())
                });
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
            })?;
    }

    Ok(CapturedSelectionPath {
        path,
        first_dictionary_key_info,
    })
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

enum CachedAccessorValue<'a> {
    Value(ValueOrRef<'a>),
    Failed,
}

#[derive(Default)]
struct PathAccessorState<'a> {
    failures: AHashMap<usize, AHashMap<usize, DictionaryComparisonFailure>>,
    scalar_accessors: Vec<Option<CachedAccessorValue<'a>>>,
}

pub(crate) struct ValuePathUpdater<'a, 'b, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>> {
    diagnostic_receiver: &'b TDiagnostics,
    path: &'b [ColumnarEngineSelectionPath<'a>],
    track_failures: bool,
    accessors: Option<Box<PathAccessorState<'a>>>,
}

impl<'a, 'b, TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>
    ValuePathUpdater<'a, 'b, TDiagnostics>
{
    pub(crate) fn new(
        diagnostic_receiver: &'b TDiagnostics,
        path: &'b [ColumnarEngineSelectionPath<'a>],
    ) -> Self {
        assert!(!path.is_empty());
        Self {
            diagnostic_receiver,
            path,
            track_failures: diagnostic_receiver
                .is_diagnostic_level_enabled(ColumnarEngineDiagnosticLevel::Warn),
            accessors: None,
        }
    }

    pub(crate) fn expression(&self, depth: usize) -> &'a dyn Expression {
        match &self.path[depth] {
            ColumnarEngineSelectionPath::Key { expression, .. }
            | ColumnarEngineSelectionPath::Index { expression, .. }
            | ColumnarEngineSelectionPath::Dictionary { expression, .. } => *expression,
        }
    }

    pub(crate) fn resolve(
        &mut self,
        depth: usize,
        key_index: Option<usize>,
    ) -> Option<ValueOrRef<'a>> {
        match &self.path[depth] {
            ColumnarEngineSelectionPath::Key { value, .. } => {
                Some(ValueOrRef::String(value.clone()))
            }
            ColumnarEngineSelectionPath::Index { value, .. } => Some(ValueOrRef::Integer(*value)),
            ColumnarEngineSelectionPath::Dictionary { expression, value } => {
                let Some(key_index) = key_index else {
                    self.diagnostic_receiver.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        *expression,
                        || "Cannot update a single value using a dictionary accessor".into(),
                    );
                    return None;
                };
                let Some(source_index) = value.get_value_index(key_index) else {
                    return Some(ValueOrRef::Null);
                };
                let scalar = matches!(value.keys(), DictionaryKeyArray::SingleValue { .. });
                if scalar
                    && let Some(Some(cached)) = self
                        .accessors
                        .as_ref()
                        .and_then(|state| state.scalar_accessors.get(depth))
                {
                    return match cached {
                        CachedAccessorValue::Value(value) => Some(value.clone()),
                        CachedAccessorValue::Failed => None,
                    };
                }
                let resolved = match value.values().get_value_at(source_index) {
                    Ok(value) => Some(value),
                    Err(error) => {
                        if self.track_failures {
                            self.accessors
                                .get_or_insert_default()
                                .failures
                                .entry(depth)
                                .or_default()
                                .entry(source_index)
                                .or_insert(DictionaryComparisonFailure::Conversion(error));
                        }
                        None
                    }
                };
                if scalar {
                    let accessors = &mut self.accessors.get_or_insert_default().scalar_accessors;
                    if accessors.len() <= depth {
                        accessors.resize_with(depth + 1, || None);
                    }
                    accessors[depth] = Some(match &resolved {
                        Some(value) => CachedAccessorValue::Value(value.clone()),
                        None => CachedAccessorValue::Failed,
                    });
                }
                resolved
            }
        }
    }

    /// Returns the value and whether a write occurred, so callers can skip re-interning no-ops.
    pub(crate) fn update_resolved(
        &mut self,
        key_index: Option<usize>,
        depth: usize,
        source: ValueOrRef<'a>,
        current_path: ValueOrRef<'a>,
        value: ValueOrRef<'a>,
    ) -> (ValueOrRef<'a>, bool) {
        let expression = self.expression(depth);
        match current_path {
            ValueOrRef::String(key) => {
                if let ValueOrRef::Map(mut map) = source {
                    let leaf = depth + 1 == self.path.len();
                    let (value, key_exists) = if leaf {
                        let delete = matches!(value, ValueOrRef::Null);
                        let (key_exists, unchanged) = match &map {
                            MapValueOrRef::Ref(map) => {
                                map.get(key.get_value()).map_or((false, false), |current| {
                                    (
                                        true,
                                        !delete
                                            && same_value_for_update(
                                                &current.to_value().into(),
                                                &value,
                                            ),
                                    )
                                })
                            }
                            MapValueOrRef::Owned(map) => map
                                .get_values()
                                .get(key.get_value())
                                .map_or((false, false), |current| {
                                    (true, !delete && same_value_for_update(current, &value))
                                }),
                        };
                        if unchanged || (delete && !key_exists) {
                            return (ValueOrRef::Map(map), false);
                        }
                        (value, key_exists)
                    } else {
                        let current = match &map {
                            MapValueOrRef::Ref(map) => map
                                .get(key.get_value())
                                .map(|value| value.to_value().into()),
                            MapValueOrRef::Owned(map) => {
                                map.get_values().get(key.get_value()).cloned()
                            }
                        };
                        let Some(current) = current else {
                            return (ValueOrRef::Map(map), false);
                        };
                        if let MapValueOrRef::Owned(owned) = &mut map
                            && let Some(owned) = Rc::get_mut(owned)
                        {
                            // Release the lookup clone before descending into an owned child.
                            drop(current);
                            let current = owned
                                .get_values_mut()
                                .get_mut(key.get_value())
                                .expect("child exists");
                            let source = std::mem::replace(current, ValueOrRef::Null);
                            let (updated, changed) =
                                self.update_next(key_index, depth, source, value);
                            *current = updated;
                            return (ValueOrRef::Map(map), changed);
                        }
                        let (updated, changed) = self.update_next(key_index, depth, current, value);
                        if !changed {
                            return (ValueOrRef::Map(map), false);
                        }
                        (updated, true)
                    };
                    let mut map = match map {
                        MapValueOrRef::Owned(map) => map,
                        MapValueOrRef::Ref(map) => Rc::new(map.into()),
                    };
                    let values = Rc::make_mut(&mut map).get_values_mut();
                    if leaf && matches!(value, ValueOrRef::Null) {
                        values.remove(key.get_value());
                    } else if key_exists {
                        *values.get_mut(key.get_value()).expect("key exists") = value;
                    } else {
                        values.insert(key.get_value().into(), value);
                    }
                    (ValueOrRef::Map(MapValueOrRef::Owned(map)), true)
                } else {
                    self.diagnostic_receiver.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        expression,
                        || {
                            SelectionError::NotMap {
                                key: key.get_value(),
                                value_type: source.get_value_type(),
                            }
                            .to_string()
                        },
                    );
                    (source, false)
                }
            }
            ValueOrRef::Integer(mut index) => {
                if let ValueOrRef::Array(mut array) = source {
                    let len = array.len() as i64;
                    if index < 0 {
                        index += len;
                    }
                    if index < 0 || index >= len {
                        self.diagnostic_receiver.add_diagnostic_if_enabled(
                            ColumnarEngineDiagnosticLevel::Warn,
                            expression,
                            || SelectionError::InvalidIndex(index).to_string(),
                        );
                        return (ValueOrRef::Array(array), false);
                    }
                    if let ArrayValueOrRef::Owned(owned) = &mut array
                        && let Some(owned) = Rc::get_mut(owned)
                    {
                        let current = &mut owned.get_values_mut()[index as usize];
                        let source = std::mem::replace(current, ValueOrRef::Null);
                        let (updated, changed) = self.update_next(key_index, depth, source, value);
                        *current = updated;
                        return (ValueOrRef::Array(array), changed);
                    }
                    let (updated, changed) =
                        self.update_next(key_index, depth, array.get(index as usize), value);
                    if !changed {
                        return (ValueOrRef::Array(array), false);
                    }
                    let mut array = match array {
                        ArrayValueOrRef::Owned(array) => array,
                        array => Rc::new(array.into()),
                    };
                    Rc::make_mut(&mut array).get_values_mut()[index as usize] = updated;
                    (ValueOrRef::Array(ArrayValueOrRef::Owned(array)), true)
                } else {
                    self.diagnostic_receiver.add_diagnostic_if_enabled(
                        ColumnarEngineDiagnosticLevel::Warn,
                        expression,
                        || {
                            SelectionError::NotArray {
                                index,
                                value_type: source.get_value_type(),
                            }
                            .to_string()
                        },
                    );
                    (source, false)
                }
            }
            path => {
                self.diagnostic_receiver.add_diagnostic_if_enabled(
                    ColumnarEngineDiagnosticLevel::Warn,
                    expression,
                    || format!("Unexpected scalar expression with '{}' value type encountered in accessor expression", path.get_value_type()),
                );
                (source, false)
            }
        }
    }

    fn update_next(
        &mut self,
        key_index: Option<usize>,
        depth: usize,
        source: ValueOrRef<'a>,
        value: ValueOrRef<'a>,
    ) -> (ValueOrRef<'a>, bool) {
        let depth = depth + 1;
        if depth == self.path.len() {
            if same_value_for_update(&source, &value) {
                return (source, false);
            }
            return (value, true);
        }
        match self.resolve(depth, key_index) {
            Some(path) => self.update_resolved(key_index, depth, source, path, value),
            None => (source, false),
        }
    }

    pub(crate) fn report_failures(mut self) {
        let Some(mut state) = self.accessors.take() else {
            return;
        };
        for depth in 0..self.path.len() {
            if let Some(failures) = state.failures.remove(&depth) {
                report_comparison_failures(
                    &self.diagnostic_receiver.bind(self.expression(depth)),
                    failures.into_values(),
                );
            }
        }
    }
}

fn same_value_for_update(source: &ValueOrRef<'_>, value: &ValueOrRef<'_>) -> bool {
    match (source, value) {
        (
            ValueOrRef::Map(MapValueOrRef::Owned(source)),
            ValueOrRef::Map(MapValueOrRef::Owned(value)),
        ) => Rc::ptr_eq(source, value),
        (
            ValueOrRef::Array(ArrayValueOrRef::Owned(source)),
            ValueOrRef::Array(ArrayValueOrRef::Owned(value)),
        ) => Rc::ptr_eq(source, value),
        // Equal instants can still have observably different offsets.
        (ValueOrRef::DateTime(source), ValueOrRef::DateTime(value)) => {
            source == value && source.offset() == value.offset()
        }
        (
            ValueOrRef::Boolean(_)
            | ValueOrRef::Double(_)
            | ValueOrRef::Integer(_)
            | ValueOrRef::Null
            | ValueOrRef::TimeSpan(_),
            _,
        ) => source == value,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap};

    use crate::test_helpers::{TestRecords, build_dictionary};

    use super::*;

    /// Scenario: An accessor mixes a literal key, a negative index, and a nullable row-dependent selector.
    /// Guarantees: Capture preserves selector order, dictionary rows, and expression attribution, and reports key info only for row-dependent paths.
    #[test]
    fn capture_selector_values_preserves_mixed_paths() {
        let dictionary = build_dictionary(
            vec![Some(1), None, Some(0), Some(1)],
            vec![
                ValueOrRef::String(StringValueOrRef::new_ref("left")),
                ValueOrRef::String(StringValueOrRef::new_ref("right")),
            ],
        );
        let selectors = [
            ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                "items",
            ))),
            ScalarExpression::Static(StaticScalarExpression::Integer(
                IntegerScalarExpression::new(QueryLocation::new_fake(), -1),
            )),
            ScalarExpression::Source(SourceScalarExpression::new(
                QueryLocation::new_fake(),
                ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                    StaticScalarExpression::String(StringScalarExpression::new(
                        QueryLocation::new_fake(),
                        "selector",
                    )),
                )]),
            )),
        ];
        let pipeline = PipelineExpression::default();
        let globals = RefCell::new(AHashMap::new());
        let diagnostics = RefCell::new(vec![]);
        let context = ExecutionContext::new_root(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
            &pipeline,
            &globals,
            Some(
                TestRecords::new()
                    .with_values(HashMap::from([("selector".into(), dictionary.clone())])),
            ),
        );

        let CapturedSelectionPath {
            path,
            first_dictionary_key_info,
        } = capture_selector_values(&context, &selectors).expect("valid selectors");
        assert_eq!(
            first_dictionary_key_info,
            Some((DictionaryKeyType::UInt16, 4))
        );
        assert_eq!(
            capture_selector_values(&context, &selectors[..2])
                .expect("valid literal selectors")
                .first_dictionary_key_info,
            None,
        );
        let [
            ColumnarEngineSelectionPath::Key {
                expression: key_expression,
                value: key,
            },
            ColumnarEngineSelectionPath::Index {
                expression: index_expression,
                value: index,
            },
            ColumnarEngineSelectionPath::Dictionary {
                expression: dictionary_expression,
                value: captured_dictionary,
            },
        ] = path.as_slice()
        else {
            panic!("unexpected captured path: {path:?}");
        };
        assert_eq!(key.get_value(), "items");
        assert_eq!(*index, -1);
        assert_eq!(captured_dictionary, &dictionary);
        for (actual, expected) in [*key_expression, *index_expression, *dictionary_expression]
            .into_iter()
            .zip(&selectors)
        {
            assert!(std::ptr::addr_eq(actual, expected as &dyn Expression));
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: A valid prefix is followed by a Boolean, null, or table selector and another invalid selector.
    /// Guarantees: Capture returns an error at the first invalid step and emits only that step's correctly attributed warning.
    #[test]
    fn capture_selector_values_rejects_invalid_values_and_stops() {
        for (invalid, message) in [
            (
                ScalarExpression::Static(StaticScalarExpression::Boolean(
                    BooleanScalarExpression::new(QueryLocation::new_fake(), true),
                )),
                "Unexpected scalar expression with 'Boolean' value type encountered in accessor expression",
            ),
            (
                ScalarExpression::Static(StaticScalarExpression::Null(NullScalarExpression::new(
                    QueryLocation::new_fake(),
                ))),
                "Unexpected scalar expression with 'Null' value type encountered in accessor expression",
            ),
            (
                ScalarExpression::Source(SourceScalarExpression::new(
                    QueryLocation::new_fake(),
                    ValueAccessor::new(),
                )),
                "Unexpected scalar expression with Map value type encountered in accessor expression",
            ),
        ] {
            let selectors = [
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(QueryLocation::new_fake(), "prefix"),
                )),
                invalid,
                ScalarExpression::Static(StaticScalarExpression::Boolean(
                    BooleanScalarExpression::new(QueryLocation::new_fake(), false),
                )),
            ];
            let pipeline = PipelineExpression::default();
            let globals = RefCell::new(AHashMap::new());
            let diagnostics = RefCell::new(vec![]);
            let context = ExecutionContext::new_root(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
                &pipeline,
                &globals,
                Some(TestRecords::new()),
            );

            assert!(capture_selector_values(&context, &selectors).is_err());
            let diagnostics = diagnostics.borrow();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].get_message(), message);
            assert!(std::ptr::addr_eq(
                diagnostics[0].get_expression(),
                &selectors[1] as &dyn Expression,
            ));
        }
    }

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
