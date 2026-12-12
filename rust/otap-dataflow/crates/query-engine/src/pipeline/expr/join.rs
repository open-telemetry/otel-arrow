// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains code used for joining different expression data scopes.
//!
//! As the expression evaluates, we may encounter points that need to join data from different
//! record batches. For example, in an expression like `severity_number + attributes["x"]`, we
//! need to join the root record batch (which contains the severity_number column) with the
//! attributes record batch on root.id == attributes.parent_id, before doing addition.
//!
//! This module contains a helper function called `join` which takes the results of two expression
//! evaluations (left and right), and produces a resulting record batch by joining on the
//! id/parent_id relationship.
//!
//! The schema of the produced record batch will have the following columns:
//! - "left" - the result of the left input expression
//! - "right" - the result of the right input expression
//!
//! As well as optional columns "id", "parent_id", "scope.id" and/or "resource.id", depending on
//! whether the input expression evaluation result contained these columns.
//!
//! Note that in most cases, the joins will produce a result preserving the input order/ID columns
//!  of the left input expression. However, if the left->right relationship is one->many, we
//! produce a result preserving the input order of the right side input, to avoid losing any rows
//! and to also avoid having ambiguity about the result.
//!
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, AsArray, BooleanArray, Int32Array, PrimitiveArray,
    RecordBatch, StructArray, UInt16Array,
};
use arrow::buffer::{BooleanBuffer, MutableBuffer};
use arrow::compute::{filter, take};
use arrow::datatypes::{
    ArrowNativeType, DataType, Field, Fields, Schema, UInt8Type, UInt16Type, UInt32Type,
};
use datafusion::logical_expr::ColumnarValue;
use datafusion::scalar::ScalarValue;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::{
    get_optional_array_from_struct_array_from_record_batch, get_required_struct_array,
};
use otel_arrow_dfe_pdata::otap::filter::IdBitmap;
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts;

use crate::error::{Error, Result};
use crate::pipeline::expr::{DataScope, RecordScope, arg_column_name};
use crate::pipeline::planner::AttributesIdentifier;

/// Input to the join module, representing an evaluated expression result with its scope
/// and ID columns needed for joining.
#[derive(Debug)]
pub(crate) struct JoinInput {
    /// The computed values.
    pub values: ColumnarValue,
    /// Which scope this data belongs to.
    pub data_scope: Rc<DataScope>,
    /// ID column from the source batch.
    pub(crate) ids: Option<ArrayRef>,
    /// Parent ID column from the source batch.
    pub(crate) parent_ids: Option<ArrayRef>,
    /// Scope ID column (from root batch's scope.id struct field).
    pub(crate) scope_ids: Option<ArrayRef>,
    /// Resource ID column (from root batch's resource.id struct field).
    pub(crate) resource_ids: Option<ArrayRef>,
}

impl JoinInput {
    pub fn new(values: ColumnarValue, data_scope: Rc<DataScope>, source: &RecordBatch) -> Self {
        let is_root = *data_scope == DataScope::Record(RecordScope::Signal)
            || matches!(data_scope.as_ref(), DataScope::RootParent(_));

        let mut result = Self {
            values,
            data_scope,
            ids: source.column_by_name(consts::ID).cloned(),
            parent_ids: source.column_by_name(consts::PARENT_ID).cloned(),
            scope_ids: None,
            resource_ids: None,
        };

        if is_root {
            if let Ok(Some(resource_ids)) = get_optional_array_from_struct_array_from_record_batch(
                source,
                consts::RESOURCE,
                consts::ID,
            ) {
                result.resource_ids = Some(Arc::clone(resource_ids))
            }

            if let Ok(Some(scope_ids)) = get_optional_array_from_struct_array_from_record_batch(
                source,
                consts::SCOPE,
                consts::ID,
            ) {
                result.scope_ids = Some(Arc::clone(scope_ids))
            }
        }

        result
    }

    pub fn new_with_parent_ids(
        values: ColumnarValue,
        data_scope: Rc<DataScope>,
        parent_ids: ArrayRef,
    ) -> Self {
        Self {
            values,
            data_scope,
            ids: None,
            parent_ids: Some(parent_ids),
            scope_ids: None,
            resource_ids: None,
        }
    }
}

/// Join the results of two expression evaluations.
///
/// Returns a RecordBatch containing "left" and "right" from the values of the left/right
/// expression evaluation results.
///
/// It preserves the IDs/row order from one of the sides, which will be indicated by the returned
// DataScope. Normally this will be the left side, except in cases where left:right is one:many.
pub fn join<'a>(
    left: &'a JoinInput,
    right: &'a JoinInput,
    otap_batch: &'a OtapArrowRecords,
) -> Result<(RecordBatch, Rc<DataScope>)> {
    // determine the join strategy from the source of the data
    match (left.data_scope.as_ref(), right.data_scope.as_ref()) {
        // If either side is a scalar, handle first by simply broadcasting the scalar to the
        // length of the other side (this also effectively produces a unit length record batch
        // if both sides are scalar). We broadcast when the scope is StaticScalar, and also when
        // the value is scalar at runtime under another scope, such as the now() UDF returns. The
        // StaticScalar scope is handled separately from the runtime-value check because a
        // StaticScalar value may still be a length-1 array rather than a Scalar.
        (_, DataScope::StaticScalar) => {
            let join_exec = ScalarJoin {
                left_is_scalar: false,
            };
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (_, _) if matches!(right.values, ColumnarValue::Scalar(_)) => {
            let join_exec = ScalarJoin {
                left_is_scalar: false,
            };
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (DataScope::StaticScalar, _) => {
            let join_exec = ScalarJoin {
                left_is_scalar: true,
            };
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, right.data_scope.clone()))
        }
        (_, _) if matches!(left.values, ColumnarValue::Scalar(_)) => {
            let join_exec = ScalarJoin {
                left_is_scalar: true,
            };
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, right.data_scope.clone()))
        }
        // handle special case where both sides have same source/row order
        (left_scope, right_scope) if left_scope == right_scope => {
            let join_result = EqualScopeJoin::default().join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (
            DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_),
            DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_),
        ) => {
            let join_result = EqualScopeJoin::default().join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        // Child record (e.g. data point) joining to root record: broadcast parent values
        // to each child row via child.parent_id -> root.id.
        (
            DataScope::Record(RecordScope::Child(_)),
            DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_),
        ) => {
            let join_exec = ChildRecordToRootJoin;
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }

        (DataScope::Attribute(left_attrs_id, _, _), DataScope::Attribute(right_attrs_id, _, _)) => {
            if left_attrs_id == right_attrs_id {
                let join_exec = AttributeToSameAttributeJoin::new();
                let join_result = join_exec.join(left, right, otap_batch)?;
                Ok((join_result, left.data_scope.clone()))
            } else if is_one_to_many(left_attrs_id, right_attrs_id) {
                let join_exec =
                    AttributeToDifferentAttributeReverseJoin::new(*left_attrs_id, *right_attrs_id);
                let join_result = join_exec.join(left, right, otap_batch)?;
                Ok((join_result, right.data_scope.clone()))
            } else {
                let join_exec =
                    AttributeToDifferentAttributeJoin::new(*left_attrs_id, *right_attrs_id);
                let join_result = join_exec.join(left, right, otap_batch)?;
                Ok((join_result, left.data_scope.clone()))
            }
        }
        // Child records (e.g. data points) joining to non-record attributes (resource/scope)
        // require a two-hop join through the root batch.
        (
            DataScope::Record(RecordScope::Child(_)),
            DataScope::Attribute(AttributesIdentifier::NonRecord(pt), _, _),
        ) => {
            let join_exec = ChildRecordToNonRecordAttrsJoin::new(*pt);
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (DataScope::Record(_) | DataScope::RootParent(_), DataScope::Attribute(attr_id, _, _)) => {
            let join_exec = RecordToAttributesJoin::new(*attr_id);
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (DataScope::Attribute(attr_id, _, _), DataScope::Record(_) | DataScope::RootParent(_)) => {
            match attr_id {
                AttributesIdentifier::Record(_) => {
                    let join_exec = RecordAttrsToRecordJoin::new();
                    let join_result = join_exec.join(left, right, otap_batch)?;
                    Ok((join_result, left.data_scope.clone()))
                }
                AttributesIdentifier::NonRecord(payload_type) => {
                    let join_exec = NonRootAttrsToRootReverseJoin::new(*payload_type);
                    let join_result = join_exec.join(left, right, otap_batch)?;
                    Ok((join_result, right.data_scope.clone()))
                }
            }
        }
        (DataScope::Record(_) | DataScope::RootParent(_), DataScope::AttributesAll(_)) => {
            let join_exec = AttributesAllSelectionVecJoin::new(false);
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, left.data_scope.clone()))
        }
        (DataScope::AttributesAll(_), DataScope::Record(_) | DataScope::RootParent(_)) => {
            let join_exec = AttributesAllSelectionVecJoin::new(true);
            let join_result = join_exec.join(left, right, otap_batch)?;
            Ok((join_result, right.data_scope.clone()))
        }
        (left, right) => {
            // Note: with expression trees created by our logical expression planner, we shouldn't
            // end up in this error case, non-handled combinations of data scopes don't end up
            // added to expressions in ways that require joins
            Err(Error::ExecutionError {
                cause: format!("Invalid data scopes for join: left {left:?} right {right:?}"),
            })
        }
    }
}

// helper function for determining join order. In most of our join implementations, we build a
// lookup table for the right side, then scan the left. However, if the left:right
// relationship is one:many, we need do the join backwards to avoid ambiguity about which row on
// in the lookup corresponds with the row from the side we're scanning.
//
// one:many relationships include:
// - Resource -> Scope
// - Resource -> Log/Trace/Metric,
// - Scope -> Log/Trace/Metric
//
pub fn is_one_to_many(
    left_attrs_id: &AttributesIdentifier,
    right_attrs_id: &AttributesIdentifier,
) -> bool {
    match (left_attrs_id, right_attrs_id) {
        (AttributesIdentifier::Record(_), _) => false,
        (AttributesIdentifier::NonRecord(_), AttributesIdentifier::Record(_)) => true,
        (AttributesIdentifier::NonRecord(left), AttributesIdentifier::NonRecord(right)) => {
            *left == ArrowPayloadType::ResourceAttrs && *right == ArrowPayloadType::ScopeAttrs
        }
    }
}

/// Describes how two sides of a join are aligned after computing the join.
enum JoinAlignment {
    /// Both sides have the same data scope and row order; no reordering needed.
    EqualScope,
    /// The left side's row order is preserved; the right side is reordered by the given indices.
    LeftPreserved(Int32Array),
    /// The right side's row order is preserved; the left side is reordered by the given indices.
    RightPreserved(Int32Array),
}

/// Determines the alignment strategy for joining two expression results, returning which side's
/// row order is preserved and the take-indices for reordering the other side.
fn compute_join_alignment(
    left: &JoinInput,
    right: &JoinInput,
    otap_batch: &OtapArrowRecords,
) -> Result<(JoinAlignment, Rc<DataScope>)> {
    if left.data_scope == right.data_scope {
        return Ok((JoinAlignment::EqualScope, left.data_scope.clone()));
    }

    // Static scalars can broadcast to any row count without reordering.
    if left.data_scope.is_scalar() {
        return Ok((JoinAlignment::EqualScope, right.data_scope.clone()));
    }
    if right.data_scope.is_scalar() {
        return Ok((JoinAlignment::EqualScope, left.data_scope.clone()));
    }

    match (left.data_scope.as_ref(), right.data_scope.as_ref()) {
        (DataScope::Attribute(left_attrs_id, _, _), DataScope::Attribute(right_attrs_id, _, _)) => {
            if left_attrs_id == right_attrs_id {
                let exec = AttributeToSameAttributeJoin::new();
                let indices = exec.rows_to_take(left, right, otap_batch)?;
                Ok((
                    JoinAlignment::LeftPreserved(indices),
                    left.data_scope.clone(),
                ))
            } else if is_one_to_many(left_attrs_id, right_attrs_id) {
                let exec =
                    AttributeToDifferentAttributeReverseJoin::new(*left_attrs_id, *right_attrs_id);
                let indices = exec.rows_to_take(left, right, otap_batch)?;
                Ok((
                    JoinAlignment::RightPreserved(indices),
                    right.data_scope.clone(),
                ))
            } else {
                let exec = AttributeToDifferentAttributeJoin::new(*left_attrs_id, *right_attrs_id);
                let indices = exec.rows_to_take(left, right, otap_batch)?;
                Ok((
                    JoinAlignment::LeftPreserved(indices),
                    left.data_scope.clone(),
                ))
            }
        }
        (DataScope::Record(_) | DataScope::RootParent(_), DataScope::Attribute(attr_id, _, _)) => {
            let exec = RecordToAttributesJoin::new(*attr_id);
            let indices = exec.rows_to_take(left, right, otap_batch)?;
            Ok((
                JoinAlignment::LeftPreserved(indices),
                left.data_scope.clone(),
            ))
        }
        (DataScope::Attribute(attr_id, _, _), DataScope::Record(_) | DataScope::RootParent(_)) => {
            match attr_id {
                AttributesIdentifier::Record(_) => {
                    let exec = RecordAttrsToRecordJoin::new();
                    let indices = exec.rows_to_take(left, right, otap_batch)?;
                    Ok((
                        JoinAlignment::LeftPreserved(indices),
                        left.data_scope.clone(),
                    ))
                }
                AttributesIdentifier::NonRecord(payload_type) => {
                    let exec = NonRootAttrsToRootReverseJoin::new(*payload_type);
                    let indices = exec.rows_to_take(left, right, otap_batch)?;
                    Ok((
                        JoinAlignment::RightPreserved(indices),
                        right.data_scope.clone(),
                    ))
                }
            }
        }
        (left, right) => Err(Error::ExecutionError {
            cause: format!("invalid data scopes for join: left {left:?} right {right:?}"),
        }),
    }
}

/// Joins multiple expression evaluation results into a single record batch.
///
/// The resulting record batch contains columns named "arg_0", "arg_1", ..., "arg_{N-1}"
/// (one per input result), plus ID columns (id, parent_id, resource, scope) from whichever
/// side's row order is preserved.
///
/// The implementation works by iteratively joining each new result against the accumulated
/// row order. When a join preserves the left (accumulated) side, the accumulated value arrays
/// keep their order and only the new argument needs reordering. When a reverse join preserves
/// the right (new) side, all previously accumulated value arrays are reordered.
pub fn multi_join(
    results: &[JoinInput],
    otap_batch: &OtapArrowRecords,
) -> Result<(RecordBatch, Rc<DataScope>)> {
    if results.is_empty() {
        return Err(Error::ExecutionError {
            cause: "multi_join called with no results".into(),
        });
    }

    // If there's only one result, produce a single-column record batch directly.
    // This shouldn't happen in practice (the planner only creates MultiJoin when there
    // are incompatible scopes across 2+ args), but we handle it defensively.
    if results.len() == 1 {
        let result = &results[0];
        let mut columns = Vec::new();
        let mut fields = Vec::new();

        let values = result.values.to_array(
            result
                .parent_ids
                .as_ref()
                .map(|a| a.len())
                .or_else(|| result.ids.as_ref().map(|a| a.len()))
                .unwrap_or(1),
        )?;
        fields.push(Field::new(
            arg_column_name(0),
            values.data_type().clone(),
            true,
        ));
        columns.push(values);

        insert_id_columns(
            result.ids.as_ref(),
            result.parent_ids.as_ref(),
            result.scope_ids.as_ref(),
            result.resource_ids.as_ref(),
            &mut fields,
            &mut columns,
        );

        let schema = Schema::new(fields);
        let rb = RecordBatch::try_new(Arc::new(schema), columns)?;
        return Ok((rb, result.data_scope.clone()));
    }

    // Start with the first result as the accumulator.
    let first = &results[0];
    let first_values = first.values.to_array(
        first
            .parent_ids
            .as_ref()
            .map(|a| a.len())
            .or_else(|| first.ids.as_ref().map(|a| a.len()))
            .unwrap_or(1),
    )?;
    let mut accumulated_values: Vec<ArrayRef> = vec![first_values];
    let mut accum_scope = first.data_scope.clone();
    let mut accum_ids = first.ids.clone();
    let mut accum_parent_ids = first.parent_ids.clone();
    let mut accum_resource_ids = first.resource_ids.clone();
    let mut accum_scope_ids = first.scope_ids.clone();

    for result in results.iter().skip(1) {
        // Build a temporary JoinInput for the accumulator to pass to
        // compute_join_alignment. We use the first accumulated value as the "values" field
        // (the alignment only depends on the data scope and ID columns, not the actual values).
        let accum_result = JoinInput {
            values: ColumnarValue::Array(accumulated_values[0].clone()),
            data_scope: accum_scope.clone(),
            ids: accum_ids.clone(),
            parent_ids: accum_parent_ids.clone(),
            scope_ids: accum_scope_ids.clone(),
            resource_ids: accum_resource_ids.clone(),
        };

        let (alignment, new_scope) = compute_join_alignment(&accum_result, result, otap_batch)?;

        match alignment {
            JoinAlignment::EqualScope => {
                if accum_scope.is_scalar() && !result.data_scope.is_scalar() {
                    // Transitioning from scalar to non-scalar. Adopt the new result array's
                    // length and re-broadcast any previously accumulated scalar values to
                    // match the new result's row count.
                    let new_len = match &result.values {
                        ColumnarValue::Array(arr) => arr.len(),
                        ColumnarValue::Scalar(_) => result
                            .parent_ids
                            .as_ref()
                            .map(|a| a.len())
                            .or_else(|| result.ids.as_ref().map(|a| a.len()))
                            .unwrap_or(1),
                    };
                    for arr in accumulated_values.iter_mut() {
                        *arr = ColumnarValue::Scalar(ScalarValue::try_from_array(arr, 0)?)
                            .to_array(new_len)?;
                    }
                    let new_values = result.values.to_array(new_len)?;
                    accumulated_values.push(new_values);
                    accum_ids = result.ids.clone();
                    accum_parent_ids = result.parent_ids.clone();
                    accum_resource_ids = result.resource_ids.clone();
                    accum_scope_ids = result.scope_ids.clone();
                } else {
                    // Same row order - just add the new arg's values directly.
                    let new_values = result.values.to_array(accumulated_values[0].len())?;
                    accumulated_values.push(new_values);
                }
            }
            JoinAlignment::LeftPreserved(right_take_indices) => {
                // Left (accumulator) order preserved. Reorder the new arg's values.
                let new_arr_len = result
                    .parent_ids
                    .as_ref()
                    .map(|a| a.len())
                    .or_else(|| result.ids.as_ref().map(|a| a.len()))
                    .unwrap_or(1);
                let new_values = result.values.to_array(new_arr_len)?;
                let aligned_new = take(&new_values, &right_take_indices, None)?;
                accumulated_values.push(aligned_new);
                // Scope and IDs stay with the accumulator (left side preserved).
            }
            JoinAlignment::RightPreserved(left_take_indices) => {
                // Right (new arg) order preserved. Reorder ALL accumulated values.
                for arr in accumulated_values.iter_mut() {
                    *arr = take(arr, &left_take_indices, None)?;
                }
                // Add the new arg's values directly (right side order is preserved).
                let new_arr_len = result
                    .parent_ids
                    .as_ref()
                    .map(|a| a.len())
                    .or_else(|| result.ids.as_ref().map(|a| a.len()))
                    .unwrap_or(1);
                let new_values = result.values.to_array(new_arr_len)?;
                accumulated_values.push(new_values);
                // Update IDs to the right (new) side since its row order is preserved.
                accum_ids = result.ids.clone();
                accum_parent_ids = result.parent_ids.clone();
                accum_resource_ids = result.resource_ids.clone();
                accum_scope_ids = result.scope_ids.clone();
            }
        }
        accum_scope = new_scope;
    }

    // Build the final RecordBatch with "arg_0", "arg_1", ..., "arg_{N-1}" columns + ID columns.
    let num_args = accumulated_values.len();
    let mut fields = Vec::with_capacity(num_args + 4);
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(num_args + 4);

    for (i, values) in accumulated_values.into_iter().enumerate() {
        fields.push(Field::new(
            arg_column_name(i),
            values.data_type().clone(),
            true,
        ));
        columns.push(values);
    }

    insert_id_columns(
        accum_ids.as_ref(),
        accum_parent_ids.as_ref(),
        accum_scope_ids.as_ref(),
        accum_resource_ids.as_ref(),
        &mut fields,
        &mut columns,
    );

    let record_batch = RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)?;
    Ok((record_batch, accum_scope))
}

fn insert_id_columns(
    ids: Option<&ArrayRef>,
    parent_ids: Option<&ArrayRef>,
    scope_ids: Option<&ArrayRef>,
    resource_ids: Option<&ArrayRef>,
    fields: &mut Vec<Field>,
    columns: &mut Vec<ArrayRef>,
) {
    if let Some(ids) = ids {
        fields.push(Field::new(consts::ID, ids.data_type().clone(), true));
        columns.push(ids.clone());
    }

    if let Some(parent_ids) = parent_ids {
        fields.push(Field::new(
            consts::PARENT_ID,
            parent_ids.data_type().clone(),
            false,
        ));
        columns.push(parent_ids.clone());
    }

    if let Some(col) = resource_ids {
        let struct_arr = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
            vec![col.clone()],
            None,
        );
        fields.push(Field::new(
            consts::RESOURCE,
            struct_arr.data_type().clone(),
            true,
        ));
        columns.push(Arc::new(struct_arr));
    }

    if let Some(col) = scope_ids {
        let struct_arr = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
            vec![col.clone()],
            None,
        );
        fields.push(Field::new(
            consts::SCOPE,
            struct_arr.data_type().clone(),
            true,
        ));
        columns.push(Arc::new(struct_arr));
    }
}

// helper functions for producing errors from results. Normally, we wouldn't produce these errors
// unless we received invalid input record batches with missing ID/parent_id columns or batches
// where these records are an unexpected type

fn missing_column_err(column_name: &str) -> Error {
    Error::ExecutionError {
        cause: format!("Invalid record batch: missing required column {column_name}"),
    }
}

fn invalid_column_type_error(data_type: &DataType) -> Error {
    Error::ExecutionError {
        cause: format!("Invalid record batch. Expected u16 ID column, found {data_type:?}"),
    }
}

/// Helper function to extract and downcast a UInt16Array from an optional ArrayRef
fn extract_u16_array<'a>(
    array_ref: Option<&'a ArrayRef>,
    column_name: &str,
) -> Result<&'a UInt16Array> {
    let array = array_ref.ok_or_else(|| missing_column_err(column_name))?;
    array
        .as_any()
        .downcast_ref::<UInt16Array>()
        .ok_or_else(|| invalid_column_type_error(array.data_type()))
}

/// Helper function to perform a simple left-to-right join using an ID/Parent ID relationship.
///
/// This returns the indices that should be taken from the right side to match the row order of
/// the IDs on the left side.
fn try_build_simple_join_ids<T: IdJoinLookupType, const PAGE_SIZE: usize>(
    left_ids: &dyn Array,
    right_lookup: &IdJoinLookup<T, PAGE_SIZE>,
) -> Result<Int32Array> {
    if let Some(ids_as_primitive) = left_ids.as_primitive_opt::<T::ArrowType>() {
        Ok(build_simple_join_indices_from_iter(
            ids_as_primitive.iter(),
            right_lookup,
        ))
    } else if let Some(ids_as_dict) = left_ids.as_dictionary_opt::<UInt8Type>() {
        if let Some(typed_dict) = ids_as_dict.downcast_dict::<PrimitiveArray<T::ArrowType>>() {
            Ok(build_simple_join_indices_from_iter(
                typed_dict.into_iter(),
                right_lookup,
            ))
        } else {
            Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: left_ids.data_type().clone(),
            }
            .into())
        }
    } else if let Some(ids_as_dict) = left_ids.as_dictionary_opt::<UInt16Type>() {
        if let Some(typed_dict) = ids_as_dict.downcast_dict::<PrimitiveArray<T::ArrowType>>() {
            Ok(build_simple_join_indices_from_iter::<T, _, _>(
                typed_dict.into_iter(),
                right_lookup,
            ))
        } else {
            Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: left_ids.data_type().clone(),
            }
            .into())
        }
    } else {
        Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
            data_type: left_ids.data_type().clone(),
        }
        .into())
    }
}

fn build_simple_join_indices_from_iter<
    T: IdJoinLookupType,
    I: ExactSizeIterator<Item = Option<<T::ArrowType as ArrowPrimitiveType>::Native>>,
    const PAGE_SIZE: usize,
>(
    left_ids: I,
    right_lookup: &IdJoinLookup<T, PAGE_SIZE>,
) -> Int32Array {
    let mut to_take = Int32Array::builder(left_ids.len());
    left_ids.for_each(|id| {
        if let Some(left_id) = id {
            let right_index = right_lookup.lookup(left_id.into()).map(|i| i as i32);
            to_take.append_option(right_index);
        } else {
            to_take.append_null();
        }
    });

    to_take.finish()
}

/// Helper function to build join indices for two-hop joins through an intermediate lookup
/// Used when joining attributes from different scopes via the root record batch as an
/// intermediary (e.g., resource attrs + scope attrs)
fn build_two_hop_join_indices(
    left_ids: &UInt16Array,
    intermediate_lookup: &U16IdJoinLookup,
    right_root_ids: &UInt16Array,
    right_lookup: &U16IdJoinLookup,
) -> Int32Array {
    let mut to_take = Int32Array::builder(left_ids.len());

    left_ids.iter().for_each(|left_id_opt| {
        let index = left_id_opt
            .and_then(|id| intermediate_lookup.lookup(id))
            .filter(|&i| right_root_ids.is_valid(i))
            .map(|i| right_root_ids.value(i))
            .and_then(|id| right_lookup.lookup(id))
            .map(|i| i as i32);

        match index {
            Some(i) => to_take.append_value(i),
            None => to_take.append_null(),
        }
    });

    to_take.finish()
}

/// Helper function to extract id column from root batch based on AttributesIdentifier.
fn get_attrs_id_values<'a>(
    root_batch: &'a RecordBatch,
    attrs_id: &'a AttributesIdentifier,
) -> Result<&'a UInt16Array> {
    match attrs_id {
        AttributesIdentifier::Record(_) => {
            let id_col = root_batch
                .column_by_name(consts::ID)
                .ok_or_else(|| missing_column_err(consts::ID))?;
            Ok(id_col
                .as_any()
                .downcast_ref::<UInt16Array>()
                .ok_or_else(|| invalid_column_type_error(id_col.data_type()))?)
        }
        AttributesIdentifier::NonRecord(payload_type) => {
            match payload_type {
                ArrowPayloadType::ResourceAttrs => {
                    let resource_struct = get_required_struct_array(root_batch, consts::RESOURCE)
                        .map_err(|e| Error::ExecutionError {
                        cause: format!("Failed to get resource struct: {e}"),
                    })?;
                    let id_col = resource_struct
                        .column_by_name(consts::ID)
                        .ok_or_else(|| missing_column_err(consts::ID))?;
                    Ok(id_col
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .ok_or_else(|| invalid_column_type_error(id_col.data_type()))?)
                }
                ArrowPayloadType::ScopeAttrs => {
                    let scope_struct = get_required_struct_array(root_batch, consts::SCOPE)
                        .map_err(|e| Error::ExecutionError {
                            cause: format!("Failed to get scope struct: {e}"),
                        })?;
                    let id_col = scope_struct
                        .column_by_name(consts::ID)
                        .ok_or_else(|| missing_column_err(consts::ID))?;
                    Ok(id_col
                        .as_any()
                        .downcast_ref::<UInt16Array>()
                        .ok_or_else(|| invalid_column_type_error(id_col.data_type()))?)
                }
                _ => Err(Error::ExecutionError {
                    cause: "Unsupported attribute type".to_string(),
                }),
            }
        }
    }
}

/// Produce a record batch from the result of a join
fn to_join_result(left: &JoinInput, right_col: ArrayRef) -> Result<RecordBatch> {
    // pre-allocate with enough capacity for left/right plus Id columns
    let mut columns = Vec::with_capacity(5);
    let mut fields = Vec::with_capacity(5);

    let left_values = left.values.to_array(right_col.len())?;
    fields.push(Field::new(
        arg_column_name(0),
        left_values.data_type().clone(),
        true,
    ));
    columns.push(left_values.clone());

    fields.push(Field::new(
        arg_column_name(1),
        right_col.data_type().clone(),
        true,
    ));
    columns.push(right_col);

    if let Some(ids) = &left.ids {
        fields.push(Field::new(consts::ID, ids.data_type().clone(), true));
        columns.push(ids.clone());
    }

    if let Some(parent_ids) = &left.parent_ids {
        fields.push(Field::new(
            consts::PARENT_ID,
            parent_ids.data_type().clone(),
            false,
        ));
        columns.push(parent_ids.clone());
    }

    if let Some(col) = &left.resource_ids {
        let struct_arr = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
            vec![col.clone()],
            None,
        );
        fields.push(Field::new(
            consts::RESOURCE,
            struct_arr.data_type().clone(),
            true,
        ));
        columns.push(Arc::new(struct_arr));
    }

    if let Some(col) = &left.scope_ids {
        let struct_arr = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
            vec![col.clone()],
            None,
        );
        fields.push(Field::new(
            consts::SCOPE,
            struct_arr.data_type().clone(),
            true,
        ));
        columns.push(Arc::new(struct_arr));
    }

    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

pub trait JoinExec {
    /// produce the rows that should be taken
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array>;

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch>;
}

// Join strategies ...

/// When both sides of the join come from the same "data scope", meaning that they select
/// the same rows from the same record batch in the same order, we use this specialized "join"
/// which just selects the values columns from both sides with no reordering
#[derive(Default)]
struct EqualScopeJoin {}

impl JoinExec for EqualScopeJoin {
    fn rows_to_take(
        &self,
        _left: &JoinInput,
        _right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // Not implemented - if joining two results with the same row order, can just append
        // the valued directly into a vec of columns to form a joined record batch.
        Err(Error::ExecutionError {
            cause: "rows_to_take not implemented for EqualScopeJoin".into(),
        })
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let right_values = match &right.values {
            ColumnarValue::Array(arr) => Arc::clone(arr),
            ColumnarValue::Scalar(_) => {
                // ScalarJoin should have been the chosen strategy instead
                return Err(Error::ExecutionError {
                    cause: "JoinExec expected right-side values to be Array but found Scalar"
                        .into(),
                });
            }
        };

        to_join_result(left, right_values)
    }
}

/// flips the left/right side of a two way join.
///
/// When we do a two-way join, the left-side gets column name "arg_0" and the right side
/// gets column name "arg_1". This function simply switches the column names.
///
/// Safety note: it is expected that the record batch passed has both these columns.
fn flip_left_right(record_batch: RecordBatch) -> RecordBatch {
    // join left to right, then switch the field names
    let (schema, columns, _) = record_batch.into_parts();
    let fields = schema.fields.clone();
    let (left_field_idx, left_field) = fields
        .find(&arg_column_name(0))
        .expect("left column present");
    let (right_field_idx, right_field) = fields
        .find(&arg_column_name(1))
        .expect("right_column present");

    let left_field_name_fixed = left_field.as_ref().clone().with_name(arg_column_name(1));
    let right_field_name_fixed = right_field.as_ref().clone().with_name(arg_column_name(0));

    let mut fields = fields.to_vec();
    fields[left_field_idx] = Arc::new(left_field_name_fixed);
    fields[right_field_idx] = Arc::new(right_field_name_fixed);

    RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("valid schema")
}

/// Broadcasts the scalar
struct ScalarJoin {
    left_is_scalar: bool,
}

impl JoinExec for ScalarJoin {
    fn rows_to_take(
        &self,
        _left: &JoinInput,
        _right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // Not implemented - should not need to compute rows to take. instead, we just broadcast
        // the scalar value
        Err(Error::ExecutionError {
            cause: "rows_to_take not implemented for ScalarJoin".into(),
        })
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        // The non-scalar side (if any) defines the row count. to_join_result also carries that
        // side's ID columns through unchanged, so when both values are scalar we fall back to the
        // length of those preserved IDs to keep all output columns the same length.
        let (scalar_col, array_col, id_bearing) = if self.left_is_scalar {
            (&left.values, &right.values, right)
        } else {
            (&right.values, &left.values, left)
        };

        let rows = match array_col {
            ColumnarValue::Array(a) => a.len(),
            // Both values are scalar. Fall back to the length of any ID column to_join_result
            // will carry through, so every output column has the same length.
            ColumnarValue::Scalar(_) => [
                id_bearing.ids.as_ref(),
                id_bearing.parent_ids.as_ref(),
                id_bearing.resource_ids.as_ref(),
                id_bearing.scope_ids.as_ref(),
            ]
            .into_iter()
            .flatten()
            .map(|ids| ids.len())
            .max()
            .unwrap_or(1),
        };

        if self.left_is_scalar {
            let rb = to_join_result(right, scalar_col.to_array(rows)?)?;
            Ok(flip_left_right(rb))
        } else {
            to_join_result(left, scalar_col.to_array(rows)?)
        }
    }
}

/// Joins record batch (root logs/metrics/traces or child such as metric data points) to a child
/// attributes record batch on `record.id == attributes.parent_id`. In the case that the record
/// is the root signal, this can also be used to join the root signal record batch to resource or
/// scope attributes. The resulting row order will be that of the left side (the record).
pub struct RecordToAttributesJoin {
    attrs_id: AttributesIdentifier,
}

impl RecordToAttributesJoin {
    pub fn new(attrs_id: AttributesIdentifier) -> Self {
        Self { attrs_id }
    }
}

impl JoinExec for RecordToAttributesJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // choose the correct ID column type; child record batches (such as metric data points)
        // have a u32 ID column. by contrast non-child records (such as the root signal type) have
        // a u16 ID column
        let is_u32_ids = matches!(
            left.data_scope.as_ref(),
            DataScope::Record(RecordScope::Child(_))
        );

        let left_ids = if !is_u32_ids {
            match self.attrs_id {
                AttributesIdentifier::Record(_) => left.ids.as_ref(),
                AttributesIdentifier::NonRecord(payload_type) => match payload_type {
                    ArrowPayloadType::ResourceAttrs => left.resource_ids.as_ref(),
                    ArrowPayloadType::ScopeAttrs => left.scope_ids.as_ref(),
                    other => {
                        return Err(Error::ExecutionError {
                            cause: format!(
                                "RootToAttributesJoin received invalid attrs payload type {other:?}"
                            ),
                        });
                    }
                },
            }
        } else {
            // Children (which use u32 Ids) cannot be joined NonRecord attributes (such as
            // resource/scope) attributes by this strategy so, unlike u16 ID (the root signal)
            // case, we simply use the ID column from the record
            left.ids.as_ref()
        }
        .ok_or_else(|| missing_column_err(consts::ID))?;

        let right_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        if is_u32_ids {
            let right_lookup = U32IdJoinLookup::try_new_from_array(right_parent_ids)?;
            try_build_simple_join_ids(left_ids, &right_lookup)
        } else {
            let right_lookup = U16IdJoinLookup::try_new_from_array(right_parent_ids)?;
            try_build_simple_join_ids(left_ids, &right_lookup)
        }
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let right_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let right_values = right.values.to_array(right_parent_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;

        to_join_result(left, joined_arr)
    }
}

/// Joins a child record batch (e.g. metric data points) to a non-record attribute batch
/// (resource or scope attributes) through a two-hop join via the root record batch.
///
/// The relationship is: `child.parent_id -> root.id -> root.{resource,scope}.id -> attrs.parent_id`
///
/// This is used when a data-point expression references resource or scope attributes, which are
/// grandparents of the data point. The resulting row order is that of the left side (the child
/// record).
struct ChildRecordToNonRecordAttrsJoin {
    attrs_payload_type: ArrowPayloadType,
}

impl ChildRecordToNonRecordAttrsJoin {
    fn new(attrs_payload_type: ArrowPayloadType) -> Self {
        Self { attrs_payload_type }
    }
}

impl JoinExec for ChildRecordToNonRecordAttrsJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        let child_parent_ids = left
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        let attrs_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        let root_rb = otap_batch
            .root_record_batch()
            .ok_or_else(|| Error::ExecutionError {
                cause: "ChildRecordToNonRecordAttrsJoin requires a root record batch".into(),
            })?;

        let parent_struct = match self.attrs_payload_type {
            ArrowPayloadType::ResourceAttrs => consts::RESOURCE,
            ArrowPayloadType::ScopeAttrs => consts::SCOPE,
            other => {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "ChildRecordToNonRecordAttrsJoin received invalid payload type {other:?}"
                    ),
                });
            }
        };

        // Two-hop join:
        // 1. Build a lookup of attrs.parent_id -> attrs row index
        // 2. For each root record, look up its {resource,scope}.id in the attrs lookup
        // 3. Build a lookup of root.id -> root row index
        // 4. For each child record, look up its parent_id in the root lookup, then
        //    take from the root_to_attrs result

        let root_ids = root_rb
            .column_by_name(consts::ID)
            .ok_or_else(|| missing_column_err(consts::ID))?;
        let Some(root_struct_ids) = get_optional_array_from_struct_array_from_record_batch(
            root_rb,
            parent_struct,
            consts::ID,
        )?
        else {
            // Parent struct has no ID column -- return all nulls (no attribute matches)
            return Ok(Int32Array::new_null(child_parent_ids.len()));
        };

        let attrs_lookup = U16IdJoinLookup::try_new_from_array(attrs_parent_ids)?;
        let root_to_attrs_rows =
            try_build_simple_join_ids(root_struct_ids.as_ref(), &attrs_lookup)?;

        let root_lookup = U16IdJoinLookup::try_new_from_array(root_ids)?;
        let child_to_root_rows =
            try_build_simple_join_ids(child_parent_ids.as_ref(), &root_lookup)?;

        Ok(take(&root_to_attrs_rows, &child_to_root_rows, None)?
            .as_primitive::<arrow::datatypes::Int32Type>()
            .clone())
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let right_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let right_values = right.values.to_array(right_parent_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;

        to_join_result(left, joined_arr)
    }
}

/// Joins a child record batch (e.g. metric data points) to the root record batch (the parent)
/// via `child.parent_id -> root.id`. Each child row gets the value from its parent root row.
/// The resulting row order is that of the left side (the child record).
struct ChildRecordToRootJoin;

impl JoinExec for ChildRecordToRootJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        let child_parent_ids = left
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let root_ids = right
            .ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::ID))?;

        let root_lookup = U16IdJoinLookup::try_new_from_array(root_ids)?;
        try_build_simple_join_ids(child_parent_ids.as_ref(), &root_lookup)
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let root_ids = right
            .ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::ID))?;
        let right_values = right.values.to_array(root_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;

        to_join_result(left, joined_arr)
    }
}

/// Joins record attributes (e.g. from root signal log/span/metric.attributes, or child record
/// attributes such as data point attributes) to their associated record batch on
/// `attributes.parent_id == record.id`, producing a result that is aligned with the left-side
/// (the attributes).
pub(crate) struct RecordAttrsToRecordJoin {}

impl RecordAttrsToRecordJoin {
    pub fn new() -> Self {
        Self {}
    }
}

impl JoinExec for RecordAttrsToRecordJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        let left_parent_ids = left
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let right_ids = right
            .ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        // choose the correct ID column type; child record batches (such as metric data points)
        // have a u32 ID column. by contrast non-child records (such as the root signal type) have
        // a u16 ID column
        let is_u32_ids = matches!(
            left.data_scope.as_ref(),
            DataScope::Attribute(AttributesIdentifier::Record(RecordScope::Child(_)), _, _)
        );

        if is_u32_ids {
            let right_lookup = U32IdJoinLookup::try_new_from_array(right_ids)?;
            try_build_simple_join_ids(left_parent_ids, &right_lookup)
        } else {
            let right_lookup = U16IdJoinLookup::try_new_from_array(right_ids)?;
            try_build_simple_join_ids(left_parent_ids, &right_lookup)
        }
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let right_ids = right
            .ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::ID))?;
        let right_values = right.values.to_array(right_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;

        to_join_result(left, joined_arr)
    }
}

/// Joins non-root attributes (e.g. scope.attributes or resource.attributes) to the root.
///
/// This join uses the left side of the join as the lookup, and produces a result by scanning the
/// right side over the lookup, creating a result where the row order/ID columns of the right side
/// (in this case, the root batch) are preserved.
///
/// We do this because resource/scope -> log/span/metric is a one -> many relationship which means,
/// if we had done the join the non-reversed way, scanning the left would result in ambiguity about
/// which row to take from the right side, and we'd also lose rows from the right side as a result.
struct NonRootAttrsToRootReverseJoin {
    attrs_payload_type: ArrowPayloadType,
}

impl NonRootAttrsToRootReverseJoin {
    fn new(attrs_payload_type: ArrowPayloadType) -> Self {
        Self { attrs_payload_type }
    }
}

impl JoinExec for NonRootAttrsToRootReverseJoin {
    /// produce the rows that should be taken
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // build a lookup of ID to index for the left side
        let left_parent_ids = extract_u16_array(left.parent_ids.as_ref(), consts::PARENT_ID)?;
        let left_lookup = U16IdJoinLookup::new_from_primitive(left_parent_ids);

        let right_ids = match self.attrs_payload_type {
            ArrowPayloadType::ResourceAttrs => right.resource_ids.as_ref(),
            ArrowPayloadType::ScopeAttrs => right.scope_ids.as_ref(),
            other => {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "NonRootAttrsToRootReverseJoin received invalid attrs id payload type {other:?}"
                    ),
                });
            }
        };

        let right_ids = right_ids.ok_or_else(|| missing_column_err(consts::ID))?;
        let right_ids = right_ids
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| invalid_column_type_error(right_ids.data_type()))?;

        // map right-side IDs to indices to take from left side values
        Ok(Int32Array::from_iter(right_ids.iter().map(|id| {
            id.and_then(|id| left_lookup.lookup(id).map(|i| i as i32))
        })))
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        // pre-allocate with enough space for right/left + ID columns
        let mut fields = Vec::with_capacity(5);
        let mut columns = Vec::with_capacity(5);

        if let Some(col) = &right.ids {
            fields.push(Field::new(consts::ID, col.data_type().clone(), true));
            columns.push(col.clone());
        }

        if let Some(col) = &right.resource_ids {
            let struct_arr = StructArray::new(
                Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
                vec![col.clone()],
                None,
            );
            fields.push(Field::new(
                consts::RESOURCE,
                struct_arr.data_type().clone(),
                true,
            ));
            columns.push(Arc::new(struct_arr));
        }

        if let Some(col) = &right.scope_ids {
            let struct_arr = StructArray::new(
                Fields::from(vec![Field::new(consts::ID, col.data_type().clone(), true)]),
                vec![col.clone()],
                None,
            );
            fields.push(Field::new(
                consts::SCOPE,
                struct_arr.data_type().clone(),
                true,
            ));
            columns.push(Arc::new(struct_arr));
        }

        let left_parent_ids = extract_u16_array(left.parent_ids.as_ref(), consts::PARENT_ID)?;
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let left_values = left.values.to_array(left_parent_ids.len())?;
        let joined_vals = take(&left_values, &to_take, None)?;
        fields.push(Field::new(
            arg_column_name(0),
            joined_vals.data_type().clone(),
            true,
        ));
        columns.push(joined_vals);

        let right_ids = match self.attrs_payload_type {
            ArrowPayloadType::ResourceAttrs => right.resource_ids.as_ref(),
            ArrowPayloadType::ScopeAttrs => right.scope_ids.as_ref(),
            other => {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "NonRootAttrsToRootReverseJoin received invalid attrs id payload type {other:?}"
                    ),
                });
            }
        };

        let right_ids = right_ids.ok_or_else(|| missing_column_err(consts::ID))?;
        let right_ids = right_ids
            .as_any()
            .downcast_ref::<UInt16Array>()
            .ok_or_else(|| invalid_column_type_error(right_ids.data_type()))?;
        let child_col = right.values.to_array(right_ids.len())?;
        fields.push(Field::new(
            arg_column_name(1),
            child_col.data_type().clone(),
            true,
        ));
        columns.push(child_col);

        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }
}

/// Join attributes that come from the same payload type on attrs.parent_id = attrs.parent_id.
///
/// Note, the reason we need to join these is because we may have a different set of rows selected
/// on either side. This would happen for expressions like `attributes["x"] + attributes["y"]`.
pub(crate) struct AttributeToSameAttributeJoin {}

impl AttributeToSameAttributeJoin {
    pub fn new() -> Self {
        Self {}
    }
}

impl JoinExec for AttributeToSameAttributeJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        let left_parent_ids = left
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let right_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        // choose the correct ID column type; child record batches (such as metric data points)
        // have a u32 ID column. by contrast non-child records (such as the root signal type) have
        // a u16 ID column
        let is_u32_ids = matches!(
            left.data_scope.as_ref(),
            DataScope::Attribute(AttributesIdentifier::Record(RecordScope::Child(_)), _, _)
        );

        if is_u32_ids {
            let right_lookup = U32IdJoinLookup::try_new_from_array(right_parent_ids)?;
            try_build_simple_join_ids(left_parent_ids, &right_lookup)
        } else {
            let right_lookup = U16IdJoinLookup::try_new_from_array(right_parent_ids)?;
            try_build_simple_join_ids(left_parent_ids, &right_lookup)
        }
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let to_take = self.rows_to_take(left, right, otap_batch)?;

        // take right side values and produce result
        let right_parent_ids = right
            .parent_ids
            .as_ref()
            .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;
        let right_values = right.values.to_array(right_parent_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;
        to_join_result(left, joined_arr)
    }
}

/// Join rows from one set of attributes to another set that came from a different attributes
/// record batch. For example, left side may be root attributes and right side may be resource
/// attributes.
///
/// In this case, the parent_ids on both sides do not reference the same column on the root, so
/// we need to do the join using another intermediate lookup built using ID columns from the root.
///
/// i.e. join on left.parent_id == root.id and right.parent_id = root.<scope/resource>.id
///
pub(crate) struct AttributeToDifferentAttributeJoin {
    left: AttributesIdentifier,
    right: AttributesIdentifier,
}

impl AttributeToDifferentAttributeJoin {
    pub fn new(left: AttributesIdentifier, right: AttributesIdentifier) -> Self {
        Self { left, right }
    }
}

impl JoinExec for AttributeToDifferentAttributeJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // build mapping of the right side parent_id to right side index
        let right_parent_ids = extract_u16_array(right.parent_ids.as_ref(), consts::PARENT_ID)?;
        let right_lookup = U16IdJoinLookup::new_from_primitive(right_parent_ids);

        // get root batch and extract the id columns we need
        let root_batch = otap_batch
            .root_record_batch()
            .ok_or_else(|| Error::ExecutionError {
                cause: "Missing root record batch".to_string(),
            })?;

        let left_root_ids = get_attrs_id_values(root_batch, &self.left)?;
        let right_root_ids = get_attrs_id_values(root_batch, &self.right)?;

        // build mapping from left root id -> root index to use as bridge
        let inter_join_lookup = U16IdJoinLookup::new_from_primitive(left_root_ids);

        // determine indices of right side values to take
        let left_parent_ids = extract_u16_array(left.parent_ids.as_ref(), consts::PARENT_ID)?;

        Ok(build_two_hop_join_indices(
            left_parent_ids,
            &inter_join_lookup,
            right_root_ids,
            &right_lookup,
        ))
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let right_parent_ids = extract_u16_array(right.parent_ids.as_ref(), consts::PARENT_ID)?;
        let to_take = self.rows_to_take(left, right, otap_batch)?;

        let right_values = right.values.to_array(right_parent_ids.len())?;
        let joined_arr = take(&right_values, &to_take, None)?;

        to_join_result(left, joined_arr)
    }
}

/// This performs the same kind of join as [`AttributeToDifferentAttributeJoin`] where we must use
/// root ID columns as an intermediary bridge.
///
/// However, the difference with this join strategy is that the order & ID columns of the right
/// side are what is preserved. This would be used if the relationship between left->right is
/// one->many, for example if left side was resource attributes and right side was log attributes.
///
struct AttributeToDifferentAttributeReverseJoin {
    left: AttributesIdentifier,
    right: AttributesIdentifier,
}

impl AttributeToDifferentAttributeReverseJoin {
    fn new(left: AttributesIdentifier, right: AttributesIdentifier) -> Self {
        Self { left, right }
    }
}

impl JoinExec for AttributeToDifferentAttributeReverseJoin {
    fn rows_to_take(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // build mapping of the left side parent_id to left side index
        let left_parent_ids = extract_u16_array(left.parent_ids.as_ref(), consts::PARENT_ID)?;
        let left_lookup = U16IdJoinLookup::new_from_primitive(left_parent_ids);

        // get root batch and extract the id columns we need
        let root_batch = otap_batch
            .root_record_batch()
            .ok_or_else(|| Error::ExecutionError {
                cause: "Missing root record batch".to_string(),
            })?;

        let left_root_ids = get_attrs_id_values(root_batch, &self.left)?;
        let right_root_ids = get_attrs_id_values(root_batch, &self.right)?;

        // build mapping from right root id -> root index to use as bridge
        let inter_join_lookup = U16IdJoinLookup::new_from_primitive(right_root_ids);

        // determine indices of left side values to take
        let right_parent_ids = extract_u16_array(right.parent_ids.as_ref(), consts::PARENT_ID)?;

        Ok(build_two_hop_join_indices(
            right_parent_ids,
            &inter_join_lookup,
            left_root_ids,
            &left_lookup,
        ))
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let mut fields = Vec::with_capacity(3);
        let mut columns = Vec::with_capacity(3);

        fields.push(Field::new(consts::PARENT_ID, DataType::UInt16, false));
        columns.push(
            right
                .parent_ids
                .as_ref()
                .ok_or_else(|| missing_column_err(consts::PARENT_ID))?
                .clone(),
        );

        let left_parent_ids = extract_u16_array(left.parent_ids.as_ref(), consts::PARENT_ID)?;
        let left_values = left.values.to_array(left_parent_ids.len())?;
        let to_take = self.rows_to_take(left, right, otap_batch)?;
        let joined_vals = take(&left_values, &to_take, None)?;
        fields.push(Field::new(
            arg_column_name(0),
            joined_vals.data_type().clone(),
            true,
        ));
        columns.push(joined_vals);

        let right_parent_ids = extract_u16_array(right.parent_ids.as_ref(), consts::PARENT_ID)?;
        let child_col = right.values.to_array(right_parent_ids.len())?;
        fields.push(Field::new(
            arg_column_name(1),
            child_col.data_type().clone(),
            true,
        ));
        columns.push(child_col);

        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }
}

/// This implementation aligns the result of a "fused" attribute evaluation with the data on
/// the other side. The resulting data is always aligned with the join on the non-all-attrs side.
///
/// It expects the all-attrs side has returned a boolean, and this implementation produces a result
/// from this boolean column in the order of the non-attrs batch, selecting a boolean value of
/// "true" if some row in the attrs side has a "true", and "false" otherwise.
///
/// For example:
/// ```text
/// left side:
/// parent_id | value
/// ----------|------
///    0      | true
///    0      | false
///    1      | true
///    2      | false
///    4      | true
///
/// right side:
/// id  | val
/// --- | ---
///  0  | ... (val column of right side isn't factored into join)
///  1  |
///  2  |
///  3  |
///  4  |
///
/// result:
/// id  | arg0  | arg1
/// --- | ----- |----
///  0  | true  | ... (the original val column)
///  1  | true  |
///  2  | false |
///  3  | false |
///  4  | true  |
/// ```
///
/// Currently the only "other side" supported is the root record batch, since this is currently
/// the only data that gets planned for the other side. Other implementations may be added in
/// future as need arises.
struct AttributesAllSelectionVecJoin {
    all_attrs_left: bool,
}

impl AttributesAllSelectionVecJoin {
    fn new(all_attrs_left: bool) -> Self {
        Self { all_attrs_left }
    }

    fn extract_probe_ids(input: &JoinInput, attrs_id: AttributesIdentifier) -> Result<&ArrayRef> {
        if matches!(
            input.data_scope.as_ref(),
            DataScope::Record(_) | DataScope::RootParent(_)
        ) {
            match attrs_id {
                AttributesIdentifier::Record(_) => input.ids.as_ref(),
                AttributesIdentifier::NonRecord(payload) => match payload {
                    ArrowPayloadType::ResourceAttrs => input.resource_ids.as_ref(),
                    ArrowPayloadType::ScopeAttrs => input.scope_ids.as_ref(),
                    _ => {
                        return Err(Error::ExecutionError {
                            cause: format!("invalid attrs payload {payload:?}"),
                        });
                    }
                },
            }
            .ok_or_else(|| missing_column_err(consts::ID))
        } else {
            // not yet supported
            Err(Error::NotYetSupportedError {
                message:
                    "joining result with scope AttributesAll to non-record scope not yet supported"
                        .into(),
            })
        }
    }
}

impl JoinExec for AttributesAllSelectionVecJoin {
    fn rows_to_take(
        &self,
        _left: &JoinInput,
        _right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<Int32Array> {
        // Not implemented - should not need to compute rows to take. instead, just determine
        // alignment based on the ordering of the other side's matching IDs
        Err(Error::ExecutionError {
            cause: "rows_to_take not implemented for AttributesAllSelectionVecJoin".into(),
        })
    }

    fn join(
        &self,
        left: &JoinInput,
        right: &JoinInput,
        _otap_batch: &OtapArrowRecords,
    ) -> Result<RecordBatch> {
        let vals = if self.all_attrs_left {
            &left.values
        } else {
            &right.values
        };

        if vals.data_type() != DataType::Boolean {
            return Err(Error::ExecutionError {
                cause: format!(
                    "Invalid type from AttributesAll eval {:?}",
                    vals.data_type()
                ),
            });
        }

        // filter for only the selected parent Ids
        let parent_ids = if self.all_attrs_left {
            left.parent_ids.as_ref()
        } else {
            right.parent_ids.as_ref()
        }
        .ok_or_else(|| missing_column_err(consts::PARENT_ID))?;

        let selection_vec = match vals {
            ColumnarValue::Array(arr) => arr.as_boolean().clone(),
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(true))) => {
                BooleanArray::new(BooleanBuffer::new_set(parent_ids.len()), None)
            }
            ColumnarValue::Scalar(ScalarValue::Boolean(Some(false) | None)) => {
                BooleanArray::new(BooleanBuffer::new_unset(parent_ids.len()), None)
            }
            ColumnarValue::Scalar(other) => {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "Invalid scalar value from AttributesAll eval {:?}",
                        other.data_type()
                    ),
                });
            }
        };

        let selected_parent_ids = filter(parent_ids, &selection_vec)?;
        let mut selected_lookup = IdBitmap::new();
        selected_lookup.try_populate_from_id_column(&selected_parent_ids)?;

        let attrs_side_scope = if self.all_attrs_left { left } else { right }
            .data_scope
            .as_ref();
        let attrs_side_id = match attrs_side_scope {
            DataScope::AttributesAll(attrs_id) => attrs_id,
            other => {
                return Err(Error::ExecutionError {
                    cause: format!("Invalid scope value from AttributesAll join {other:?}"),
                });
            }
        };

        let id_col = Self::extract_probe_ids(
            if self.all_attrs_left { right } else { left },
            *attrs_side_id,
        )?;
        let bool_buf = match id_col.data_type() {
            DataType::UInt16 => {
                let id_col = id_col.as_primitive::<UInt16Type>();
                MutableBuffer::collect_bool(id_col.len(), |index| {
                    let parent_id = id_col.values()[index];
                    selected_lookup.contains(parent_id as u32)
                })
            }
            DataType::UInt32 => {
                let id_col = id_col.as_primitive::<UInt32Type>();
                MutableBuffer::collect_bool(id_col.len(), |index| {
                    let parent_id = id_col.values()[index];
                    selected_lookup.contains(parent_id)
                })
            }
            other => {
                return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                    data_type: other.clone(),
                }
                .into());
            }
        };

        let aligned_selection_vec =
            BooleanArray::new(BooleanBuffer::new(bool_buf.into(), 0, id_col.len()), None);

        if self.all_attrs_left {
            let rb = to_join_result(right, Arc::new(aligned_selection_vec))?;
            Ok(flip_left_right(rb))
        } else {
            to_join_result(left, Arc::new(aligned_selection_vec))
        }
    }
}

/// Lookup structure for joining two record batches by ID.
///
/// Provides O(1) inserts and lookups for mapping ID -> row index, using a paged vector
/// structure that avoids allocating the entire ID range.
///
/// Instead of a flat vector indexed by ID (which would be wasteful for large ID types)
/// or a HashMap (which has hashing overhead), IDs are split into a page index and a
/// page offset using bit shifting. Pages are allocated on demand, so only the parts of
/// the ID space that are actually used consume memory.
///
/// In practice, IDs are typically dense starting from 0 (since they're relative to a
/// batch), so most lookups hit the first few pages. This gives us good cache locality
/// and minimal allocations.
///
/// Page sizes were chosen based on benchmarking insert performance across different
/// batch sizes (128, 1024, 8096), comparing against HashMap:
/// - u16: PAGE_BITS=8, 256-entry pages (~2KB each), 256 possible pages
/// - u32: PAGE_BITS=10, 1024-entry pages (~8KB each), ~4M possible pages
///
/// Smaller pages keep each allocation L1-cache-friendly, which matters more than
/// minimizing the number of allocations.
struct IdJoinLookup<T: IdJoinLookupType, const PAGE_SIZE: usize> {
    pages: Vec<Option<Box<[Option<usize>; PAGE_SIZE]>>>,
    _phantom: PhantomData<T>,
}

const U16_ID_LOOKUP_PAGE_SIZE: usize = const { 1 << <u16 as IdJoinLookupType>::PAGE_BITS };
const U32_ID_LOOKUP_PAGE_SIZE: usize = const { 1 << <u32 as IdJoinLookupType>::PAGE_BITS };

type U16IdJoinLookup = IdJoinLookup<u16, U16_ID_LOOKUP_PAGE_SIZE>;
type U32IdJoinLookup = IdJoinLookup<u32, U32_ID_LOOKUP_PAGE_SIZE>;

impl<T: IdJoinLookupType, const PAGE_SIZE: usize> IdJoinLookup<T, PAGE_SIZE> {
    /// Create a new instance from an ID column.
    ///
    /// Returns an error if the ID column is not either `PrimitiveArray<T>` or  `Dict<u8|u16, T>`
    /// as these are the expected types for ID columns in OTAP. This also returns an error that
    /// the column is missing if id_arr is `None`
    fn try_new_from_array(ids_arr: &ArrayRef) -> Result<Self> {
        if let Some(ids_as_primitive) = ids_arr.as_primitive_opt::<T::ArrowType>() {
            return Ok(Self::new_from_primitive(ids_as_primitive));
        } else if let Some(ids_as_dict) = ids_arr.as_dictionary_opt::<UInt8Type>() {
            if let Some(typed_dict) = ids_as_dict.downcast_dict::<PrimitiveArray<T::ArrowType>>() {
                return Ok(Self::new_from_iter(typed_dict.into_iter()));
            }
        } else if let Some(ids_as_dict) = ids_arr.as_dictionary_opt::<UInt16Type>()
            && let Some(typed_dict) = ids_as_dict.downcast_dict::<PrimitiveArray<T::ArrowType>>()
        {
            return Ok(Self::new_from_iter(typed_dict.into_iter()));
        }

        Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
            data_type: ids_arr.data_type().clone(),
        }
        .into())
    }

    /// Creates a new IdJoin from a PrimitiveArray of parent IDs.
    ///
    /// # Arguments
    /// * `parent_ids` - The parent_id array from the right side of the join
    ///
    /// # Returns
    /// A lookup structure mapping parent_id -> row index. Null values in the array are skipped.
    fn new_from_primitive(ids: &PrimitiveArray<T::ArrowType>) -> Self {
        Self::new_from_iter::<_>(ids.iter())
    }

    /// Create a new instance populating non-null IDs from the iter
    fn new_from_iter<I: Iterator<Item = Option<<T::ArrowType as ArrowPrimitiveType>::Native>>>(
        ids_array_iter: I,
    ) -> Self {
        // This const assertion is here to ensure that it is a compiler error if this generic
        // type is constructed using PAGE_SIZE that is different than the page size expected
        // by the ID mask helper, which could cause certain lookups to panic.
        const { assert!(PAGE_SIZE == T::PAGE_SIZE) };

        let mut pages = Vec::new();
        for (row_idx, value) in ids_array_iter.enumerate() {
            let Some(value) = value else { continue };

            let parent_id = value.as_usize();
            let page_idx = parent_id >> T::PAGE_BITS;
            let page_offset = parent_id & T::PAGE_MASK;

            // ensure length in pages
            if page_idx >= pages.len() {
                pages.resize_with(page_idx + 1, || None);
            }

            // allocate page if needed
            if pages[page_idx].is_none() {
                pages[page_idx] = Some(Box::new([None; PAGE_SIZE]))
            }

            // Store the mapping
            // safety: we've initialized lookup[outer] in the block above, so safe to expect
            pages[page_idx].as_mut().expect("allocated")[page_offset] = Some(row_idx);
        }
        Self {
            pages,
            _phantom: Default::default(),
        }
    }

    /// Looks up a left-side ID and returns the corresponding right-side row index.
    ///
    /// # Arguments
    /// * `left_id` - The ID value from the left side to look up
    ///
    /// # Returns
    /// * `Some(row_idx)` - The row index in the right batch if a match exists
    /// * `None` - No matching parent_id found
    #[inline]
    pub fn lookup(&self, left_id: T) -> Option<usize> {
        // see comment in Self::new_from_iter about the purpose of this const assertion.
        const { assert!(PAGE_SIZE == T::PAGE_SIZE) };

        let page_idx = left_id.as_usize() >> T::PAGE_BITS;
        let page_offset = left_id.as_usize() & T::PAGE_MASK;

        self.pages
            .get(page_idx)
            .and_then(|page| page.as_ref().and_then(|page| page[page_offset]))
    }
}
// Helper trait for defining the size of various structures in the IdJoinLookup paged vec.
#[allow(missing_docs)]
trait IdJoinLookupType:
    Copy
    + std::ops::Shr<Output = Self>
    + std::ops::BitAnd<Output = Self>
    + From<<Self::ArrowType as ArrowPrimitiveType>::Native>
    + Sized
{
    const PAGE_BITS: usize;
    const PAGE_SIZE: usize = 1 << Self::PAGE_BITS;
    const PAGE_MASK: usize = Self::PAGE_SIZE - 1;
    type ArrowType: ArrowPrimitiveType;

    fn as_usize(self) -> usize;
}

impl IdJoinLookupType for u16 {
    const PAGE_BITS: usize = 8;
    type ArrowType = UInt16Type;

    #[inline]
    fn as_usize(self) -> usize {
        self as usize
    }
}

impl IdJoinLookupType for u32 {
    const PAGE_BITS: usize = 10;
    type ArrowType = UInt32Type;

    #[inline]
    fn as_usize(self) -> usize {
        self as usize
    }
}

/// Support utilities for benchmarks
#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench_support {
    use arrow::array::UInt32Array;

    use super::*;

    /// pub wrapper around [`U16IdJoinLookup`]
    pub struct U16IdLookupBenchWrapper {
        inner: U16IdJoinLookup,
    }

    impl U16IdLookupBenchWrapper {
        /// inserts all non-null entries into wrapped data structure
        #[must_use]
        pub fn new(data: &UInt16Array) -> Self {
            Self {
                inner: U16IdJoinLookup::new_from_primitive(data),
            }
        }

        #[must_use]
        pub fn lookup(&self, id: u16) -> Option<usize> {
            self.inner.lookup(id)
        }
    }

    /// pub wrapper around [`U32IdJoinLookup`]
    pub struct U32IdLookupBenchWrapper {
        inner: U32IdJoinLookup,
    }

    impl U32IdLookupBenchWrapper {
        /// inserts all non-null entries into wrapped data structure
        #[must_use]
        pub fn new(data: &UInt32Array) -> Self {
            Self {
                inner: U32IdJoinLookup::new_from_primitive(data),
            }
        }

        #[must_use]
        pub fn lookup(&self, id: u32) -> Option<usize> {
            self.inner.lookup(id)
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use arrow::array::Int64Array;
    use datafusion::scalar::ScalarValue;
    use otel_arrow_dfe_pdata::otap::Logs;

    fn empty_otap_batch() -> OtapArrowRecords {
        OtapArrowRecords::Logs(Logs::default())
    }

    /// Helper to build a minimal JoinInput with the given values and scope.
    fn make_result(values: ArrayRef, scope: DataScope) -> JoinInput {
        JoinInput {
            values: ColumnarValue::Array(values),
            data_scope: Rc::new(scope),
            ids: None,
            parent_ids: None,
            scope_ids: None,
            resource_ids: None,
        }
    }

    /// Scenario: join two scalar values where the record-scoped side still carries a multi-row ID
    /// column, as happens when a UDF such as now() returns a Scalar after being evaluated against
    /// the root batch. Both sides are scalar at runtime.
    /// Guarantees: the scalar join broadcasts to the record's row count so the preserved ID column
    /// matches the value columns, instead of failing because the IDs are longer than the values.
    #[test]
    fn test_join_two_scalars_preserves_multi_row_ids() {
        let otap_batch = empty_otap_batch();

        let left = JoinInput {
            values: ColumnarValue::Scalar(ScalarValue::Int64(Some(1))),
            data_scope: Rc::new(DataScope::Record(RecordScope::Signal)),
            ids: Some(Arc::new(UInt16Array::from(vec![0, 1, 2]))),
            parent_ids: None,
            scope_ids: None,
            resource_ids: None,
        };
        let right = JoinInput {
            values: ColumnarValue::Scalar(ScalarValue::Int64(Some(2))),
            data_scope: Rc::new(DataScope::StaticScalar),
            ids: None,
            parent_ids: None,
            scope_ids: None,
            resource_ids: None,
        };

        let (rb, _scope) = join(&left, &right, &otap_batch).unwrap();

        assert_eq!(rb.num_rows(), 3);
    }

    #[test]
    fn test_multi_join_empty_results_returns_error() {
        let otap_batch = empty_otap_batch();
        let err = multi_join(&[], &otap_batch);
        assert!(err.is_err(), "expected error for empty results");
    }

    #[test]
    fn test_multi_join_single_result_returns_single_column() {
        let otap_batch = empty_otap_batch();
        let values: ArrayRef = Arc::new(Int64Array::from(vec![10, 20, 30]));
        let result = make_result(values, DataScope::Record(RecordScope::Signal));

        let (rb, scope) = multi_join(&[result], &otap_batch).unwrap();

        assert_eq!(*scope, DataScope::Record(RecordScope::Signal));
        assert_eq!(rb.num_columns(), 1);
        assert_eq!(rb.num_rows(), 3);
        assert_eq!(rb.schema().field(0).name(), "arg_0");

        let col = rb.column(0).as_any().downcast_ref::<Int64Array>().unwrap();
        assert_eq!(col.values(), &[10, 20, 30]);
    }
}
