// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::common::exec_err;
use datafusion::error::{DataFusionError, Result};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::{
    ColumnarValue, Documentation, Expr, Operator, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl,
    Signature, Volatility,
};
use datafusion::scalar::ScalarValue;

use crate::pipeline::filter::compare::compare;

/// Scalar UDF for invoking [`compare`].
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct CompareFunc {
    operator: Operator,
    case_sensitive: bool,
    signature: Signature,
}

impl CompareFunc {
    pub fn new(operator: Operator, case_sensitive: bool) -> Self {
        Self {
            operator,
            case_sensitive,
            signature: Signature::any(2, Volatility::Immutable),
        }
    }

    /// return an [`Expr`] that invokes this function on the given args
    pub fn new_expr(left: Expr, operator: Operator, right: Expr, case_sensitive: bool) -> Expr {
        Expr::ScalarFunction(ScalarFunction::new_udf(
            Arc::new(ScalarUDF::new_from_shared_impl(Arc::new(CompareFunc::new(
                operator,
                case_sensitive,
            )))),
            vec![left, right],
        ))
    }
}

impl ScalarUDFImpl for CompareFunc {
    fn name(&self) -> &str {
        "compare"
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _: &[DataType]) -> Result<DataType> {
        Ok(DataType::Boolean)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> Result<ColumnarValue> {
        if args.args.len() != 2 {
            return exec_err!(
                "invalid number of args. received {} expected 2",
                args.args.len()
            );
        }

        let is_scalar = matches!(args.args[0], ColumnarValue::Scalar(_))
            && matches!(args.args[1], ColumnarValue::Scalar(_));
        let result = compare(
            &args.args[0],
            self.operator,
            &args.args[1],
            self.case_sensitive,
        )
        .map_err(|e| DataFusionError::Execution(e.to_string()))?;

        if is_scalar {
            let result = ScalarValue::try_from_array(&result, 0)
                .map_err(|e| DataFusionError::Execution(e.to_string()))?;
            Ok(ColumnarValue::Scalar(result))
        } else {
            Ok(ColumnarValue::Array(Arc::new(result)))
        }
    }

    fn documentation(&self) -> Option<&Documentation> {
        None
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use arrow::array::{BooleanArray, StringArray};
    use datafusion::common::ScalarValue;
    use datafusion::common::config::ConfigOptions;
    use datafusion::logical_expr::Operator;

    /// Scenario: both arguments are scalars - the result should be a scalar, not a one-element array
    /// Guarantees: this prevents length mismatch errors when combining scalar comparisons with
    /// other filters in multi-row batches
    #[test]
    fn test_compare_udf_scalar_scalar() {
        let udf = CompareFunc::new(Operator::Eq, true);
        let arg_fields = vec![
            arrow::datatypes::Field::new("a", DataType::Utf8, true).into(),
            arrow::datatypes::Field::new("a", DataType::Utf8, true).into(),
        ];

        let left = ColumnarValue::Scalar(ScalarValue::Utf8(Some("hello".to_string())));
        let right = ColumnarValue::Scalar(ScalarValue::Utf8(Some("hello".to_string())));

        let args = ScalarFunctionArgs {
            args: vec![left, right],
            arg_fields,
            number_rows: 1,
            return_field: arrow::datatypes::Field::new("f", DataType::Boolean, true).into(),
            config_options: Arc::new(ConfigOptions::default()),
        };

        let result = udf.invoke_with_args(args).unwrap();

        // Verify the result is a scalar, not an array
        match result {
            ColumnarValue::Scalar(scalar) => {
                assert_eq!(scalar, ScalarValue::Boolean(Some(true)));
            }
            ColumnarValue::Array(arr) => {
                panic!("expected scalar result, got array: {:?}", arr);
            }
        }
    }

    /// Scenario: one argument is a scalar and the other is an array - result should be an array
    /// Guarantees: array inputs still produce array outputs as expected
    #[test]
    fn test_compare_udf_scalar_array() {
        let udf = CompareFunc::new(Operator::Eq, true);
        let arg_fields = vec![
            arrow::datatypes::Field::new("a", DataType::Utf8, true).into(),
            arrow::datatypes::Field::new("a", DataType::Utf8, true).into(),
        ];

        let left = ColumnarValue::Scalar(ScalarValue::Utf8(Some("hello".to_string())));
        let right = ColumnarValue::Array(Arc::new(StringArray::from(vec!["hello", "world"])));

        let args = ScalarFunctionArgs {
            args: vec![left, right],
            arg_fields,
            number_rows: 2,
            return_field: arrow::datatypes::Field::new("f", DataType::Boolean, true).into(),
            config_options: Arc::new(ConfigOptions::default()),
        };

        let result = udf.invoke_with_args(args).unwrap();

        // Verify the result is an array with the correct values
        match result {
            ColumnarValue::Array(arr) => {
                let bool_arr = arr.as_any().downcast_ref::<BooleanArray>().unwrap();
                assert_eq!(
                    bool_arr.into_iter().collect::<Vec<_>>(),
                    vec![Some(true), Some(false)]
                );
            }
            ColumnarValue::Scalar(_) => {
                panic!("expected array result, got scalar");
            }
        }
    }

    /// Scenario: scalar-scalar comparison combined with array comparison in a multi-row batch
    /// Guarantees: reproduces issue #5001 - the compare UDF must return a scalar when both
    /// inputs are scalar, otherwise the length mismatch causes filter evaluation to fail
    /// on multi-row batches
    #[tokio::test]
    async fn test_compare_udf_scalar_scalar_in_multirow_filter() {
        use crate::pipeline::test::exec_logs_pipeline;
        use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::{LogRecord, LogsData};
        use otel_arrow_dfe_query_engine_languages::opl::parser::OplParser;

        let log_records = vec![
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("2")
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("2")
                .finish(),
        ];

        let logs_data = LogsData {
            resource_logs: vec![
                otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::ResourceLogs {
                    scope_logs: vec![
                        otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::ScopeLogs {
                            log_records,
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                },
            ],
        };

        // this query exercises scalar-scalar comparison (contains((now() as String), "t") ==
        // contains(replace(...), "y")) combined with array comparison (event_name == "2") via or.
        // Before the fix, the scalar-scalar compare returned a 1-element array, causing a length
        // mismatch when combined with the 2-element array result from event_name == "2".
        let query = r#"logs | where contains((now() as String), "t") == contains(replace(now() as String, "baz", "z"), "y") or event_name == "2""#;

        let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;
        assert_eq!(result.resource_logs[0].scope_logs[0].log_records.len(), 2);
    }
}
