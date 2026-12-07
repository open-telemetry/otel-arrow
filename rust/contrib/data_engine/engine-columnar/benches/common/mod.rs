// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

#![allow(dead_code)]

use std::cell::RefCell;

use ahash::AHashMap;
use arrow::array::{BooleanArray, Int32Array, Int64Array, TimestampSecondArray, UInt64Array};
use otel_arrow_contrib_data_engine_expressions::{
    ExpressionError, PipelineExpression, QueryLocation, ScalarExpression, SourceScalarExpression,
    StaticScalarExpression, StringScalarExpression, ValueAccessor,
};

use crate::{
    dictionary_transform::BooleanArrayOrValue, execution_context::ExecutionContext,
    resolved_value::ResolvedSingleOrDictionaryValue, test_helpers::TestRecords, *,
};

pub const ROWS: usize = 65_536;
pub const SLICE_ROWS: usize = 64;

#[derive(Default)]
pub struct BenchmarkContext<'pipeline> {
    pipeline: PipelineExpression,
    global_variables: RefCell<AHashMap<Box<str>, ResolvedSingleOrDictionaryValue<'pipeline>>>,
    diagnostics: RefCell<Vec<ColumnarEngineDiagnostic<'pipeline>>>,
}

impl<'pipeline> BenchmarkContext<'pipeline> {
    pub fn context(
        &'pipeline self,
        diagnostic_level: ColumnarEngineDiagnosticLevel,
        records: TestRecords<'pipeline>,
    ) -> ExecutionContext<'pipeline, 'pipeline, TestRecords<'pipeline>> {
        ExecutionContext::new(
            diagnostic_level,
            &self.diagnostics,
            &self.pipeline,
            &self.global_variables,
            Some(records),
        )
    }

    pub fn assert_diagnostics(&self, expected: &[String]) {
        assert_diagnostics(&self.diagnostics, expected);
    }

    pub fn clear_diagnostics(&self) {
        self.diagnostics.borrow_mut().clear();
    }
}

pub fn source(name: &str) -> ScalarExpression {
    ScalarExpression::Source(SourceScalarExpression::new(
        QueryLocation::new_fake(),
        ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
            StaticScalarExpression::String(StringScalarExpression::new(
                QueryLocation::new_fake(),
                name,
            )),
        )]),
    ))
}

pub fn assert_logical_output(
    actual: resolved_value::ResolvedLogicalValue,
    expected: &[Option<bool>],
) {
    match actual {
        resolved_value::ResolvedLogicalValue::Single(value) => {
            assert!(expected.iter().all(|expected| *expected == value));
        }
        resolved_value::ResolvedLogicalValue::Array { values, .. } => {
            assert_eq!(values.iter().collect::<Vec<_>>(), expected);
        }
    }
}

pub struct ValuesCase {
    pub name: &'static str,
    pub values: DictionaryValueArray<'static>,
}

pub struct DictionaryCase {
    pub name: &'static str,
    pub dictionary: Dictionary<'static>,
    pub threshold: i64,
    pub reject_null: bool,
}

pub fn integers(length: usize) -> DictionaryValueArray<'static> {
    DictionaryValueArray::from(&Int64Array::from(
        (0..length)
            .map(|index| i64::try_from(index).expect("fixture index fits i64"))
            .collect::<Vec<_>>(),
    ))
}

pub fn unsigned(length: usize, failure_stride: usize) -> DictionaryValueArray<'static> {
    DictionaryValueArray::from(&UInt64Array::from(
        (0..length)
            .map(|index| {
                if failure_stride != 0 && index % failure_stride == 0 {
                    u64::MAX
                } else {
                    u64::try_from(index).expect("fixture index fits u64")
                }
            })
            .collect::<Vec<_>>(),
    ))
}

pub fn timestamps(length: usize, failure_stride: usize) -> DictionaryValueArray<'static> {
    DictionaryValueArray::from(&TimestampSecondArray::from(
        (0..length)
            .map(|index| {
                if failure_stride != 0 && index % failure_stride == 0 {
                    i64::MAX
                } else {
                    i64::try_from(index).expect("fixture index fits i64")
                }
            })
            .collect::<Vec<_>>(),
    ))
}

pub fn indexed(
    rows: usize,
    values: DictionaryValueArray<'static>,
    referenced: usize,
    null_stride: usize,
) -> Dictionary<'static> {
    assert!(referenced > 0 && referenced <= values.len());
    let keys = Int32Array::from(
        (0..rows)
            .map(|row| {
                if null_stride != 0 && (row + 1) % null_stride == 0 {
                    None
                } else {
                    Some(i32::try_from(row % referenced).expect("fixture key fits i32"))
                }
            })
            .collect::<Vec<_>>(),
    );
    Dictionary::new(keys.into(), values).expect("valid indexed fixture")
}

pub fn implicit(rows: usize, values: DictionaryValueArray<'static>) -> Dictionary<'static> {
    Dictionary::new(
        DictionaryKeyArray::new_unique_values(DictionaryKeyType::Int32, rows),
        values,
    )
    .expect("valid implicit fixture")
}

pub fn values_cases() -> Vec<ValuesCase> {
    let mut cases = Vec::new();
    for (name, length) in [
        ("arrow_empty", 0),
        ("arrow_tiny", 2),
        ("arrow_small", SLICE_ROWS),
        ("arrow_word_boundary", SLICE_ROWS + 1),
        ("arrow_non_null", ROWS),
    ] {
        cases.push(ValuesCase {
            name,
            values: integers(length),
        });
    }
    for (name, stride) in [
        ("arrow_quarter_negative", 4),
        ("arrow_half_negative", 2),
        ("arrow_all_negative", 1),
        ("arrow_late_negative", ROWS),
    ] {
        let values = (0..ROWS)
            .map(|index| {
                if (index + 1) % stride == 0 {
                    -1
                } else {
                    i64::try_from(index).expect("fixture index fits i64")
                }
            })
            .collect::<Vec<_>>();
        cases.push(ValuesCase {
            name,
            values: DictionaryValueArray::from(&Int64Array::from(values)),
        });
    }
    cases.push(ValuesCase {
        name: "arrow_null_inputs",
        values: DictionaryValueArray::from(&Int64Array::from(
            (0..ROWS)
                .map(|index| {
                    (index % 4 != 0).then(|| i64::try_from(index).expect("fixture index fits i64"))
                })
                .collect::<Vec<_>>(),
        )),
    });
    for (name, last_value) in [("arrow_late_duplicate", Some(0)), ("arrow_late_null", None)] {
        cases.push(ValuesCase {
            name,
            values: DictionaryValueArray::from(&Int64Array::from(
                (0..ROWS)
                    .map(|index| {
                        if index == ROWS - 1 {
                            last_value
                        } else {
                            Some(i64::try_from(index).expect("fixture index fits i64"))
                        }
                    })
                    .collect::<Vec<_>>(),
            )),
        });
    }
    cases.push(ValuesCase {
        name: "owned_quarter_negative",
        values: (0..ROWS)
            .map(|index| {
                ValueOrRef::Integer(if index % 4 == 0 {
                    -1
                } else {
                    i64::try_from(index).expect("fixture index fits i64")
                })
            })
            .collect::<Vec<_>>()
            .into(),
    });
    cases.push(ValuesCase {
        name: "boolean_identity",
        values: DictionaryValueArray::Boolean,
    });
    for (name, stride) in [
        ("uint_no_failures", 0),
        ("uint_rare_failures", 4096),
        ("uint_half_failures", 2),
        ("uint_all_failures", 1),
    ] {
        cases.push(ValuesCase {
            name,
            values: unsigned(ROWS, stride),
        });
    }
    for (name, stride) in [
        ("timestamp_no_failures", 0),
        ("timestamp_rare_failures", 4096),
        ("timestamp_all_failures", 1),
    ] {
        cases.push(ValuesCase {
            name,
            values: timestamps(ROWS, stride),
        });
    }
    cases
}

pub fn dictionary_cases() -> Vec<DictionaryCase> {
    let mut cases = Vec::new();
    for (name, rows, stored, referenced, null_stride, threshold) in [
        ("dense_repeated", ROWS, 16, 16, 0, 8),
        ("uniform_subset", ROWS, 16, 1, 0, 32),
        ("high_cardinality", ROWS, ROWS, ROWS, 0, 32_768),
        ("sparse_retained", SLICE_ROWS, ROWS, 16, 0, 8),
        ("nullable_keys", ROWS, 16, 16, 4, 8),
        ("all_null_keys", ROWS, ROWS, 16, 1, 8),
        ("empty_retained", 0, ROWS, 16, 0, 8),
    ] {
        cases.push(DictionaryCase {
            name,
            dictionary: indexed(rows, integers(stored), referenced, null_stride),
            threshold,
            reject_null: false,
        });
    }
    for (name, rows, threshold) in [
        ("implicit_full", ROWS, 32_768),
        ("implicit_prefix", SLICE_ROWS, 32),
        ("implicit_empty", 0, 8),
    ] {
        cases.push(DictionaryCase {
            name,
            dictionary: implicit(rows, integers(ROWS)),
            threshold,
            reject_null: false,
        });
    }
    cases.push(DictionaryCase {
        name: "single_key",
        dictionary: Dictionary::new(
            DictionaryKeyArray::SingleValue {
                data_type: DictionaryKeyType::Int32,
                length: ROWS,
                value_index: Some(0),
            },
            integers(ROWS),
        )
        .expect("valid single-key fixture"),
        threshold: 8,
        reject_null: false,
    });
    for (name, null_stride) in [("boolean_identity", 0), ("boolean_nullable", 4)] {
        cases.push(DictionaryCase {
            name,
            dictionary: Dictionary::new_boolean(
                DictionaryKeyType::Int8,
                BooleanArray::from(
                    (0..ROWS)
                        .map(|row| {
                            (null_stride == 0 || (row + 1) % null_stride != 0)
                                .then_some(row % 2 != 0)
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            threshold: 0,
            reject_null: false,
        });
    }
    cases
}

pub fn boolean_transform(value: &ValueOrRef<'_>) -> Option<bool> {
    match value {
        ValueOrRef::Integer(value) if *value >= 0 => Some(value & 1 == 0),
        ValueOrRef::Integer(_) => None,
        ValueOrRef::DateTime(value) => Some(value.timestamp() & 1 == 0),
        ValueOrRef::Boolean(value) => Some(*value),
        ValueOrRef::Null => Some(true),
        other => panic!("unexpected numeric fixture: {other:?}"),
    }
}

pub fn deduplicate<'a>(value: &ValueOrRef<'a>) -> ValueOrRef<'a> {
    match value {
        ValueOrRef::Integer(value) if *value >= 0 => ValueOrRef::Integer(value % 16),
        ValueOrRef::Null => ValueOrRef::Integer(0),
        other => other.clone(),
    }
}

pub fn compare_number(value: &ValueOrRef<'_>, threshold: i64) -> bool {
    match value {
        ValueOrRef::Integer(value) => *value >= threshold,
        ValueOrRef::DateTime(value) => value.timestamp() >= threshold,
        ValueOrRef::Boolean(value) => *value,
        ValueOrRef::Null => false,
        other => panic!("unexpected numeric fixture: {other:?}"),
    }
}

#[derive(Default)]
pub struct ExpectedWarnings {
    integers: usize,
    timestamps: usize,
    messages: Vec<String>,
}

impl ExpectedWarnings {
    pub fn convert<'a>(
        &mut self,
        value: Result<ValueOrRef<'a>, DictionaryValueError>,
    ) -> ValueOrRef<'a> {
        match value {
            Ok(value) => value,
            Err(DictionaryValueError::IntegerConversionFailure { .. }) => {
                self.integers += 1;
                ValueOrRef::Null
            }
            Err(DictionaryValueError::TimestampConversionFailure { .. }) => {
                self.timestamps += 1;
                ValueOrRef::Null
            }
            Err(error) => panic!("unexpected fixture conversion: {error}"),
        }
    }

    pub fn compare(&mut self, value: Result<bool, ExpressionError>) -> bool {
        match value {
            Ok(value) => value,
            Err(error) => {
                self.messages.push(error.into_parts().1);
                false
            }
        }
    }

    pub fn finish(mut self) -> Vec<String> {
        for (count, source, target) in [
            (self.integers, "UInt64", "Integer"),
            (self.timestamps, "Timestamp", "DateTime"),
        ] {
            if count > 0 {
                self.messages.push(format!(
                    "Encountered {count} {source} value(s) which could not be converted into '{target}'"
                ));
            }
        }
        self.messages
    }
}

pub fn expected_comparison(
    dictionary: &Dictionary<'_>,
    compare: impl Fn(&ValueOrRef<'_>) -> Result<bool, ExpressionError>,
) -> (Vec<Option<bool>>, Vec<String>) {
    let mut referenced = vec![false; dictionary.values().len()];
    let mut has_null = false;
    for row in 0..dictionary.len() {
        if let Some(index) = dictionary.get_value_index(row) {
            referenced[index] = true;
        } else {
            has_null = true;
        }
    }
    let mut warnings = ExpectedWarnings::default();
    let mut results = vec![false; referenced.len()];
    for (index, used) in referenced.into_iter().enumerate() {
        if used {
            let value = warnings.convert(dictionary.values().get_value_at(index));
            results[index] = warnings.compare(compare(&value));
        }
    }
    let null = has_null && warnings.compare(compare(&ValueOrRef::Null));
    let expected = (0..dictionary.len())
        .map(|row| {
            Some(
                dictionary
                    .get_value_index(row)
                    .map_or(null, |index| results[index]),
            )
        })
        .collect();
    (expected, warnings.finish())
}

pub fn assert_boolean_output(output: BooleanArrayOrValue, expected: &[Option<bool>]) {
    match output {
        BooleanArrayOrValue::Value(value) => {
            assert!(
                !expected.is_empty(),
                "empty comparisons must return an array"
            );
            assert!(expected.iter().all(|expected| *expected == Some(value)));
        }
        BooleanArrayOrValue::Array(values) => {
            assert_eq!(values.iter().collect::<Vec<_>>(), expected);
        }
    }
}

pub fn assert_diagnostics(
    diagnostics: &RefCell<Vec<ColumnarEngineDiagnostic<'_>>>,
    expected: &[String],
) {
    let mut diagnostics = diagnostics.borrow_mut();
    assert!(
        diagnostics
            .iter()
            .all(|value| { value.get_diagnostic_level() == ColumnarEngineDiagnosticLevel::Warn })
    );
    let mut actual = diagnostics
        .iter()
        .map(|value| value.get_message().to_owned())
        .collect::<Vec<_>>();
    let mut expected = expected.to_vec();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected);
    diagnostics.clear();
}
