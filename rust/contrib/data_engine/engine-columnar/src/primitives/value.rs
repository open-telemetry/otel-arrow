// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::hash::{Hash, Hasher};
use std::rc::Rc;

use chrono::{DateTime, FixedOffset, TimeDelta};
use otel_arrow_contrib_data_engine_expressions::*;
use regex::Regex;

use crate::selection::*;
use crate::*;

/// A stored value whose equality preserves floating-point bits, timestamp offsets,
/// and compiled regex object identity.
/// Query equality is defined separately by `Value::are_values_equal`.
#[derive(Debug, Clone)]
pub enum ValueOrRef<'a> {
    Array(ArrayValueOrRef<'a>),
    Boolean(bool),
    DateTime(DateTime<FixedOffset>),
    Double(f64),
    Integer(i64),
    Map(MapValueOrRef<'a>),
    Null,
    Regex(RegexValueOrRef<'a>),
    String(StringValueOrRef<'a>),
    TimeSpan(TimeDelta),
}

impl<'a> ValueOrRef<'a> {
    pub fn to_string(&self) -> StringValueOrRef<'a> {
        self.into()
    }

    pub fn into_dictionary(
        self,
        key_data_type: DictionaryKeyType,
        key_count: usize,
    ) -> Dictionary<'a> {
        match self {
            ValueOrRef::Null => Dictionary::new_null(key_data_type, key_count),
            v => Dictionary::new_scalar(key_data_type, key_count, v),
        }
    }

    /// Updates a non-empty scalar path, reusing uniquely owned descendants.
    /// Unreachable paths and identical primitive assignments preserve source sharing.
    /// Dictionary accessors require row context and warn instead of updating single values.
    pub fn with_value_and_path<TDiagnostics: ColumnarEngineDiagnosticReceiver<'a>>(
        &mut self,
        diagnostic_receiver: &TDiagnostics,
        path: &[ColumnarEngineSelectionPath<'a>],
        value: ValueOrRef<'a>,
    ) {
        let mut updater = ValuePathUpdater::new(diagnostic_receiver, path);
        if let Some(path_value) = updater.resolve(0, None) {
            let source = std::mem::replace(self, ValueOrRef::Null);
            *self = updater
                .update_resolved(None, 0, source, path_value, value)
                .0;
        }
        updater.report_failures();
    }
}

impl ValueOrRef<'_> {
    pub fn to_int<T>(&self) -> Option<T>
    where
        T: TryFrom<i64>,
    {
        let v = match self {
            ValueOrRef::Null => {
                return None;
            }
            ValueOrRef::Integer(i) => *i,
            v => match v.to_value().convert_to_integer() {
                None => {
                    return None;
                }
                Some(v) => v,
            },
        };

        v.try_into().ok()
    }
}

#[derive(Debug, Clone)]
pub enum RegexValueOrRef<'a> {
    Ref(&'a Regex),
    Owned(Rc<Regex>),
}

impl RegexValueOrRef<'_> {
    pub fn new_owned(value: Regex) -> RegexValueOrRef<'static> {
        RegexValueOrRef::Owned(value.into())
    }
}

impl<'a> RegexValueOrRef<'a> {
    pub fn new_ref(value: &'a Regex) -> RegexValueOrRef<'a> {
        RegexValueOrRef::Ref(value)
    }
}

impl RegexValue for RegexValueOrRef<'_> {
    fn get_value(&self) -> &Regex {
        match self {
            RegexValueOrRef::Ref(r) => r,
            RegexValueOrRef::Owned(r) => r,
        }
    }
}

impl Hash for ValueOrRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            ValueOrRef::String(s) => {
                [0].hash(state);
                s.hash(state);
            }
            ValueOrRef::Integer(i) => {
                [1].hash(state);
                i.get_value().hash(state);
            }
            ValueOrRef::Double(d) => {
                [2].hash(state);
                state.write_u64(d.get_value().to_bits());
            }
            ValueOrRef::Boolean(b) => {
                [3].hash(state);
                b.hash(state);
            }
            ValueOrRef::DateTime(d) => {
                [4].hash(state);
                d.hash(state);
                d.offset().hash(state);
            }
            ValueOrRef::TimeSpan(t) => {
                [5].hash(state);
                t.hash(state);
            }
            ValueOrRef::Regex(r) => {
                [6].hash(state);
                std::ptr::from_ref(r.get_value()).hash(state);
            }
            ValueOrRef::Array(a) => {
                a.hash(state);
            }
            ValueOrRef::Map(m) => {
                m.hash(state);
            }
            ValueOrRef::Null => [9].hash(state),
        }
    }
}

impl PartialEq for ValueOrRef<'_> {
    fn eq(&self, other: &Self) -> bool {
        match self {
            ValueOrRef::String(s) => {
                if let ValueOrRef::String(other) = other {
                    s == other
                } else {
                    false
                }
            }
            ValueOrRef::Integer(i) => match other {
                ValueOrRef::Integer(r) => *i == *r,
                _ => false,
            },
            ValueOrRef::Double(d) => match other {
                ValueOrRef::Double(r) => d.get_value().to_bits() == r.get_value().to_bits(),
                _ => false,
            },
            ValueOrRef::Boolean(b) => match other {
                ValueOrRef::Boolean(r) => *b == *r,
                _ => false,
            },
            ValueOrRef::DateTime(d) => match other {
                ValueOrRef::DateTime(o) => *d == *o && d.offset() == o.offset(),
                _ => false,
            },
            ValueOrRef::TimeSpan(t) => match other {
                ValueOrRef::TimeSpan(o) => *t == *o,
                _ => false,
            },
            ValueOrRef::Regex(r) => {
                if let ValueOrRef::Regex(other) = other {
                    // Work around Regex's missing options API with reference equality;
                    // identical pattern text can have different compiled matching behavior.
                    std::ptr::eq(r.get_value(), other.get_value())
                } else {
                    false
                }
            }
            ValueOrRef::Array(a) => {
                if let ValueOrRef::Array(other) = other {
                    a.eq(other)
                } else {
                    false
                }
            }
            ValueOrRef::Map(m) => {
                let m = m.as_map_value();

                if let ValueOrRef::Map(other) = other {
                    let other = other.as_map_value();
                    if m.len() == other.len() {
                        return m.get_items(&mut |k, l| match other.get(k) {
                            None => false,
                            Some(r) => {
                                Into::<ValueOrRef>::into(l)
                                    == Into::<ValueOrRef>::into(r.to_value())
                            }
                        });
                    }
                }

                false
            }
            ValueOrRef::Null => matches!(other, ValueOrRef::Null),
        }
    }
}

impl Eq for ValueOrRef<'_> {}

impl AsValue for ValueOrRef<'_> {
    fn get_value_type(&self) -> ValueType {
        match self {
            ValueOrRef::Array(_) => ValueType::Array,
            ValueOrRef::String(_) => ValueType::String,
            ValueOrRef::Integer(_) => ValueType::Integer,
            ValueOrRef::Double(_) => ValueType::Double,
            ValueOrRef::Boolean(_) => ValueType::Boolean,
            ValueOrRef::DateTime(_) => ValueType::DateTime,
            ValueOrRef::TimeSpan(_) => ValueType::TimeSpan,
            ValueOrRef::Regex(_) => ValueType::Regex,
            ValueOrRef::Map(_) => ValueType::Map,
            ValueOrRef::Null => ValueType::Null,
        }
    }

    fn to_value(&self) -> Value<'_> {
        match self {
            ValueOrRef::String(s) => Value::String(s),
            ValueOrRef::Integer(i) => Value::Integer(i),
            ValueOrRef::Double(d) => Value::Double(d),
            ValueOrRef::Boolean(b) => Value::Boolean(b),
            ValueOrRef::DateTime(d) => Value::DateTime(d),
            ValueOrRef::TimeSpan(t) => Value::TimeSpan(t),
            ValueOrRef::Regex(r) => Value::Regex(r),
            ValueOrRef::Array(ArrayValueOrRef::Ref(a)) => Value::Array(*a),
            ValueOrRef::Map(m) => Value::Map(m.as_map_value()),
            ValueOrRef::Array(a) => Value::Array(a.as_array_value()),
            ValueOrRef::Null => Value::Null,
        }
    }
}

impl<'a> From<Value<'a>> for ValueOrRef<'a> {
    fn from(val: Value<'a>) -> Self {
        match val {
            Value::Array(a) => ValueOrRef::Array(ArrayValueOrRef::Ref(a)),
            Value::Boolean(b) => ValueOrRef::Boolean(b.get_value()),
            Value::DateTime(d) => ValueOrRef::DateTime(d.get_value()),
            Value::Double(d) => ValueOrRef::Double(d.get_value()),
            Value::Integer(i) => ValueOrRef::Integer(i.get_value()),
            Value::Map(m) => ValueOrRef::Map(MapValueOrRef::Ref(m)),
            Value::Null => ValueOrRef::Null,
            Value::Regex(r) => ValueOrRef::Regex(RegexValueOrRef::Ref(r.get_value())),
            Value::String(s) => ValueOrRef::String(StringValueOrRef::Ref(s.get_value())),
            Value::TimeSpan(t) => ValueOrRef::TimeSpan(t.get_value()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// Scenario: Equal timestamp instants have different offsets, directly or inside owned and borrowed maps and arrays.
    /// Guarantees: Storage distinguishes offsets and deduplicates equivalent wrappers, while query equality still compares instants.
    #[test]
    fn timestamp_storage_identity_preserves_offsets_and_query_equality() {
        let utc = DateTime::parse_from_rfc3339("2024-01-01T00:00:00.123456789Z").unwrap();
        let shifted = DateTime::parse_from_rfc3339("2024-01-01T01:00:00.123456789+01:00").unwrap();
        let location = QueryLocation::new_fake();
        for kind in ["datetime", "map", "array", "map_array"] {
            let wrap = |timestamp| {
                let value = ValueOrRef::DateTime(timestamp);
                match kind {
                    "datetime" => value,
                    "map" => ValueOrRef::Map([("timestamp".into(), value)].into()),
                    "array" => ValueOrRef::Array([value].into()),
                    "map_array" => ValueOrRef::Map(
                        [("timestamp".into(), ValueOrRef::Array([value].into()))].into(),
                    ),
                    _ => unreachable!(),
                }
            };
            let original = wrap(utc);
            let replacement = wrap(shifted);
            assert!(
                Value::are_values_equal(
                    &location,
                    &original.to_value(),
                    &replacement.to_value(),
                    false,
                )
                .unwrap(),
                "{kind}",
            );
            assert_ne!(original, replacement, "{kind}");
            let mut values = ValueOrRefSet::default();
            assert_eq!(values.insert_full(original.clone()), (0, true));
            assert_eq!(
                values.insert_full(ValueOrRef::from(original.to_value())),
                (0, false),
            );
            assert_eq!(values.insert_full(replacement), (1, true));
        }
    }

    /// Scenario: Equal regex patterns use different compiled options, directly or inside owned and borrowed maps and arrays.
    /// Guarantees: Storage distinguishes compiled objects and retains matching behavior while query equality still compares pattern text.
    #[test]
    fn regex_storage_identity_preserves_options_and_query_equality() {
        let sensitive = RegexValueOrRef::new_owned(Regex::new("^otel$").unwrap());
        let insensitive = RegexValueOrRef::new_owned(
            regex::RegexBuilder::new("^otel$")
                .case_insensitive(true)
                .build()
                .unwrap(),
        );
        assert!(!sensitive.get_value().is_match("OTEL"));
        assert!(insensitive.get_value().is_match("OTEL"));
        let location = QueryLocation::new_fake();
        for kind in ["regex", "map", "array", "map_array"] {
            let wrap = |regex| {
                let value = ValueOrRef::Regex(regex);
                match kind {
                    "regex" => value,
                    "map" => ValueOrRef::Map([("regex".into(), value)].into()),
                    "array" => ValueOrRef::Array([value].into()),
                    "map_array" => ValueOrRef::Map(
                        [("regex".into(), ValueOrRef::Array([value].into()))].into(),
                    ),
                    _ => unreachable!(),
                }
            };
            let original = wrap(sensitive.clone());
            let replacement = wrap(insensitive.clone());
            assert!(
                Value::are_values_equal(
                    &location,
                    &original.to_value(),
                    &replacement.to_value(),
                    false,
                )
                .unwrap(),
                "{kind}",
            );
            assert_ne!(original, replacement, "{kind}");
            let mut values = ValueOrRefSet::default();
            assert_eq!(values.insert_full(original.clone()), (0, true));
            assert_eq!(
                values.insert_full(ValueOrRef::from(original.to_value())),
                (0, false),
            );
            assert_eq!(values.insert_full(replacement), (1, true));
            assert_eq!(
                values.insert_full(wrap(RegexValueOrRef::new_owned(
                    sensitive.get_value().clone(),
                ))),
                (2, true),
            );
        }
    }

    /// Scenario: Missing parents or absent deletions are reached through shared maps and arrays.
    /// Guarantees: No-op writes preserve the original map allocation and do not evaluate unreachable selectors.
    #[test]
    fn scalar_path_updates_preserve_sharing_for_no_ops() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let original = ValueOrRef::Map(
            [(
                "parent".into(),
                ValueOrRef::Array([ValueOrRef::Map([].into())].into()),
            )]
            .into(),
        );
        let key = |value| ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref(value),
        };
        for (path, replacement) in [
            (vec![key("missing"), key("leaf")], ValueOrRef::Integer(7)),
            (vec![key("missing")], ValueOrRef::Null),
            (
                vec![
                    key("parent"),
                    ColumnarEngineSelectionPath::Index {
                        expression: &expression,
                        value: -1,
                    },
                    key("missing"),
                ],
                ValueOrRef::Null,
            ),
            (
                vec![
                    key("parent"),
                    ColumnarEngineSelectionPath::Index {
                        expression: &expression,
                        value: -1,
                    },
                    key("missing"),
                    ColumnarEngineSelectionPath::Dictionary {
                        expression: &expression,
                        value: Dictionary::new_null(DictionaryKeyType::Int8, 1),
                    },
                ],
                ValueOrRef::Integer(7),
            ),
        ] {
            let mut output = original.clone();
            output.with_value_and_path(&receiver, &path, replacement);
            assert_eq!(output, original);
            let (
                ValueOrRef::Map(MapValueOrRef::Owned(original)),
                ValueOrRef::Map(MapValueOrRef::Owned(output)),
            ) = (&original, &output)
            else {
                panic!("expected shared maps");
            };
            assert!(Rc::ptr_eq(original, output));
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: A uniquely owned map/array tree receives a nested write followed by a rejected dictionary accessor.
    /// Guarantees: Descent preserves parent and child storage, and rejected selectors restore every moved child.
    #[test]
    fn scalar_path_updates_preserve_unique_descendant_storage() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let mut source = ValueOrRef::Map(
            [(
                "child".into(),
                ValueOrRef::Array(
                    [ValueOrRef::Map(
                        [
                            ("leaf".into(), ValueOrRef::Integer(0)),
                            ("kept".into(), ValueOrRef::Boolean(true)),
                        ]
                        .into(),
                    )]
                    .into(),
                ),
            )]
            .into(),
        );
        let ValueOrRef::Map(MapValueOrRef::Owned(root)) = &source else {
            panic!("expected owned root");
        };
        let ValueOrRef::Array(ArrayValueOrRef::Owned(children)) = &root.get_values()["child"]
        else {
            panic!("expected owned array");
        };
        let ValueOrRef::Map(MapValueOrRef::Owned(child)) = &children.get_values()[0] else {
            panic!("expected owned child");
        };
        let root_pointer = Rc::as_ptr(root);
        let array_pointer = Rc::as_ptr(children);
        let child_pointer = Rc::as_ptr(child);
        let kept_pointer = std::ptr::from_ref(&child.get_values()["kept"]);
        for rejected in [false, true] {
            let mut path = vec![
                ColumnarEngineSelectionPath::Key {
                    expression: &expression,
                    value: StringValueOrRef::new_ref("child"),
                },
                ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: 0,
                },
            ];
            path.push(if rejected {
                ColumnarEngineSelectionPath::Dictionary {
                    expression: &expression,
                    value: Dictionary::new_null(DictionaryKeyType::Int8, 1),
                }
            } else {
                ColumnarEngineSelectionPath::Key {
                    expression: &expression,
                    value: StringValueOrRef::new_ref("leaf"),
                }
            });
            source.with_value_and_path(&receiver, &path, ValueOrRef::Integer(7));
            let ValueOrRef::Map(MapValueOrRef::Owned(root)) = &source else {
                panic!("expected owned root");
            };
            let ValueOrRef::Array(ArrayValueOrRef::Owned(children)) = &root.get_values()["child"]
            else {
                panic!("expected owned array");
            };
            let ValueOrRef::Map(MapValueOrRef::Owned(child)) = &children.get_values()[0] else {
                panic!("expected owned child");
            };
            assert_eq!(Rc::as_ptr(root), root_pointer);
            assert_eq!(Rc::as_ptr(children), array_pointer);
            assert_eq!(Rc::as_ptr(child), child_pointer);
            assert_eq!(
                std::ptr::from_ref(&child.get_values()["kept"]),
                kept_pointer
            );
            assert_eq!(child.get_values()["leaf"], ValueOrRef::Integer(7));
            assert_eq!(child.get_values()["kept"], ValueOrRef::Boolean(true));
        }
        let diagnostics = diagnostics.borrow();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(
            diagnostics[0].get_message(),
            "Cannot update a single value using a dictionary accessor",
        );
    }

    /// Scenario: Shared map and array leaves receive equal primitives, distinct float bits, or a new timestamp offset.
    /// Guarantees: Only identical primitive writes retain sharing; map nulls still delete keys and timestamp offsets are replaced.
    #[test]
    fn scalar_path_updates_skip_identical_primitive_writes() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let timestamp = DateTime::parse_from_rfc3339("2024-01-01T00:00:00Z").unwrap();
        let nan = f64::from_bits(0x7ff8_0000_0000_0001);
        for (source, replacement, unchanged) in [
            (ValueOrRef::Boolean(true), ValueOrRef::Boolean(true), true),
            (ValueOrRef::Integer(7), ValueOrRef::Integer(7), true),
            (ValueOrRef::Double(nan), ValueOrRef::Double(nan), true),
            (ValueOrRef::Double(0.0), ValueOrRef::Double(-0.0), false),
            (
                ValueOrRef::Double(nan),
                ValueOrRef::Double(f64::from_bits(0x7ff8_0000_0000_0002)),
                false,
            ),
            (
                ValueOrRef::DateTime(timestamp),
                ValueOrRef::DateTime(timestamp),
                true,
            ),
            (
                ValueOrRef::DateTime(timestamp),
                ValueOrRef::DateTime(
                    DateTime::parse_from_rfc3339("2024-01-01T01:00:00+01:00").unwrap(),
                ),
                false,
            ),
            (
                ValueOrRef::TimeSpan(TimeDelta::seconds(1)),
                ValueOrRef::TimeSpan(TimeDelta::seconds(1)),
                true,
            ),
            (ValueOrRef::Null, ValueOrRef::Null, true),
        ] {
            for map in [false, true] {
                let (original, path) = if map {
                    (
                        ValueOrRef::Map([("leaf".into(), source.clone())].into()),
                        ColumnarEngineSelectionPath::Key {
                            expression: &expression,
                            value: StringValueOrRef::new_ref("leaf"),
                        },
                    )
                } else {
                    (
                        ValueOrRef::Array([source.clone()].into()),
                        ColumnarEngineSelectionPath::Index {
                            expression: &expression,
                            value: 0,
                        },
                    )
                };
                let mut output = original.clone();
                output.with_value_and_path(&receiver, &[path], replacement.clone());
                let actual = match (&original, &output) {
                    (
                        ValueOrRef::Map(MapValueOrRef::Owned(original)),
                        ValueOrRef::Map(MapValueOrRef::Owned(output)),
                    ) => {
                        let deleted = matches!(replacement, ValueOrRef::Null);
                        assert_eq!(Rc::ptr_eq(original, output), unchanged && !deleted);
                        assert_eq!(output.get_values().contains_key("leaf"), !deleted);
                        output
                            .get_values()
                            .get("leaf")
                            .cloned()
                            .unwrap_or(ValueOrRef::Null)
                    }
                    (
                        ValueOrRef::Array(ArrayValueOrRef::Owned(original)),
                        ValueOrRef::Array(ArrayValueOrRef::Owned(output)),
                    ) => {
                        assert_eq!(Rc::ptr_eq(original, output), unchanged);
                        output.get_values()[0].clone()
                    }
                    _ => panic!("expected matching owned containers"),
                };
                assert_eq!(actual, replacement);
                if let (ValueOrRef::DateTime(actual), ValueOrRef::DateTime(expected)) =
                    (&actual, &replacement)
                {
                    assert_eq!(actual.offset(), expected.offset());
                }
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Shared map and array parents are assigned their identical Rc-backed map or array child.
    /// Guarantees: Identity no-ops retain the original parent allocation while distinct replacement containers still update the child.
    #[test]
    fn scalar_path_updates_skip_identical_container_writes() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        for child_is_map in [false, true] {
            let make_child = |value| {
                if child_is_map {
                    ValueOrRef::Map([("x".into(), ValueOrRef::Integer(value))].into())
                } else {
                    ValueOrRef::Array([ValueOrRef::Integer(value)].into())
                }
            };
            let child = make_child(0);
            for parent_is_map in [false, true] {
                let (original, path) = if parent_is_map {
                    (
                        ValueOrRef::Map([("leaf".into(), child.clone())].into()),
                        ColumnarEngineSelectionPath::Key {
                            expression: &expression,
                            value: StringValueOrRef::new_ref("leaf"),
                        },
                    )
                } else {
                    (
                        ValueOrRef::Array([child.clone()].into()),
                        ColumnarEngineSelectionPath::Index {
                            expression: &expression,
                            value: 0,
                        },
                    )
                };
                let mut output = original.clone();
                output.with_value_and_path(&receiver, std::slice::from_ref(&path), child.clone());
                match (&original, &output) {
                    (
                        ValueOrRef::Map(MapValueOrRef::Owned(original)),
                        ValueOrRef::Map(MapValueOrRef::Owned(output)),
                    ) => assert!(Rc::ptr_eq(original, output)),
                    (
                        ValueOrRef::Array(ArrayValueOrRef::Owned(original)),
                        ValueOrRef::Array(ArrayValueOrRef::Owned(output)),
                    ) => assert!(Rc::ptr_eq(original, output)),
                    _ => panic!("expected matching owned containers"),
                }
                assert_eq!(output, original);
                let replacement = make_child(7);
                output.with_value_and_path(&receiver, &[path], replacement.clone());
                let actual = match output {
                    ValueOrRef::Map(MapValueOrRef::Owned(map)) => map.get_values()["leaf"].clone(),
                    ValueOrRef::Array(ArrayValueOrRef::Owned(array)) => {
                        array.get_values()[0].clone()
                    }
                    _ => panic!("expected owned parent"),
                };
                assert_eq!(actual, replacement);
                let unchanged = match original {
                    ValueOrRef::Map(MapValueOrRef::Owned(map)) => map.get_values()["leaf"].clone(),
                    ValueOrRef::Array(ArrayValueOrRef::Owned(array)) => {
                        array.get_values()[0].clone()
                    }
                    _ => panic!("expected owned parent"),
                };
                assert_eq!(unchanged, child);
            }
        }
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Scalar updates use map and array accessors on values of the wrong type.
    /// Guarantees: The source remains unchanged and warnings describe the source type, not the replacement type.
    #[test]
    fn scalar_path_updates_report_source_types() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        for (path, message) in [
            (
                ColumnarEngineSelectionPath::Key {
                    expression: &expression,
                    value: StringValueOrRef::new_ref("x"),
                },
                "Could not search for map key 'x' specified in accessor expression because current node is a 'Boolean' value",
            ),
            (
                ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: 0,
                },
                "Could not search for array index '0' specified in accessor expression because current node is a 'Boolean' value",
            ),
        ] {
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let mut source = ValueOrRef::Boolean(true);
            source.with_value_and_path(&receiver, &[path], ValueOrRef::Integer(7));
            assert_eq!(source, ValueOrRef::Boolean(true));
            let diagnostics = diagnostics.borrow();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].get_message(), message);
            assert!(std::ptr::addr_eq(
                diagnostics[0].get_expression(),
                &expression as &dyn Expression,
            ));
        }
    }

    /// Scenario: A dictionary accessor targets a single value at the root or inside a map or array.
    /// Guarantees: Unsupported row-dependent writes warn without panicking or changing any source value.
    #[test]
    fn scalar_path_updates_reject_dictionary_accessors() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        for source in [
            ValueOrRef::Integer(0),
            ValueOrRef::Map([("x".into(), ValueOrRef::Integer(0))].into()),
            ValueOrRef::Array([ValueOrRef::Integer(0)].into()),
        ] {
            let diagnostics = RefCell::new(vec![]);
            let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
                ColumnarEngineDiagnosticLevel::Warn,
                &diagnostics,
            );
            let mut path = match &source {
                ValueOrRef::Map(_) => vec![ColumnarEngineSelectionPath::Key {
                    expression: &expression,
                    value: StringValueOrRef::new_ref("x"),
                }],
                ValueOrRef::Array(_) => vec![ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: 0,
                }],
                _ => vec![],
            };
            path.push(ColumnarEngineSelectionPath::Dictionary {
                expression: &expression,
                value: Dictionary::new_scalar(DictionaryKeyType::Int8, 2, ValueOrRef::Integer(0)),
            });
            let mut output = source.clone();
            output.with_value_and_path(&receiver, &path, ValueOrRef::Integer(7));
            assert_eq!(output, source);
            let diagnostics = diagnostics.borrow();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(
                diagnostics[0].get_message(),
                "Cannot update a single value using a dictionary accessor",
            );
        }
    }

    /// Scenario: Scalar writes traverse maps and arrays, including null replacements and negative or invalid indexes.
    /// Guarantees: Nested writes preserve neighboring values, map nulls remove keys, and invalid paths leave the source unchanged.
    #[test]
    fn scalar_path_updates_preserve_nested_write_semantics() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let original = ValueOrRef::Map(
            [(
                "x".into(),
                ValueOrRef::Array([ValueOrRef::Integer(1), ValueOrRef::Integer(2)].into()),
            )]
            .into(),
        );
        let mut output = original.clone();
        let key = ColumnarEngineSelectionPath::Key {
            expression: &expression,
            value: StringValueOrRef::new_ref("x"),
        };
        let index = ColumnarEngineSelectionPath::Index {
            expression: &expression,
            value: -1,
        };
        output.with_value_and_path(&receiver, &[key, index], ValueOrRef::Null);
        assert_eq!(
            output,
            ValueOrRef::Map(
                [(
                    "x".into(),
                    ValueOrRef::Array([ValueOrRef::Integer(1), ValueOrRef::Null].into()),
                )]
                .into(),
            ),
        );
        output.with_value_and_path(
            &receiver,
            &[ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("x"),
            }],
            ValueOrRef::Null,
        );
        assert_eq!(output, ValueOrRef::Map([].into()));
        for index in [i64::MIN, 2] {
            let mut output = ValueOrRef::Array([original.clone()].into());
            let unchanged = output.clone();
            output.with_value_and_path(
                &receiver,
                &[ColumnarEngineSelectionPath::Index {
                    expression: &expression,
                    value: index,
                }],
                ValueOrRef::Integer(7),
            );
            assert_eq!(output, unchanged);
        }
        assert_eq!(diagnostics.borrow().len(), 2);
    }

    /// Scenario: Writes target an absent leaf inside an existing map or a leaf below a missing parent.
    /// Guarantees: Leaf insertion and deletion preserve siblings, while absent intermediate maps are never implicitly created.
    #[test]
    fn scalar_path_updates_distinguish_missing_map_selectors() {
        let expression = NullScalarExpression::new(QueryLocation::new_fake());
        let diagnostics = RefCell::new(vec![]);
        let receiver = ColumnarEngineDiagnosticReceiverImpl::new(
            ColumnarEngineDiagnosticLevel::Warn,
            &diagnostics,
        );
        let original = ValueOrRef::Map(
            [
                (
                    "parent".into(),
                    ValueOrRef::Map([("kept".into(), ValueOrRef::Integer(1))].into()),
                ),
                ("sibling".into(), ValueOrRef::Integer(2)),
            ]
            .into(),
        );
        let path = [
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("parent"),
            },
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("leaf"),
            },
        ];
        let mut output = original.clone();
        output.with_value_and_path(&receiver, &path, ValueOrRef::Integer(7));
        assert_eq!(
            output,
            ValueOrRef::Map(
                [
                    (
                        "parent".into(),
                        ValueOrRef::Map(
                            [
                                ("kept".into(), ValueOrRef::Integer(1)),
                                ("leaf".into(), ValueOrRef::Integer(7)),
                            ]
                            .into(),
                        ),
                    ),
                    ("sibling".into(), ValueOrRef::Integer(2)),
                ]
                .into(),
            ),
        );
        output.with_value_and_path(&receiver, &path, ValueOrRef::Null);
        assert_eq!(output, original);
        let missing_parent_path = [
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("missing"),
            },
            ColumnarEngineSelectionPath::Key {
                expression: &expression,
                value: StringValueOrRef::new_ref("leaf"),
            },
        ];
        output.with_value_and_path(&receiver, &missing_parent_path, ValueOrRef::Integer(7));
        assert_eq!(output, original);
        assert!(diagnostics.borrow().is_empty());
    }

    /// Scenario: Integer conversion is requested from native integers, convertible strings, invalid strings, and Null.
    /// Guarantees: Successful conversions respect the destination range and failed conversions return None.
    #[test]
    fn integer_conversion_handles_types_and_ranges() {
        assert_eq!(ValueOrRef::Integer(255).to_int::<u8>(), Some(255));
        assert_eq!(ValueOrRef::Integer(256).to_int::<u8>(), None);
        assert_eq!(
            ValueOrRef::String(StringValueOrRef::new_ref("-12")).to_int::<i16>(),
            Some(-12)
        );
        assert_eq!(
            ValueOrRef::String(StringValueOrRef::new_ref("not-a-number")).to_int::<i64>(),
            None
        );
        assert_eq!(ValueOrRef::Null.to_int::<i64>(), None);
    }

    /// Scenario: Floating-point values include NaNs with identical bits and positive and negative zero.
    /// Guarantees: Equality follows the exact bit representation used by hashing.
    #[test]
    fn double_equality_uses_exact_bits() {
        let nan_bits = 0x7ff8_0000_0000_0001;
        assert_eq!(
            ValueOrRef::Double(f64::from_bits(nan_bits)),
            ValueOrRef::Double(f64::from_bits(nan_bits))
        );
        assert_ne!(ValueOrRef::Double(0.0), ValueOrRef::Double(-0.0));
    }

    /// Scenario: A compiled regex object is alternately borrowed and retained by a shared owned reference.
    /// Guarantees: Both forms deduplicate to one stored value and preserve the Regex value type through AsValue.
    #[test]
    fn regex_references_and_owned_values_are_equivalent() {
        let regex = Rc::new(Regex::new("^otel$").unwrap());
        let borrowed = ValueOrRef::Regex(RegexValueOrRef::new_ref(&regex));
        let owned = ValueOrRef::Regex(RegexValueOrRef::Owned(regex.clone()));

        assert_eq!(borrowed, owned);
        assert_eq!(borrowed.get_value_type(), ValueType::Regex);
        assert_eq!(borrowed.to_value().convert_to_string().as_ref(), "^otel$");
        let mut values = ValueOrRefSet::default();
        assert_eq!(values.insert_full(borrowed), (0, true));
        assert_eq!(values.insert_full(owned.clone()), (0, false));
        assert_eq!(values.insert_full(owned), (0, false));
    }
}
