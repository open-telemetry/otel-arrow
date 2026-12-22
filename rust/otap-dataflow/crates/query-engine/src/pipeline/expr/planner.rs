// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Planner that converts AST expressions (`ScalarExpression` and `LogicalExpression`)
//! into `ScopedExpr` execution trees.

use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;

use arrow::datatypes::DataType;
use datafusion::functions::core::coalesce::CoalesceFunc;
use datafusion::functions::core::expr_ext::FieldAccessor;
use datafusion::functions::string::{concat, concat_ws, replace};
use datafusion::logical_expr::expr::ScalarFunction;
use datafusion::logical_expr::simplify::{ExprSimplifyResult, SimplifyContext};
use datafusion::logical_expr::{BinaryExpr, Expr, Operator, ScalarUDF, col, lit, not};
use datafusion::logical_expr::{ScalarUDFImpl, cast};
use datafusion::scalar::ScalarValue;
use otel_arrow_contrib_data_engine_expressions::{
    BinaryMathematicalScalarExpression, BooleanValue, CaptureTextScalarExpression,
    CoalesceScalarExpression, CollectionScalarExpression, CombineScalarExpression,
    ConvertScalarExpression, DateTimeValue, DoubleValue, Expression, IntegerValue,
    InvokeFunctionArgument, InvokeFunctionScalarExpression, JoinTextScalarExpression,
    LogicalExpression, MathScalarExpression, PipelineFunction, PipelineFunctionImplementation,
    ReplaceTextScalarExpression, ScalarExpression, StaticScalarExpression, StringScalarExpression,
    StringValue, TextScalarExpression, ValueType,
};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_engine::pdata_context::NodeBindings;
use otel_arrow_dfe_pdata::otlp::metrics::MetricType;
use otel_arrow_dfe_pdata::schema::{UTC_TIME_ZONE, consts};
use regex::Regex;

use crate::error::{Error, Result};
use crate::pipeline::expr::batch::SignalTypePredicate;
use crate::pipeline::expr::join::is_one_to_many;
use crate::pipeline::expr::planner::func::{
    BatchEvalFuncDef, DataFusionFunctionDef, FunctionDefinition,
};
use crate::pipeline::expr::types::{
    ExprLogicalType, attribute_field_type, cast_expr, coerce_arithmetic, data_point_field_type,
    nested_struct_field_type, root_field_type,
};
use crate::pipeline::expr::{
    ChildRecordKind, ChildrenAlignment, DataScope, LeafEval, RecordScope, RootParentStruct,
    ScopedExpr, ShortCircuitStrategy, VALUE_COLUMN_NAME, arg_column_name,
};
use crate::pipeline::functions::compare::CompareFunc;
use crate::pipeline::functions::expr_fn::contains;
use crate::pipeline::functions::is_type::IsTypeFunc;
use crate::pipeline::functions::regex_match::RegexMatchFunc;
use crate::pipeline::functions::{arity_range, regexp_substr, substring};
use crate::pipeline::planner::{AttributesIdentifier, ColumnAccessor, RecordType};
use crate::pipeline::project::{Projection, ProjectionOptions};

pub(crate) mod func;

/// Planner that converts AST expressions into `ScopedExpr` execution trees.
pub(crate) struct ExprPlanner<'a> {
    /// Whether attribute key matching should be case-sensitive. Defaults to `true`.
    /// When `false`, attribute key filtering uses case-insensitive comparison.
    attr_key_case_sensitive: bool,

    /// Which type within the OTel data-model hierarchy should be treated as the root record
    /// the expression that is being planned.
    record_type: RecordType,

    /// Context bindings associated the the DFE component instance that will evaluate the
    /// query-engine pipeline containing the expression being planned.
    node_bindings: &'a NodeBindings,
}

/// Intermediate planning result that carries type information alongside the `ScopedExpr`
pub(crate) struct PlannedOp {
    pub expr: ScopedExpr,
    pub expr_type: ExprLogicalType,
    pub requires_dict_downcast: bool,
}

impl<'a> ExprPlanner<'a> {
    /// Creates a new `ExprPlanner`
    pub fn new(
        attr_key_case_sensitive: bool,
        record_type: RecordType,
        node_bindings: &'a NodeBindings,
    ) -> Self {
        Self {
            attr_key_case_sensitive,
            record_type,
            node_bindings,
        }
    }

    /// Return the scope of the record for which the expression is being planned.
    ///
    /// e.g. if this expression is being planned to evaluate on logs, metrics, spans
    /// this should return Root. If it is being planned to evaluate on data points, it
    /// should return the record scope identifying this data.
    fn record_scope(&self) -> RecordScope {
        match &self.record_type {
            RecordType::DataPoint(_) => RecordScope::Child(ChildRecordKind::DataPoint),
            // In attributes mode the attributes batch IS the "root" for evaluation,
            // so we use Signal scope -- same as the top-level signal case.
            _ => RecordScope::Signal,
        }
    }

    /// Plan a `ScalarExpression` into a `ScopedExpr` that produces a value
    pub fn plan_scalar(
        &self,
        expr: &ScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        match expr {
            ScalarExpression::Source(source_scalar_expr) => {
                let value_accessor = source_scalar_expr.get_value_accessor();
                let column_accessor =
                    ColumnAccessor::try_from_value_accessor(value_accessor, &self.record_type)?;

                match column_accessor {
                    ColumnAccessor::ColumnName(column_name) => {
                        let field_type = match &self.record_type {
                            RecordType::Signal(signal_context) => root_field_type(
                                &column_name,
                                signal_context,
                            )
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: format!(
                                    "unknown field {column_name} for signal type {signal_context:?}"
                                ),
                                query_location: Some(
                                    source_scalar_expr.get_query_location().clone(),
                                ),
                            }),
                            RecordType::DataPoint(dp_context) => data_point_field_type(
                                &column_name,
                                dp_context,
                            )
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: format!(
                                    "unknown field {column_name} for data point type {dp_context:?}"
                                ),
                                query_location: Some(
                                    source_scalar_expr.get_query_location().clone(),
                                ),
                            }),
                            RecordType::Attributes => attribute_field_type(&column_name)
                                .ok_or_else(|| Error::InvalidPipelineError {
                                    cause: format!("unknown field {column_name} for attribute"),
                                    query_location: Some(
                                        source_scalar_expr.get_query_location().clone(),
                                    ),
                                }),
                        }?;
                        Ok(PlannedOp {
                            expr: ScopedExpr::Eval {
                                scope: DataScope::Record(self.record_scope()),
                                eval: LeafEval::new_df_expr(col(column_name), false)?,
                            },
                            expr_type: field_type,
                            requires_dict_downcast: false,
                        })
                    }
                    ColumnAccessor::StructCol(column_name, struct_field_name) => {
                        let field_type = nested_struct_field_type(&struct_field_name)
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: format!(
                                    "unknown field {struct_field_name} on {column_name} struct column"
                                ),
                                query_location: Some(
                                    source_scalar_expr.get_query_location().clone(),
                                ),
                            })?;
                        let data_scope = match column_name {
                            consts::RESOURCE => DataScope::RootParent(RootParentStruct::Resource),
                            consts::SCOPE => DataScope::RootParent(RootParentStruct::Scope),
                            _ => DataScope::Record(self.record_scope()),
                        };
                        Ok(PlannedOp {
                            expr: ScopedExpr::Eval {
                                scope: data_scope,
                                eval: LeafEval::new_df_expr(
                                    col(column_name).field(struct_field_name),
                                    false,
                                )?,
                            },
                            expr_type: field_type,
                            requires_dict_downcast: false,
                        })
                    }
                    ColumnAccessor::Attributes(attrs_id, key) => Ok(PlannedOp {
                        expr: ScopedExpr::Eval {
                            scope: DataScope::Attribute(attrs_id, key, Vec::new()),
                            eval: LeafEval::new_df_expr_with_key_case(
                                col(VALUE_COLUMN_NAME),
                                false,
                                self.attr_key_case_sensitive,
                            )?,
                        },
                        expr_type: ExprLogicalType::AnyValue,
                        requires_dict_downcast: false,
                    }),
                    ColumnAccessor::NestedAttribute(attrs_id, key, path) => Ok(PlannedOp {
                        expr: ScopedExpr::Eval {
                            scope: DataScope::Attribute(attrs_id, key, path),
                            eval: LeafEval::new_df_expr_with_key_case(
                                col(VALUE_COLUMN_NAME),
                                false,
                                self.attr_key_case_sensitive,
                            )?,
                        },
                        expr_type: ExprLogicalType::AnyValue,
                        requires_dict_downcast: false,
                    }),
                }
            }

            ScalarExpression::Static(static_scalar_expr) => {
                let (logical_expr, expr_type) = match static_scalar_expr {
                    StaticScalarExpression::Integer(int_expr) => {
                        (lit(int_expr.get_value()), ExprLogicalType::AnyInt)
                    }
                    StaticScalarExpression::Double(double_expr) => {
                        (lit(double_expr.get_value()), ExprLogicalType::Float64)
                    }
                    StaticScalarExpression::Boolean(bool_expr) => {
                        (lit(bool_expr.get_value()), ExprLogicalType::Boolean)
                    }
                    StaticScalarExpression::String(string_expr) => {
                        (lit(string_expr.get_value()), ExprLogicalType::String)
                    }
                    StaticScalarExpression::Null(_) => (Expr::default(), ExprLogicalType::AnyValue),
                    StaticScalarExpression::DateTime(dt_expr) => {
                        let val = dt_expr.get_value().timestamp_nanos_opt().ok_or_else(|| {
                            Error::ExecutionError {
                                cause: format!(
                                    "failed to convert {:?} to nanosecond timestamp",
                                    dt_expr
                                ),
                            }
                        })?;
                        // Tag the literal with UTC so it compares against
                        // OTAP timestamp columns, which are always UTC.
                        (
                            lit(ScalarValue::TimestampNanosecond(
                                Some(val),
                                Some(UTC_TIME_ZONE.into()),
                            )),
                            ExprLogicalType::TimestampNanosecond,
                        )
                    }
                    _ => {
                        return Err(Error::NotYetSupportedError {
                            message: format!(
                                "static scalar expression type not yet supported: {static_scalar_expr:?}"
                            ),
                        });
                    }
                };

                Ok(PlannedOp {
                    expr: ScopedExpr::Eval {
                        scope: DataScope::StaticScalar,
                        eval: LeafEval::new_df_expr(logical_expr, false)?,
                    },
                    expr_type,
                    requires_dict_downcast: false,
                })
            }

            ScalarExpression::Math(math_scalar_expr) => match math_scalar_expr {
                MathScalarExpression::Add(e) => self.plan_binary_math(e, Operator::Plus, functions),
                MathScalarExpression::Subtract(e) => {
                    self.plan_binary_math(e, Operator::Minus, functions)
                }
                MathScalarExpression::Multiply(e) => {
                    self.plan_binary_math(e, Operator::Multiply, functions)
                }
                MathScalarExpression::Divide(e) => {
                    self.plan_binary_math(e, Operator::Divide, functions)
                }
                MathScalarExpression::Modulus(e) => {
                    self.plan_binary_math(e, Operator::Modulo, functions)
                }
                other => Err(Error::NotYetSupportedError {
                    message: format!("math expression not yet supported {other:?}"),
                }),
            },

            ScalarExpression::Coalesce(coalesce_expr) => {
                self.plan_coalesce_expr(coalesce_expr, functions)
            }

            ScalarExpression::Convert(convert_scalar_expression) => {
                self.plan_type_cast_expr(convert_scalar_expression, functions)
            }

            ScalarExpression::InvokeFunction(invoke_expr) => {
                self.plan_function_invocation(invoke_expr, functions)
            }

            ScalarExpression::Slice(slice_expr) => {
                let start =
                    slice_expr
                        .get_range_start()
                        .ok_or_else(|| Error::InvalidPipelineError {
                            cause: "start index is required for substring".into(),
                            query_location: Some(slice_expr.get_query_location().clone()),
                        })?;

                let mut arg_exprs: Vec<&ScalarExpression> = vec![slice_expr.get_source(), start];
                if let Some(end) = slice_expr.get_range_length() {
                    arg_exprs.push(end);
                }

                let (df_args, scope, eval_scope, dict_downcast) =
                    self.plan_function_args(arg_exprs.into_iter(), functions)?;

                Ok(PlannedOp {
                    expr: self.build_eval_or_join(
                        Expr::ScalarFunction(ScalarFunction::new_udf(substring(), df_args)),
                        scope,
                        eval_scope,
                        dict_downcast,
                    )?,
                    expr_type: ExprLogicalType::String,
                    requires_dict_downcast: dict_downcast,
                })
            }

            ScalarExpression::Text(text_expr) => self.plan_text_expr(text_expr, functions),

            ScalarExpression::Logical(logical_expr) => {
                let expr = self.plan_logical(logical_expr, functions)?;
                Ok(PlannedOp {
                    expr,
                    expr_type: ExprLogicalType::Boolean,
                    requires_dict_downcast: false,
                })
            }

            other_expr => Err(Error::NotYetSupportedError {
                message: format!("expression not yet supported {other_expr:?}"),
            }),
        }
    }

    /// Plan a `LogicalExpression` into a `ScopedExpr` that produces a boolean.
    pub fn plan_logical(
        &self,
        expr: &LogicalExpression,
        functions: &[PipelineFunction],
    ) -> Result<ScopedExpr> {
        match expr {
            LogicalExpression::EqualTo(eq_expr) => {
                // check for signal type check pattern first
                if let Some(type_check_expr) = self.try_plan_as_type_check(
                    eq_expr.get_left(),
                    Operator::Eq,
                    eq_expr.get_right(),
                    functions,
                )? {
                    return Ok(type_check_expr);
                }

                let case_sensitive = !eq_expr.get_case_insensitive();
                self.plan_comparison(
                    eq_expr.get_left(),
                    Operator::Eq,
                    eq_expr.get_right(),
                    case_sensitive,
                    functions,
                )
            }

            LogicalExpression::GreaterThan(gt_expr) => self.plan_comparison(
                gt_expr.get_left(),
                Operator::Gt,
                gt_expr.get_right(),
                true,
                functions,
            ),

            LogicalExpression::GreaterThanOrEqualTo(gte_expr) => self.plan_comparison(
                gte_expr.get_left(),
                Operator::GtEq,
                gte_expr.get_right(),
                true,
                functions,
            ),

            LogicalExpression::And(and_expr) => {
                let left = self.plan_logical(and_expr.get_left(), functions)?;
                let right = self.plan_logical(and_expr.get_right(), functions)?;
                let left_planned = PlannedOp {
                    expr: left,
                    expr_type: ExprLogicalType::Boolean,
                    requires_dict_downcast: false,
                };
                let right_planned = PlannedOp {
                    expr: right,
                    expr_type: ExprLogicalType::Boolean,
                    requires_dict_downcast: false,
                };

                let combined_scope = try_combine_scopes(&left_planned, &right_planned);
                let left = left_planned.expr;
                let right = right_planned.expr;
                if let Some(combined_scope) = combined_scope
                    && !matches!(combined_scope, DataScope::AttributesAll(_))
                    && left.is_df_eval_expr()
                    && right.is_df_eval_expr()
                {
                    let downcast_dicts =
                        leaf_requires_dict_downcast(&left) || leaf_requires_dict_downcast(&right);
                    let left_expr =
                        left.into_df_eval_expr()
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: "invalid input to and".into(),
                                query_location: None,
                            })?;
                    let right_expr =
                        right
                            .into_df_eval_expr()
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: "invalid input to and".into(),
                                query_location: None,
                            })?;
                    Ok(ScopedExpr::Eval {
                        scope: combined_scope,
                        eval: LeafEval::new_df_expr(left_expr.and(right_expr), downcast_dicts)?,
                    })
                } else {
                    let mut align_children_to_root = false;
                    if let (
                        DataScope::AttributesAll(left_attrs_id),
                        DataScope::AttributesAll(right_attrs_id),
                    ) = (
                        left.effective_value_scope(&self.record_type)?.as_ref(),
                        right.effective_value_scope(&self.record_type)?.as_ref(),
                    ) {
                        if left_attrs_id == right_attrs_id {
                            // most performant way to "and" the results of the children exprs
                            // is to create a bitmap of the parent_ids passing each side then
                            // combine the bitmaps
                            return Ok(ScopedExpr::BitmapAnd(Box::new(left), Box::new(right)));
                        } else {
                            // here we're "and"ing the results of filters on attributes, but the
                            // parent_id columns represent different IDs, so we can't "and" the
                            // bitmaps. We set `align_children_to_root` because it's just the most
                            // performant way to line up the results of the filters on each side in
                            // join eval
                            align_children_to_root = true;
                        }
                    }

                    Ok(ScopedExpr::JoinAndEval {
                        children: vec![left, right],
                        eval: LeafEval::new_df_expr(
                            col(arg_column_name(0)).and(col(arg_column_name(1))),
                            false,
                        )?,
                        align_children: if align_children_to_root {
                            ChildrenAlignment::Record
                        } else {
                            ChildrenAlignment::None
                        },
                        default_null_children: false,
                        short_circuit: Some(ShortCircuitStrategy::And),
                    })
                }
            }

            LogicalExpression::Or(or_expr) => {
                let left = self.plan_logical(or_expr.get_left(), functions)?;
                let right = self.plan_logical(or_expr.get_right(), functions)?;
                let left_planned = PlannedOp {
                    expr: left,
                    expr_type: ExprLogicalType::Boolean,
                    requires_dict_downcast: false,
                };
                let right_planned = PlannedOp {
                    expr: right,
                    expr_type: ExprLogicalType::Boolean,
                    requires_dict_downcast: false,
                };
                let combined_scope = try_combine_scopes(&left_planned, &right_planned);
                let left = left_planned.expr;
                let right = right_planned.expr;

                if let Some(combined_scope) = combined_scope
                    && !matches!(combined_scope, DataScope::AttributesAll(_))
                    && left.is_df_eval_expr()
                    && right.is_df_eval_expr()
                {
                    let downcast_dicts =
                        leaf_requires_dict_downcast(&left) || leaf_requires_dict_downcast(&right);
                    let left_expr =
                        left.into_df_eval_expr()
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: "invalid input to or".into(),
                                query_location: None,
                            })?;
                    let right_expr =
                        right
                            .into_df_eval_expr()
                            .ok_or_else(|| Error::InvalidPipelineError {
                                cause: "invalid input to or".into(),
                                query_location: None,
                            })?;
                    Ok(ScopedExpr::Eval {
                        scope: combined_scope,
                        eval: LeafEval::new_df_expr(left_expr.or(right_expr), downcast_dicts)?,
                    })
                } else {
                    let left_scope = left.effective_value_scope(&self.record_type)?;
                    let right_scope = right.effective_value_scope(&self.record_type)?;

                    // If both sides are AttributesAll with the same ID, the most
                    // performant path is a bitmap OR over parent_ids.
                    if let (
                        DataScope::AttributesAll(left_attrs_id),
                        DataScope::AttributesAll(right_attrs_id),
                    ) = (left_scope.as_ref(), right_scope.as_ref())
                        && left_attrs_id == right_attrs_id
                    {
                        return Ok(ScopedExpr::BitmapOr(Box::new(left), Box::new(right)));
                    }

                    // When either side is attribute-scoped, align children to root
                    // so that root rows without the attribute get null (not dropped
                    // by an inner join).
                    let align_children_to_root =
                        left_scope.attrs_id().is_some() || right_scope.attrs_id().is_some();

                    Ok(ScopedExpr::JoinAndEval {
                        children: vec![left, right],
                        eval: LeafEval::new_df_expr(
                            col(arg_column_name(0)).or(col(arg_column_name(1))),
                            false,
                        )?,
                        align_children: if align_children_to_root {
                            ChildrenAlignment::Record
                        } else {
                            ChildrenAlignment::None
                        },
                        default_null_children: false,
                        short_circuit: Some(ShortCircuitStrategy::Or),
                    })
                }
            }

            LogicalExpression::Not(not_expr) => {
                let inner_expr = not_expr.get_inner_expression();

                // The parser will plan Lt/LtEq as Not(GtEq)/Not(Gt) - we look for this pattern and
                // simply plan comparison with the correct operator when its encountered
                match inner_expr {
                    LogicalExpression::GreaterThan(gt_expr) => {
                        return self.plan_comparison(
                            gt_expr.get_left(),
                            Operator::LtEq,
                            gt_expr.get_right(),
                            false,
                            functions,
                        );
                    }
                    LogicalExpression::GreaterThanOrEqualTo(gte_expr) => {
                        return self.plan_comparison(
                            gte_expr.get_left(),
                            Operator::Lt,
                            gte_expr.get_right(),
                            false,
                            functions,
                        );
                    }
                    _ => {}
                }

                let inner = self.plan_logical(inner_expr, functions)?;
                let is_attrs_all_scope = matches!(
                    inner.effective_value_scope(&self.record_type)?.as_ref(),
                    DataScope::AttributesAll(_)
                );
                Ok(match inner {
                    ScopedExpr::Eval { scope, eval } => match eval {
                        LeafEval::DatafusionExpr {
                            logical_expr,
                            physical_expr: _,
                            projection,
                            projection_opts,
                            eval_anyval_as_struct,
                            attr_key_case_sensitive,
                            missing_data_passes,
                        } if !is_attrs_all_scope => ScopedExpr::Eval {
                            scope,
                            eval: LeafEval::DatafusionExpr {
                                logical_expr: not(logical_expr),
                                physical_expr: None,
                                projection,
                                projection_opts,
                                eval_anyval_as_struct,
                                attr_key_case_sensitive,
                                missing_data_passes: !missing_data_passes,
                            },
                        },
                        _ => ScopedExpr::BitmapNot(Box::new(ScopedExpr::Eval { scope, eval })),
                    },
                    ScopedExpr::JoinAndEval {
                        children,
                        eval,
                        default_null_children,
                        align_children,
                        short_circuit,
                    } if !is_attrs_all_scope => match eval {
                        LeafEval::DatafusionExpr {
                            logical_expr,
                            physical_expr: _,
                            projection,
                            projection_opts,
                            eval_anyval_as_struct,
                            attr_key_case_sensitive,
                            missing_data_passes,
                        } => ScopedExpr::JoinAndEval {
                            children,
                            default_null_children,
                            align_children,
                            short_circuit: short_circuit.map(|s| s.invert()),
                            eval: LeafEval::DatafusionExpr {
                                logical_expr: not(logical_expr),
                                physical_expr: None,
                                projection,
                                projection_opts,
                                eval_anyval_as_struct,
                                attr_key_case_sensitive,
                                missing_data_passes: !missing_data_passes,
                            },
                        },
                        _ => ScopedExpr::BitmapNot(Box::new(ScopedExpr::JoinAndEval {
                            children,
                            eval,
                            default_null_children,
                            align_children,
                            short_circuit,
                        })),
                    },
                    _ => ScopedExpr::BitmapNot(Box::new(inner)),
                })
            }

            LogicalExpression::Contains(contains_expr) => {
                self.plan_contains(contains_expr, functions)
            }

            LogicalExpression::Matches(matches_expr) => self.plan_matches(matches_expr, functions),

            LogicalExpression::Scalar(scalar_expr) => match scalar_expr {
                ScalarExpression::Static(StaticScalarExpression::Boolean(bool_val)) => {
                    Ok(ScopedExpr::Eval {
                        scope: DataScope::StaticScalar,
                        eval: LeafEval::new_df_expr(lit(bool_val.get_value()), false)?,
                    })
                }
                other => {
                    let planned = self.plan_scalar(other, functions)?;
                    Ok(planned.expr)
                }
            },
        }
    }

    fn plan_binary_math(
        &self,
        binary_expr: &BinaryMathematicalScalarExpression,
        operator: Operator,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        let mut left = self.plan_scalar(binary_expr.get_left_expression(), functions)?;
        let mut right = self.plan_scalar(binary_expr.get_right_expression(), functions)?;

        // extract mutable parts for coercion
        let (left_df_expr, right_df_expr, left_type, right_type) =
            extract_coercion_parts(&mut left, &mut right);

        let expr_type = match (left_df_expr, right_df_expr, left_type, right_type) {
            (Some(le), Some(re), Some(lt), Some(rt)) => coerce_arithmetic(le, lt, re, rt)
                .ok_or_else(|| Error::InvalidPipelineError {
                    cause: format!(
                        "could not coerce types for arithmetic: left type {:?}, right type {:?}",
                        left.expr_type, right.expr_type
                    ),
                    query_location: Some(binary_expr.get_query_location().clone()),
                })?,
            _ => {
                // one side is not an Eval(DatafusionExpr) node (e.g., a JoinAndEval or Bitmap node).
                // cannot coerce in this case, but the types might already be compatible.
                left.expr_type.clone()
            }
        };

        let expr = self.build_binary_expr(left, operator, right, true)?;

        Ok(PlannedOp {
            expr,
            expr_type,
            requires_dict_downcast: true,
        })
    }

    fn plan_coalesce_expr(
        &self,
        coalesce_expr: &CoalesceScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        let (df_args, args_scope, data_scope, _) =
            self.plan_function_args(coalesce_expr.get_expressions().iter(), functions)?;

        // DataFusion's `coalesce` UDF does not support direct physical evaluation; the optimizer
        // rewrites it via `CoalesceFunc::simplify`. Reuse that implementation here.
        let coalesce_func = CoalesceFunc::new();
        let simplify_result = coalesce_func
            .simplify(df_args, &SimplifyContext::default())
            .map_err(Error::from)?;

        let case_expr = match simplify_result {
            ExprSimplifyResult::Simplified(expr) => expr,
            ExprSimplifyResult::Original(_) => {
                return Err(Error::InvalidPipelineError {
                    cause: "expected coalesce simplify to produce a single expression".into(),
                    query_location: None,
                });
            }
        };

        let mut expr = self.build_eval_or_join(case_expr, args_scope, data_scope, true)?;
        if let ScopedExpr::JoinAndEval {
            children,
            align_children,
            default_null_children,
            ..
        } = &mut expr
        {
            *align_children = coalesce_children_alignment(children, &self.record_type)?;
            // An argument absent from the whole batch (e.g. an attribute key no record has) is
            // null for every record, so a later argument can still provide the value.
            *default_null_children = true;
        } else if let ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr {
                projection_opts, ..
            },
            ..
        } = &mut expr
        {
            // Likewise, when the arguments share one scope, an optional column (e.g. no record
            // has a body) or an attribute absent from the whole batch is null for every record
            // rather than making the whole result absent.
            projection_opts.default_null_columns = true;
        }

        Ok(PlannedOp {
            expr,
            // Like `concat`, mixed attribute columns (often dictionary-encoded) and literals need
            // dictionary downcasting before CASE can build a single array.
            expr_type: ExprLogicalType::AnyValue,
            requires_dict_downcast: true,
        })
    }

    fn plan_function_invocation(
        &self,
        invoke_expr: &InvokeFunctionScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        let function_id = invoke_expr.get_function_id();
        let function = functions
            .get(function_id)
            .ok_or_else(|| Error::InvalidPipelineError {
                cause: format!("function id {function_id} not found"),
                query_location: Some(invoke_expr.get_query_location().clone()),
            })?;

        let PipelineFunctionImplementation::External(func_name) = function.get_implementation()
        else {
            return Err(Error::NotYetSupportedError {
                message: "Only external functions currently supported in expression".into(),
            });
        };

        match FunctionDefinition::from_func_name(func_name) {
            Some(FunctionDefinition::BatchEval(batch_eval_func_def)) => {
                self.plan_batch_eval_function_invocation(invoke_expr, batch_eval_func_def)
            }
            Some(FunctionDefinition::DataFusion(df_udf)) => {
                self.plan_df_function_invocation(invoke_expr, functions, func_name, df_udf)
            }
            None => Err(Error::InvalidPipelineError {
                cause: format!("Unknown function '{func_name}"),
                query_location: Some(invoke_expr.get_query_location().clone()),
            }),
        }
    }

    fn plan_batch_eval_function_invocation(
        &self,
        invoke_expr: &InvokeFunctionScalarExpression,
        batch_eval_func_def: BatchEvalFuncDef,
    ) -> Result<PlannedOp> {
        let batch_eval = batch_eval_func_def.create(
            self.node_bindings,
            invoke_expr.get_arguments(),
            Some(invoke_expr.get_query_location()),
        )?;

        Ok(PlannedOp {
            expr: ScopedExpr::Eval {
                scope: DataScope::Record(RecordScope::Signal),
                eval: LeafEval::BatchEval(batch_eval),
            },
            expr_type: batch_eval_func_def.logical_type().clone(),
            requires_dict_downcast: false,
        })
    }

    fn plan_df_function_invocation(
        &self,
        invoke_expr: &InvokeFunctionScalarExpression,
        functions: &[PipelineFunction],
        func_name: &str,
        df_udf: DataFusionFunctionDef,
    ) -> Result<PlannedOp> {
        let invoke_arg_exprs = invoke_expr.get_arguments();
        let num_args = invoke_arg_exprs.len();

        if let Some(arity_range) = arity_range(&df_udf.scalar_udf.signature().type_signature)
            && !arity_range.contains(&num_args)
        {
            return Err(Error::InvalidPipelineError {
                cause: format!(
                    "function '{func_name}' expects {} arguments. Received {num_args}",
                    if arity_range.len() > 1 {
                        format!("{}-{}", arity_range.start, arity_range.end - 1)
                    } else {
                        format!("{}", arity_range.start)
                    }
                ),
                query_location: Some(invoke_expr.get_query_location().clone()),
            });
        }

        let (arg_exprs, args_scope, data_scope, source_dict_downcast) = if invoke_arg_exprs
            .is_empty()
        {
            // For zero-arg functions (e.g. `uuid_v4()`, `uuid_v7()`), evaluate against the
            // root batch so that volatile UDFs produce one value per row rather than a single
            // scalar that gets broadcast across rows.
            (
                Vec::new(),
                FunctionArgScope::Combined(DataScope::Record(self.record_scope())),
                Some(DataScope::Record(self.record_scope())),
                false,
            )
        } else {
            let scalar_arg_exprs = invoke_arg_exprs
                .iter()
                .map(|arg| match arg {
                    InvokeFunctionArgument::Scalar(scalar_expr) => Ok(scalar_expr),
                    InvokeFunctionArgument::MutableValue(_) => Err(Error::NotYetSupportedError {
                        message:
                            "Mutable value as function argument not yet supported in expression"
                                .into(),
                    }),
                })
                .collect::<Result<Vec<_>>>()?;

            self.plan_function_args(scalar_arg_exprs.into_iter(), functions)?
        };

        let mut logical_expr =
            Expr::ScalarFunction(ScalarFunction::new_udf(df_udf.scalar_udf, arg_exprs));

        if let Some(data_type) = df_udf.cast_result_to {
            logical_expr = cast(logical_expr, data_type);
        }

        let dict_downcast = source_dict_downcast || df_udf.requires_dict_downcast;

        Ok(PlannedOp {
            expr: self.build_eval_or_join(logical_expr, args_scope, data_scope, dict_downcast)?,
            expr_type: df_udf.return_type,
            requires_dict_downcast: dict_downcast,
        })
    }

    /// Plan a list of scalar expression arguments and determine scope combinability.
    ///
    /// Returns:
    /// - `Vec<Expr>`: the DataFusion expressions for each argument (either raw or
    ///   col("arg_N") references for multi-join)
    /// - `FunctionArgScope`: whether all args share a scope or require multi-join
    /// - `bool`: dict_downcast
    fn plan_function_args<'expr>(
        &self,
        arg_exprs: impl Iterator<Item = &'expr ScalarExpression>,
        functions: &[PipelineFunction],
    ) -> Result<(Vec<Expr>, FunctionArgScope, Option<DataScope>, bool)> {
        let planned_args: Vec<PlannedOp> = arg_exprs
            .map(|arg| self.plan_scalar(arg, functions))
            .collect::<Result<Vec<_>>>()?;

        if planned_args.is_empty() {
            return Ok((
                Vec::new(),
                FunctionArgScope::Combined(DataScope::StaticScalar),
                None,
                false,
            ));
        }

        // check if all arguments can be combined into a single scope
        let mut combined_scope: Option<DataScope> = None;
        let mut all_combinable = true;
        let mut dict_downcast = false;

        for arg in &planned_args {
            dict_downcast |= arg.requires_dict_downcast;

            let arg_scope = match arg.expr.eval_scope() {
                Some(scope) => scope,
                None => {
                    all_combinable = false;
                    break;
                }
            };

            // "combined" execution also means we pass all the args into the same datafusion
            // udf invocation Expr, so if any arg will be evaluated as something other than a
            // datafusion Expr (like a BatchEval), we can't combine the args into one df Expr.
            if arg.expr.as_df_eval_expr_ref().is_none() {
                all_combinable = false;
                break;
            }

            combined_scope = match combined_scope.take() {
                None => Some(arg_scope.clone()),
                Some(existing) => {
                    if existing.can_combine(arg_scope) {
                        Some(if !existing.is_scalar() {
                            existing
                        } else {
                            arg_scope.clone()
                        })
                    } else {
                        all_combinable = false;
                        break;
                    }
                }
            };
        }

        if all_combinable {
            let scope = combined_scope.unwrap_or(DataScope::StaticScalar);
            let df_exprs = planned_args
                .into_iter()
                .filter_map(|a| a.expr.into_df_eval_expr())
                .collect();

            Ok((
                df_exprs,
                FunctionArgScope::Combined(scope.clone()),
                Some(scope),
                dict_downcast,
            ))
        } else {
            let arg_col_exprs: Vec<Expr> = (0..planned_args.len())
                .map(|i| col(arg_column_name(i)))
                .collect();
            let children = planned_args.into_iter().map(|a| a.expr).collect();

            Ok((
                arg_col_exprs,
                FunctionArgScope::Join(children),
                None,
                dict_downcast,
            ))
        }
    }

    fn plan_text_expr(
        &self,
        text_expr: &TextScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        match text_expr {
            TextScalarExpression::Concat(combine_expr) => {
                self.plan_concat_expr(combine_expr, functions)
            }
            TextScalarExpression::Join(join_expr) => self.plan_join_text_expr(join_expr, functions),
            TextScalarExpression::Replace(replace_expr) => {
                self.plan_replace_text_expr(replace_expr, functions)
            }
            TextScalarExpression::Capture(capture_expr) => {
                self.plan_capture_text_expr(capture_expr, functions)
            }
        }
    }

    fn plan_concat_expr(
        &self,
        combine_expr: &CombineScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        match combine_expr.get_values_expression() {
            ScalarExpression::Collection(CollectionScalarExpression::List(list_expr)) => {
                let (df_args, args_scope, data_scope, _) =
                    self.plan_function_args(list_expr.get_value_expressions().iter(), functions)?;

                Ok(PlannedOp {
                    expr: self.build_eval_or_join(
                        Expr::ScalarFunction(ScalarFunction::new_udf(concat(), df_args)),
                        args_scope,
                        data_scope,
                        true,
                    )?,
                    expr_type: ExprLogicalType::String,
                    requires_dict_downcast: true,
                })
            }
            other => Err(Error::InvalidPipelineError {
                cause: format!(
                    "Unexpected scalar expression for CombineScalarExpression values {other:?}"
                ),
                query_location: Some(combine_expr.get_query_location().clone()),
            }),
        }
    }

    fn plan_join_text_expr(
        &self,
        join_expr: &JoinTextScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        match join_expr.get_values_expression() {
            ScalarExpression::Collection(CollectionScalarExpression::List(list_expr)) => {
                let (df_args, args_scope, data_scope, _) = self.plan_function_args(
                    [join_expr.get_separator_expression()]
                        .into_iter()
                        .chain(list_expr.get_value_expressions().iter()),
                    functions,
                )?;

                Ok(PlannedOp {
                    expr: self.build_eval_or_join(
                        Expr::ScalarFunction(ScalarFunction::new_udf(concat_ws(), df_args)),
                        args_scope,
                        data_scope,
                        true,
                    )?,
                    expr_type: ExprLogicalType::String,
                    requires_dict_downcast: true,
                })
            }
            other => Err(Error::InvalidPipelineError {
                cause: format!(
                    "Unexpected scalar expression for JoinTextScalarExpression values {other:?}"
                ),
                query_location: Some(join_expr.get_query_location().clone()),
            }),
        }
    }

    fn plan_replace_text_expr(
        &self,
        replace_expr: &ReplaceTextScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        let (df_args, args_scope, data_scope, _) = self.plan_function_args(
            [
                replace_expr.get_haystack_expression(),
                replace_expr.get_needle_expression(),
                replace_expr.get_replacement_expression(),
            ]
            .into_iter(),
            functions,
        )?;

        Ok(PlannedOp {
            expr: self.build_eval_or_join(
                Expr::ScalarFunction(ScalarFunction::new_udf(replace(), df_args)),
                args_scope,
                data_scope,
                true,
            )?,
            expr_type: ExprLogicalType::String,
            requires_dict_downcast: true,
        })
    }

    fn plan_capture_text_expr(
        &self,
        capture_expr: &CaptureTextScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        let capture_scalar_expr = match capture_expr.get_pattern() {
            ScalarExpression::Static(StaticScalarExpression::Regex(regexp_expr)) => {
                Cow::Owned(ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(
                        regexp_expr.get_query_location().clone(),
                        regexp_expr.get_value().as_str(),
                    ),
                )))
            }
            other => Cow::Borrowed(other),
        };

        let (mut df_args, args_scope, data_scope, dict_downcast) = self.plan_function_args(
            [
                capture_expr.get_haystack(),
                &capture_scalar_expr,
                capture_expr.get_capture_group(),
            ]
            .into_iter(),
            functions,
        )?;

        Ok(PlannedOp {
            expr: self.build_eval_or_join(
                Expr::ScalarFunction(ScalarFunction::new_udf(
                    regexp_substr(),
                    vec![
                        df_args.remove(0), // source
                        df_args.remove(0), // pattern
                        lit(1),            // start
                        lit(1),            // occurrence
                        Expr::default(),   // flags = literal Null
                        df_args.remove(0), // group
                    ],
                )),
                args_scope,
                data_scope,
                dict_downcast,
            )?,
            expr_type: ExprLogicalType::String,
            requires_dict_downcast: dict_downcast,
        })
    }

    fn plan_comparison(
        &self,
        left_expr: &ScalarExpression,
        operator: Operator,
        right_expr: &ScalarExpression,
        case_sensitive: bool,
        functions: &[PipelineFunction],
    ) -> Result<ScopedExpr> {
        let left_is_null = is_null_literal(left_expr);
        let right_is_null = is_null_literal(right_expr);

        // handle null comparisons specially
        if left_is_null || right_is_null {
            if operator != Operator::Eq {
                // TODO in the future we may want to relax this and return static false here
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot compare null using operator {operator}. only == is allowed"
                    ),
                    query_location: None,
                });
            }

            if left_is_null && right_is_null {
                // null == null -> always true
                return Ok(ScopedExpr::Eval {
                    scope: DataScope::StaticScalar,
                    eval: LeafEval::new_df_expr(lit(true), false)?,
                });
            }

            // one side is null, the other is a value expression
            let value_expr = if left_is_null { right_expr } else { left_expr };
            if let Some(null_compare) = self.plan_null_comparison(value_expr, functions)? {
                return Ok(null_compare);
            }
        }

        let mut left = self.plan_scalar(left_expr, functions)?;
        let mut right = self.plan_scalar(right_expr, functions)?;
        let either_side_literal = is_literal_eval(&left) || is_literal_eval(&right);

        // handle case-insensitive equality
        let is_case_insensitive_equals = !case_sensitive && operator == Operator::Eq;

        // Try fused attribute comparison optimization: when one side is an attribute
        // access and the other is a typed literal, skip the expensive key-filter +
        // value-projection materialization step.
        if !self.record_type.is_attribute()
            && let Some(fused) = self.try_plan_fused_attr_comparison(
                &mut left,
                operator,
                &mut right,
                case_sensitive,
            )?
        {
            return Ok(fused);
        }

        // handle body field comparisons -- body is an AnyValue struct, so we need to
        // resolve the sub-field based on the other side's type
        resolve_body_field_in_planned_ops(&mut left, &mut right);

        // apply type coercion (ignore result type -- comparisons always produce bool)
        if let (Some(le), Some(re), Some(lt), Some(rt)) =
            extract_coercion_parts(&mut left, &mut right)
        {
            // TODO using coerce_arithmetic here is a trick to get numeric types to be cast to
            // compatible types for comparison. Eventually we should refactor the signature of
            // the type coercion helpers to make the intention more clear.
            let _ = coerce_arithmetic(le, lt, re, rt);
        }

        let requires_dict_downcast = left.requires_dict_downcast || right.requires_dict_downcast;

        if self.record_type.is_attribute() {
            resolve_attr_value_column_in_planned_ops(&mut left, &mut right);
        }
        let mut expr = self.build_binary_expr(left, operator, right, requires_dict_downcast)?;
        if !either_side_literal || is_case_insensitive_equals {
            // When both sides of the comparison are not literals, we want to use a special
            // comparison evaluation which handles:
            // - when each side resolves to a different type (the normal DF binary expr evaluation
            //   produces an error for this case)
            // - when both sides are null we want to treat this as equal whereas datafusion will
            //   produce a `null` which may get coerced into false by ScopedExpr.
            //
            // This special function also handles the case-insensitive string equality check, which
            // is why it is also used for that purpose regardless of whether either side is a
            // literal.
            expr = self.compare_using_udf(operator, expr, case_sensitive);
        }

        Ok(expr)
    }

    /// Switches from using datafusion's BinaryExpr for comparison to a custom scalar UDF wrapping
    /// [`compare`](crate::pipeline::filter::compare::compare)
    fn compare_using_udf(
        &self,
        op: Operator,
        expr: ScopedExpr,
        case_sensitive: bool,
    ) -> ScopedExpr {
        fn transform_leaf(eval: LeafEval, case_sensitive: bool) -> LeafEval {
            match eval {
                LeafEval::DatafusionExpr {
                    logical_expr: Expr::BinaryExpr(binary_expr),
                    physical_expr,
                    projection,
                    projection_opts,
                    eval_anyval_as_struct,
                    attr_key_case_sensitive,
                    missing_data_passes,
                } => LeafEval::DatafusionExpr {
                    logical_expr: CompareFunc::new_expr(
                        *binary_expr.left,
                        binary_expr.op,
                        *binary_expr.right,
                        case_sensitive,
                    ),
                    physical_expr,
                    projection,
                    projection_opts: ProjectionOptions {
                        // the comparison function here handles all null columns
                        default_null_columns: true,
                        ..projection_opts
                    },
                    eval_anyval_as_struct,
                    attr_key_case_sensitive,
                    missing_data_passes,
                },
                other => other,
            }
        }

        match expr {
            ScopedExpr::Eval { scope, eval } => ScopedExpr::Eval {
                scope,
                eval: transform_leaf(eval, case_sensitive),
            },
            ScopedExpr::JoinAndEval { children, eval, .. } => ScopedExpr::JoinAndEval {
                children,
                default_null_children: true,
                align_children: if op == Operator::Eq {
                    ChildrenAlignment::Record
                } else {
                    ChildrenAlignment::None
                },
                short_circuit: None,
                eval: transform_leaf(eval, case_sensitive),
            },
            other => other,
        }
    }

    /// Plan a null comparison: `<value_expr> == null`.
    ///
    /// For column references: produces `col.is_null()`
    /// For struct columns: produces `col(struct).field(name).is_null()`
    /// For attributes: produces `BitmapNot` of a simple key-existence check e.g. if the
    /// attribute key doesn't exist, it "is null"
    /// For batch-eval scalars (e.g. metadata access functions): broadcasts the scalar to the
    /// record length then produces `is_null()` over the resulting column
    fn plan_null_comparison(
        &self,
        value_expr: &ScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<Option<ScopedExpr>> {
        // try to resolve the expression as a column accessor
        if let ScalarExpression::Source(source_expr) = value_expr {
            let value_accessor = source_expr.get_value_accessor();
            if let Ok(column_accessor) =
                ColumnAccessor::try_from_value_accessor(value_accessor, &self.record_type)
            {
                return match column_accessor {
                    ColumnAccessor::ColumnName(col_name) => {
                        let is_null_expr = if col_name == crate::consts::BODY_FIELD_NAME {
                            // body null check -- check all sub-fields
                            col(col_name).is_null()
                        } else {
                            col(col_name).is_null()
                        };
                        Ok(Some(ScopedExpr::Eval {
                            scope: DataScope::Record(self.record_scope()),
                            eval: LeafEval::new_df_expr(is_null_expr, false)?,
                        }))
                    }
                    ColumnAccessor::StructCol(struct_name, field_name) => {
                        Ok(Some(ScopedExpr::Eval {
                            scope: DataScope::Record(self.record_scope()),
                            eval: LeafEval::new_df_expr(
                                col(struct_name).field(field_name).is_null(),
                                false,
                            )?,
                        }))
                    }
                    ColumnAccessor::Attributes(attrs_id, key) => {
                        // attribute == null means the attribute key does not exist.
                        // This is expressed as NOT(key_exists), where key_exists is
                        // an Eval in the attribute scope that simply checks for row
                        // existence (any matching key row -> exists).
                        //
                        // In the ScopedExpr model: if the key doesn't match any rows,
                        // execute_as_id_mask returns IdMask::None. So:
                        //   key_exists -> IdMask::Some(matching_parent_ids)
                        //   NOT(key_exists) -> IdMask::NotSome(matching_parent_ids)
                        //
                        // We use a trivial "true" predicate in the attribute scope to
                        // check for key existence (key filtering is done at the scope level).
                        Ok(Some(ScopedExpr::BitmapNot(Box::new(ScopedExpr::Eval {
                            scope: DataScope::Attribute(attrs_id, key, Vec::new()),
                            eval: LeafEval::new_df_expr_with_key_case(
                                lit(true),
                                false,
                                self.attr_key_case_sensitive,
                            )?,
                        }))))
                    }
                    // Unresolved paths and null leaves are omitted during projection.
                    ColumnAccessor::NestedAttribute(attrs_id, key, path) => {
                        Ok(Some(ScopedExpr::BitmapNot(Box::new(ScopedExpr::Eval {
                            scope: DataScope::Attribute(attrs_id, key, path),
                            eval: LeafEval::new_df_expr_with_key_case(
                                lit(true),
                                false,
                                self.attr_key_case_sensitive,
                            )?,
                        }))))
                    }
                };
            }
        }

        // When the value expression cannot be evaluated directly as a DataFusion expression (for
        // example a batch-eval scalar such as a metadata access function, or a JoinAndEval like
        // coalesce), evaluate it to a columnar value, then apply `is_null()` on that single column.
        let value = self.plan_scalar(value_expr, functions)?;
        if !value.expr.is_df_eval_expr() {
            return match &value.expr {
                ScopedExpr::Eval {
                    scope: DataScope::Attribute(attrs_id, key, path),
                    ..
                } => Ok(Some(ScopedExpr::BitmapNot(Box::new(ScopedExpr::Eval {
                    scope: DataScope::Attribute(*attrs_id, key.clone(), path.clone()),
                    eval: LeafEval::new_df_expr_with_key_case(
                        lit(true),
                        false,
                        self.attr_key_case_sensitive,
                    )?,
                })))),
                _ => Ok(Some(ScopedExpr::JoinAndEval {
                    children: vec![value.expr],
                    default_null_children: true,
                    align_children: ChildrenAlignment::Record,
                    short_circuit: None,
                    eval: LeafEval::new_df_expr(col(arg_column_name(0)).is_null(), true)?,
                })),
            };
        }

        Ok(None)
    }

    /// Try to produce a fused attribute comparison expression that avoids the  key-filter +
    /// value-projection materialization step.
    ///
    /// When one side of a comparison is a **simple** attribute access (`attributes["key"]`)
    /// and the other is a typed literal (string, int, double, bool), we can evaluate the
    /// comparison directly on the raw attributes RecordBatch with a single expression:
    /// `col("key").eq(lit("key")).and(col("<typed_col>").<op>(lit(<value>)))`. This avoids
    /// materializing an intermediate record batch containing only rows with a key match.
    ///
    /// Returns `None` when the pattern doesn't match (falls back to the normal path).
    fn try_plan_fused_attr_comparison(
        &self,
        left: &mut PlannedOp,
        mut operator: Operator,
        right: &mut PlannedOp,
        case_sensitive: bool,
    ) -> Result<Option<ScopedExpr>> {
        // Identify which side is the attribute access and which is the literal.
        let (attrs_op, literal_op, attrs_on_left) =
            match (left.expr.eval_scope(), right.expr.eval_scope()) {
                (Some(DataScope::Attribute(_, _, path)), Some(DataScope::StaticScalar))
                    if path.is_empty() =>
                {
                    (left, right, true)
                }
                (Some(DataScope::StaticScalar), Some(DataScope::Attribute(_, _, path)))
                    if path.is_empty() =>
                {
                    (right, left, false)
                }
                _ => return Ok(None),
            };

        // Only apply when the attribute side is a simple `col("value")` reference --
        // not when the attribute value is used in arithmetic, function calls, etc.
        if !is_simple_attr_value_column(attrs_op) {
            return Ok(None);
        }

        if operator == Operator::Eq && !case_sensitive {
            escape_like_literals(literal_op);
            operator = Operator::ILikeMatch;
        }

        // Extract the attribute key and attrs_id
        let (attrs_id, key) = match attrs_op.expr.eval_scope() {
            Some(DataScope::Attribute(id, key, path)) if path.is_empty() => (*id, key.clone()),
            _ => return Ok(None),
        };

        // Determine the typed attribute column for the literal's type
        let typed_col = match attr_value_column_for_expr_type(&literal_op.expr_type) {
            Some(col_name) => col_name,
            None => return Ok(None), // type not optimizable, fall back
        };

        // Extract the literal expression
        let literal_expr = match literal_op.expr.as_df_eval_expr_ref() {
            Some(expr) => expr.clone(),
            None => return Ok(None),
        };

        // Build the key filter expression.
        // For case-insensitive key matching, use ilike with escaped LIKE special chars.
        let key_filter = if self.attr_key_case_sensitive {
            col(consts::ATTRIBUTE_KEY).eq(lit(&key))
        } else {
            let escaped_key = if contains_like_pattern(&key) {
                escape_like_pattern(&key)
            } else {
                key.clone()
            };
            col(consts::ATTRIBUTE_KEY).ilike(lit(escaped_key))
        };

        // Build the value comparison expression.
        // If the attribute is on the right (literal on left), flip the operator.
        let effective_operator = if attrs_on_left {
            operator
        } else {
            flip_comparison_operator(operator)
        };

        let value_cmp = Expr::BinaryExpr(BinaryExpr::new(
            Box::new(col(typed_col)),
            effective_operator,
            Box::new(literal_expr),
        ));

        // Fuse: key_filter AND value_comparison
        let fused_expr = key_filter.and(value_cmp);

        Ok(Some(ScopedExpr::Eval {
            scope: DataScope::AttributesAll(attrs_id),
            eval: LeafEval::new_df_expr(fused_expr, false)?,
        }))
    }

    fn plan_contains(
        &self,
        contains_expr: &otel_arrow_contrib_data_engine_expressions::ContainsLogicalExpression,
        functions: &[PipelineFunction],
    ) -> Result<ScopedExpr> {
        let mut haystack = self.plan_scalar(contains_expr.get_haystack(), functions)?;
        let mut needle = self.plan_scalar(contains_expr.get_needle(), functions)?;
        // Try fused attribute contains optimization: when haystack is attributes["key"]
        // and needle is a string literal.
        if !self.record_type.is_attribute()
            && let Some(fused) = self.try_plan_fused_attr_contains(&haystack, &needle)?
        {
            return Ok(fused);
        }

        // for body column, resolve to body.str for text contains
        let mut has_body_field = is_body_planned_op(&haystack);
        if has_body_field {
            rewrite_body_expr(&mut haystack, consts::ATTRIBUTE_STR);
        }
        if is_body_planned_op(&needle) {
            rewrite_body_expr(&mut needle, consts::ATTRIBUTE_STR);
            has_body_field = true;
        }

        // for attribute-level mode, resolve col("value") to col("str") since
        // contains always operates on string columns
        if self.record_type.is_attribute() {
            if is_attr_value_column(&haystack) {
                rewrite_attr_value_column(&mut haystack, consts::ATTRIBUTE_STR);
            }
            if is_attr_value_column(&needle) {
                rewrite_attr_value_column(&mut needle, consts::ATTRIBUTE_STR);
            }
        }

        let possible_scope = try_combine_scopes(&haystack, &needle);
        if let Some(scope) = possible_scope
            && haystack.expr.is_df_eval_expr()
            && needle.expr.is_df_eval_expr()
        {
            // note: currently the InvalidPipelineError shouldn't happen, as the check to combine
            // scopes checks if the expr is a DF Eval, which is the same condition that determines
            // whether into_df_eval_expr will return Some. The error here is just being cautious
            let haystack_expr =
                haystack
                    .expr
                    .into_df_eval_expr()
                    .ok_or_else(|| Error::InvalidPipelineError {
                        cause: "invalid input to contains".into(),
                        query_location: None,
                    })?;
            let needle_expr =
                needle
                    .expr
                    .into_df_eval_expr()
                    .ok_or_else(|| Error::InvalidPipelineError {
                        cause: "invalid input to contains".into(),
                        query_location: None,
                    })?;

            let dict_downcast = haystack.requires_dict_downcast || needle.requires_dict_downcast;
            let eval = if has_body_field {
                LeafEval::new_df_expr_anyval_as_struct(
                    contains(haystack_expr, needle_expr),
                    dict_downcast,
                )?
            } else {
                LeafEval::new_df_expr_with_key_case(
                    contains(haystack_expr, needle_expr),
                    dict_downcast,
                    self.attr_key_case_sensitive,
                )?
            };
            Ok(ScopedExpr::Eval { scope, eval })
        } else {
            Ok(ScopedExpr::JoinAndEval {
                children: vec![haystack.expr, needle.expr],
                default_null_children: false,
                align_children: ChildrenAlignment::None,
                short_circuit: None,
                eval: LeafEval::new_df_expr(
                    contains(col(arg_column_name(0)), col(arg_column_name(1))),
                    true,
                )?,
            })
        }
    }

    /// Try to produce a fused attribute `contains` expression.
    ///
    /// When the haystack is `attributes["key"]` and the needle is a string literal,
    /// produces: `col("key").eq(lit("key")).and(contains(col("str"), lit("needle")))`
    fn try_plan_fused_attr_contains(
        &self,
        haystack: &PlannedOp,
        needle: &PlannedOp,
    ) -> Result<Option<ScopedExpr>> {
        // Haystack must be an attribute access, needle must be a static string literal
        let (attrs_id, key) = match haystack.expr.eval_scope() {
            Some(DataScope::Attribute(id, key, path)) if path.is_empty() => (*id, key.clone()),
            _ => return Ok(None),
        };

        if !is_simple_attr_value_column(haystack) {
            return Ok(None);
        }

        if !matches!(needle.expr.eval_scope(), Some(DataScope::StaticScalar)) {
            return Ok(None);
        }

        if !matches!(needle.expr_type, ExprLogicalType::String) {
            return Ok(None);
        }

        let needle_expr = match needle.expr.as_df_eval_expr_ref() {
            Some(expr) => expr.clone(),
            None => return Ok(None),
        };

        let key_filter = if self.attr_key_case_sensitive {
            col(consts::ATTRIBUTE_KEY).eq(lit(&key))
        } else {
            col(consts::ATTRIBUTE_KEY).ilike(lit(escape_like_pattern(&key)))
        };

        let value_contains = contains(col(consts::ATTRIBUTE_STR), needle_expr);

        let fused_expr = key_filter.and(value_contains);

        Ok(Some(ScopedExpr::Eval {
            scope: DataScope::AttributesAll(attrs_id),
            eval: LeafEval::new_df_expr(fused_expr, false)?,
        }))
    }

    fn plan_matches(
        &self,
        matches_expr: &otel_arrow_contrib_data_engine_expressions::MatchesLogicalExpression,
        functions: &[PipelineFunction],
    ) -> Result<ScopedExpr> {
        let pattern = match matches_expr.get_pattern() {
            ScalarExpression::Static(StaticScalarExpression::Regex(regex)) => regex.get_value(),
            _ => {
                return Err(Error::InvalidPipelineError {
                    cause: "expected pattern to be a static regex".into(),
                    query_location: Some(matches_expr.get_query_location().clone()),
                });
            }
        };

        let mut haystack = self.plan_scalar(matches_expr.get_haystack(), functions)?;
        // Try fused attribute matches optimization: when haystack is attributes["key"]
        // and pattern is a static regex.
        if !self.record_type.is_attribute()
            && let Some(fused) = self.try_plan_fused_attr_matches(&haystack, pattern)?
        {
            return Ok(fused);
        }

        // When the haystack cannot be evaluated directly as a DataFusion expression (for example a
        // batch-eval scalar such as a metadata access function), eval the inner expression to get
        // the columnar value then apply regex match to this single column
        if !haystack.expr.is_df_eval_expr() {
            return Ok(ScopedExpr::JoinAndEval {
                children: vec![haystack.expr],
                default_null_children: false,
                align_children: ChildrenAlignment::None,
                short_circuit: None,
                eval: LeafEval::new_df_expr(
                    regex_match_expr(pattern, col(arg_column_name(0))),
                    true,
                )?,
            });
        }

        // for body column, resolve to body.str for regex matching
        let has_body_field = is_body_planned_op(&haystack);
        if has_body_field {
            rewrite_body_expr(&mut haystack, consts::ATTRIBUTE_STR);
        }

        // for attribute-level mode, resolve col("value") to col("str") since regex
        // matching always operates on string columns
        if self.record_type.is_attribute() && is_attr_value_column(&haystack) {
            rewrite_attr_value_column(&mut haystack, consts::ATTRIBUTE_STR);
        }

        let scope = haystack
            .expr
            .eval_scope()
            .cloned()
            .unwrap_or(DataScope::Record(self.record_scope()));
        let haystack_expr =
            haystack
                .expr
                .into_df_eval_expr()
                .ok_or_else(|| Error::InvalidPipelineError {
                    cause: "invalid input to match".into(),
                    query_location: None,
                })?;

        let eval = if has_body_field {
            LeafEval::new_df_expr_anyval_as_struct(
                regex_match_expr(pattern, haystack_expr),
                haystack.requires_dict_downcast,
            )?
        } else {
            LeafEval::new_df_expr_with_key_case(
                regex_match_expr(pattern, haystack_expr),
                haystack.requires_dict_downcast,
                self.attr_key_case_sensitive,
            )?
        };

        Ok(ScopedExpr::Eval { scope, eval })
    }

    /// Try to produce a fused attribute `matches` (regex) expression.
    ///
    /// When the haystack is `attributes["key"]` and the pattern is a static regex,
    /// produces: `col("key").eq(lit("key")).and(col("str") ~ lit("pattern"))`
    fn try_plan_fused_attr_matches(
        &self,
        haystack: &PlannedOp,
        pattern: &Regex,
    ) -> Result<Option<ScopedExpr>> {
        let (attrs_id, key) = match haystack.expr.eval_scope() {
            Some(DataScope::Attribute(id, key, path)) if path.is_empty() => (*id, key.clone()),
            _ => return Ok(None),
        };

        if !is_simple_attr_value_column(haystack) {
            return Ok(None);
        }

        let key_filter = if self.attr_key_case_sensitive {
            col(consts::ATTRIBUTE_KEY).eq(lit(&key))
        } else {
            col(consts::ATTRIBUTE_KEY).ilike(lit(escape_like_pattern(&key)))
        };

        let value_regex = regex_match_expr(pattern, col(consts::ATTRIBUTE_STR));

        let fused_expr = key_filter.and(value_regex);

        Ok(Some(ScopedExpr::Eval {
            scope: DataScope::AttributesAll(attrs_id),
            eval: LeafEval::new_df_expr(fused_expr, false)?,
        }))
    }

    /// Try to plan as a batch-level type check (e.g., `is Log`).
    fn try_plan_as_type_check(
        &self,
        left_expr: &ScalarExpression,
        operator: Operator,
        right_expr: &ScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<Option<ScopedExpr>> {
        match (left_expr, operator, right_expr) {
            (
                ScalarExpression::GetRecordType(_),
                Operator::Eq,
                ScalarExpression::Static(StaticScalarExpression::String(typename_expr)),
            ) => {
                if let RecordType::DataPoint(_) = &self.record_type {
                    return Err(Error::NotYetSupportedError {
                        message: "Checking record type for data points not yet supported".into(),
                    });
                }

                let type_name = typename_expr.get_value();
                let signal_type = match type_name {
                    "Log" => SignalType::Logs,
                    "Metric" => SignalType::Metrics,
                    "Span" => SignalType::Traces,
                    other if let Ok(metric_type) = MetricType::from_str(other) => {
                        // produce a plan that simply checks if the value in the "type" column
                        // is equivalent to the metric type discriminant. This will always quickly
                        // evaluate to `None` for non-metrics batches because projection will not
                        // find such a column and the result will  be interpreted as `false` in a
                        // filtering scenario
                        return Ok(Some(ScopedExpr::Eval {
                            scope: DataScope::Record(RecordScope::Signal),
                            eval: LeafEval::new_df_expr(
                                col(consts::METRIC_TYPE).eq(lit(metric_type as u8)),
                                false,
                            )?,
                        }));
                    }
                    _ => {
                        return Err(Error::InvalidPipelineError {
                            cause: format!("Unknown stream type name {type_name}"),
                            query_location: Some(right_expr.get_query_location().clone()),
                        });
                    }
                };

                Ok(Some(ScopedExpr::Eval {
                    scope: DataScope::Record(RecordScope::Signal),
                    eval: LeafEval::BatchEval(Box::new(SignalTypePredicate::new(signal_type))),
                }))
            }

            (
                ScalarExpression::GetType(get_type_expr),
                Operator::Eq,
                ScalarExpression::Static(StaticScalarExpression::String(typename_expr)),
            ) => {
                let expr_source = self.plan_scalar(get_type_expr.get_value(), functions)?;

                let type_name = typename_expr.get_value();
                let value_type = ValueType::from_str_opt(type_name).ok_or_else(|| {
                    Error::InvalidPipelineError {
                        cause: format!("Unknown type name {type_name}"),
                        query_location: Some(right_expr.get_query_location().clone()),
                    }
                })?;

                // Array, Map, and Null types have no standalone Arrow representation --
                // they only appear as subtypes inside AnyValue struct columns. Handle
                // them via the IsTypeFunc UDF on the AnyValue discriminator.
                if matches!(
                    value_type,
                    ValueType::Array | ValueType::Map | ValueType::Null
                ) {
                    use crate::pipeline::functions::is_type::IsTypeFunc;
                    use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;

                    if !matches!(
                        expr_source.expr_type,
                        ExprLogicalType::AnyValue | ExprLogicalType::AnyValueNumeric
                    ) {
                        return Ok(Some(ScopedExpr::Eval {
                            scope: DataScope::StaticScalar,
                            eval: LeafEval::new_df_expr(lit(false), false)?,
                        }));
                    }

                    let subtype = match value_type {
                        ValueType::Array => AttributeValueType::Slice,
                        ValueType::Map => AttributeValueType::Map,
                        ValueType::Null => AttributeValueType::Empty,
                        _ => unreachable!(),
                    };

                    // TODO - need to test this kind of expression on data point fields
                    let scope = expr_source
                        .expr
                        .eval_scope()
                        .cloned()
                        .unwrap_or(DataScope::Record(self.record_scope()));
                    let source_expr = expr_source.expr.into_df_eval_expr().ok_or_else(|| {
                        Error::InvalidPipelineError {
                            cause: "invalid input to match".into(),
                            query_location: None,
                        }
                    })?;

                    let is_type_expr = Expr::ScalarFunction(ScalarFunction::new_udf(
                        Arc::new(ScalarUDF::new_from_shared_impl(Arc::new(
                            IsTypeFunc::for_any_value_subtype(subtype),
                        ))),
                        vec![source_expr],
                    ));

                    // Use eval_anyval_as_struct because the IsTypeFunc UDF
                    // operates directly on the AnyValue struct discriminator -- no
                    // type-based partitioning needed.
                    return Ok(Some(ScopedExpr::Eval {
                        scope,
                        eval: LeafEval::new_df_expr_anyval_as_struct(is_type_expr, false)?,
                    }));
                }

                let expected_type = match value_type {
                    ValueType::Boolean => ExprLogicalType::Boolean,
                    ValueType::Bytes => ExprLogicalType::Binary,
                    ValueType::DateTime => ExprLogicalType::TimestampNanosecond,
                    ValueType::Double => ExprLogicalType::Float64,
                    ValueType::Integer => ExprLogicalType::AnyInt,
                    ValueType::String => ExprLogicalType::String,
                    ValueType::TimeSpan => ExprLogicalType::DurationNanoSecond,
                    _ => {
                        return Err(Error::NotYetSupportedError {
                            message: format!(
                                "type check logical expression using type {value_type:?} not yet supported"
                            ),
                        });
                    }
                };

                if expr_source.expr_type == expected_type {
                    return Ok(Some(ScopedExpr::Eval {
                        scope: DataScope::StaticScalar,
                        eval: LeafEval::new_df_expr(lit(true), false)?,
                    }));
                }

                if expr_source.expr_type.is_concrete() {
                    return Ok(Some(ScopedExpr::Eval {
                        scope: DataScope::StaticScalar,
                        eval: LeafEval::new_df_expr(lit(false), false)?,
                    }));
                }

                // dynamic type check using IsTypeFunc UDF
                let scope = expr_source
                    .expr
                    .eval_scope()
                    .cloned()
                    .unwrap_or(DataScope::Record(self.record_scope()));
                let source_expr = expr_source.expr.into_df_eval_expr().ok_or_else(|| {
                    Error::InvalidPipelineError {
                        cause: "invalid input to type check".into(),
                        query_location: None,
                    }
                })?;

                let is_type_expr = Expr::ScalarFunction(ScalarFunction::new_udf(
                    Arc::new(ScalarUDF::new_from_shared_impl(Arc::new(IsTypeFunc::new(
                        expected_type,
                    )))),
                    vec![source_expr],
                ));

                Ok(Some(ScopedExpr::Eval {
                    scope,
                    eval: LeafEval::new_df_expr(is_type_expr, false)?,
                }))
            }

            _ => Ok(None),
        }
    }

    fn plan_type_cast_expr(
        &self,
        convert_scalar_expression: &ConvertScalarExpression,
        functions: &[PipelineFunction],
    ) -> Result<PlannedOp> {
        // TODO there are opportunities to optimize this type conversion:
        //
        // The convert expression only specifies the logical type that the eval result
        // should be converted to. For now we're naively casting to the arrow data type
        // type which will may eventually be converted to yet another type for example:
        // - if the result is being used in assignment to a dictionary field, we may need
        //   to convert the cast result to a DictionaryArray
        // - in the cast of an integer type, the type may be converted to a different int
        //   according to arithmetic conversion rules or for assignment to a field of a
        //   different type of integer.
        //
        // We may do better here by:
        // a) implementing a UDF that can do a "logical cast", and apply the cast operation
        // to only dictionary values if that is what it receives as an argument
        // b) have an expression optimizer that can check for double casts, for example to
        // different integer types or from dict to non-dict arrays multiple times, and
        // collapsing into a single cast to the final target type.

        let (expr_logical_type, arrow_type, inner) = match convert_scalar_expression {
            ConvertScalarExpression::Integer(inner) => {
                (ExprLogicalType::AnyInt, DataType::Int64, inner)
            }
            ConvertScalarExpression::String(inner) => {
                (ExprLogicalType::String, DataType::Utf8, inner)
            }
            ConvertScalarExpression::Double(inner) => {
                (ExprLogicalType::Float64, DataType::Float64, inner)
            }
            ConvertScalarExpression::Boolean(inner) => {
                (ExprLogicalType::Boolean, DataType::Boolean, inner)
            }
            other => {
                return Err(Error::NotYetSupportedError {
                    message: format!("conversion expression not yet supported {other:?}"),
                });
            }
        };

        fn cast_leaf_eval(eval: &mut LeafEval, arrow_type: DataType) -> Result<()> {
            match eval {
                LeafEval::DatafusionExpr {
                    logical_expr,
                    eval_anyval_as_struct,
                    projection_opts,
                    ..
                } => {
                    cast_expr(logical_expr, arrow_type);
                    *eval_anyval_as_struct = false;

                    // arrow-rs's "cast" implementation has a particular quirk where it will apply
                    // the cast to all the dictionary values before possibly expanding them into a
                    // non-dict encoded array. This includes dict values that are orphaned, which
                    // means if we have an expr like `attributes["stringified_int"] as Integer`,
                    // we will filter the attr record batch by this key and then must ensure there
                    // are no orphaned values in a post-filter, dict encoded values column, as
                    // these could cause the cast to unexpectedly fail
                    projection_opts.sanitize_dicts = true;

                    Ok(())
                }
                LeafEval::BatchEval(_) => {
                    // TODO add support for expressions such as `is Log as String` which would
                    // produce "true" for log batches, and false otherwise
                    //
                    // See https://github.com/open-telemetry/otel-arrow/issues/4708
                    Err(Error::NotYetSupportedError {
                        message: "casting result of batch expr eval not yet supported".into(),
                    })
                }
            }
        }

        let mut source = self.plan_scalar(inner.get_inner_expression(), functions)?;
        source.expr_type = expr_logical_type.clone();

        match &mut source.expr {
            ScopedExpr::BitmapAnd(_, _) | ScopedExpr::BitmapOr(_, _) | ScopedExpr::BitmapNot(_) => {
                let mut eval = LeafEval::new_df_expr(col(arg_column_name(0)), false)?;
                cast_leaf_eval(&mut eval, arrow_type)?;
                source.expr = ScopedExpr::JoinAndEval {
                    children: vec![source.expr],
                    eval,
                    default_null_children: false,
                    align_children: ChildrenAlignment::None,
                    short_circuit: None,
                };
            }
            ScopedExpr::Eval { eval, .. } | ScopedExpr::JoinAndEval { eval, .. } => {
                cast_leaf_eval(eval, arrow_type)?;
            }
        }

        Ok(source)
    }

    /// Build a binary operation as either a single `Eval` (same-scope) or `JoinAndEval`
    /// (cross-scope).
    fn build_binary_expr(
        &self,
        left: PlannedOp,
        operator: Operator,
        right: PlannedOp,
        dict_downcast: bool,
    ) -> Result<ScopedExpr> {
        let possible_scope = try_combine_scopes(&left, &right);

        match (possible_scope, left.expr, right.expr) {
            // If same scope and both sides are datafusion exprs, combine into a single df expr
            (
                Some(scope),
                ScopedExpr::Eval {
                    eval:
                        LeafEval::DatafusionExpr {
                            logical_expr: left_df_expr,
                            ..
                        },
                    ..
                },
                ScopedExpr::Eval {
                    eval:
                        LeafEval::DatafusionExpr {
                            logical_expr: right_df_expr,
                            ..
                        },
                    ..
                },
            ) => Ok(ScopedExpr::Eval {
                scope,
                eval: LeafEval::new_df_expr_with_key_case(
                    Expr::BinaryExpr(BinaryExpr::new(
                        Box::new(left_df_expr),
                        operator,
                        Box::new(right_df_expr),
                    )),
                    dict_downcast,
                    self.attr_key_case_sensitive,
                )?,
            }),

            // otherwise evaluate both sides as OTAP query-engine exprs and join the results
            (_, left_expr, right_expr) => Ok(ScopedExpr::JoinAndEval {
                children: vec![left_expr, right_expr],
                default_null_children: false,
                align_children: ChildrenAlignment::None,
                short_circuit: None,
                eval: LeafEval::new_df_expr(
                    Expr::BinaryExpr(BinaryExpr::new(
                        Box::new(col(arg_column_name(0))),
                        operator,
                        Box::new(col(arg_column_name(1))),
                    )),
                    dict_downcast,
                )?,
            }),
        }
    }

    /// Build either an `Eval` or `JoinAndEval` node depending on the function arg scope.
    fn build_eval_or_join(
        &self,
        expr: Expr,
        scope: FunctionArgScope,
        _eval_scope: Option<DataScope>,
        dict_downcast: bool,
    ) -> Result<ScopedExpr> {
        match scope {
            FunctionArgScope::Combined(scope) => Ok(ScopedExpr::Eval {
                scope,
                eval: LeafEval::new_df_expr_with_key_case(
                    expr,
                    dict_downcast,
                    self.attr_key_case_sensitive,
                )?,
            }),
            FunctionArgScope::Join(children) => Ok(ScopedExpr::JoinAndEval {
                children,
                default_null_children: false,
                align_children: ChildrenAlignment::None,
                short_circuit: None,
                eval: LeafEval::new_df_expr(expr, dict_downcast)?,
            }),
        }
    }
}

/// Compute the coarsest alignment target that preserves all rows across `coalesce` children
/// without aligning coarser scopes (scalars, single-level resource/scope attributes) down to the
/// root record.
///
/// Mixed `ResourceAttrs` and `ScopeAttrs` promote to `ChildrenAlignment::Record` because a single
/// `scope.id` can be shared across multiple resources in OTAP, so scope IDs do not uniquely
/// identify a resource.
fn coalesce_children_alignment(
    children: &[ScopedExpr],
    record_type: &RecordType,
) -> Result<ChildrenAlignment> {
    let mut alignment = ChildrenAlignment::None;
    for child in children {
        match child.effective_value_scope(record_type)?.as_ref() {
            DataScope::StaticScalar => {}
            DataScope::Attribute(AttributesIdentifier::NonRecord(payload_type), _, _) => {
                alignment = match (alignment, *payload_type) {
                    (ChildrenAlignment::None, pt) => ChildrenAlignment::NonRecordAttrs(pt),
                    (ChildrenAlignment::NonRecordAttrs(existing), pt) if existing == pt => {
                        ChildrenAlignment::NonRecordAttrs(existing)
                    }
                    _ => return Ok(ChildrenAlignment::Record),
                };
            }
            DataScope::Record(_)
            | DataScope::RootParent(_)
            | DataScope::Attribute(AttributesIdentifier::Record(_), _, _)
            | DataScope::AttributesAll(_) => {
                return Ok(ChildrenAlignment::Record);
            }
        }
    }
    Ok(alignment)
}

/// Result of checking if function arguments share a scope.
enum FunctionArgScope {
    /// All args share a combinable scope.
    Combined(DataScope),
    /// Args require a joining data with different scopes.
    Join(Vec<ScopedExpr>),
}

impl ScopedExpr {
    /// If this is an `Eval` node, return a reference to its scope.
    pub(crate) fn eval_scope(&self) -> Option<&DataScope> {
        match self {
            Self::Eval { scope, .. } => Some(scope),
            _ => None,
        }
    }

    /// returns the scope of the data that would be produced if this Expr was evaluated to
    /// produce a scoped value
    ///
    /// # Arguments
    /// - `record_type` - the root record type for which the expression would be evaluated.
    pub(crate) fn effective_value_scope(
        &self,
        record_type: &RecordType,
    ) -> Result<Cow<'_, DataScope>> {
        match self {
            Self::Eval { scope, .. } => Ok(Cow::Borrowed(scope)),
            Self::JoinAndEval {
                children,
                align_children,
                ..
            } => {
                if children.is_empty() {
                    return Err(Error::InvalidPipelineError {
                        cause:
                            "Error computing expr scope. invalid join eval passed with no children"
                                .into(),
                        query_location: None,
                    });
                }

                match align_children {
                    ChildrenAlignment::Record => {
                        let record_scope = match record_type {
                            RecordType::DataPoint(_) => {
                                RecordScope::Child(ChildRecordKind::DataPoint)
                            }
                            _ => RecordScope::Signal,
                        };
                        return Ok(Cow::Owned(DataScope::Record(record_scope)));
                    }
                    ChildrenAlignment::NonRecordAttrs(payload_type) => {
                        return Ok(Cow::Owned(DataScope::Attribute(
                            AttributesIdentifier::NonRecord(*payload_type),
                            String::new(),
                            Vec::new(),
                        )));
                    }
                    ChildrenAlignment::None => {}
                }

                let mut curr_scope = children[0].effective_value_scope(record_type)?;

                // compute the data scope of what will be produced when the children are join:
                for child in children.iter().skip(1) {
                    let next_scope = child.effective_value_scope(record_type)?;
                    curr_scope = match (curr_scope.as_ref(), next_scope.as_ref()) {
                        (_, DataScope::StaticScalar | DataScope::AttributesAll(_)) => curr_scope,
                        (DataScope::StaticScalar | DataScope::AttributesAll(_), _) => next_scope,
                        (
                            DataScope::Attribute(left_attrs_id, _, _),
                            DataScope::Attribute(right_attrs_id, _, _),
                        ) => {
                            if left_attrs_id == right_attrs_id {
                                curr_scope
                            } else if is_one_to_many(left_attrs_id, right_attrs_id) {
                                next_scope
                            } else {
                                curr_scope
                            }
                        }
                        (
                            DataScope::Record(_) | DataScope::RootParent(_),
                            DataScope::Attribute(_, _, _),
                        ) => curr_scope,
                        (
                            DataScope::Attribute(attr_id, _, _),
                            DataScope::Record(_) | DataScope::RootParent(_),
                        ) => match attr_id {
                            AttributesIdentifier::Record(_) => curr_scope,
                            AttributesIdentifier::NonRecord(_) => next_scope,
                        },

                        // rest always have record alignment
                        (DataScope::Record(_), DataScope::Record(_)) => curr_scope,
                        (DataScope::RootParent(_), DataScope::Record(_)) => curr_scope,
                        (DataScope::Record(_), DataScope::RootParent(_)) => curr_scope,
                        (DataScope::RootParent(_), DataScope::RootParent(_)) => curr_scope,
                    }
                }

                Ok(curr_scope)
            }
            Self::BitmapAnd(_, _) | Self::BitmapOr(_, _) | Self::BitmapNot(_) => {
                let record_scope = match record_type {
                    RecordType::DataPoint(_) => RecordScope::Child(ChildRecordKind::DataPoint),
                    _ => RecordScope::Signal,
                };
                Ok(Cow::Owned(DataScope::Record(record_scope)))
            }
        }
    }

    /// Consume an `Eval(DatafusionExpr)` node and return its DataFusion logical expression.
    /// Returns `None` for non-`Eval` or `LeafEval::BatchPredicate` variants.
    pub(crate) fn into_df_eval_expr(self) -> Option<Expr> {
        match self {
            Self::Eval {
                eval: LeafEval::DatafusionExpr { logical_expr, .. },
                ..
            } => Some(logical_expr),
            _ => None,
        }
    }

    /// If this is an `Eval(DatafusionExpr)` node, return a reference to its DataFusion logical
    /// expression. Returns `None` for non-`Eval` or `BatchPredicate` variants.
    pub(crate) fn as_df_eval_expr_ref(&self) -> Option<&Expr> {
        match self {
            Self::Eval {
                eval: LeafEval::DatafusionExpr { logical_expr, .. },
                ..
            } => Some(logical_expr),
            _ => None,
        }
    }

    pub(crate) fn is_df_eval_expr(&self) -> bool {
        matches!(
            self,
            Self::Eval {
                eval: LeafEval::DatafusionExpr { .. },
                ..
            }
        )
    }
}

/// Build `regex_match(haystack)` with the pattern compiled once here rather than per batch
/// (DataFusion's `Operator::RegexMatch` recompiles a scalar pattern on every evaluation).
fn regex_match_expr(pattern: &Regex, haystack: Expr) -> Expr {
    Expr::ScalarFunction(ScalarFunction::new_udf(
        Arc::new(ScalarUDF::new_from_impl(RegexMatchFunc::new(
            pattern.clone(),
        ))),
        vec![haystack],
    ))
}

fn is_literal_eval(plan: &PlannedOp) -> bool {
    matches!(
        plan.expr,
        ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr {
                logical_expr: Expr::Literal(_, _),
                ..
            },
            ..
        }
    )
}

/// Try to combine the scopes of two `PlannedOp`s. Returns `Some(scope)` if they're
/// combinable (same scope or one is scalar), `None` if they require a join.
fn try_combine_scopes(left: &PlannedOp, right: &PlannedOp) -> Option<DataScope> {
    let left_scope = left.expr.eval_scope()?;
    let right_scope = right.expr.eval_scope()?;

    if left_scope.can_combine(right_scope) {
        Some(if !left_scope.is_scalar() {
            left_scope.clone()
        } else {
            right_scope.clone()
        })
    } else {
        None
    }
}

/// Extract mutable references to the DataFusion expr and type from two `PlannedOp`s
/// for type coercion. Returns `None` for fields that aren't accessible (non-Eval nodes).
fn extract_coercion_parts<'a>(
    left: &'a mut PlannedOp,
    right: &'a mut PlannedOp,
) -> (
    Option<&'a mut Expr>,
    Option<&'a mut Expr>,
    Option<&'a mut ExprLogicalType>,
    Option<&'a mut ExprLogicalType>,
) {
    let left_expr = match &mut left.expr {
        ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr { logical_expr, .. },
            ..
        } => Some(logical_expr as &mut Expr),
        _ => None,
    };
    let right_expr = match &mut right.expr {
        ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr { logical_expr, .. },
            ..
        } => Some(logical_expr as &mut Expr),
        _ => None,
    };
    let left_type = Some(&mut left.expr_type);
    let right_type = Some(&mut right.expr_type);
    (left_expr, right_expr, left_type, right_type)
}

/// If the `PlannedOp` is a string literal `Eval`, escape LIKE special characters in it.
fn escape_like_literals(planned: &mut PlannedOp) {
    if let ScopedExpr::Eval {
        eval:
            LeafEval::DatafusionExpr {
                logical_expr: Expr::Literal(ScalarValue::Utf8(Some(s)), _),
                ..
            },
        ..
    } = &mut planned.expr
        && contains_like_pattern(s)
    {
        *s = escape_like_pattern(s);
    }
}

/// Check whether a string contains LIKE-pattern special characters (`%`, `_`, `\`).
fn contains_like_pattern(pattern: &str) -> bool {
    memchr::memchr3(b'%', b'_', b'\\', pattern.as_bytes()).is_some()
}

/// Escape LIKE-pattern special characters in a string by prefixing them with `\`.
fn escape_like_pattern(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch == '%' || ch == '_' || ch == '\\' {
            result.push('\\');
        }
        result.push(ch);
    }
    result
}

/// Check if a `ScalarExpression` is a null literal.
fn is_null_literal(expr: &ScalarExpression) -> bool {
    matches!(
        expr,
        ScalarExpression::Static(StaticScalarExpression::Null(_))
    )
}

/// Check if a `PlannedOp` is a body column reference (Eval on root scope with `col("body")`
/// expression and AnyValue type).
fn is_body_planned_op(planned: &PlannedOp) -> bool {
    planned.expr_type == ExprLogicalType::AnyValue
        && matches!(
            &planned.expr,
            ScopedExpr::Eval {
                scope: DataScope::Record(RecordScope::Signal),
                eval: LeafEval::DatafusionExpr { logical_expr: Expr::Column(c), .. },
            } if c.name() == crate::consts::BODY_FIELD_NAME
        )
}

/// Check if a `PlannedOp` is a simple attribute value column reference.
///
/// Returns `true` if this is an attribute-scoped `Eval` with a simple `col("value")`
/// expression -- the pattern produced by `plan_scalar` for `attributes["key"]`.
///
/// Returns `false` if the attribute value has been used in arithmetic, function calls,
/// or other complex expressions that require the actual typed value column to be
/// materialized.
fn is_simple_attr_value_column(planned: &PlannedOp) -> bool {
    matches!(
        &planned.expr,
        ScopedExpr::Eval {
            scope: DataScope::Attribute(_, _, _),
            eval: LeafEval::DatafusionExpr { logical_expr: Expr::Column(c), .. },
        } if c.name() == VALUE_COLUMN_NAME
    )
}

/// Check if a `PlannedOp` is a `col("value")` reference (used in attribute-level pipelines
/// where `"value"` is a virtual column that must be resolved to a concrete typed column).
fn is_attr_value_column(planned: &PlannedOp) -> bool {
    matches!(
        &planned.expr,
        ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr { logical_expr: Expr::Column(c), .. },
            ..
        } if c.name() == crate::consts::VALUE_FIELD_NAME
    )
}

/// When operating inside `apply attributes { ... }`, resolve the virtual `"value"` column
/// to the concrete typed attribute column (`str`, `int`, `double`, `bool`) based on the
/// type of the other operand. For example, `value > 10` becomes `int > 10`.
///
/// This replaces the `AttrValueColumnSelectionOptimizer` from the old filter planning path.
fn resolve_attr_value_column_in_planned_ops(left: &mut PlannedOp, right: &mut PlannedOp) {
    if is_attr_value_column(left)
        && let Some(col_name) = get_literal_any_val_field(right)
    {
        rewrite_attr_value_column(left, col_name);
        return;
    }

    if is_attr_value_column(right)
        && let Some(col_name) = get_literal_any_val_field(left)
    {
        rewrite_attr_value_column(right, col_name);
    }
}

/// Rewrite a `PlannedOp`'s expression from `col("value")` to `col(field_name)` (e.g.,
/// `col("str")`, `col("int")`).
fn rewrite_attr_value_column(planned: &mut PlannedOp, field_name: &str) {
    if let ScopedExpr::Eval {
        eval:
            LeafEval::DatafusionExpr {
                logical_expr,
                physical_expr,
                projection,
                ..
            },
        ..
    } = &mut planned.expr
    {
        let new_expr = col(field_name);
        *logical_expr = new_expr.clone();
        *physical_expr = None; // reset lazy physical expr
        if let Ok(new_proj) = Projection::try_new(&new_expr) {
            *projection = new_proj;
        }

        // update the expr type based on the column
        planned.expr_type = match field_name {
            consts::ATTRIBUTE_STR => ExprLogicalType::String,
            consts::ATTRIBUTE_INT => ExprLogicalType::Int64,
            consts::ATTRIBUTE_DOUBLE => ExprLogicalType::Float64,
            consts::ATTRIBUTE_BOOL => ExprLogicalType::Boolean,
            _ => ExprLogicalType::AnyValue,
        };
    }
}

/// When one side of a comparison is the `body` column (AnyValue type) and the other is a
/// typed literal, rewrite the body side's DataFusion expression from `col("body")` to
/// `col("body").field("str")` (or the appropriate sub-field based on the literal type).
fn resolve_body_field_in_planned_ops(left: &mut PlannedOp, right: &mut PlannedOp) {
    // body == literal: rewrite body
    if is_body_planned_op(left)
        && let Some(field_name) = get_literal_any_val_field(right)
    {
        rewrite_body_expr(left, field_name);
        return;
    }

    // literal == body: rewrite body
    if is_body_planned_op(right)
        && let Some(field_name) = get_literal_any_val_field(left)
    {
        rewrite_body_expr(right, field_name);
    }
}

/// If the `PlannedOp` is a static literal, return the AnyValue sub-field name for its type.
fn get_literal_any_val_field(planned: &PlannedOp) -> Option<&'static str> {
    attr_value_column_for_expr_type(&planned.expr_type)
}

/// Map an `ExprLogicalType` to the corresponding attribute value column name.
///
/// Returns the column name in the OTAP attributes RecordBatch schema for this type:
/// - String -> "str"
/// - Int32/Int64/AnyInt -> "int"
/// - Float64 -> "double"
/// - Boolean -> "bool"
fn attr_value_column_for_expr_type(expr_type: &ExprLogicalType) -> Option<&'static str> {
    use otel_arrow_dfe_pdata::schema::consts as pdata_consts;

    match expr_type {
        ExprLogicalType::String => Some(pdata_consts::ATTRIBUTE_STR),
        ExprLogicalType::AnyInt | ExprLogicalType::Int32 | ExprLogicalType::Int64 => {
            Some(pdata_consts::ATTRIBUTE_INT)
        }
        ExprLogicalType::Float64 => Some(pdata_consts::ATTRIBUTE_DOUBLE),
        ExprLogicalType::Boolean => Some(pdata_consts::ATTRIBUTE_BOOL),
        _ => None,
    }
}

/// Flip comparison operators for cases where the operand positions are swapped.
///
/// When we detect `"literal" > attributes["x"]` but want to express it as
/// `attributes["x"] < "literal"`, we need to flip the operator.
fn flip_comparison_operator(op: Operator) -> Operator {
    match op {
        Operator::Gt => Operator::Lt,
        Operator::GtEq => Operator::LtEq,
        Operator::Lt => Operator::Gt,
        Operator::LtEq => Operator::GtEq,
        // Eq, NotEq, etc. are symmetric
        other => other,
    }
}

/// Rewrite a body `PlannedOp`'s expression from `col("body")` to
/// `col("body").field(field_name)`.
fn rewrite_body_expr(planned: &mut PlannedOp, field_name: &str) {
    use datafusion::functions::core::expr_ext::FieldAccessor;

    if let ScopedExpr::Eval {
        eval:
            LeafEval::DatafusionExpr {
                logical_expr,
                physical_expr,
                projection,
                eval_anyval_as_struct,
                ..
            },
        ..
    } = &mut planned.expr
    {
        let new_expr = col(crate::consts::BODY_FIELD_NAME).field(field_name);
        *logical_expr = new_expr.clone();
        *physical_expr = None; // reset lazy physical expr
        *eval_anyval_as_struct = false;
        if let Ok(new_proj) = Projection::try_new(&new_expr) {
            *projection = new_proj;
        }

        // update the expr type based on the field
        planned.expr_type = match field_name {
            consts::ATTRIBUTE_STR => ExprLogicalType::String,
            consts::ATTRIBUTE_INT => ExprLogicalType::Int64,
            consts::ATTRIBUTE_DOUBLE => ExprLogicalType::Float64,
            consts::ATTRIBUTE_BOOL => ExprLogicalType::Boolean,
            _ => ExprLogicalType::AnyValue,
        };
    }
}

/// Returns the `downcast_dicts` option from the inner `LeafEval::DatafusionExpr` projection
/// options, if this is an `Eval(DatafusionExpr)` node. Returns `false` otherwise.
pub(crate) fn leaf_requires_dict_downcast(expr: &ScopedExpr) -> bool {
    match expr {
        ScopedExpr::Eval {
            eval: LeafEval::DatafusionExpr {
                projection_opts, ..
            },
            ..
        } => projection_opts.downcast_dicts,
        _ => false,
    }
}

#[cfg(test)]
mod test {
    use std::sync::LazyLock;

    use super::*;

    use datafusion::common::cast::as_boolean_array;
    use datafusion::logical_expr::ColumnarValue;
    use datafusion::scalar::ScalarValue;
    use otel_arrow_contrib_data_engine_expressions::{
        EqualToLogicalExpression, GetRecordTypeScalarExpression, GreaterThanLogicalExpression,
        IntegerScalarExpression, NotLogicalExpression, QueryLocation, SourceScalarExpression,
        ValueAccessor,
    };
    use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;
    use otel_arrow_dfe_pdata::proto::OtlpProtoMessage;
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogRecord;
    use otel_arrow_dfe_pdata::testing::round_trip::{otlp_to_otap, to_logs_data};

    use crate::pipeline::expr::eval::EvalContext;
    use crate::pipeline::expr::{DataScope, ScopedExpr, ShortCircuitStrategy};
    use crate::pipeline::id_mask::IdMask;
    use crate::pipeline::planner::{AttributesIdentifier, SignalContext};
    use crate::pipeline::state::ExecutionState;
    use crate::pipeline::{Pipeline, SignalKind};

    fn ql() -> QueryLocation {
        QueryLocation::new_fake()
    }

    fn make_column_expr(col_name: &str) -> ScalarExpression {
        ScalarExpression::Source(SourceScalarExpression::new(
            ql(),
            ValueAccessor::new_with_selectors(vec![ScalarExpression::Static(
                StaticScalarExpression::String(StringScalarExpression::new(ql(), col_name)),
            )]),
        ))
    }

    fn make_attr_expr(key: &str) -> ScalarExpression {
        ScalarExpression::Source(SourceScalarExpression::new(
            ql(),
            ValueAccessor::new_with_selectors(vec![
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(ql(), "attributes"),
                )),
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(ql(), key),
                )),
            ]),
        ))
    }

    fn make_int_literal(v: i64) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::Integer(
            IntegerScalarExpression::new(ql(), v),
        ))
    }

    fn make_string_literal(s: &str) -> ScalarExpression {
        ScalarExpression::Static(StaticScalarExpression::String(StringScalarExpression::new(
            ql(),
            s,
        )))
    }

    fn make_expr_planner(
        attr_key_case_sensitive: bool,
        record_type: RecordType,
    ) -> ExprPlanner<'static> {
        static DEFAULT_NODE_BINDINGS: LazyLock<NodeBindings> = LazyLock::new(NodeBindings::default);
        ExprPlanner::new(attr_key_case_sensitive, record_type, &DEFAULT_NODE_BINDINGS)
    }

    /// Test OTAP batch: 3 log records with severity fields and attributes.
    fn test_otap() -> otel_arrow_dfe_pdata::OtapArrowRecords {
        let logs = to_logs_data(vec![
            LogRecord::build()
                .severity_text("WARN")
                .severity_number(13)
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .event_name("e1")
                .finish(),
            LogRecord::build()
                .severity_text("ERROR")
                .severity_number(17)
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("b"))])
                .event_name("e2")
                .finish(),
            LogRecord::build()
                .severity_text("WARN")
                .severity_number(13)
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .event_name("e3")
                .finish(),
        ]);
        otlp_to_otap(&OtlpProtoMessage::Logs(logs))
    }

    #[test]
    fn test_plan_column_reference() {
        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );
        let expr = make_column_expr("severity_text");
        let planned = planner.plan_scalar(&expr, &[]).unwrap();

        // should produce an Eval with Root scope
        assert!(matches!(
            planned.expr,
            ScopedExpr::Eval {
                scope: DataScope::Record(RecordScope::Signal),
                ..
            }
        ));
        assert_eq!(planned.expr_type, ExprLogicalType::String);

        // execute and verify
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = planned.expr;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        assert_eq!(result.scope, DataScope::Record(RecordScope::Signal));

        // should have 3 string values
        match &result.values {
            ColumnarValue::Array(arr) => assert_eq!(arr.len(), 3),
            other => panic!("expected array, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_attribute_access() {
        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));
        let expr = make_attr_expr("x");
        let planned = planner.plan_scalar(&expr, &[]).unwrap();

        assert!(matches!(
            planned.expr,
            ScopedExpr::Eval {
                scope: DataScope::Attribute(
                    AttributesIdentifier::Record(RecordScope::Signal),
                    _,
                    _
                ),
                ..
            }
        ));
        assert_eq!(planned.expr_type, ExprLogicalType::AnyValue);

        // execute and verify
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = planned.expr;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        assert!(matches!(
            result.scope,
            DataScope::Attribute(AttributesIdentifier::Record(RecordScope::Signal), _, _)
        ));
        // 3 attribute rows (one per log record, each has key "x")
        match &result.values {
            ColumnarValue::Array(arr) => assert_eq!(arr.len(), 3),
            other => panic!("expected array, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_static_literal() {
        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));
        let expr = make_int_literal(42);
        let planned = planner.plan_scalar(&expr, &[]).unwrap();

        assert!(matches!(
            planned.expr,
            ScopedExpr::Eval {
                scope: DataScope::StaticScalar,
                ..
            }
        ));
        assert_eq!(planned.expr_type, ExprLogicalType::AnyInt);

        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = planned.expr;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        match &result.values {
            ColumnarValue::Scalar(ScalarValue::Int64(Some(42))) => {}
            other => panic!("expected Int64(42), got {other:?}"),
        }
    }

    #[test]
    fn test_plan_same_scope_arithmetic() {
        use otel_arrow_contrib_data_engine_expressions::{
            BinaryMathematicalScalarExpression, MathScalarExpression,
        };

        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );
        let left = make_column_expr("severity_number");
        let right = make_int_literal(2);
        let binary = BinaryMathematicalScalarExpression::new(ql(), left, right);
        let expr = ScalarExpression::Math(MathScalarExpression::Add(binary));

        let planned = planner.plan_scalar(&expr, &[]).unwrap();

        // same scope (root + scalar) -> single Eval with Root scope
        assert!(matches!(
            planned.expr,
            ScopedExpr::Eval {
                scope: DataScope::Record(RecordScope::Signal),
                ..
            }
        ));

        // execute and verify: severity_numbers are [13, 17, 13], +2 = [15, 19, 15]
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = planned.expr;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        match &result.values {
            ColumnarValue::Array(arr) => {
                assert_eq!(arr.len(), 3);
            }
            other => panic!("expected array, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Test 5: Cross-scope arithmetic -> JoinAndEval
    // -----------------------------------------------------------------------

    #[test]
    fn test_plan_cross_scope_arithmetic() {
        use otel_arrow_contrib_data_engine_expressions::{
            BinaryMathematicalScalarExpression, MathScalarExpression,
        };

        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );
        let left = make_column_expr("severity_number");
        let right = make_attr_expr("x");
        let binary = BinaryMathematicalScalarExpression::new(ql(), left, right);
        let expr = ScalarExpression::Math(MathScalarExpression::Add(binary));

        let planned = planner.plan_scalar(&expr, &[]).unwrap();

        // different scopes (root + attrs) -> JoinAndEval
        assert!(matches!(planned.expr, ScopedExpr::JoinAndEval { .. }));
    }

    #[test]
    fn test_plan_same_scope_comparison() {
        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );
        let left = make_column_expr("severity_text");
        let right = make_string_literal("WARN");

        let eq_expr = EqualToLogicalExpression::new(ql(), left, right, false);
        let logical = LogicalExpression::EqualTo(eq_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // same scope (root + scalar) -> single Eval with Root scope
        assert!(matches!(
            op,
            ScopedExpr::Eval {
                scope: DataScope::Record(RecordScope::Signal),
                ..
            }
        ));

        // execute and verify: rows 0 and 2 have severity_text="WARN"
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = op;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        let bool_arr = as_boolean_array(match &result.values {
            ColumnarValue::Array(arr) => arr,
            other => panic!("expected array, got {other:?}"),
        })
        .unwrap();
        assert!(bool_arr.value(0));
        assert!(!bool_arr.value(1));
        assert!(bool_arr.value(2));
    }

    #[test]
    fn test_plan_and_two_root_predicates() {
        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        // severity_text == "WARN" AND severity_number > 10
        let left_eq = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_column_expr("severity_text"),
            make_string_literal("WARN"),
            false,
        ));
        let right_gt = LogicalExpression::GreaterThan(GreaterThanLogicalExpression::new(
            ql(),
            make_column_expr("severity_number"),
            make_int_literal(10),
        ));

        let and_expr = otel_arrow_contrib_data_engine_expressions::AndLogicalExpression::new(
            ql(),
            left_eq,
            right_gt,
        );
        let logical = LogicalExpression::And(and_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // should be a Eval because they're a combinable source
        assert!(matches!(op, ScopedExpr::Eval { .. }));

        // execute and verify: all 3 rows have severity_number > 10 AND severity_text="WARN"
        // -> rows 0 and 2 pass (row 1 has severity_text="ERROR")
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 should pass");
                assert!(!bitmap.contains(1), "row 1 (ERROR) should not pass");
                assert!(bitmap.contains(2), "row 2 should pass");
            }
            other => panic!("expected Some bitmap, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_signal_type_check() {
        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        let get_record_type =
            ScalarExpression::GetRecordType(GetRecordTypeScalarExpression::new(ql()));
        let type_name = make_string_literal("Log");
        let eq_expr = EqualToLogicalExpression::new(ql(), get_record_type, type_name, false);
        let logical = LogicalExpression::EqualTo(eq_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // should produce an Eval(BatchPredicate)
        assert!(matches!(
            op,
            ScopedExpr::Eval {
                eval: LeafEval::BatchEval(_),
                ..
            }
        ));

        // on a logs batch -> IdMask::All
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();
        assert_eq!(result.mask, IdMask::All);
    }

    #[test]
    fn test_plan_scalar_logical() {
        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        // Logical(severity_text == "WARN") as a scalar expression
        let inner = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_column_expr("severity_text"),
            make_string_literal("WARN"),
            false,
        ));
        let expr = ScalarExpression::Logical(Box::new(inner));

        let planned = planner.plan_scalar(&expr, &[]).unwrap();
        assert_eq!(planned.expr_type, ExprLogicalType::Boolean);

        // execute and verify it produces a boolean result
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut op = planned.expr;
        let result = op.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();

        // the value should be a boolean array
        let bool_arr = as_boolean_array(match &result.values {
            ColumnarValue::Array(arr) => arr,
            other => panic!("expected array, got {other:?}"),
        })
        .unwrap();
        assert!(bool_arr.value(0));
        assert!(!bool_arr.value(1));
        assert!(bool_arr.value(2));
    }

    #[test]
    fn test_plan_not() {
        let planner = make_expr_planner(
            false,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        let inner = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_column_expr("severity_text"),
            make_string_literal("WARN"),
            false,
        ));
        let not_expr = NotLogicalExpression::new(ql(), inner);
        let logical = LogicalExpression::Not(not_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();
        // should be eval b/c it's a combinable source
        assert!(matches!(op, ScopedExpr::Eval { .. }));

        // execute: NOT(WARN) should match row 1 (ERROR)
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        // not(Some({0, 2})) = matches everything except 0 and 2 = matches 1
        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(!bitmap.contains(0), "0 in negated set");
                assert!(bitmap.contains(1), "1 not in negated set");
                assert!(!bitmap.contains(2), "2 in negated set");
            }
            other => panic!("expected NotSome, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_fused_attr_eq_string() {
        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        // attributes["x"] == "a"
        let attr_expr = make_attr_expr("x");
        let literal_expr = make_string_literal("a");
        let eq_expr = EqualToLogicalExpression::new(ql(), attr_expr, literal_expr, false);
        let logical = LogicalExpression::EqualTo(eq_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // Should produce an Eval with AttributesUnfiltered scope (fused optimization)
        assert!(matches!(
            op,
            ScopedExpr::Eval {
                scope: DataScope::AttributesAll(AttributesIdentifier::Record(RecordScope::Signal)),
                ..
            }
        ));

        // Execute and verify: rows 0 and 2 have x="a", row 1 has x="b"
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 (x=a) should pass");
                assert!(!bitmap.contains(1), "row 1 (x=b) should not pass");
                assert!(bitmap.contains(2), "row 2 (x=a) should pass");
            }
            other => panic!("expected Some bitmap, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_fused_attr_eq_literal_on_left() {
        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        // "a" == attributes["x"] (literal on left)
        let literal_expr = make_string_literal("a");
        let attr_expr = make_attr_expr("x");
        let eq_expr = EqualToLogicalExpression::new(ql(), literal_expr, attr_expr, false);
        let logical = LogicalExpression::EqualTo(eq_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // Should still produce fused optimization
        assert!(matches!(
            op,
            ScopedExpr::Eval {
                scope: DataScope::AttributesAll(AttributesIdentifier::Record(RecordScope::Signal)),
                ..
            }
        ));

        // Execute and verify
        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 should pass");
                assert!(!bitmap.contains(1), "row 1 should not pass");
                assert!(bitmap.contains(2), "row 2 should pass");
            }
            other => panic!("expected Some bitmap, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_fused_attr_gt_integer() {
        use otel_arrow_contrib_data_engine_expressions::GreaterThanLogicalExpression;

        // Test batch with integer attributes
        let logs = to_logs_data(vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("count", AnyValue::new_int(10))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("count", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("count", AnyValue::new_int(20))])
                .finish(),
        ]);
        let otap = otlp_to_otap(&OtlpProtoMessage::Logs(logs));

        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        // attributes["count"] > 7
        let attr_expr = make_attr_expr("count");
        let literal_expr = make_int_literal(7);
        let gt_expr = GreaterThanLogicalExpression::new(ql(), attr_expr, literal_expr);
        let logical = LogicalExpression::GreaterThan(gt_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // Should produce fused optimization
        assert!(matches!(
            op,
            ScopedExpr::Eval {
                scope: DataScope::AttributesAll(AttributesIdentifier::Record(RecordScope::Signal)),
                ..
            }
        ));

        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 (count=10 > 7) should pass");
                assert!(!bitmap.contains(1), "row 1 (count=5 < 7) should not pass");
                assert!(bitmap.contains(2), "row 2 (count=20 > 7) should pass");
            }
            other => panic!("expected Some bitmap, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_fused_attr_two_attrs_combined_with_and() {
        // attributes["x"] == "a" AND attributes["x"] == "a" (same key, same value)
        // Both should use fused paths and then BitmapAnd combines them

        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        let left = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_attr_expr("x"),
            make_string_literal("a"),
            false,
        ));
        let right = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_attr_expr("x"),
            make_string_literal("a"),
            false,
        ));

        let and_expr = otel_arrow_contrib_data_engine_expressions::AndLogicalExpression::new(
            ql(),
            left,
            right,
        );
        let logical = LogicalExpression::And(and_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // Should be BitmapAnd of two fused evals
        assert!(matches!(op, ScopedExpr::BitmapAnd(_, _)));

        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 should pass");
                assert!(!bitmap.contains(1), "row 1 should not pass");
                assert!(bitmap.contains(2), "row 2 should pass");
            }
            other => panic!("expected Some bitmap, got {other:?}"),
        }
    }

    #[test]
    fn test_plan_no_fused_for_attr_plus_arithmetic() {
        // attributes["x"] + 2 > 5 should NOT use fused path (attribute in arithmetic)
        // But just attributes["x"] > 5 SHOULD use fused path

        use otel_arrow_contrib_data_engine_expressions::{
            BinaryMathematicalScalarExpression, GreaterThanLogicalExpression, MathScalarExpression,
        };

        let logs = to_logs_data(vec![
            LogRecord::build()
                .severity_text("INFO")
                .attributes(vec![KeyValue::new("num", AnyValue::new_int(10))])
                .finish(),
        ]);
        let otap = otlp_to_otap(&OtlpProtoMessage::Logs(logs));

        let planner = make_expr_planner(false, RecordType::Signal(SignalContext::All));

        // attributes["num"] + 2 > 5
        let attr_expr = make_attr_expr("num");
        let two = make_int_literal(2);
        let add_expr = BinaryMathematicalScalarExpression::new(ql(), attr_expr, two);
        let math_expr = ScalarExpression::Math(MathScalarExpression::Add(add_expr));

        let gt_expr = GreaterThanLogicalExpression::new(ql(), math_expr, make_int_literal(5));
        let logical = LogicalExpression::GreaterThan(gt_expr);

        let op = planner.plan_logical(&logical, &[]).unwrap();

        // Should NOT be fused (math on attribute requires value materialization)
        // The left side is JoinAndEval or Eval with Attributes scope
        // but NOT AttributesUnfiltered
        let is_fused = matches!(
            &op,
            ScopedExpr::Eval {
                scope: DataScope::AttributesAll(_),
                ..
            }
        );
        assert!(
            !is_fused,
            "arithmetic on attribute should not use fused path"
        );

        // Still should execute correctly
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let mut pool = IdBitmapPool::new();
        let mut op = op;
        let result = op.execute_as_id_mask(&otap, &eval_ctx, &mut pool).unwrap();

        // 10 + 2 = 12 > 5 -> should pass
        match &result.mask {
            IdMask::Some(bitmap) => {
                assert!(bitmap.contains(0), "row 0 should pass");
            }
            IdMask::All => {} // Also acceptable
            other => panic!("expected Some or All, got {other:?}"),
        }
    }

    /// Scenario: cross-scope AND (root field AND attribute predicate) produces
    /// a JoinAndEval with ShortCircuitStrategy::And.
    /// Guarantees: the planner assigns And short-circuit strategy to cross-scope
    /// AND expressions so the evaluator can skip the right child and join when
    /// the left child is all-false.
    #[test]
    fn test_plan_cross_scope_and_has_short_circuit_strategy() {
        let planner = make_expr_planner(
            true,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        // severity_text == "WARN" AND attributes["x"] == "a"
        // Root scope vs Attribute scope -> cross-scope -> JoinAndEval
        let left_eq = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_column_expr("severity_text"),
            make_string_literal("WARN"),
            false,
        ));
        let right_eq = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_attr_expr("x"),
            make_string_literal("a"),
            false,
        ));

        let and_expr = otel_arrow_contrib_data_engine_expressions::AndLogicalExpression::new(
            ql(),
            left_eq,
            right_eq,
        );
        let logical = LogicalExpression::And(and_expr);
        let op = planner.plan_logical(&logical, &[]).unwrap();

        match &op {
            ScopedExpr::JoinAndEval { short_circuit, .. } => {
                assert_eq!(
                    *short_circuit,
                    Some(ShortCircuitStrategy::And),
                    "cross-scope AND should have And short-circuit strategy"
                );
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
    }

    /// Scenario: cross-scope OR (root field OR attribute predicate) produces
    /// a JoinAndEval with ShortCircuitStrategy::Or.
    /// Guarantees: the planner assigns Or short-circuit strategy to cross-scope
    /// OR expressions so the evaluator can skip the right child and join when
    /// the left child is all-true.
    #[test]
    fn test_plan_cross_scope_or_has_short_circuit_strategy() {
        let planner = make_expr_planner(
            true,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        // severity_text == "WARN" OR attributes["x"] == "a"
        // Root scope vs Attribute scope -> cross-scope -> JoinAndEval
        let left_eq = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_column_expr("severity_text"),
            make_string_literal("WARN"),
            false,
        ));
        let right_eq = LogicalExpression::EqualTo(EqualToLogicalExpression::new(
            ql(),
            make_attr_expr("x"),
            make_string_literal("a"),
            false,
        ));

        let or_expr = otel_arrow_contrib_data_engine_expressions::OrLogicalExpression::new(
            ql(),
            left_eq,
            right_eq,
        );
        let logical = LogicalExpression::Or(or_expr);
        let op = planner.plan_logical(&logical, &[]).unwrap();

        match &op {
            ScopedExpr::JoinAndEval { short_circuit, .. } => {
                assert_eq!(
                    *short_circuit,
                    Some(ShortCircuitStrategy::Or),
                    "cross-scope OR should have Or short-circuit strategy"
                );
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
    }

    /// Scenario: cross-scope arithmetic (root + attribute) produces a JoinAndEval
    /// with no short-circuit strategy.
    /// Guarantees: non-logical cross-scope expressions do not receive a short-circuit
    /// strategy, preventing incorrect early termination of arithmetic evaluation.
    #[test]
    fn test_plan_cross_scope_arithmetic_no_short_circuit_strategy() {
        use otel_arrow_contrib_data_engine_expressions::{
            BinaryMathematicalScalarExpression, MathScalarExpression,
        };

        let planner = make_expr_planner(
            true,
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
        );

        // severity_number + attributes["x"]
        let binary = BinaryMathematicalScalarExpression::new(
            ql(),
            make_column_expr("severity_number"),
            make_attr_expr("x"),
        );
        let math_expr = ScalarExpression::Math(MathScalarExpression::Add(binary));

        let planned = planner.plan_scalar(&math_expr, &[]).unwrap();

        match &planned.expr {
            ScopedExpr::JoinAndEval { short_circuit, .. } => {
                assert_eq!(
                    *short_circuit, None,
                    "cross-scope arithmetic should have no short-circuit strategy"
                );
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
    }

    fn make_nested_attr_expr(parent: &str, key: &str) -> ScalarExpression {
        ScalarExpression::Source(SourceScalarExpression::new(
            ql(),
            ValueAccessor::new_with_selectors(vec![
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(ql(), parent),
                )),
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(ql(), "attributes"),
                )),
                ScalarExpression::Static(StaticScalarExpression::String(
                    StringScalarExpression::new(ql(), key),
                )),
            ]),
        ))
    }

    /// Scenario: plan `coalesce` across resource attributes, scope+resource attributes, and
    /// record+resource attributes.
    /// Guarantees: `plan_coalesce_expr` picks the coarsest alignment target that preserves all
    /// rows without promoting resource or scope attribute expressions to root record alignment.
    #[test]
    fn test_plan_coalesce_alignment_by_child_scopes() {
        use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
        let record_type = RecordType::Signal(SignalContext::Single(SignalKind::Logs));
        let planner = make_expr_planner(true, record_type.clone());

        // resource attrs + literal -> NonRecordAttrs(ResourceAttrs)
        let res_coalesce = ScalarExpression::Coalesce(CoalesceScalarExpression::new(
            ql(),
            vec![
                make_nested_attr_expr("resource", "a"),
                make_nested_attr_expr("resource", "b"),
                make_string_literal("unknown"),
            ],
        ));
        let planned = planner.plan_scalar(&res_coalesce, &[]).unwrap();
        match &planned.expr {
            ScopedExpr::JoinAndEval { align_children, .. } => {
                assert_eq!(
                    *align_children,
                    ChildrenAlignment::NonRecordAttrs(ArrowPayloadType::ResourceAttrs)
                );
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
        assert_eq!(
            planned
                .expr
                .effective_value_scope(&record_type)
                .unwrap()
                .as_ref(),
            &DataScope::Attribute(
                AttributesIdentifier::NonRecord(ArrowPayloadType::ResourceAttrs),
                String::new(),
                Vec::new(),
            )
        );

        // scope attrs only + literal -> NonRecordAttrs(ScopeAttrs)
        let scope_only_coalesce = ScalarExpression::Coalesce(CoalesceScalarExpression::new(
            ql(),
            vec![
                make_nested_attr_expr("instrumentation_scope", "a"),
                make_nested_attr_expr("instrumentation_scope", "b"),
                make_string_literal("unknown"),
            ],
        ));
        let planned = planner.plan_scalar(&scope_only_coalesce, &[]).unwrap();
        match &planned.expr {
            ScopedExpr::JoinAndEval { align_children, .. } => {
                assert_eq!(
                    *align_children,
                    ChildrenAlignment::NonRecordAttrs(ArrowPayloadType::ScopeAttrs)
                );
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
        assert_eq!(
            planned
                .expr
                .effective_value_scope(&record_type)
                .unwrap()
                .as_ref(),
            &DataScope::Attribute(
                AttributesIdentifier::NonRecord(ArrowPayloadType::ScopeAttrs),
                String::new(),
                Vec::new(),
            )
        );

        // mixed scope attrs + resource attrs + literal -> Record (scope IDs can be shared
        // across resources)
        let mixed_scope_res_coalesce = ScalarExpression::Coalesce(CoalesceScalarExpression::new(
            ql(),
            vec![
                make_nested_attr_expr("instrumentation_scope", "a"),
                make_nested_attr_expr("resource", "b"),
                make_string_literal("unknown"),
            ],
        ));
        let planned = planner.plan_scalar(&mixed_scope_res_coalesce, &[]).unwrap();
        match &planned.expr {
            ScopedExpr::JoinAndEval { align_children, .. } => {
                assert_eq!(*align_children, ChildrenAlignment::Record);
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
        assert_eq!(
            planned
                .expr
                .effective_value_scope(&record_type)
                .unwrap()
                .as_ref(),
            &DataScope::Record(RecordScope::Signal)
        );

        // record attrs + resource attrs + literal -> Record
        let record_coalesce = ScalarExpression::Coalesce(CoalesceScalarExpression::new(
            ql(),
            vec![
                make_attr_expr("a"),
                make_nested_attr_expr("resource", "b"),
                make_string_literal("unknown"),
            ],
        ));
        let planned = planner.plan_scalar(&record_coalesce, &[]).unwrap();
        match &planned.expr {
            ScopedExpr::JoinAndEval { align_children, .. } => {
                assert_eq!(*align_children, ChildrenAlignment::Record);
            }
            other => panic!("expected JoinAndEval, got {other:?}"),
        }
        assert_eq!(
            planned
                .expr
                .effective_value_scope(&record_type)
                .unwrap()
                .as_ref(),
            &DataScope::Record(RecordScope::Signal)
        );
    }

    /// Scenario: `coalesce_children_alignment` and `JoinAndEval` with `default_null_children`
    /// when all children have `DataScope::StaticScalar` (e.g. scalar metadata function + literal).
    /// Guarantees: alignment stays `ChildrenAlignment::None` and an absent child evaluates to a
    /// `StaticScalar` fallback rather than aligning to the root record.
    #[test]
    fn test_coalesce_all_scalar_children_stays_scalar() {
        use crate::pipeline::expr::batch::BatchEval;
        use datafusion::logical_expr::ColumnarValue;

        #[derive(Debug)]
        struct AlwaysAbsentBatchEval;

        impl BatchEval for AlwaysAbsentBatchEval {
            fn evaluate(
                &self,
                _otap_batch: &otel_arrow_dfe_pdata::OtapArrowRecords,
                _eval_ctx: &EvalContext<'_>,
            ) -> Result<Option<ScalarValue>> {
                Ok(None)
            }
        }

        let record_type = RecordType::Signal(SignalContext::Single(SignalKind::Logs));
        let children = vec![
            ScopedExpr::Eval {
                scope: DataScope::StaticScalar,
                eval: LeafEval::BatchEval(Box::new(AlwaysAbsentBatchEval)),
            },
            ScopedExpr::Eval {
                scope: DataScope::StaticScalar,
                eval: LeafEval::new_df_expr(lit("unknown"), false).unwrap(),
            },
        ];

        let align_children = coalesce_children_alignment(&children, &record_type).unwrap();
        assert_eq!(align_children, ChildrenAlignment::None);

        let coalesce_func = CoalesceFunc::new();
        let ExprSimplifyResult::Simplified(case_expr) = coalesce_func
            .simplify(
                vec![col(arg_column_name(0)), col(arg_column_name(1))],
                &SimplifyContext::default(),
            )
            .unwrap()
        else {
            panic!("expected simplified coalesce expr");
        };

        let mut expr = ScopedExpr::JoinAndEval {
            children,
            eval: LeafEval::new_df_expr(case_expr, true).unwrap(),
            default_null_children: true,
            align_children,
            short_circuit: None,
        };
        assert_eq!(
            expr.effective_value_scope(&record_type).unwrap().as_ref(),
            &DataScope::StaticScalar
        );

        let otap = test_otap();
        let session_ctx = Pipeline::create_session_context();
        let exec_state = ExecutionState::default();
        let eval_ctx = EvalContext::new(&session_ctx, &exec_state);
        let result = expr.execute_as_value(&otap, &eval_ctx).unwrap().unwrap();
        assert_eq!(result.scope, DataScope::StaticScalar);
        match result.values {
            ColumnarValue::Scalar(ScalarValue::Utf8(Some(val))) => assert_eq!(val, "unknown"),
            other => panic!("expected Scalar Utf8(\"unknown\"), got {other:?}"),
        }
    }
}
