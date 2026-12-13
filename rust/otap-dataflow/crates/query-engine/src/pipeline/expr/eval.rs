// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Implementation of `execute_as_value` for each `ScopedExpr` variant.
//!
//! This module contains the logic for evaluating a `ScopedExpr` tree and producing a
//! `ScopedValue` result. Each variant has its own evaluation strategy.
//!
//! The core evaluation functions (`eval_df_expr_value` and `join_and_eval_value`) are also
//! used by the `bitmap` module when it needs to evaluate a node as a value first and then
//! convert the result to an `IdMask`.

use std::borrow::Cow;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use arrow::array::{
    Array, ArrayRef, AsArray, BooleanArray, BooleanBufferBuilder, NullArray, RecordBatch,
    RecordBatchOptions, StringArray, StructArray, UInt8Array, UInt32Array,
};
use arrow::compute::filter_record_batch;
use arrow::compute::kernels::cmp::eq;
use arrow::datatypes::{DataType, Field, Fields, Schema, UInt8Type, UInt16Type, UInt32Type};
use datafusion::common::DFSchema;
use datafusion::logical_expr::{ColumnarValue, Expr};
use datafusion::physical_expr::{PhysicalExprRef, create_physical_expr};
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    ByteArrayAccessor, get_optional_array_from_struct_array_from_record_batch, get_required_array,
};
use otel_arrow_dfe_pdata::encode::record::attributes::AnyValuesRecordsBuilder;
use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
use otel_arrow_dfe_pdata::otlp::attributes::cbor::{
    SerializedAttributeScalarValue, SerializedValuePathElement, read_cbor_scalar,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

use crate::error::{Error, Result};
use crate::pipeline::expr::bitmap::combine_scope;
use crate::pipeline::expr::join::{JoinInput, join, multi_join};
use crate::pipeline::expr::types::MetricDataPointType;
use crate::pipeline::expr::{
    ChildRecordKind, DataScope, LeafEval, RecordScope, SCALAR_RECORD_BATCH_INPUT, ScopedExpr,
    ScopedValue, ShortCircuitStrategy, VALUE_COLUMN_NAME, arg_column_name,
};
use crate::pipeline::id_mask::IdMask;
use crate::pipeline::planner::AttributesIdentifier;
use crate::pipeline::project::anyval::{
    find_any_value_columns, project_any_value_columns, stitch_partitioned_results,
};
use crate::pipeline::project::{Projection, ProjectionOptions};
use crate::pipeline::state::ExecutionState;
use otel_arrow_dfe_pdata::otap::filter::IdBitmapPool;

/// Context for evaluating [`ScopedExpr`]
pub(crate) struct EvalContext<'a> {
    /// When evaluating a [`ScopedExpr`] and encountering a data scope identifying the source
    /// as a metric data point, this will be used to determine which record batch is that which
    /// should be used.
    data_point_type: Option<MetricDataPointType>,

    /// DataFusion Session context. Used for planning physical expression from logical exprs
    session_context: &'a SessionContext,

    /// Execution State. Contains extensions and batch metadata.
    exec_state: &'a ExecutionState,
}

impl<'a> EvalContext<'a> {
    pub fn new(session_ctx: &'a SessionContext, exec_state: &'a ExecutionState) -> Self {
        Self {
            data_point_type: None,
            session_context: session_ctx,
            exec_state,
        }
    }

    pub fn new_for_metrics_data_points(
        data_point_type: MetricDataPointType,
        session_ctx: &'a SessionContext,
        exec_state: &'a ExecutionState,
    ) -> Self {
        Self {
            data_point_type: Some(data_point_type),
            session_context: session_ctx,
            exec_state,
        }
    }

    /// Returns the record batch whose rows are the records being evaluated, with its data
    /// scope: the data points batch when evaluating metric data points, otherwise the root
    /// batch. Returns `None` if that batch is absent.
    pub(crate) fn record_batch<'b>(
        &self,
        otap_batch: &'b OtapArrowRecords,
    ) -> Option<(&'b RecordBatch, DataScope)> {
        match self.data_point_type.as_ref() {
            Some(dp_type) => otap_batch.get(dp_type.payload_type()).map(|rb| {
                (
                    rb,
                    DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint)),
                )
            }),
            None => otap_batch
                .root_record_batch()
                .map(|rb| (rb, DataScope::Record(RecordScope::Signal))),
        }
    }

    /// return the data_point_type
    pub fn data_point_type(&self) -> Option<&MetricDataPointType> {
        self.data_point_type.as_ref()
    }

    pub fn state(&'a self) -> &'a ExecutionState {
        self.exec_state
    }
}

impl ScopedExpr {
    /// Produce a full `ScopedValue` (array + scope + IDs).
    ///
    /// Returns `None` when the expression's input data is absent (e.g., missing attributes or
    /// optional columns) propagating nulls.
    ///
    /// Primarily used when the consumer needs actual values -- e.g., for assignment to a column,
    /// as input to arithmetic, or as an argument to a function call.
    pub(crate) fn execute_as_value(
        &mut self,
        otap_batch: &OtapArrowRecords,
        eval_ctx: &EvalContext<'_>,
    ) -> Result<Option<ScopedValue>> {
        match self {
            Self::Eval { scope, eval } => {
                eval_datafusion_expr_value(scope, eval, otap_batch, eval_ctx)
            }
            Self::JoinAndEval {
                children,
                eval,
                default_null_children,
                align_children_to_record,
                short_circuit,
            } => join_and_eval_value(
                children.as_mut_slice(),
                eval,
                *default_null_children,
                *align_children_to_record,
                short_circuit.as_ref(),
                otap_batch,
                eval_ctx,
            ),
            Self::BitmapAnd(left, right) => {
                execute_bitmap_and_as_value(left, right, otap_batch, eval_ctx)
            }
            Self::BitmapOr(left, right) => {
                execute_bitmap_or_as_value(left, right, otap_batch, eval_ctx)
            }
            Self::BitmapNot(child) => execute_bitmap_not_as_value(child, otap_batch, eval_ctx),
        }
    }

    /// Evaluate this node directly on the provided `RecordBatch`, ignoring scope resolution.
    ///
    /// Used for nested attribute pipelines where the "root" is the attributes batch itself
    /// (e.g., `logs | apply attributes { set value = value + 2 }`).
    ///
    /// `parent_batch` is the OTAP batch containing the attributes. It is only used to evaluate
    /// expressions on properties of the whole batch (`LeafEval::BatchEval`), such as
    /// `is Log` or `has_transport_header("foo")`, which produce a scalar applying to every
    /// attribute.
    ///
    /// All children are aligned to the same attribute rows. Bitmap operations combine
    /// row predicates directly, without resolving parent IDs or broadcasting scalars.
    pub(crate) fn evaluate_on_attrs_batch(
        &mut self,
        attrs_record_batch: &RecordBatch,
        parent_batch: &OtapArrowRecords,
        eval_ctx: &EvalContext<'_>,
    ) -> Result<ColumnarValue> {
        match self {
            Self::Eval {
                eval: LeafEval::BatchEval(batch_eval),
                ..
            } => Ok(ColumnarValue::Scalar(
                batch_eval.evaluate(parent_batch, eval_ctx)?,
            )),
            Self::JoinAndEval {
                children,
                eval,
                default_null_children,
                ..
            } => join_and_eval_on_attrs_batch(
                children,
                eval,
                *default_null_children,
                attrs_record_batch,
                parent_batch,
                eval_ctx,
            ),
            Self::BitmapAnd(left, right) => combine_attrs_predicates(
                left,
                right,
                ShortCircuitStrategy::And,
                attrs_record_batch,
                parent_batch,
                eval_ctx,
            ),
            Self::BitmapOr(left, right) => combine_attrs_predicates(
                left,
                right,
                ShortCircuitStrategy::Or,
                attrs_record_batch,
                parent_batch,
                eval_ctx,
            ),
            Self::BitmapNot(child) => {
                let child_result =
                    child.evaluate_on_attrs_batch(attrs_record_batch, parent_batch, eval_ctx)?;
                invert_attrs_predicate(child_result)
            }
            Self::Eval {
                eval:
                    LeafEval::DatafusionExpr {
                        logical_expr,
                        physical_expr,
                        projection,
                        projection_opts,
                        missing_data_passes,
                        ..
                    },
                ..
            } => {
                match projection.project_attrs_record_batch(attrs_record_batch, projection_opts)? {
                    Some(projected_rb) => {
                        let values =
                            evaluate_df_expr(logical_expr, physical_expr, eval_ctx, &projected_rb)?;
                        Ok(attrs_expr_value(values, *missing_data_passes))
                    }
                    None => Ok(attrs_missing_data_value(*missing_data_passes)),
                }
            }
        }
    }
}

/// A missing comparison is a non-match at a logical operator, but must stay null
/// when passed to a value expression such as coalesce.
fn combine_attrs_predicates(
    left: &mut ScopedExpr,
    right: &mut ScopedExpr,
    strategy: ShortCircuitStrategy,
    attrs: &RecordBatch,
    parent: &OtapArrowRecords,
    ctx: &EvalContext<'_>,
) -> Result<ColumnarValue> {
    let evaluate = |child: &mut ScopedExpr| -> Result<ColumnarValue> {
        let values = child.evaluate_on_attrs_batch(attrs, parent, ctx)?;
        match values {
            ColumnarValue::Scalar(ScalarValue::Null) => {
                Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(false))))
            }
            _ if values.data_type() == DataType::Boolean => {
                Ok(coerce_nulls_for_predicate(values, false))
            }
            _ => Err(Error::ExecutionError {
                cause: format!(
                    "expected boolean attribute predicate, got {:?}",
                    values.data_type()
                ),
            }),
        }
    };

    let left = evaluate(left)?;
    let scope = DataScope::Record(RecordScope::Signal);
    if strategy.should_short_circuit(&scope, &left) {
        return Ok(strategy.value().values);
    }
    let right = evaluate(right)?;

    // An undecided scalar is the identity (true AND x or false OR x). Avoid
    // counting bits in the last array when there is no more work to skip.
    match (left, right) {
        (ColumnarValue::Scalar(_), right) => Ok(right),
        (left, right @ ColumnarValue::Scalar(_)) => {
            if strategy.should_short_circuit(&scope, &right) {
                Ok(right)
            } else {
                Ok(left)
            }
        }
        (ColumnarValue::Array(left), ColumnarValue::Array(right)) => {
            let result = if strategy == ShortCircuitStrategy::And {
                arrow::compute::and(left.as_boolean(), right.as_boolean())?
            } else {
                arrow::compute::or(left.as_boolean(), right.as_boolean())?
            };
            Ok(ColumnarValue::Array(Arc::new(result)))
        }
    }
}

/// Evaluate a `JoinAndEval` node on an attributes batch (see
/// [`ScopedExpr::evaluate_on_attrs_batch`]).
///
/// Only broadcast scalar arguments when another argument varies by row. An expression
/// with all scalar inputs is evaluated on one row and stays scalar for its parent.
fn join_and_eval_on_attrs_batch(
    children: &mut [ScopedExpr],
    eval: &mut LeafEval,
    default_null_children: bool,
    attrs_record_batch: &RecordBatch,
    parent_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<ColumnarValue> {
    let LeafEval::DatafusionExpr {
        logical_expr,
        physical_expr,
        projection,
        projection_opts,
        eval_anyval_as_struct,
        attr_key_case_sensitive: _,
        missing_data_passes,
    } = eval
    else {
        return Err(Error::ExecutionError {
            cause: "JoinAndEval requires a DatafusionExpr leaf evaluation".into(),
        });
    };

    let mut args = Vec::with_capacity(children.len());
    for child in children {
        let values = child.evaluate_on_attrs_batch(attrs_record_batch, parent_batch, eval_ctx)?;
        if !default_null_children && matches!(values, ColumnarValue::Scalar(ScalarValue::Null)) {
            return Ok(attrs_missing_data_value(*missing_data_passes));
        }
        args.push(values);
    }

    let all_scalar = args
        .iter()
        .all(|arg| matches!(arg, ColumnarValue::Scalar(_)));
    let columns = ColumnarValue::values_to_arrays(&args)?;
    let joined_rb = RecordBatch::try_from_iter_with_nullable(
        columns
            .into_iter()
            .enumerate()
            .map(|(i, column)| (arg_column_name(i), column, true)),
    )?;

    let Some(projected_rb) = projection.project_with_options(&joined_rb, projection_opts)? else {
        return Ok(attrs_missing_data_value(*missing_data_passes));
    };

    let mut result_vals = evaluate_projected_expr(
        logical_expr,
        physical_expr,
        projection_opts,
        *eval_anyval_as_struct,
        eval_ctx,
        &projected_rb,
    )?;

    if all_scalar && let ColumnarValue::Array(arr) = &result_vals {
        result_vals = ColumnarValue::Scalar(ScalarValue::try_from_array(arr, 0)?);
    }
    Ok(attrs_expr_value(result_vals, *missing_data_passes))
}

/// Preserve nulls in value arguments unless the predicate explicitly matches missing data.
fn attrs_expr_value(values: ColumnarValue, missing_data_passes: bool) -> ColumnarValue {
    if missing_data_passes {
        coerce_nulls_for_predicate(values, true)
    } else {
        values
    }
}

/// The result of an expression evaluated on an attributes batch when the data it reads is
/// absent: `true` if the expression was planned so that missing data passes (e.g. `is_null`),
/// otherwise an untyped null, which `join_and_eval_on_attrs_batch` treats as an absent child.
fn attrs_missing_data_value(missing_data_passes: bool) -> ColumnarValue {
    ColumnarValue::Scalar(if missing_data_passes {
        ScalarValue::Boolean(Some(true))
    } else {
        ScalarValue::Null
    })
}

/// Invert the boolean result of a predicate evaluated on an attributes batch.
///
/// Consistent with how a `BitmapNot` is evaluated on records, a null result (e.g. the data the
/// predicate reads is absent) is treated as not matching the predicate, so it becomes `true`
/// once inverted.
fn invert_attrs_predicate(values: ColumnarValue) -> Result<ColumnarValue> {
    match values {
        ColumnarValue::Scalar(ScalarValue::Boolean(Some(b))) => {
            Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(!b))))
        }
        ColumnarValue::Scalar(ScalarValue::Boolean(None) | ScalarValue::Null) => {
            Ok(ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))))
        }
        ColumnarValue::Array(arr) => {
            let bool_arr = arr.as_boolean_opt().ok_or_else(|| Error::ExecutionError {
                cause: format!(
                    "expected boolean array to invert predicate, got {:?}",
                    arr.data_type()
                ),
            })?;
            let matches = match bool_arr.nulls() {
                Some(nulls) => bool_arr.values() & nulls.inner(),
                None => bool_arr.values().clone(),
            };
            Ok(ColumnarValue::Array(Arc::new(BooleanArray::new(
                !&matches, None,
            ))))
        }
        ColumnarValue::Scalar(other) => Err(Error::ExecutionError {
            cause: format!(
                "expected boolean scalar to invert predicate, got {:?}",
                other.data_type()
            ),
        }),
    }
}

/// Execute an `Eval` node as a value.
pub(super) fn eval_datafusion_expr_value(
    scope: &DataScope,
    eval: &mut LeafEval,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    match eval {
        LeafEval::DatafusionExpr {
            logical_expr,
            physical_expr,
            projection,
            projection_opts,
            eval_anyval_as_struct,
            attr_key_case_sensitive,
            missing_data_passes,
        } => {
            // resolve the source RecordBatch for this scope
            let source_rb = match scope {
                DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_) => {
                    otap_batch.root_record_batch().map(Cow::Borrowed)
                }
                DataScope::Record(RecordScope::Child(child)) => match child {
                    ChildRecordKind::DataPoint => match &eval_ctx.data_point_type {
                        Some(dp_type) => otap_batch.get(dp_type.payload_type()).map(Cow::Borrowed),
                        None => {
                            return Err(Error::ExecutionError {
                                cause: format!(
                                    "Expr planned with source DataScope {scope:?} but no data_point_type in eval context",
                                ),
                            });
                        }
                    },
                },
                DataScope::Attribute(attrs_id, key, path) => {
                    let attrs_payload_type =
                        resolve_attrs_payload_type(attrs_id, otap_batch, eval_ctx)?;
                    otap_batch
                        .get(attrs_payload_type)
                        .map(|rb| project_attrs(rb, key.as_str(), path, *attr_key_case_sensitive))
                        .transpose()?
                        .flatten()
                        .map(Cow::Owned)
                }
                DataScope::AttributesAll(attrs_id) => {
                    let attrs_payload_type =
                        resolve_attrs_payload_type(attrs_id, otap_batch, eval_ctx)?;
                    otap_batch.get(attrs_payload_type).map(Cow::Borrowed)
                }
                DataScope::StaticScalar => Some(Cow::Borrowed(SCALAR_RECORD_BATCH_INPUT.deref())),
            };

            let source_rb = match source_rb {
                Some(rb) => rb,
                None => {
                    // source data absent. For is_null expressions, missing data means
                    // the field IS null to all rows pass.
                    if *missing_data_passes {
                        return Ok(Some(ScopedValue {
                            values: ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))),
                            scope: DataScope::StaticScalar,
                            ids: None,
                            parent_ids: None,
                        }));
                    }
                    if projection_opts.default_null_columns {
                        // The expression treats absent data as null (e.g. `coalesce` of an
                        // attribute no record has): its value is the same for every record.
                        return eval_on_null_row(
                            logical_expr,
                            projection,
                            projection_opts,
                            eval_ctx,
                        );
                    }
                    return Ok(None);
                }
            };

            // project the source RecordBatch to match the physical expression's expected schema
            let projected_rb = if *scope != DataScope::StaticScalar {
                match projection.project_with_options(source_rb.as_ref(), projection_opts)? {
                    Some(projected) => projected,
                    None => {
                        // required columns missing
                        if *missing_data_passes {
                            return Ok(Some(ScopedValue {
                                values: ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))),
                                scope: DataScope::StaticScalar,
                                ids: None,
                                parent_ids: None,
                            }));
                        }
                        return Ok(None);
                    }
                }
            } else {
                source_rb.as_ref().clone()
            };

            // check for AnyValue struct columns that need resolution
            let any_value_indices = find_any_value_columns(projected_rb.schema_ref());

            let result_vals = if any_value_indices.is_empty() || *eval_anyval_as_struct {
                evaluate_df_expr(logical_expr, physical_expr, eval_ctx, &projected_rb)?
            } else {
                evaluate_with_anyval_partitions(
                    logical_expr,
                    physical_expr,
                    projection_opts,
                    eval_ctx,
                    &projected_rb,
                    &any_value_indices,
                )?
            };

            let result = ScopedValue::new(
                coerce_nulls_for_predicate(result_vals, *missing_data_passes),
                scope.clone(),
                &source_rb,
            );

            Ok(Some(result))
        }

        LeafEval::BatchEval(eval) => {
            let result = eval.evaluate(otap_batch, eval_ctx)?;
            Ok(Some(ScopedValue {
                values: ColumnarValue::Scalar(result),
                scope: DataScope::StaticScalar,
                ids: None,
                parent_ids: None,
            }))
        }
    }
}

/// Execute a `JoinAndEval` node as a value.
///
/// Evaluates all children, joins their results into a single RecordBatch, then evaluates
/// the DataFusion expression on the joined result.
pub(super) fn join_and_eval_value(
    children: &mut [ScopedExpr],
    eval: &mut LeafEval,
    default_null_children: bool,
    align_children_to_record: bool,
    short_circuit: Option<&ShortCircuitStrategy>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    // evaluate all children
    let num_children = children.len();
    let mut child_results = Vec::with_capacity(num_children);
    for i in 0..num_children {
        let result = match children[i].execute_as_value(otap_batch, eval_ctx)? {
            Some(mut result) => {
                // maybe align children to root if configured. We skip alignment for scalar results
                // because it's handled by the join below
                if align_children_to_record && matches!(result.values, ColumnarValue::Array(_)) {
                    // result = pre_join_align_to_record(result, otap_batch)?;
                    if let DataScope::Attribute(attrs_id, _, _)
                    | DataScope::AttributesAll(attrs_id) = result.scope
                    {
                        result = align_attrs_to_record(result, attrs_id, otap_batch, eval_ctx)?
                    }
                }
                result
            }
            None => {
                if default_null_children {
                    // When children are aligned to the records, an absent child is a null for
                    // every record. Using a null column with the records' row order (rather
                    // than a null scalar) keeps the join input aligned even if every child is
                    // absent.
                    match eval_ctx.record_batch(otap_batch) {
                        Some((record_rb, record_scope)) if align_children_to_record => {
                            ScopedValue::new(
                                ColumnarValue::Array(Arc::new(NullArray::new(
                                    record_rb.num_rows(),
                                ))),
                                record_scope,
                                record_rb,
                            )
                        }
                        _ => ScopedValue::new_scalar(ScalarValue::Null),
                    }
                } else if let Some((strategy, default)) =
                    short_circuit.and_then(|s| s.absent_child_default().map(|d| (s, d)))
                {
                    // The short-circuit strategy can handle absent children (e.g. OR
                    // treats absent data as "no match"/false). For the 2-child OR
                    // case we skip the join entirely and return the other child's
                    // result directly.
                    if num_children == 2
                        && matches!(
                            strategy,
                            ShortCircuitStrategy::Or | ShortCircuitStrategy::NotOr
                        )
                    {
                        // The other child is either already evaluated (in
                        // child_results) or is the next child to evaluate.
                        let other = if let Some(sv) = child_results.into_iter().next() {
                            Some(sv)
                        } else {
                            children[i + 1].execute_as_value(otap_batch, eval_ctx)?
                        };
                        return resolve_or_with_absent_child(
                            other,
                            default,
                            align_children_to_record,
                            strategy,
                            otap_batch,
                            eval_ctx,
                        );
                    }
                    // Otherwise, fall back to substituting the identity value and
                    // proceeding through the join.
                    default
                } else {
                    return Ok(None); // if any child is absent, the whole expression is null
                }
            }
        };
        // Check for short-circuit: skip remaining children and the join when the
        // outcome is already determined by this child's result.
        if let Some(strategy) = short_circuit
            && strategy.should_short_circuit(&result.scope, &result.values)
        {
            return Ok(Some(strategy.value()));
        }

        child_results.push(result)
    }

    // convert ScopedValues to JoinInputs for the join boundary
    let join_inputs: Vec<JoinInput> = child_results
        .into_iter()
        .map(|sv| scoped_value_to_join_input(sv, otap_batch))
        .collect::<Result<Vec<_>>>()?;

    // perform the join
    // TODO in the future we should consolidate join strategy so multi-join is the only option.
    let (joined_rb, result_scope) = if join_inputs.len() == 2 {
        join(&join_inputs[0], &join_inputs[1], otap_batch)?
    } else {
        multi_join(&join_inputs, otap_batch)?
    };

    // evaluate the expression on the joined RecordBatch
    let LeafEval::DatafusionExpr {
        logical_expr,
        physical_expr,
        projection,
        projection_opts,
        eval_anyval_as_struct,
        attr_key_case_sensitive: _,
        missing_data_passes,
    } = eval
    else {
        // TODO - technically we could evaluate the batch predicate w/out joining. It would be
        // correct, although the planner doesn't produce plans that join before a batch predicate
        // so it's fine to just treat this as an error for now.
        return Err(Error::ExecutionError {
            cause: "JoinAndEval requires a DatafusionExpr leaf evaluation".into(),
        });
    };

    // project the joined batch
    let projected_rb = match projection.project_with_options(&joined_rb, projection_opts)? {
        Some(projected) => projected,
        None => return Ok(None),
    };

    // handle AnyValue columns
    let mut result_vals = evaluate_projected_expr(
        logical_expr,
        physical_expr,
        projection_opts,
        *eval_anyval_as_struct,
        eval_ctx,
        &projected_rb,
    )?;

    // if we evaluated the expression on a unit length record batch comprised of scalar result
    // values, convert the back into a scalar value
    if *result_scope == DataScope::StaticScalar
        && let ColumnarValue::Array(arr) = &result_vals
        && arr.len() == 1
    {
        result_vals = ColumnarValue::Scalar(ScalarValue::try_from_array(arr, 0)?);
    }

    let result = ScopedValue::new(
        coerce_nulls_for_predicate(result_vals, *missing_data_passes),
        DataScope::clone(&result_scope),
        &joined_rb,
    );

    Ok(Some(result))
}

/// When one child of a 2-child OR/NotOr `JoinAndEval` is absent (returns `None`), the
/// join can be skipped entirely. The absent side is the OR identity (`false`), so the
/// non-absent child's result alone determines the outcome.
fn resolve_or_with_absent_child(
    other: Option<ScopedValue>,
    absent_default: ScopedValue,
    align_children_to_root: bool,
    strategy: &ShortCircuitStrategy,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let mut sv = match other {
        None => absent_default,
        Some(mut sv) => {
            if align_children_to_root
                && matches!(sv.values, ColumnarValue::Array(_))
                && let DataScope::Attribute(attrs_id, _, _) | DataScope::AttributesAll(attrs_id) =
                    sv.scope
            {
                sv = align_attrs_to_record(sv, attrs_id, otap_batch, eval_ctx)?
            }
            sv
        }
    };

    // For NotOr, invert the result.
    if matches!(strategy, ShortCircuitStrategy::NotOr) {
        sv = invert_boolean_scoped_value(sv)?;
    }

    Ok(Some(sv))
}

/// Invert a boolean `ScopedValue` (flip true/false, preserve scope and ids).
fn invert_boolean_scoped_value(sv: ScopedValue) -> Result<ScopedValue> {
    let inverted = match sv.values {
        ColumnarValue::Scalar(ScalarValue::Boolean(Some(b))) => {
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(!b)))
        }
        ColumnarValue::Scalar(ScalarValue::Boolean(None) | ScalarValue::Null) => {
            // null stays null (NOT null = null)
            sv.values
        }
        ColumnarValue::Array(ref arr) => {
            let bool_arr = arr.as_boolean_opt().ok_or_else(|| Error::ExecutionError {
                cause: format!(
                    "expected boolean array for NotOr inversion, got {:?}",
                    arr.data_type()
                ),
            })?;
            ColumnarValue::Array(Arc::new(arrow::compute::not(bool_arr)?))
        }
        _ => {
            return Err(Error::ExecutionError {
                cause: format!(
                    "expected boolean value for NotOr inversion, got {:?}",
                    sv.values.data_type()
                ),
            });
        }
    };
    Ok(ScopedValue {
        values: inverted,
        scope: sv.scope,
        ids: sv.ids,
        parent_ids: sv.parent_ids,
    })
}

fn coerce_nulls_for_predicate(
    result_vals: ColumnarValue,
    missing_data_passes: bool,
) -> ColumnarValue {
    match &result_vals {
        ColumnarValue::Array(arr) => {
            if let Some(boolean_arr) = arr.as_boolean_opt()
                && let Some(nulls) = boolean_arr.nulls()
            {
                let combined = if missing_data_passes {
                    boolean_arr.values() | &!nulls.inner()
                } else {
                    boolean_arr.values() & nulls.inner()
                };
                return ColumnarValue::Array(Arc::new(BooleanArray::new(combined, None)));
            }
        }
        ColumnarValue::Scalar(ScalarValue::Boolean(None)) => {
            return ColumnarValue::Scalar(ScalarValue::Boolean(Some(missing_data_passes)));
        }
        _ => {}
    }

    result_vals
}

/// Execute a `BitmapAnd` node as a value.
///
/// Evaluates both children as IdMasks (staying in bitmap space), intersects them, then
/// materializes the combined result to a root-aligned BooleanArray once. This avoids
/// aligning each child independently which would do duplicate parent_id -> root mappings.
fn execute_bitmap_and_as_value(
    left: &mut Box<ScopedExpr>,
    right: &mut Box<ScopedExpr>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let mut pool = IdBitmapPool::new();
    let left_result = left.execute_as_id_mask(otap_batch, eval_ctx, &mut pool)?;

    // short-circuit: if left is all-false, skip right
    if left_result.mask == IdMask::None {
        return materialize_id_mask_to_value(IdMask::None, None, otap_batch, eval_ctx);
    }

    let right_result = right.execute_as_id_mask(otap_batch, eval_ctx, &mut pool)?;
    let combined_scope = combine_scope(left_result.scope, right_result.scope);
    let combined = left_result.mask.combine_and(right_result.mask, &mut pool);
    materialize_id_mask_to_value(combined, combined_scope, otap_batch, eval_ctx)
}

/// Execute a `BitmapOr` node as a value.
///
/// Same strategy as `BitmapAnd` -- stays in IdMask space and materializes once at the end.
fn execute_bitmap_or_as_value(
    left: &mut Box<ScopedExpr>,
    right: &mut Box<ScopedExpr>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let mut pool = IdBitmapPool::new();
    let left_result = left.execute_as_id_mask(otap_batch, eval_ctx, &mut pool)?;

    // short-circuit: if left is all-true, skip right
    // TODO - should we also be checking if it's weirdly IdMask::Some(x) where x.false() == 0 ? or w/e? (same for NotSome)
    if left_result.mask == IdMask::All {
        return materialize_id_mask_to_value(IdMask::All, None, otap_batch, eval_ctx);
    }

    let right_result = right.execute_as_id_mask(otap_batch, eval_ctx, &mut pool)?;
    let combined_scope = combine_scope(left_result.scope, right_result.scope);
    let combined = left_result.mask.combine_or(right_result.mask, &mut pool);
    materialize_id_mask_to_value(combined, combined_scope, otap_batch, eval_ctx)
}

/// Execute a `BitmapNot` node as a value.
fn execute_bitmap_not_as_value(
    child: &mut Box<ScopedExpr>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let mut pool = IdBitmapPool::new();
    let child_result = child.execute_as_id_mask(otap_batch, eval_ctx, &mut pool)?;
    let inverted = invert_id_mask(child_result.mask);
    materialize_id_mask_to_value(inverted, child_result.scope, otap_batch, eval_ctx)
}

/// Evaluate a DataFusion expression on a RecordBatch.
/// A record batch with no columns and a single row, used to evaluate an expression once when
/// all of its input data is absent from the batch.
static NULL_ROW_RECORD_BATCH_INPUT: LazyLock<RecordBatch> = LazyLock::new(|| {
    RecordBatch::try_new_with_options(
        Arc::new(Schema::empty()),
        Vec::new(),
        &RecordBatchOptions::new().with_row_count(Some(1)),
    )
    .expect("a record batch with no columns and one row is valid")
});

/// Evaluate an expression whose input data is absent from the whole batch as if every column
/// it reads were null. The result applies to every record, so it is returned as a static
/// scalar, or `None` if it is null.
///
/// The physical expression is planned for this evaluation only rather than cached in the
/// [`LeafEval`]: the null placeholder columns don't have the types the columns have when the
/// data is present in a later batch.
fn eval_on_null_row(
    logical_expr: &Expr,
    projection: &Projection,
    projection_opts: &ProjectionOptions,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let Some(projected_rb) =
        projection.project_with_options(NULL_ROW_RECORD_BATCH_INPUT.deref(), projection_opts)?
    else {
        return Ok(None);
    };
    let value = match evaluate_df_expr(logical_expr, &mut None, eval_ctx, &projected_rb)? {
        ColumnarValue::Scalar(value) => value,
        ColumnarValue::Array(values) => ScalarValue::try_from_array(&values, 0)?,
    };
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(ScopedValue::new_scalar(value)))
}

fn evaluate_df_expr(
    logical_expr: &Expr,
    physical_expr: &mut Option<PhysicalExprRef>,
    eval_ctx: &EvalContext<'_>,
    record_batch: &RecordBatch,
) -> Result<ColumnarValue> {
    if physical_expr.is_none() {
        // lazily plan the physical expression
        let session_state = eval_ctx.session_context.state();
        let df_schema = DFSchema::try_from(record_batch.schema_ref().as_ref().clone())?;
        let expr = create_physical_expr(
            logical_expr,
            &df_schema,
            session_state.execution_props(),
            &Default::default(),
        )?;
        *physical_expr = Some(expr);
    }

    // SAFETY: physical_expr is initialized above if it was None
    let result = physical_expr
        .as_ref()
        .expect("physical expr initialized above")
        .evaluate(record_batch)?;

    Ok(result)
}

/// Evaluate a projected expression, partitioning AnyValue columns when required.
fn evaluate_projected_expr(
    logical_expr: &Expr,
    physical_expr: &mut Option<PhysicalExprRef>,
    projection_opts: &ProjectionOptions,
    eval_anyval_as_struct: bool,
    eval_ctx: &EvalContext<'_>,
    projected_rb: &RecordBatch,
) -> Result<ColumnarValue> {
    let any_value_indices = find_any_value_columns(projected_rb.schema_ref());
    if any_value_indices.is_empty() || eval_anyval_as_struct {
        evaluate_df_expr(logical_expr, physical_expr, eval_ctx, projected_rb)
    } else {
        evaluate_with_anyval_partitions(
            logical_expr,
            physical_expr,
            projection_opts,
            eval_ctx,
            projected_rb,
            &any_value_indices,
        )
    }
}

/// Evaluate a DataFusion expression on a RecordBatch that has AnyValue struct columns,
/// using the split-evaluate-stitch pattern where each value type is evaluated as a separate
/// partition and the results are then stitched back together.
fn evaluate_with_anyval_partitions(
    logical_expr: &Expr,
    physical_expr: &mut Option<PhysicalExprRef>,
    projection_opts: &ProjectionOptions,
    eval_ctx: &EvalContext<'_>,
    projected_rb: &RecordBatch,
    any_value_indices: &[usize],
) -> Result<ColumnarValue> {
    let partitions = project_any_value_columns(projected_rb, any_value_indices)?;

    if partitions.len() == 1 {
        let partition = partitions.into_iter().next().expect("non-empty");
        let batch = maybe_downcast_dicts(partition.batch, projection_opts)?;
        evaluate_df_expr(logical_expr, physical_expr, eval_ctx, &batch)
    } else {
        let total_rows = projected_rb.num_rows();
        let mut partition_results = Vec::with_capacity(partitions.len());

        for partition in partitions {
            let batch = maybe_downcast_dicts(partition.batch, projection_opts)?;
            let result = evaluate_df_expr(logical_expr, physical_expr, eval_ctx, &batch)?;
            let result_arr = result.into_array(batch.num_rows())?;
            partition_results.push((result_arr, partition.original_row_ranges));
        }

        let stitched = stitch_partitioned_results(partition_results, total_rows)?;
        Ok(ColumnarValue::Array(stitched))
    }
}

/// Resolve the `ArrowPayloadType` for an attribute scope identifier.
pub(crate) fn resolve_attrs_payload_type(
    attrs_id: &AttributesIdentifier,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<ArrowPayloadType> {
    match *attrs_id {
        AttributesIdentifier::Record(RecordScope::Signal) => Ok(match otap_batch.root_payload_type() {
            ArrowPayloadType::Logs => ArrowPayloadType::LogAttrs,
            ArrowPayloadType::Spans => ArrowPayloadType::SpanAttrs,
            _ => ArrowPayloadType::MetricAttrs,
        }),
        AttributesIdentifier::Record(RecordScope::Child(ChildRecordKind::DataPoint)) => {
            eval_ctx.data_point_type.as_ref().map(MetricDataPointType::dp_attrs_payload_type).ok_or(Error::ExecutionError {
                                cause: format!(
                                    "Attr access planned with source attrs_id {attrs_id:?} but no data_point_type in eval context",
                                ),
                            })
        },
        AttributesIdentifier::NonRecord(payload_type) => Ok(payload_type),
    }
}

/// Convert a `ScopedValue` into a `JoinInput` for use with the join module.
///
/// For root-scoped values, this looks up `scope_ids` and `resource_ids` from the root batch.
/// For other scopes, these fields are left as `None`.
pub(crate) fn scoped_value_to_join_input(
    sv: ScopedValue,
    otap_batch: &OtapArrowRecords,
) -> Result<JoinInput> {
    let is_root = matches!(
        sv.scope,
        DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_)
    );

    let mut result = JoinInput {
        values: sv.values,
        data_scope: Rc::new(sv.scope),
        ids: sv.ids,
        parent_ids: sv.parent_ids,
        scope_ids: None,
        resource_ids: None,
    };

    // for root-scoped results, extract scope_ids and resource_ids from the root batch
    if is_root && let Some(root_rb) = otap_batch.root_record_batch() {
        if let Ok(Some(resource_ids)) = get_optional_array_from_struct_array_from_record_batch(
            root_rb,
            consts::RESOURCE,
            consts::ID,
        ) {
            result.resource_ids = Some(Arc::clone(resource_ids));
        }

        if let Ok(Some(scope_ids)) = get_optional_array_from_struct_array_from_record_batch(
            root_rb,
            consts::SCOPE,
            consts::ID,
        ) {
            result.scope_ids = Some(Arc::clone(scope_ids));
        }
    }

    Ok(result)
}

/// Invert an `IdMask`: `All` <-> `None`, `Some` <-> `NotSome`.
pub(super) fn invert_id_mask(mask: IdMask) -> IdMask {
    match mask {
        IdMask::All => IdMask::None,
        IdMask::None => IdMask::All,
        IdMask::Some(bm) => IdMask::NotSome(bm),
        IdMask::NotSome(bm) => IdMask::Some(bm),
    }
}

/// Materialize an `IdMask` to a root-aligned `BooleanArray` wrapped in a `ScopedValue`.
///
/// The `mask_scope`, if passed, parameter will be used to determine which ID column
/// (`id`, `scope.id` or `resource.id`) will be checked for membership in the `mask`.
/// This function considers a scope not associated with an ID column (like a scalar)
/// an invalid argument.
///
/// This function expects that if the `IdMask` variant is `Some` or `NotSome` that the
/// `mask_scope` wil be `Some` to avoid any ambiguity about which Id column to use when
/// creating the boolean `ScopedValue`.
fn materialize_id_mask_to_value(
    mask: IdMask,
    mask_scope: Option<DataScope>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<Option<ScopedValue>> {
    let scalar_val = match mask {
        IdMask::All => Some(true),
        IdMask::None => Some(false),
        _ => None,
    };

    if let Some(scalar_val) = scalar_val {
        return Ok(Some(ScopedValue::new_scalar(ScalarValue::Boolean(Some(
            scalar_val,
        )))));
    }

    let root_rb = match otap_batch.root_record_batch() {
        Some(rb) => rb,
        None => return Ok(None),
    };

    let missing_dp_error = || {
        Error::ExecutionError {
            cause: "missing metric data point type in eval ctx when materializing Id bitmask as scoped value".into()
        }
    };

    let (id_col, result_record_scope) = match mask_scope {
        None => {
            Err(Error::ExecutionError {
                cause: "cannot materialize value from ID mask of variant Some/NotSome without specified data scope".into()
            })
        }
        Some(DataScope::StaticScalar) => {
            Err(Error::ExecutionError {
                cause: "invalid scalar scope encountered when materializing expression value from bitmap".into(),
            })
        }
        Some(DataScope::Attribute(attrs_id, _, _)) | Some(DataScope::AttributesAll(attrs_id)) => {
            match attrs_id {
                AttributesIdentifier::Record(RecordScope::Signal) => {
                    Ok((root_rb.column_by_name(consts::ID), RecordScope::Signal))
                }
                AttributesIdentifier::Record(RecordScope::Child(ChildRecordKind::DataPoint)) => {
                    let metric_dp_type = eval_ctx.data_point_type.as_ref().ok_or_else(missing_dp_error)?;
                    let Some(metric_dp_batch) = otap_batch.get(metric_dp_type.payload_type())
                    else {
                        return Ok(None);
                    };

                    Ok((
                        metric_dp_batch.column_by_name(consts::ID),
                        RecordScope::Child(ChildRecordKind::DataPoint),
                    ))
                }
                AttributesIdentifier::NonRecord(payload_type) => Ok((
                    match payload_type {
                        ArrowPayloadType::ResourceAttrs => {
                            get_optional_array_from_struct_array_from_record_batch(
                                root_rb,
                                consts::RESOURCE,
                                consts::ID,
                            )?
                        }
                        ArrowPayloadType::ScopeAttrs => {
                            get_optional_array_from_struct_array_from_record_batch(
                                root_rb,
                                consts::SCOPE,
                                consts::ID,
                            )?
                        }
                        other => {
                            return Err(Error::ExecutionError {
                                cause: format!("invalid payload type from IdMask scope: {other:?}"),
                            });
                        }
                    },
                    RecordScope::Signal,
                )),
            }
        }
        Some(DataScope::Record(RecordScope::Signal)) | Some(DataScope::RootParent(_)) => {
            Ok((root_rb.column_by_name(consts::ID), RecordScope::Signal))
        }
        Some(DataScope::Record(RecordScope::Child(ChildRecordKind::DataPoint))) => {
            let metric_dp_type = eval_ctx.data_point_type.as_ref().ok_or_else(missing_dp_error)?;
            let Some(metric_dp_batch) = otap_batch.get(metric_dp_type.payload_type()) else {
                return Ok(None);
            };

            Ok((
                metric_dp_batch.column_by_name(consts::ID),
                RecordScope::Child(ChildRecordKind::DataPoint),
            ))
        }
    }?;

    let selection_vec = match id_col {
        Some(id_col) => selection_vec_for_ids(id_col, &mask)?,
        None => {
            // This shouldn't happen, unless we somehow got an invalid batch. Basically it
            // means we did some filtering on a child batch that was present, but there is
            // no ID column to join with it
            return Err(Error::InvalidPipelineError {
                cause:
                    "materialize_id_mask_to_value expected id column for materializing id bitmap"
                        .into(),
                query_location: None,
            });
        }
    };

    let result_rb = match result_record_scope {
        RecordScope::Signal => root_rb,
        RecordScope::Child(ChildRecordKind::DataPoint) => {
            let metric_dp_type = eval_ctx
                .data_point_type
                .as_ref()
                .ok_or_else(missing_dp_error)?;
            let Some(metric_dp_batch) = otap_batch.get(metric_dp_type.payload_type()) else {
                return Ok(None);
            };
            metric_dp_batch
        }
    };

    Ok(Some(ScopedValue::new(
        ColumnarValue::Array(Arc::new(selection_vec)),
        DataScope::Record(result_record_scope),
        result_rb,
    )))
}

/// Creates a [`BooleanArray`] containing `true` in positions where some element of the ID column
/// is present in the [`IdMask`]. This returns `Err` if the passed `id_col` is not a known array
/// type used by OTAP for ID columns (`u16`, `u32` or `Dict<u8/u16, u32>`).
fn selection_vec_for_ids(id_col: &ArrayRef, selected_ids: &IdMask) -> Result<BooleanArray> {
    match id_col.data_type() {
        DataType::UInt16 => {
            let id_col = id_col.as_primitive::<UInt16Type>();
            Ok(selection_vec_from_id_iter(
                id_col.iter().map(|i| i.map(|i| i as u32)),
                selected_ids,
            ))
        }
        DataType::UInt32 => {
            let id_col = id_col.as_primitive::<UInt32Type>();
            Ok(selection_vec_from_id_iter(id_col.iter(), selected_ids))
        }
        DataType::Dictionary(k, _) => match k.as_ref() {
            DataType::UInt8 => {
                let dict_arr = id_col.as_dictionary::<UInt8Type>();
                let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() else {
                    return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                        data_type: id_col.data_type().clone(),
                    }
                    .into());
                };
                Ok(selection_vec_from_id_iter(
                    typed_dict.into_iter(),
                    selected_ids,
                ))
            }
            DataType::UInt16 => {
                let dict_arr = id_col.as_dictionary::<UInt16Type>();
                let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() else {
                    return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                        data_type: id_col.data_type().clone(),
                    }
                    .into());
                };
                Ok(selection_vec_from_id_iter(
                    typed_dict.into_iter(),
                    selected_ids,
                ))
            }
            _ => Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: id_col.data_type().clone(),
            }
            .into()),
        },
        _ => Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
            data_type: id_col.data_type().clone(),
        }
        .into()),
    }
}

/// Creates a [`BooleanArray`] containing `true` in positions where some element of the ID iterator
/// is present in the [`IdMask`].
fn selection_vec_from_id_iter<I: ExactSizeIterator<Item = Option<u32>>>(
    id_iter: I,
    selected_ids: &IdMask,
) -> BooleanArray {
    // For NotSome masks, a null ID means "no attributes exist for this row",
    // which means the row is NOT in the bitmap -- so it passes.
    // For Some masks, null ID means no match.
    let null_id_passes = matches!(selected_ids, IdMask::NotSome(_));

    let mut builder = BooleanBufferBuilder::new(id_iter.len());
    let mut segment_val = false;
    let mut segment_len = 0usize;

    for id in id_iter {
        let row_val = match id {
            Some(id) => selected_ids.contains(id),
            None => null_id_passes,
        };

        if segment_val != row_val {
            if segment_len > 0 {
                builder.append_n(segment_len, segment_val);
            }
            segment_val = row_val;
            segment_len = 0;
        }
        segment_len += 1;
    }
    if segment_len > 0 {
        builder.append_n(segment_len, segment_val);
    }

    BooleanArray::new(builder.finish(), None)
}

/// Filter an attributes RecordBatch by key and project it into the canonical
/// `[parent_id, value]` shape expected by downstream evaluation.
///
/// For example, if we had an input batch like:
/// key:        ["a", "a", "b", "b"]
/// type:       [1, 1, 1, 1] // type 1 = str
/// str:        ["x", "x", "y", "z"]
/// parent_id:  [0, 1, 0, 1]
///
/// If the "key" argument to this function was "b", the result would be:
/// parent_id: [0, 1]
/// value:     Struct { type: [1, 1], str: ["y", "z"], ... }  (tagged as AnyValue)
///
/// When `case_sensitive` is false, the key comparison is case-insensitive.
///
/// A non-empty `path` projects scalar leaves from serialized values instead. Rows whose path is
/// missing, crosses an incompatible container, or resolves to null or a container are omitted.
fn project_attrs(
    record_batch: &RecordBatch,
    key: &str,
    path: &[SerializedValuePathElement],
    case_sensitive: bool,
) -> Result<Option<RecordBatch>> {
    // Get the key column and create a mask for rows matching the specified key
    let key_col = get_required_array(record_batch, consts::ATTRIBUTE_KEY).map_err(|e| {
        Error::ExecutionError {
            cause: e.to_string(),
        }
    })?;

    let key_mask = if case_sensitive {
        eq(key_col, &StringArray::new_scalar(key))?
    } else {
        build_case_insensitive_mask(key_col, &key.to_lowercase())?
    };

    let filtered_batch = filter_record_batch(record_batch, &key_mask)?;

    if filtered_batch.num_rows() == 0 {
        return Ok(None);
    }

    // Build the parent_id column
    let parent_id_col = filtered_batch
        .column_by_name(consts::PARENT_ID)
        .cloned()
        .ok_or_else(|| Error::ExecutionError {
            cause: "invalid attributes record batch: missing parent_id column".into(),
        })?;

    // Build the AnyValue struct from the type + value sub-columns
    let (parent_id_col, any_value_struct) = if path.is_empty() {
        (parent_id_col, build_any_value_struct(&filtered_batch)?)
    } else {
        match project_serialized_path(&filtered_batch, &parent_id_col, key, path)? {
            Some(projected) => projected,
            None => return Ok(None),
        }
    };

    let mut fields: Vec<Arc<Field>> = Vec::with_capacity(2);
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(2);

    fields.push(Arc::new(Field::new(
        consts::PARENT_ID,
        parent_id_col.data_type().clone(),
        false,
    )));
    columns.push(parent_id_col);

    fields.push(Arc::new(Field::new(
        VALUE_COLUMN_NAME,
        any_value_struct.data_type().clone(),
        true,
    )));
    columns.push(Arc::new(any_value_struct));

    let schema = Arc::new(Schema::new(fields));
    let projected_batch = RecordBatch::try_new(schema, columns)?;

    Ok(Some(projected_batch))
}

/// Build `(parent_id, AnyValue)` columns for scalar leaves resolved from serialized values.
fn project_serialized_path(
    filtered_batch: &RecordBatch,
    parent_id_col: &ArrayRef,
    key: &str,
    path: &[SerializedValuePathElement],
) -> Result<Option<(ArrayRef, StructArray)>> {
    let Some(ser_col) = filtered_batch.column_by_name(consts::ATTRIBUTE_SER) else {
        return Ok(None);
    };
    let type_col = get_required_array(filtered_batch, consts::ATTRIBUTE_TYPE)
        .map_err(|e| Error::ExecutionError {
            cause: e.to_string(),
        })?
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| Error::ExecutionError {
            cause: "attribute type column must be UInt8".into(),
        })?;
    let ser_values = ByteArrayAccessor::try_new(ser_col)?;
    let container_type = match path.first() {
        Some(SerializedValuePathElement::Index(_)) => AttributeValueType::Slice,
        _ => AttributeValueType::Map,
    } as u8;

    let mut resolved_rows = BooleanBufferBuilder::new(filtered_batch.num_rows());
    let mut values = AnyValuesRecordsBuilder::new();
    for row in 0..filtered_batch.num_rows() {
        let value = match ser_values.slice_at(row) {
            Some(bytes) if type_col.value(row) == container_type => {
                read_cbor_scalar(bytes, path).map_err(|e| Error::ExecutionError {
                    cause: format!(
                        "failed to read serialized attribute {key:?} at path {path:?}: {e}"
                    ),
                })?
            }
            _ => None,
        };

        let resolved = match value {
            Some(SerializedAttributeScalarValue::Text(value)) => {
                values.append_str(value.as_bytes());
                true
            }
            Some(SerializedAttributeScalarValue::Integer(value)) => {
                values.append_int(value);
                true
            }
            Some(SerializedAttributeScalarValue::Float(value)) => {
                values.append_double(value);
                true
            }
            Some(SerializedAttributeScalarValue::Bool(value)) => {
                values.append_bool(value);
                true
            }
            Some(SerializedAttributeScalarValue::Bytes(value)) => {
                values.append_bytes(&value);
                true
            }
            Some(SerializedAttributeScalarValue::Null) | None => false,
        };
        resolved_rows.append(resolved);
    }

    let resolved_rows = BooleanArray::new(resolved_rows.finish(), None);
    if resolved_rows.true_count() == 0 {
        return Ok(None);
    }

    let parent_ids = arrow::compute::filter(parent_id_col.as_ref(), &resolved_rows)?;
    let mut columns = Vec::new();
    let mut fields = Vec::new();
    values.finish(&mut columns, &mut fields)?;
    let any_value_struct = StructArray::try_new(Fields::from(fields), columns, None)?;

    Ok(Some((parent_ids, any_value_struct)))
}

/// Build a `BooleanArray` mask for case-insensitive string matching against a key column.
/// Supports both plain `StringArray` and `DictionaryArray<UInt8, Utf8>`.
fn build_case_insensitive_mask(key_col: &dyn Array, key_lower: &str) -> Result<BooleanArray> {
    use arrow::array::{AsArray, StringArray};
    use arrow::datatypes::DataType;

    match key_col.data_type() {
        DataType::Utf8 => {
            let key_arr = key_col
                .as_any()
                .downcast_ref::<StringArray>()
                .expect("data type is Utf8, downcast to StringArray must succeed");
            Ok(BooleanArray::from_iter(key_arr.iter().map(|opt_val| {
                opt_val.map(|v| v.to_lowercase() == *key_lower)
            })))
        }
        DataType::Dictionary(_, value_type) if matches!(value_type.as_ref(), DataType::Utf8) => {
            let dict_arr = key_col
                .as_any()
                .downcast_ref::<arrow::array::DictionaryArray<UInt8Type>>()
                .ok_or_else(|| Error::ExecutionError {
                    cause: format!(
                        "expected Dict<UInt8, Utf8> for attribute key column, found {:?}",
                        key_col.data_type()
                    ),
                })?;

            let values = dict_arr.values().as_string::<i32>();
            let keys = dict_arr.keys();

            Ok(BooleanArray::from_iter((0..dict_arr.len()).map(|i| {
                if dict_arr.is_valid(i) {
                    let key_idx = keys.value(i) as usize;
                    Some(values.value(key_idx).to_lowercase() == *key_lower)
                } else {
                    Some(false)
                }
            })))
        }
        other => Err(Error::ExecutionError {
            cause: format!("expected string-like type for attribute key column, found {other:?}"),
        }),
    }
}

/// Collect the `type` discriminant and all present value sub-columns from an attributes
/// record batch into a single [`StructArray`].
///
/// The columns included are: `type` (required), plus whichever of `str`, `int`, `double`,
/// `bool`, `bytes`, `ser` are present in the batch.
fn build_any_value_struct(filtered_batch: &RecordBatch) -> Result<StructArray> {
    let mut struct_fields: Vec<Arc<Field>> = Vec::new();
    let mut struct_columns: Vec<ArrayRef> = Vec::new();

    // The type column is required
    let type_col = get_required_array(filtered_batch, consts::ATTRIBUTE_TYPE).map_err(|e| {
        Error::ExecutionError {
            cause: e.to_string(),
        }
    })?;
    struct_fields.push(Arc::new(Field::new(
        consts::ATTRIBUTE_TYPE,
        type_col.data_type().clone(),
        false,
    )));
    struct_columns.push(type_col.clone());

    // Collect whichever value sub-columns are present
    let value_col_names = [
        consts::ATTRIBUTE_STR,
        consts::ATTRIBUTE_INT,
        consts::ATTRIBUTE_DOUBLE,
        consts::ATTRIBUTE_BOOL,
        consts::ATTRIBUTE_BYTES,
        consts::ATTRIBUTE_SER,
    ];

    for col_name in value_col_names {
        if let Some(col) = filtered_batch.column_by_name(col_name) {
            struct_fields.push(Arc::new(Field::new(
                col_name,
                col.data_type().clone(),
                true,
            )));
            struct_columns.push(col.clone());
        }
    }

    StructArray::try_new(struct_fields.into(), struct_columns, None).map_err(|e| {
        Error::ExecutionError {
            cause: format!("failed to build AnyValue struct: {e}"),
        }
    })
}

/// Apply dictionary downcasting to a RecordBatch if `downcast_dicts` option is enabled.
fn maybe_downcast_dicts(batch: RecordBatch, opts: &ProjectionOptions) -> Result<RecordBatch> {
    if !opts.downcast_dicts {
        return Ok(batch);
    }

    let schema = batch.schema();
    let mut fields: Vec<Arc<Field>> = schema.fields().iter().cloned().collect();
    let mut columns: Vec<ArrayRef> = batch.columns().to_vec();

    Projection::try_downcast_dicts(&mut fields, &mut columns)?;

    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

/// Converts the row order of the passed value to match the record batch associated with
/// the attributes identifier.
pub fn align_attrs_to_record(
    value: ScopedValue,
    attrs_id: AttributesIdentifier,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
) -> Result<ScopedValue> {
    match attrs_id {
        // Non-record (resource/scope) attributes in a data-point context: align to data-point
        // row order. For Attribute scope, the ChildRecordToNonRecordAttrsJoin handles the
        // two-hop join directly. For AttributesAll scope (fused predicate results), we first
        // align to the root batch then to data points, since the AttributesAllSelectionVecJoin
        // only knows how to align against root records.
        AttributesIdentifier::NonRecord(_) if eval_ctx.data_point_type.is_some() => {
            let data_points_rb = eval_ctx
                .data_point_type
                .as_ref()
                .and_then(|dp_type| otap_batch.get(dp_type.payload_type()));
            let root_rb = otap_batch.root_record_batch();

            match (&data_points_rb, &root_rb) {
                (Some(dp_rb), Some(root_rb)) => {
                    if matches!(value.scope, DataScope::AttributesAll(_)) {
                        // Two-step: AttributesAll -> root -> data points
                        let root_aligned =
                            align_value_to_record(value, RecordScope::Signal, root_rb, otap_batch)?;
                        align_value_to_record(
                            root_aligned,
                            RecordScope::Child(ChildRecordKind::DataPoint),
                            dp_rb,
                            otap_batch,
                        )
                    } else {
                        // Direct two-hop join via ChildRecordToNonRecordAttrsJoin
                        align_value_to_record(
                            value,
                            RecordScope::Child(ChildRecordKind::DataPoint),
                            dp_rb,
                            otap_batch,
                        )
                    }
                }
                _ => Ok(value),
            }
        }
        AttributesIdentifier::Record(RecordScope::Signal) | AttributesIdentifier::NonRecord(_) => {
            if let Some(root_rb) = otap_batch.root_record_batch() {
                align_value_to_record(value, RecordScope::Signal, root_rb, otap_batch)
            } else {
                Ok(value)
            }
        }
        AttributesIdentifier::Record(RecordScope::Child(ChildRecordKind::DataPoint)) => {
            if let Some(data_points_rb) = eval_ctx
                .data_point_type
                .as_ref()
                .and_then(|dp_type| otap_batch.get(dp_type.payload_type()))
            {
                align_value_to_record(
                    value,
                    RecordScope::Child(ChildRecordKind::DataPoint),
                    data_points_rb,
                    otap_batch,
                )
            } else {
                Ok(value)
            }
        }
    }
}

/// Converts the row order of the passed value to match the row order of the "record" (e.g, the
/// what the current stream evaluating this expression considers an element of the stream, be it
/// a signal, metric data point, etc.).
///
/// The value may have been computed from attributes, or a scalar, or some other expression
/// will have the row order based on the computation input. This method realigns the rows so
/// that they match the record row order by invoking join.
pub(crate) fn align_value_to_record(
    value: ScopedValue,
    record_scope: RecordScope,
    record_rb: &RecordBatch,
    otap_batch: &OtapArrowRecords,
) -> Result<ScopedValue> {
    let left_input = JoinInput::new(
        ColumnarValue::Scalar(ScalarValue::Null),
        Rc::new(DataScope::Record(record_scope)),
        record_rb,
    );

    let right_input = scoped_value_to_join_input(value, otap_batch)?;

    let (result_rb, result_scope) = join(&left_input, &right_input, otap_batch)?;
    let result_col_name = arg_column_name(1);
    let col = result_rb
        .column_by_name(&result_col_name)
        .ok_or_else(|| Error::ExecutionError {
            // shouldn't happen - we expect the join to always produce the column with the
            // correct name, but returning the error here is just being defensive
            cause: format!("unexpected join result - expected column {result_col_name}"),
        })?
        .clone();

    debug_assert!(matches!(
        result_scope.as_ref(),
        DataScope::Record(result_record_scope) if record_scope == *result_record_scope
    ));

    Ok(ScopedValue::new(
        ColumnarValue::Array(col),
        result_scope.as_ref().clone(),
        record_rb,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scenario: two null Boolean slots have different underlying value bits.
    /// Guarantees: each null resolves to the predicate's missing-data default and valid
    /// values are preserved.
    #[test]
    fn coerce_null_predicate_bits() {
        let input = BooleanArray::new(
            vec![false, true, false, true].into(),
            Some(vec![true, true, false, false].into()),
        );
        let values = ColumnarValue::Array(Arc::new(input));
        for default in [true, false] {
            let ColumnarValue::Array(result) = coerce_nulls_for_predicate(values.clone(), default)
            else {
                panic!("expected an array");
            };
            assert_eq!(
                result.as_boolean(),
                &BooleanArray::from(vec![false, true, default, default])
            );
        }
    }

    /// Scenario: a negated attribute predicate produces null or boolean results.
    /// Guarantees: null passes under negation and each non-null boolean is inverted.
    #[test]
    fn invert_nullable_attribute_predicates() {
        for value in [ScalarValue::Null, ScalarValue::Boolean(None)] {
            assert!(matches!(
                invert_attrs_predicate(ColumnarValue::Scalar(value)).unwrap(),
                ColumnarValue::Scalar(ScalarValue::Boolean(Some(true)))
            ));
        }
        for (input, expected) in [
            (vec![Some(true), None, Some(false)], vec![false, true, true]),
            (vec![Some(false), Some(true)], vec![true, false]),
        ] {
            let values = ColumnarValue::Array(Arc::new(BooleanArray::from(input)));
            let ColumnarValue::Array(result) = invert_attrs_predicate(values).unwrap() else {
                panic!("expected an array");
            };
            assert_eq!(result.as_boolean(), &BooleanArray::from(expected));
        }
    }

    /// Scenario: a non-boolean scalar or array reaches attribute predicate negation.
    /// Guarantees: evaluation rejects the operand and reports its data type.
    #[test]
    fn reject_non_boolean_attribute_predicates() {
        for value in [
            ColumnarValue::Scalar(ScalarValue::UInt8(Some(1))),
            ColumnarValue::Array(Arc::new(UInt8Array::from(vec![1]))),
        ] {
            assert!(matches!(
                invert_attrs_predicate(value),
                Err(Error::ExecutionError { cause }) if cause.contains("UInt8")
            ));
        }
    }
}
