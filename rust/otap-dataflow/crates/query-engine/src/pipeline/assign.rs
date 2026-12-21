// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains the implementation of a [`PipelineStage`] for assigning the result of
//! the evaluation of an expression to a column in an OTAP record batch.
//!
//! It evaluates the "set" stage in queries such as:
//! ```text
//! logs | set severity_text = "INFO"
//! ```
//!
//! Note: implementation is currently a work in progress, and not all destinations are supported
//!

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::Rc;
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, AsArray, BooleanArray, DictionaryArray, PrimitiveArray,
    RecordBatch, StringArray, StructArray, UInt8Array, UInt16Array,
};
use arrow::buffer::{BooleanBuffer, ScalarBuffer};
use arrow::compute::kernels::cmp::eq;
use arrow::compute::kernels::merge::merge;
use arrow::compute::{and_not, cast, filter, max, take};
use arrow::datatypes::{
    ArrowNativeType, DataType, Field, Fields, Schema, UInt8Type, UInt16Type, UInt32Type,
};
use async_trait::async_trait;
use datafusion::config::ConfigOptions;
use datafusion::execution::TaskContext;
use datafusion::logical_expr::ColumnarValue;
use datafusion::prelude::SessionContext;
use datafusion::scalar::ScalarValue;
use otel_arrow_contrib_data_engine_expressions::QueryLocation;
use otel_arrow_dfe_pdata::OtapArrowRecords;
use otel_arrow_dfe_pdata::arrays::ByteArrayAccessor;
use otel_arrow_dfe_pdata::encode::record::array::dictionary::DictionaryOptions;
use otel_arrow_dfe_pdata::encode::record::array::{
    ArrayAppendNulls, ArrayAppendSlice, ArrayOptions, BinaryArrayBuilder,
};
use otel_arrow_dfe_pdata::error::Error as PdataError;
use otel_arrow_dfe_pdata::otap::Logs;
use otel_arrow_dfe_pdata::otap::filter::{IdBitmap, IdBitmapPool};
use otel_arrow_dfe_pdata::otap::transform::concatenate::{
    Cardinality, FieldInfo, estimate_cardinality,
};
use otel_arrow_dfe_pdata::otap::transform::upsert_attributes::{
    AttributeUpsert, EMPTY_U16_ATTRS_RECORD_BATCH, EMPTY_U32_ATTRS_RECORD_BATCH, upsert_attributes,
};
use otel_arrow_dfe_pdata::otlp::attributes::{
    AttributeValueType,
    cbor::{
        SerializedAttributeScalarValue, SerializedValueMutation, SerializedValuePathElement,
        SerializedValuePathMutation, mutate_cbor_bytes_many,
    },
};
use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use otel_arrow_dfe_pdata::schema::consts::metadata;
use otel_arrow_dfe_pdata::schema::{consts, get_field_metadata, update_field_metadata};

use crate::error::{Error, Result};
use crate::pipeline::expr::eval::{
    EvalContext, align_attrs_to_record, align_value_to_record, scoped_value_to_join_input,
};
use crate::pipeline::expr::join::JoinInput;
use crate::pipeline::expr::join::{
    AttributeToDifferentAttributeJoin, AttributeToSameAttributeJoin, JoinExec,
    RecordAttrsToRecordJoin, RecordToAttributesJoin,
};
use crate::pipeline::expr::planner::PlannedOp;
use crate::pipeline::expr::types::{
    ExprLogicalType, MetricDataPointType, attribute_field_type, data_point_field_type,
    field_supports_dict_encoding, nested_struct_field_type, root_field_type,
};
use crate::pipeline::expr::{
    ChildRecordKind, DataScope, RecordScope, RootParentStruct, ScopedExpr, ScopedValue,
};
use crate::pipeline::planner::{AttributesIdentifier, ColumnAccessor, RecordType};
use crate::pipeline::project::anyval::{
    attempt_coerce_value_column_from_any_value_struct_column, fill_null_type_as_empty,
    is_any_value_data_type, wrap_as_any_value_struct,
};
use crate::pipeline::state::ExecutionState;
use crate::pipeline::{ParentBehavior, PipelineStage};

/// Representation of assignment source and destination
pub struct Assignment<'a> {
    pub dest_column: ColumnAccessor,

    /// Planned expression that will produce the data to be assigned to the destination column.
    /// Contains both the `ScopedExpr` execution tree and type metadata.
    pub source: PlannedOp,

    /// The query location of the assignment destination
    pub dest_query_location: Option<&'a QueryLocation>,
}

/// Pipeline stage for assigning the result of an expression evaluation to an OTAP column.
///
/// This can do more than one assignment to a given record batch at a time. This minimizes the
/// overhead of materializing intermediate results multiple times when there are multiple
/// assignments to be made.
pub(crate) struct AssignPipelineStage {
    /// Identifier of the destination column
    dest_columns: Vec<ColumnAccessor>,

    /// Data Scope of the destination column.
    ///
    /// This is used at execution time to join the results which may have been computed using data
    /// that has a different row order from the destination column. Although this type can be
    /// computed from dest_column, we create it up-front to avoid cloning data during evaluation
    dest_scopes: Vec<Rc<DataScope>>,

    /// Unified execution trees that produce the data to be assigned to the destination.
    sources: Vec<ScopedExpr>,

    /// The record type context from planning, used at runtime for field type resolution.
    record_type: RecordType,

    /// This is used when assigning attributes to keep track of ID/parent ID membership as we
    /// determine which attributes must be updated or inserted
    id_bitmap_pool: IdBitmapPool,
}

impl AssignPipelineStage {
    /// Create a new instance of [`AssignPipelineStage`]
    pub fn try_new(
        assignments: &mut Vec<Assignment<'_>>,
        record_type: &RecordType,
    ) -> Result<Self> {
        if assignments.is_empty() {
            return Err(Error::InvalidPipelineError {
                cause: "assignments cannot be empty".into(),
                query_location: None,
            });
        }

        let mut dest_columns = Vec::with_capacity(assignments.len());
        let mut source_exprs = Vec::with_capacity(assignments.len());
        for assignment in assignments.drain(..) {
            // validate that all the assignments are for the same record batch:
            if let Some(last_dest_col) = dest_columns.last() {
                let same_dest = match (&assignment.dest_column, last_dest_col) {
                    (ColumnAccessor::ColumnName(_), ColumnAccessor::ColumnName(_)) => true,
                    (
                        ColumnAccessor::Attributes(last_attr_id, _),
                        ColumnAccessor::Attributes(curr_attr_id, _),
                    ) => last_attr_id == curr_attr_id,
                    (
                        ColumnAccessor::NestedAttribute(last_attr_id, _, _),
                        ColumnAccessor::NestedAttribute(curr_attr_id, _, _),
                    ) => last_attr_id == curr_attr_id,
                    _ => false,
                };

                if !same_dest {
                    return Err(Error::InvalidPipelineError {
                        cause: format!(
                            "all assignments must be for same record batch. \
                            Found destinations {last_dest_col:?}, {:?}",
                            assignment.dest_column
                        ),
                        query_location: None,
                    });
                }
            }

            // validate that the assignment expression is valid for the destination:
            validate_assign(
                &assignment.dest_column,
                assignment.dest_query_location,
                &assignment.source,
                record_type,
            )?;

            dest_columns.push(assignment.dest_column);
            source_exprs.push(assignment.source.expr);
        }

        Ok(Self {
            dest_scopes: dest_columns
                .iter()
                .map(|col| DataScope::from_record_column(col, record_type))
                .map(Rc::new)
                .collect(),
            dest_columns,
            record_type: record_type.clone(),
            sources: source_exprs,
            id_bitmap_pool: IdBitmapPool::new(),
        })
    }

    /// Assign the result of the expression evaluation to a column on the target record batch.
    fn assign_to_record(
        &self,
        mut otap_batch: OtapArrowRecords,
        mut scoped_value: ScopedValue,
        eval_ctx: &EvalContext<'_>,
        dest_scope: &DataScope,
        dest_column_name: &str,
    ) -> Result<OtapArrowRecords> {
        let (target_rb_payload_type, expected_column_logical_type) = match &self.record_type {
            RecordType::Signal(signal_ctx) => (
                otap_batch.root_payload_type(),
                root_field_type(dest_column_name, signal_ctx),
            ),
            RecordType::DataPoint(dp_ctx) => (
                eval_ctx
                    .data_point_type()
                    .map(|dp_type| dp_type.payload_type())
                    .ok_or_else(|| Error::ExecutionError {
                        cause: "missing data point type in eval context in assignment".into(),
                    })?,
                data_point_field_type(dest_column_name, dp_ctx),
            ),
            RecordType::Attributes => {
                // The caller shouldn't have used this method, and should have instead used
                // self::assign_to_attributes. return error ot be defensive.
                return Err(Error::ExecutionError {
                    cause: "cannot assign to attributes as record".into(),
                });
            }
        };

        let expected_column_logical_type =
            expected_column_logical_type.ok_or_else(|| Error::ExecutionError {
                cause: format!("column not found {dest_column_name:?}"),
            })?;

        let Some(target_rb) = otap_batch.get(target_rb_payload_type) else {
            // nothing to do
            return Ok(otap_batch);
        };

        // AnyValue destinations (e.g., body) need special handling: the result may be a
        // concrete typed array that needs wrapping into an AnyValue struct, or it may already
        // be an AnyValue struct that can be assigned directly.
        if expected_column_logical_type == ExprLogicalType::AnyValue {
            return self.assign_any_value_to_root(
                otap_batch,
                scoped_value,
                dest_scope,
                dest_column_name,
            );
        }

        let expected_column_data_type = expected_column_logical_type
            .datatype()
            // safety: this will only return None if the logical data type for the field is
            // ambiguous, which is the case for attributes/AnyValues, but we've handled AnyValue
            // above, so the remaining types are all concrete and safe to expect here
            .expect("dest column data type");
        // if we've received an AnyValue as the assignment source, but the destination is not an
        // AnyValue, we coerce attempt to coerce it into a single value
        if let ColumnarValue::Array(values) = &scoped_value.values
            && is_any_value_data_type(values.data_type())
        {
            let coerced_value_col =
                attempt_coerce_value_column_from_any_value_struct_column(values)?;
            scoped_value.values = ColumnarValue::Array(coerced_value_col);
        }

        // coerce static scalar int: if the result was a static scalar integer, it will have been
        // produced as an int64 by default, however the expression tree doesn't actually specify
        // the type, so we assume the type should have matched the expected type here and cast it
        let mut eval_result_column_type = scoped_value.values.data_type();
        if scoped_value.scope == DataScope::StaticScalar
            && eval_result_column_type.is_integer()
            && expected_column_data_type.is_integer()
        {
            scoped_value.values = scoped_value
                .values
                .cast_to(&expected_column_data_type, None)?;
            eval_result_column_type = expected_column_data_type.clone();
        }

        // check that the result type of the expr eval can be assigned to this field
        let mut type_compatible = expected_column_data_type == eval_result_column_type;

        // if it's dict encoded, check if the dict values match the expected type
        let column_supports_dict_encoding = field_supports_dict_encoding(dest_column_name);
        if !type_compatible
            && let DataType::Dictionary(_, dict_val_type) = &eval_result_column_type
            && dict_val_type.as_ref() == &expected_column_data_type
        {
            type_compatible = true;

            // if dict encoding isn't supported for this column, simply remove the dict encoding
            if !column_supports_dict_encoding {
                scoped_value.values = scoped_value.values.cast_to(dict_val_type, None)?;
            }
        }

        // if result is not type compatible, return error
        if !type_compatible {
            return Err(Error::ExecutionError {
                cause: format!(
                    "cannot assign expression result of type {:?} to column expecting type {:?}",
                    eval_result_column_type, expected_column_data_type
                ),
            });
        }

        // if the row-order of the results is from some attributes record batch, we will need to
        // align the rows to the assignment target.
        let source_scope_attrs_id = match scoped_value.scope {
            DataScope::Attribute(attrs_id, _, _) | DataScope::AttributesAll(attrs_id) => {
                Some(attrs_id)
            }
            // already aligned to the record / scalar, no alignment needed ..
            DataScope::Record(_) | DataScope::RootParent(_) | DataScope::StaticScalar => None,
        };

        if let Some(attrs_id) = source_scope_attrs_id {
            // if we're here, it means we have received a column value that has the row order
            // of something other than the target attribute batch, basically meaning the result was
            // computed from attributes. We'll need to join the result's values column to the target
            // column to get the values in the correct order ...
            scoped_value = align_attrs_to_record(scoped_value, attrs_id, &otap_batch, eval_ctx)?
        }

        // convert the expression evaluation result to an array, with the correct dict encoding if
        // the destination column supports it
        let values = eval_result_to_array(
            &scoped_value.values,
            column_supports_dict_encoding,
            target_rb.num_rows(),
        )?;

        // replace the root record batch with the new one
        otap_batch.set(
            target_rb_payload_type,
            try_upsert_column(dest_column_name, values, target_rb)?,
        )?;

        Ok(otap_batch)
    }

    /// Assign an expression result to an AnyValue column on the root batch (e.g., `body`).
    ///
    /// If the result is already an AnyValue struct, it is assigned directly. Otherwise the
    /// concrete typed array is wrapped into an AnyValue struct via [`wrap_as_any_value_struct`].
    fn assign_any_value_to_root(
        &self,
        mut otap_batch: OtapArrowRecords,
        scoped_value: ScopedValue,
        dest_scope: &DataScope,
        dest_column_name: &str,
    ) -> Result<OtapArrowRecords> {
        let Some(root_batch) = otap_batch.root_record_batch() else {
            // nothing to do
            return Ok(otap_batch);
        };
        // Convert the evaluation result to an array (no dict encoding for struct columns)
        let mut values = eval_result_to_array(&scoped_value.values, false, root_batch.num_rows())?;

        // Align row order if the result came from a different data scope (e.g., attributes)
        let already_aligned = scoped_value.scope.is_scalar() || scoped_value.scope == *dest_scope;

        if !already_aligned {
            let DataScope::Attribute(attrs_id, _, _) = &scoped_value.scope else {
                unreachable!("unexpected data_scope for non-aligned result")
            };

            let join_exec = RecordToAttributesJoin::new(*attrs_id);

            let vals_take_indices = join_exec.rows_to_take(
                &JoinInput::new(
                    ColumnarValue::Scalar(ScalarValue::Null),
                    Rc::new(dest_scope.clone()),
                    root_batch,
                ),
                &scoped_value_to_join_input(scoped_value, &otap_batch)?,
                &OtapArrowRecords::Logs(Logs::default()),
            )?;

            values = take(&values, &vals_take_indices, None)?;
        }

        // If the value is already an AnyValue struct, use it directly. Otherwise coerce
        // dict encoding to match AnyValue field rules, then wrap into an AnyValue struct.
        let any_value_column = if is_any_value_data_type(values.data_type()) {
            // for any rows that didn't have the attribute value that produced this AnyValue array
            //after joining here we may end up with nulls in the type column. Need to fill them
            fill_null_type_as_empty(&values)?
        } else {
            let values = coerce_to_any_value_struct_column(values)?;
            wrap_as_any_value_struct(&values)?
        };

        let root_payload_type = otap_batch.root_payload_type();
        otap_batch.set(
            root_payload_type,
            try_upsert_column(dest_column_name, any_value_column, root_batch)?,
        )?;

        Ok(otap_batch)
    }

    /// try to assign an all-null column to the target record batch. In practice, this just means
    /// removing the column from the record batch. This will return an error if it turns out the
    /// column is not nullable.
    fn assign_null_record_column(
        &self,
        mut otap_batch: OtapArrowRecords,
        eval_ctx: &EvalContext<'_>,
        dest_column_name: &str,
    ) -> Result<OtapArrowRecords> {
        let target_rb_payload_type = match &self.record_type {
            RecordType::Signal(_) => otap_batch.root_payload_type(),
            RecordType::DataPoint(_) => eval_ctx
                .data_point_type()
                .map(|dp_type| dp_type.payload_type())
                .ok_or_else(|| Error::ExecutionError {
                    cause: "missing data point type in eval context in assignment".into(),
                })?,
            RecordType::Attributes => {
                // The caller shouldn't have used this method, and should have instead used
                // self::assign_to_attributes. return error ot be defensive.
                return Err(Error::ExecutionError {
                    cause: "cannot assign to attributes as record".into(),
                });
            }
        };
        let Some(target_rb) = otap_batch.get(target_rb_payload_type) else {
            // nothing to do
            return Ok(otap_batch);
        };

        // remove the column if it exists because it's all null result
        // Note: once again we're assuming that if the field is nullable that it is also optional
        let schema = target_rb.schema_ref();
        let maybe_found_column = schema.fields().find(dest_column_name);
        if let Some((column_index, field)) = maybe_found_column {
            if field.is_nullable() {
                let mut new_rb = target_rb.clone();
                _ = new_rb.remove_column(column_index);
                otap_batch.set(target_rb_payload_type, new_rb)?;
            } else {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "cannot assign null result to non-nullable column {dest_column_name}"
                    ),
                });
            }
        }

        Ok(otap_batch)
    }

    /// try to assign an all-null value to a field within a struct column in the root record batch.
    /// In practice, this just means removing the field from the struct. This will return an error
    /// if it turns out the field is not nullable. If the struct column or the field does not exist,
    /// this is a no-op.
    fn assign_null_struct_field(
        &self,
        mut otap_batch: OtapArrowRecords,
        struct_col_name: &str,
        field_name: &str,
    ) -> Result<OtapArrowRecords> {
        let root_batch = match otap_batch.root_record_batch() {
            Some(rb) => rb,
            None => {
                // nothing to do
                return Ok(otap_batch);
            }
        };

        let schema = root_batch.schema_ref();
        let maybe_struct_col = schema.fields().find(struct_col_name);
        if let Some((struct_col_index, struct_field)) = maybe_struct_col {
            // the column should always be a struct, but guard against schema corruption
            let DataType::Struct(struct_fields) = struct_field.data_type() else {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "expected struct column '{struct_col_name}' to have DataType::Struct, \
                        found {:?}",
                        struct_field.data_type()
                    ),
                });
            };

            let maybe_found_field = struct_fields.find(field_name);
            if let Some((field_index, field)) = maybe_found_field {
                if field.is_nullable() {
                    let struct_array = root_batch.column(struct_col_index).as_struct();
                    let mut new_fields = struct_fields.to_vec();
                    _ = new_fields.remove(field_index);
                    let mut new_columns = struct_array.columns().to_vec();
                    _ = new_columns.remove(field_index);

                    let root_payload_type = otap_batch.root_payload_type();
                    if new_columns.is_empty() {
                        let mut new_root_batch = root_batch.clone();
                        _ = new_root_batch.remove_column(struct_col_index);
                        otap_batch.set(root_payload_type, new_root_batch)?;
                    } else {
                        let new_struct = Arc::new(StructArray::new(
                            Fields::from(new_fields),
                            new_columns,
                            struct_array.nulls().cloned(),
                        ));
                        otap_batch.set(
                            root_payload_type,
                            try_upsert_column(struct_col_name, new_struct, root_batch)?,
                        )?;
                    }
                } else {
                    return Err(Error::ExecutionError {
                        cause: format!(
                            "cannot assign null to non-nullable field '{field_name}' \
                            on struct column '{struct_col_name}'"
                        ),
                    });
                }
            }
        }

        Ok(otap_batch)
    }

    fn assign_to_struct_column(
        &self,
        mut otap_batch: OtapArrowRecords,
        mut scoped_value: ScopedValue,
        dest_scope: &Rc<DataScope>,
        dest_column_name: &str,
        dest_field_name: &str,
    ) -> Result<OtapArrowRecords> {
        let root_batch = match otap_batch.root_record_batch() {
            Some(rb) => rb,
            None => {
                // nothing to do
                return Ok(otap_batch);
            }
        };

        let column_supports_dict_encoding =
            nested_struct_field_supports_dict_encoding(dest_column_name, dest_field_name);

        if let ColumnarValue::Array(values) = &scoped_value.values
            && is_any_value_data_type(values.data_type())
        {
            let coerced = attempt_coerce_value_column_from_any_value_struct_column(values)?;
            scoped_value.values = ColumnarValue::Array(coerced);
        }

        // Coerce static scalar integers to the destination field type (e.g. AnyInt literal -> UInt32).
        // Mirrors the same cast done in assign_to_root.
        if let Some(dest_logical_type) = nested_struct_field_type(dest_field_name)
            && let Some(dest_arrow_type) = dest_logical_type.datatype()
            && scoped_value.scope == DataScope::StaticScalar
            && scoped_value.values.data_type().is_integer()
            && dest_arrow_type.is_integer()
        {
            scoped_value.values = scoped_value.values.cast_to(&dest_arrow_type, None)?;
        }

        let mut values = eval_result_to_array(
            &scoped_value.values,
            column_supports_dict_encoding,
            root_batch.num_rows(),
        )?;

        // Check if the source rows are already aligned with the root batch rows.
        // Scalars broadcast to any row count; Root and RootParent both live in the root batch
        // so their row order matches. If the source is an Attributes batch, it has fewer rows
        // (one per scope/resource) than the root batch (one per log/span/metric), so we need
        // a join to expand and reorder the values to match the root batch row count.
        let already_aligned = scoped_value.scope.is_scalar()
            || &scoped_value.scope == dest_scope.as_ref()
            || matches!(
                scoped_value.scope,
                DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_)
            );

        if !already_aligned {
            let DataScope::Attribute(attrs_id, _, _) = scoped_value.scope else {
                unreachable!("unexpected data_scope")
            };

            let join_exec = RecordToAttributesJoin::new(attrs_id);
            let vals_take_indices = join_exec.rows_to_take(
                &JoinInput::new(
                    ColumnarValue::Scalar(ScalarValue::Null),
                    Rc::clone(dest_scope),
                    root_batch,
                ),
                &scoped_value_to_join_input(scoped_value, &otap_batch)?,
                &OtapArrowRecords::Logs(Logs::default()),
            )?;

            values = take(&values, &vals_take_indices, None)?;
        }

        otap_batch.set(
            otap_batch.root_payload_type(),
            try_upsert_struct_col(dest_column_name, dest_field_name, values, root_batch)?,
        )?;

        Ok(otap_batch)
    }

    fn assign_to_attributes<T: ArrowPrimitiveType>(
        &mut self,
        otap_batch: &OtapArrowRecords,
        id_col: Option<ArrayRef>,
        attrs_record_batch: Cow<'_, RecordBatch>,
        eval_results: &mut [Option<ScopedValue>],
        dest_attrs_id: AttributesIdentifier,
    ) -> Result<RecordBatch>
    where
        u32: From<<T as ArrowPrimitiveType>::Native>,
    {
        let mut parent_id_set = self.id_bitmap_pool.acquire();
        if let Some(id_col) = id_col {
            let id_col = id_col
                .as_any()
                .downcast_ref::<PrimitiveArray<T>>()
                .ok_or_else(|| Error::ExecutionError {
                    cause: format!(
                        "invalid ID column. expected {:?} type, found {:?}",
                        T::DATA_TYPE,
                        id_col.data_type()
                    ),
                })?;
            parent_id_set.populate(id_col.iter().flatten().map(|i| i.into()));
        }

        let key_column = attrs_record_batch
            .column_by_name(consts::ATTRIBUTE_KEY)
            .ok_or_else(|| Error::ExecutionError {
                cause: "attribute record batch missing key column".into(),
            })?;

        let parent_ids_col = attrs_record_batch
            .column_by_name(consts::PARENT_ID)
            .ok_or_else(|| Error::ExecutionError {
                cause: "attribute record batch missing parent_id column".into(),
            })?;

        let mut attrs_upserts = Vec::with_capacity(eval_results.len());
        for (i, eval_result) in eval_results.iter_mut().enumerate() {
            // select the key for the attribute for which this expression evaluation result should
            // be assigned.
            let ColumnAccessor::Attributes(_, attrs_key) = &self.dest_columns[i] else {
                // safety: this function will only be called if we're inserting attributes, which
                // we check that the dest_column is of this ColumnAccessor variant. We also check
                // in the constructor that all dest_columns are the same variant.
                unreachable!("invalid column accessor variant")
            };

            // if the evaluation of the expression turned out to be null, we'll create
            // empty attributes from the Null scalar value.
            let mut scoped_value = eval_result
                .take()
                .unwrap_or_else(|| ScopedValue::new_scalar(ScalarValue::Null));

            // determine for which rows will be treated as an attribute "update", and which will
            // be treated as an "insert" (create new attributes)
            //
            // we make the determination by scanning all the IDs from the parent record batch and
            // checking if each one appears in the list of parent IDs of rows that already have
            // the attribute with this key.
            //
            // the goal here is to build up a list of parent_ids where all the updates come first
            // and are sorted in the same order as they appear in the original attribute record
            // batch, then all the inserts come after (this is what's expected as an argument to
            // the utility function that does attribute inserts)
            //
            let existing_key_mask = eq(&key_column, &StringArray::new_scalar(attrs_key))?;
            let update_parent_ids = filter(&parent_ids_col, &existing_key_mask)?;

            let parent_ids: PrimitiveArray<T> = create_upsert_attrs_parent_id_array(
                &mut self.id_bitmap_pool,
                &parent_id_set,
                &update_parent_ids,
            )?;

            // Attempt to coerce the AnyValue into a single column. In this case, we do this as an
            // optimization: this makes the join faster because we can take fewer columns, and it
            // also makes it so we avoid entering `decompose_any_value_upsert` upsert.
            if let ColumnarValue::Array(ref arr) = scoped_value.values
                && is_any_value_data_type(arr.data_type())
            {
                let coerced_value_col =
                    attempt_coerce_value_column_from_any_value_struct_column(arr)?;
                scoped_value.values = ColumnarValue::Array(coerced_value_col);
            }

            let aligned_values = if let ColumnarValue::Scalar(s) = scoped_value.values {
                // if it's a scalar, there's actually no alignment needed
                ColumnarValue::Scalar(s)
            } else {
                // align the row-order of the result with the row-order that they will be inserted
                // into the resulting record batch.
                //
                // the ScopedValue converted to a JoinInput below. The conversion consumes the it,
                // so extract the values array first
                let eval_result = scoped_value_to_join_input(scoped_value, otap_batch)?;
                let ColumnarValue::Array(ref result_values) = eval_result.values else {
                    unreachable!("expected ColumnarResult::Array")
                };

                let left_join_input = &JoinInput::new_with_parent_ids(
                    ColumnarValue::Scalar(ScalarValue::Null), // empty placeholder,
                    Rc::clone(&self.dest_scopes[i]),
                    Arc::new(parent_ids.clone()),
                );

                let vals_take_indices = match eval_result.data_scope.as_ref() {
                    DataScope::Attribute(result_attrs_id, _, _)
                    | DataScope::AttributesAll(result_attrs_id) => {
                        if dest_attrs_id == *result_attrs_id {
                            AttributeToSameAttributeJoin::new().rows_to_take(
                                left_join_input,
                                &eval_result,
                                otap_batch,
                            )?
                        } else {
                            AttributeToDifferentAttributeJoin::new(dest_attrs_id, *result_attrs_id)
                                .rows_to_take(left_join_input, &eval_result, otap_batch)?
                        }
                    }
                    DataScope::Record(_) | DataScope::RootParent(_) => {
                        RecordAttrsToRecordJoin::new().rows_to_take(
                            left_join_input,
                            &eval_result,
                            otap_batch,
                        )?
                    }
                    DataScope::StaticScalar => {
                        // safety: if the data scope was scalar, the result would have also been a
                        // Scalar which would have been handled above where we checked the
                        // ColumnarValue variant of the eval result's values.
                        unreachable!("unexpected array for scalar data scope")
                    }
                };

                ColumnarValue::Array(take(result_values, &vals_take_indices, None)?)
            };

            // If the expression produced an AnyValue struct and we were not already able to
            // coerce it into a single array of a single concrete type array, we split the upsert
            // for this attribute into multiple upserts for each type:
            if let ColumnarValue::Array(ref arr) = aligned_values
                && is_any_value_data_type(arr.data_type())
            {
                let type_filled_arr = fill_null_type_as_empty(arr)?;
                let per_type = decompose_any_value_upsert(
                    attrs_key,
                    &existing_key_mask,
                    &type_filled_arr,
                    &parent_ids,
                )?;
                attrs_upserts.extend(per_type);
                continue;
            }

            attrs_upserts.push(AttributeUpsert {
                attrs_key,
                existing_key_mask,
                new_values: aligned_values,
                upsert_parent_ids: parent_ids,
            })
        }

        self.id_bitmap_pool.release(parent_id_set);

        let new_attrs = upsert_attributes(&attrs_record_batch, &attrs_upserts)?;
        Ok(new_attrs)
    }

    fn assign_to_nested_attributes(
        &mut self,
        otap_batch: &OtapArrowRecords,
        attrs_record_batch: Cow<'_, RecordBatch>,
        eval_results: &mut [Option<ScopedValue>],
        dest_attrs_id: AttributesIdentifier,
    ) -> Result<RecordBatch> {
        let key_column = attrs_record_batch
            .column_by_name(consts::ATTRIBUTE_KEY)
            .ok_or_else(|| Error::ExecutionError {
                cause: "attribute record batch missing key column".into(),
            })?;
        let parent_ids_col = attrs_record_batch
            .column_by_name(consts::PARENT_ID)
            .ok_or_else(|| Error::ExecutionError {
                cause: "attribute record batch missing parent_id column".into(),
            })?;

        let mut updates = Vec::with_capacity(eval_results.len());
        let mut key_matches: HashMap<String, (BooleanArray, ArrayRef)> = HashMap::new();

        for (i, eval_result) in eval_results.iter_mut().enumerate() {
            let ColumnAccessor::NestedAttribute(_, attrs_key, path) = &self.dest_columns[i] else {
                unreachable!("invalid column accessor variant")
            };

            let (existing_key_mask, update_parent_ids) =
                if let Some((mask, parent_ids)) = key_matches.get(attrs_key) {
                    (mask.clone(), Arc::clone(parent_ids))
                } else {
                    let existing_key_mask = eq(&key_column, &StringArray::new_scalar(attrs_key))?;
                    if existing_key_mask.true_count() == 0 {
                        continue;
                    }

                    let update_parent_ids = filter(&parent_ids_col, &existing_key_mask)?;
                    _ = key_matches.insert(
                        attrs_key.clone(),
                        (existing_key_mask.clone(), Arc::clone(&update_parent_ids)),
                    );
                    (existing_key_mask, update_parent_ids)
                };

            let mut scoped_value = eval_result
                .take()
                .unwrap_or_else(|| ScopedValue::new_scalar(ScalarValue::Null));

            if let ColumnarValue::Array(ref arr) = scoped_value.values
                && is_any_value_data_type(arr.data_type())
            {
                let coerced_value_col =
                    attempt_coerce_value_column_from_any_value_struct_column(arr)?;
                scoped_value.values = ColumnarValue::Array(coerced_value_col);
            }

            let aligned_values = if let ColumnarValue::Scalar(s) = scoped_value.values {
                ColumnarValue::Scalar(s)
            } else {
                let eval_result = scoped_value_to_join_input(scoped_value, otap_batch)?;
                let ColumnarValue::Array(ref result_values) = eval_result.values else {
                    unreachable!("expected ColumnarResult::Array")
                };

                let left_join_input = &JoinInput::new_with_parent_ids(
                    ColumnarValue::Scalar(ScalarValue::Null),
                    Rc::clone(&self.dest_scopes[i]),
                    Arc::clone(&update_parent_ids),
                );

                let vals_take_indices = match eval_result.data_scope.as_ref() {
                    DataScope::Attribute(result_attrs_id, _, _)
                    | DataScope::AttributesAll(result_attrs_id) => {
                        if dest_attrs_id == *result_attrs_id {
                            AttributeToSameAttributeJoin::new().rows_to_take(
                                left_join_input,
                                &eval_result,
                                otap_batch,
                            )?
                        } else {
                            AttributeToDifferentAttributeJoin::new(dest_attrs_id, *result_attrs_id)
                                .rows_to_take(left_join_input, &eval_result, otap_batch)?
                        }
                    }
                    DataScope::Record(_) | DataScope::RootParent(_) => {
                        RecordAttrsToRecordJoin::new().rows_to_take(
                            left_join_input,
                            &eval_result,
                            otap_batch,
                        )?
                    }
                    DataScope::StaticScalar => unreachable!("unexpected array for scalar scope"),
                };

                let mut values = take(result_values, &vals_take_indices, None)?;
                if is_any_value_data_type(values.data_type()) {
                    values = attempt_coerce_value_column_from_any_value_struct_column(&values)?;
                }
                if let DataType::Dictionary(_, value_type) = values.data_type() {
                    values = cast(&values, value_type.as_ref())?;
                }
                ColumnarValue::Array(values)
            };

            updates.push(SerializedAttributeUpdate {
                existing_key_mask,
                path,
                values: aligned_values,
            });
        }

        let new_attrs = mutate_serialized_attribute_values(&attrs_record_batch, &updates)?;
        Ok(new_attrs)
    }

    /// Fills in any nulls in the root batch's ID column with newly assigned IDs.
    ///
    /// when we are setting attributes, we must ensure that the record to which the attribute is
    /// being assigned has a non-null value in its ID column so that the parent_id of the new
    /// attribute has something to point to.
    ///
    /// Note: we only do this when assigning attributes to the root log/span/metric. We don't do
    /// this for scope/resource attributes because a null in these positions means there is no
    /// scope/resource associated with the record, meaning there is nothing for which to assign the
    /// attribute.
    fn fill_root_id_column_nulls(
        &self,
        otap_batch: &mut OtapArrowRecords,
        exec_state: &mut ExecutionState,
    ) -> Result<()> {
        let root_record_batch = match otap_batch.root_record_batch() {
            Some(rb) => rb,
            None => {
                // nothing to do
                return Ok(());
            }
        };

        let next_id_tracker = match exec_state.get_extension_mut::<NextIdTracker>() {
            Some(n) => n,
            None => &mut NextIdTracker::try_new(otap_batch)?,
        };

        let new_ids = match root_record_batch.column_by_name(consts::ID) {
            Some(id_col) => {
                if id_col.null_count() == 0 {
                    // nothing to do - there are no nulls
                    return Ok(());
                }
                let id_col = id_col
                    .as_any()
                    .downcast_ref::<UInt16Array>()
                    .ok_or_else(|| Error::ExecutionError {
                        cause: format!(
                            "invalid ID column. expected u16 type, found {:?}",
                            id_col.data_type()
                        ),
                    })?;

                // assign new IDs
                let mut new_ids = id_col.values().to_vec();
                for (i, new_id) in new_ids.iter_mut().enumerate().take(id_col.len()) {
                    if id_col.is_null(i) {
                        // unfortunate error, but nothing we can really do here
                        *new_id =
                            next_id_tracker
                                .next_id()
                                .ok_or_else(|| Error::ExecutionError {
                                    cause: "ID space saturated when assigning attributes. \
                                        Please try a smaller batch size"
                                        .into(),
                                })?;
                    }
                }

                Arc::new(UInt16Array::from(new_ids))
            }
            None => {
                // missing ID column - need create a new one
                if root_record_batch.num_rows() > u16::MAX as usize {
                    // again unfortunate error, but nothing can be done
                    return Err(Error::ExecutionError {
                        cause: "ID space saturated when assigning attributes. \
                            Please try a smaller batch size"
                            .into(),
                    });
                }

                Arc::new(UInt16Array::from_iter_values(
                    0..root_record_batch.num_rows() as u16,
                ))
            }
        };

        // If we've created a new column, it won't have the metadata indicating the Id column is
        // not delta encoded. Insert the metadata here if it is needed:
        let mut batch_with_new_ids = try_upsert_column(consts::ID, new_ids, root_record_batch)?;
        let schema = batch_with_new_ids.schema_ref().as_ref();
        if get_field_metadata(schema, consts::ID, metadata::COLUMN_ENCODING).is_none() {
            let new_schema = update_field_metadata(
                schema,
                consts::ID,
                metadata::COLUMN_ENCODING,
                metadata::encodings::PLAIN,
            );
            let (_, columns, _) = batch_with_new_ids.into_parts();
            // safety: it is safe to update create a new record batch with the same previous
            // schema nd columns with just updated metadata
            batch_with_new_ids =
                RecordBatch::try_new(Arc::new(new_schema), columns).expect("can replace schema");
        }

        // replace the ID column and replace the root batch
        otap_batch.set(otap_batch.root_payload_type(), batch_with_new_ids)?;

        Ok(())
    }
}

#[async_trait(?Send)]
impl PipelineStage for AssignPipelineStage {
    async fn execute(
        &mut self,
        mut otap_batch: OtapArrowRecords,
        session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        // if we're assigning to attributes, do it as a bulk attribute upsert for best performance
        if let ColumnAccessor::Attributes(attrs_id, _) = &self.dest_columns[0] {
            if matches!(attrs_id, AttributesIdentifier::Record(_)) {
                self.fill_root_id_column_nulls(&mut otap_batch, exec_state)?;
            }

            let root_record_batch = match otap_batch.root_record_batch() {
                Some(root_rb) => root_rb,
                None => {
                    // nothing to do
                    return Ok(otap_batch);
                }
            };

            let mut eval_results = Vec::new();
            for source in &mut self.sources {
                let eval_result = source.execute_as_value(
                    &otap_batch,
                    &EvalContext::new(session_context, exec_state),
                )?;
                eval_results.push(eval_result);
            }

            let (attrs_payload_type, id_column) = match *attrs_id {
                AttributesIdentifier::Record(RecordScope::Signal) => {
                    let attrs_payload_type = match otap_batch {
                        OtapArrowRecords::Logs(_) => ArrowPayloadType::LogAttrs,
                        OtapArrowRecords::Metrics(_) => ArrowPayloadType::MetricAttrs,
                        OtapArrowRecords::Traces(_) => ArrowPayloadType::SpanAttrs,
                    };
                    let id_col = root_record_batch.column_by_name(consts::ID);
                    (attrs_payload_type, id_col)
                }
                AttributesIdentifier::Record(RecordScope::Child(child)) => {
                    return Err(Error::InvalidPipelineError {
                        cause: format!(
                            "Cannot assign attribute of child {child:?} when executing pipeline on signal"
                        ),
                        query_location: Default::default(),
                    });
                }
                AttributesIdentifier::NonRecord(payload_type) => {
                    let struct_col_name = match payload_type {
                        ArrowPayloadType::ResourceAttrs => consts::RESOURCE,
                        ArrowPayloadType::ScopeAttrs => consts::SCOPE,
                        other => {
                            return Err(Error::InvalidPipelineError {
                                cause: format!("Unsupported attributes payload type {other:?}"),
                                query_location: None,
                            });
                        }
                    };

                    // access the ID column from the nested Resource/Scope struct
                    let id_col = root_record_batch
                        .column_by_name(struct_col_name)
                        .map(|s| {
                            s.as_any().downcast_ref::<StructArray>().ok_or_else(|| {
                                Error::ExecutionError {
                                    cause: format!(
                                        "invalid struct column. found type {:?}",
                                        s.data_type()
                                    ),
                                }
                            })
                        })
                        .transpose()?
                        .and_then(|s| s.column_by_name(consts::ID));
                    (payload_type, id_col)
                }
            };

            let attrs_record_batch = match otap_batch.get(attrs_payload_type) {
                Some(attrs_batch) => Cow::Borrowed(attrs_batch),
                None => {
                    // TODO - avoid record batch clone here
                    // https://github.com/open-telemetry/otel-arrow/issues/3988
                    //
                    // add an indicator to the parent id column that it is not transport/delta encoded.
                    // the upsert_attrs function assumes that transport/delta encoding has already been
                    // removed from the parent ID.
                    let batch = EMPTY_U16_ATTRS_RECORD_BATCH.deref();
                    let schema = batch.schema_ref();
                    Cow::Owned(RecordBatch::new_empty(Arc::new(update_field_metadata(
                        schema,
                        consts::PARENT_ID,
                        metadata::COLUMN_ENCODING,
                        metadata::encodings::PLAIN,
                    ))))
                }
            };

            let new_attrs = self.assign_to_attributes::<UInt16Type>(
                &otap_batch,
                id_column.cloned(),
                attrs_record_batch,
                &mut eval_results,
                *attrs_id,
            )?;

            otap_batch.set(attrs_payload_type, new_attrs)?;
            return Ok(otap_batch);
        }

        if let ColumnAccessor::NestedAttribute(attrs_id, _, _) = &self.dest_columns[0] {
            let mut eval_results = Vec::new();
            for source in &mut self.sources {
                let eval_result = source.execute_as_value(
                    &otap_batch,
                    &EvalContext::new(session_context, exec_state),
                )?;
                eval_results.push(eval_result);
            }

            let attrs_payload_type = match *attrs_id {
                AttributesIdentifier::Record(RecordScope::Signal) => match otap_batch {
                    OtapArrowRecords::Logs(_) => ArrowPayloadType::LogAttrs,
                    OtapArrowRecords::Metrics(_) => ArrowPayloadType::MetricAttrs,
                    OtapArrowRecords::Traces(_) => ArrowPayloadType::SpanAttrs,
                },
                AttributesIdentifier::NonRecord(payload_type) => payload_type,
                AttributesIdentifier::Record(RecordScope::Child(child)) => {
                    return Err(Error::InvalidPipelineError {
                        cause: format!(
                            "Cannot assign nested attribute of child {child:?} when executing pipeline on signal"
                        ),
                        query_location: Default::default(),
                    });
                }
            };

            let Some(attrs_record_batch) = otap_batch.get(attrs_payload_type) else {
                return Ok(otap_batch);
            };

            let new_attrs = self.assign_to_nested_attributes(
                &otap_batch,
                Cow::Borrowed(attrs_record_batch),
                &mut eval_results,
                *attrs_id,
            )?;
            otap_batch.set(attrs_payload_type, new_attrs)?;
            return Ok(otap_batch);
        }

        // Assigning to the root batch.. Unlike attribute assignment this does not currently
        // support bulk assignment so we just evaluate the expressions and update the columns
        // one at a time
        for i in 0..self.sources.len() {
            let eval_ctx = EvalContext::new(session_context, exec_state);
            let eval_result = self.sources[i].execute_as_value(&otap_batch, &eval_ctx)?;
            let dest_scope = &self.dest_scopes[i];
            match &self.dest_columns[i] {
                ColumnAccessor::ColumnName(dest_col_name) => {
                    otap_batch = match eval_result {
                        // an all-null result (e.g. every `coalesce` argument was absent) has
                        // no type to check against the column, so it's assigned as null
                        Some(eval_result) if eval_result.values.data_type() == DataType::Null => {
                            self.assign_null_record_column(otap_batch, &eval_ctx, dest_col_name)
                        }
                        Some(eval_result) => self.assign_to_record(
                            otap_batch,
                            eval_result,
                            &eval_ctx,
                            dest_scope,
                            dest_col_name,
                        ),
                        None => {
                            self.assign_null_record_column(otap_batch, &eval_ctx, dest_col_name)
                        }
                    }?;
                }
                ColumnAccessor::StructCol(struct_col_name, field_name) => {
                    otap_batch = match eval_result {
                        // as above, an all-null result is assigned as null
                        Some(eval_result) if eval_result.values.data_type() == DataType::Null => {
                            self.assign_null_struct_field(otap_batch, struct_col_name, field_name)
                        }
                        Some(eval_result) => self.assign_to_struct_column(
                            otap_batch,
                            eval_result,
                            dest_scope,
                            struct_col_name,
                            field_name,
                        ),
                        None => {
                            self.assign_null_struct_field(otap_batch, struct_col_name, field_name)
                        }
                    }?;
                }
                ColumnAccessor::Attributes(_, _) => {
                    unreachable!(
                        "attributes assignment should be handled separately before this loop"
                    )
                }
                ColumnAccessor::NestedAttribute(_, _, _) => {
                    unreachable!(
                        "nested attributes assignment should be handled separately before this loop"
                    )
                }
            };
        }

        Ok(otap_batch)
    }

    /// Assigns the result of this pipeline stage's source expression to a column on the attributes
    /// record batch.
    ///
    /// This will be called to evaluate the `set` operator call in the context of a nested pipeline
    /// applied to attributes. For example:
    /// ```text
    /// logs | apply attributes { set value = "hello" }
    /// ```
    ///
    /// ## Limitations:
    ///
    /// Currently there are some limitations on the types of expressions which can be evaluated:
    ///
    /// 1. assignment destination can only be the attribute "value". Updating attribute key/type
    /// using this pipeline expression is not yet supported. This means it will not evaluate
    /// expressions such as:
    /// ```text
    /// logs | apply attributes { set key = "hello" } // not yet supported!
    /// logs | apply attributes { set type = 1 } // not yet supported!
    /// ```
    ///
    /// 2. both source/destination cannot reference specific values columns. Although attributes
    /// `RecordBatch`s may contain additional columns such as `type`, `int`, `float`, `str`, etc.
    /// it is not yet supported use these columns as the assignment destination, not is it yet
    /// supported to reference these columns in the source expression. This means it will not
    /// evaluate expressions such as:
    /// ```text
    /// logs | apply attributes { set str = "hello" } // not yet supported!
    /// logs | apply attributes { set value = int * 2 } // not yet supported!
    /// ```
    ///
    /// Effectively what this means is the only types of expressions that will be evaluated are
    /// those which reference the virtual "value" column and/or static literals.
    async fn execute_on_attributes(
        &mut self,
        attrs_record_batch: RecordBatch,
        session_context: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<RecordBatch> {
        if attrs_record_batch.num_rows() == 0 {
            // nothing to do
            return Ok(attrs_record_batch);
        }

        let input_schema = attrs_record_batch.schema_ref();

        // determine the input attribute type
        let (type_column_index, _) = input_schema
            .fields()
            .find(consts::ATTRIBUTE_TYPE)
            .ok_or_else(|| Error::ExecutionError {
                cause: PdataError::ColumnNotFound {
                    name: consts::ATTRIBUTE_TYPE.into(),
                }
                .to_string(),
            })?;
        let type_column = attrs_record_batch.column(type_column_index);
        let type_column = type_column
            .as_any()
            .downcast_ref::<UInt8Array>()
            .ok_or_else(|| Error::ExecutionError {
                cause: PdataError::ColumnDataTypeMismatch {
                    name: consts::ATTRIBUTE_TYPE.into(),
                    expect: DataType::UInt8,
                    actual: type_column.data_type().clone(),
                }
                .to_string(),
            })?;

        if type_column.null_count() != 0 {
            // even though we only look at the first non-null value to determine the input type,
            // we'll be strict here validate that there aren't any nulls
            return Err(Error::ExecutionError {
                cause: "attribute record batch type column should not contain nulls".into(),
            });
        }

        // evaluate the expression
        let mut result = self.sources[0]
            .evaluate_on_attrs_batch(
                &attrs_record_batch,
                &EvalContext::new(session_context, exec_state),
            )?
            .to_array(attrs_record_batch.num_rows())?;

        // determine the "logical" type of the result (e.g. the array type, or the values if the
        // result happens to be dictionary encoded.
        let mut result_logical_type = result.data_type().clone();
        if let DataType::Dictionary(_, v) = &result_logical_type {
            result_logical_type = v.as_ref().clone();
        }

        // prepare insert the result into the record batch by determining the column name and
        // tye result attribute type (e.g. value in "type" column) and whether to support dict
        // encoding for the result column
        let (field_name, supports_dict, result_attr_type) = match result_logical_type {
            DataType::Utf8 => (Some(consts::ATTRIBUTE_STR), true, AttributeValueType::Str),
            DataType::Int64 => (Some(consts::ATTRIBUTE_INT), true, AttributeValueType::Int),
            DataType::Float64 => (
                Some(consts::ATTRIBUTE_DOUBLE),
                false,
                AttributeValueType::Double,
            ),
            DataType::Boolean => (
                Some(consts::ATTRIBUTE_BOOL),
                false,
                AttributeValueType::Bool,
            ),
            DataType::Null => (None, false, AttributeValueType::Empty),
            other => {
                return Err(Error::NotYetSupportedError {
                    message: format!(
                        "Setting attributes of from arrow type {:?} in nested pipeline not yet supported",
                        other
                    ),
                });
            }
        };

        // possibly cast the result into a dict if the type column supports it and if it will fit
        if supports_dict {
            let needs_to_dict = match result.data_type() {
                DataType::Dictionary(k, _) => **k != DataType::UInt16,
                _ => {
                    let field_info = FieldInfo::new_from_array(&result);
                    let cardinality = estimate_cardinality(&field_info);
                    cardinality != Cardinality::GreaterThanU16
                }
            };

            if needs_to_dict {
                result = cast(
                    &result,
                    &DataType::Dictionary(
                        Box::new(DataType::UInt16),
                        Box::new(result.data_type().clone()),
                    ),
                )?
            }
        }

        // create a new record batch including the result column ...

        let field_index = field_name.and_then(|field_name| {
            attrs_record_batch
                .schema()
                .fields()
                .find(field_name)
                .map(|(i, _)| i)
        });

        let mut fields = attrs_record_batch.schema_ref().fields.to_vec();
        let mut columns = attrs_record_batch.columns().to_vec();

        // In OTAP if a column is all null, we don't include it in the batch, so this flag will
        // be used to determine whether the result column is included in the result batch
        let all_nulls = result.null_count() == attrs_record_batch.num_rows();

        if let Some(field_index) = field_index {
            if all_nulls {
                // remove the existing column
                _ = fields.remove(field_index);
                _ = columns.remove(field_index);
            } else {
                // replace the existing column
                fields[field_index] = Arc::new(
                    fields[field_index]
                        .as_ref()
                        .clone()
                        .with_data_type(result.data_type().clone()),
                );
                columns[field_index] = result;
            }
        } else {
            // insert new column
            if !all_nulls && let Some(field_name) = field_name {
                fields.push(Arc::new(Field::new(
                    field_name,
                    result.data_type().clone(),
                    true,
                )));
                columns.push(result);
            }
        }

        // replace the type column if the result may have changed the type for some row
        let type_mismatch = type_column
            .values()
            .iter()
            .any(|val| *val != result_attr_type as u8);

        if type_mismatch {
            let new_type_column = UInt8Array::from_iter_values(std::iter::repeat_n(
                result_attr_type as u8,
                attrs_record_batch.num_rows(),
            ));
            columns[type_column_index] = Arc::new(new_type_column)
        }

        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(fields)),
            columns,
        )?)
    }

    async fn execute_on_metric_data_points(
        &mut self,
        mut otap_batch: OtapArrowRecords,
        session_ctx: &SessionContext,
        _config_options: &ConfigOptions,
        _task_context: Arc<TaskContext>,
        exec_state: &mut ExecutionState,
    ) -> Result<OtapArrowRecords> {
        for data_point_type in MetricDataPointType::all() {
            let dp_payload_type = data_point_type.payload_type();
            let Some(metrics_dp_rb) = otap_batch.get(dp_payload_type) else {
                // nothing to do
                continue;
            };

            let eval_ctx =
                EvalContext::new_for_metrics_data_points(data_point_type, session_ctx, exec_state);

            // if we're assigning to attributes, do it as a bulk attribute upsert for best performance
            if let ColumnAccessor::Attributes(attrs_id, _) = &self.dest_columns[0] {
                let mut eval_results = Vec::new();
                for source in &mut self.sources {
                    let eval_result = source.execute_as_value(&otap_batch, &eval_ctx)?;
                    // If the result came from a non-record attribute (resource/scope), align
                    // it to data-point row order before the attribute upsert. The upsert join
                    // strategies only handle same-kind parent_id relationships.
                    eval_results.push(align_non_record_attrs_to_data_point(
                        eval_result,
                        metrics_dp_rb,
                        &otap_batch,
                    )?);
                }

                let attrs_payload_type = data_point_type.dp_attrs_payload_type();
                let attrs_record_batch = match otap_batch.get(attrs_payload_type) {
                    Some(dp_attrs) => Cow::Borrowed(dp_attrs),
                    None => {
                        // TODO - avoid the record batch clone here
                        // https://github.com/open-telemetry/otel-arrow/issues/3988
                        //
                        // add an indicator to the parent id column that it is not transport/delta encoded.
                        // the upsert_attrs function assumes that transport/delta encoding has already been
                        // removed from the parent ID.
                        let batch = EMPTY_U32_ATTRS_RECORD_BATCH.deref();
                        let schema = batch.schema_ref();
                        Cow::Owned(RecordBatch::new_empty(Arc::new(update_field_metadata(
                            schema,
                            consts::PARENT_ID,
                            metadata::COLUMN_ENCODING,
                            metadata::encodings::PLAIN,
                        ))))
                    }
                };

                let id_col = metrics_dp_rb.column_by_name(consts::ID);

                let new_attrs = self.assign_to_attributes::<UInt32Type>(
                    &otap_batch,
                    id_col.cloned(),
                    attrs_record_batch,
                    &mut eval_results,
                    *attrs_id,
                )?;

                otap_batch.set(attrs_payload_type, new_attrs)?;
                continue;
            }

            if let ColumnAccessor::NestedAttribute(attrs_id, _, _) = &self.dest_columns[0] {
                let mut eval_results = Vec::new();
                for source in &mut self.sources {
                    let eval_result = source.execute_as_value(&otap_batch, &eval_ctx)?;
                    eval_results.push(align_non_record_attrs_to_data_point(
                        eval_result,
                        metrics_dp_rb,
                        &otap_batch,
                    )?);
                }

                let attrs_payload_type = data_point_type.dp_attrs_payload_type();
                let Some(attrs_record_batch) = otap_batch.get(attrs_payload_type) else {
                    continue;
                };

                let new_attrs = self.assign_to_nested_attributes(
                    &otap_batch,
                    Cow::Borrowed(attrs_record_batch),
                    &mut eval_results,
                    *attrs_id,
                )?;
                otap_batch.set(attrs_payload_type, new_attrs)?;
                continue;
            }

            // Assigning to the metric data point record batch. Unlike attribute assignment, this
            // does not currently support bulk assignment, so we just evaluate the expressions and
            // update the columns one at a time.
            for i in 0..self.sources.len() {
                let eval_result = self.sources[i].execute_as_value(&otap_batch, &eval_ctx)?;
                let dest_scope = &self.dest_scopes[i];
                match &self.dest_columns[i] {
                    ColumnAccessor::ColumnName(dest_col_name) => {
                        otap_batch = match eval_result {
                            Some(eval_result)
                                if eval_result.values.data_type() == DataType::Null =>
                            {
                                self.assign_null_record_column(otap_batch, &eval_ctx, dest_col_name)
                            }
                            Some(eval_result) => self.assign_to_record(
                                otap_batch,
                                eval_result,
                                &eval_ctx,
                                dest_scope,
                                dest_col_name,
                            ),
                            None => {
                                self.assign_null_record_column(otap_batch, &eval_ctx, dest_col_name)
                            }
                        }?;
                    }

                    ColumnAccessor::StructCol(_, _) => {
                        return Err(Error::NotYetSupportedError {
                            message: "assigning metric data point columns not yet supported".into(),
                        });
                    }
                    ColumnAccessor::NestedAttribute(_, _, _) | ColumnAccessor::Attributes(_, _) => {
                        // safety: we've handled both of these in the blocks above
                        unreachable!(
                            "already handled column accessor attributes and nested attributes"
                        )
                    }
                }
            }
        }

        Ok(otap_batch)
    }

    fn supports_exec_on(&self, record_type: &RecordType) -> bool {
        matches!(
            record_type,
            RecordType::Attributes | RecordType::Signal(_) | RecordType::DataPoint(_)
        )
    }

    // Parent struct fields, scope schema URLs, and non-record attributes are shared metadata.
    fn parent_behavior(&self) -> ParentBehavior {
        let requires_reindex = self.dest_columns.iter().any(|dest| match dest {
            ColumnAccessor::ColumnName(name) => name == consts::SCHEMA_URL,
            ColumnAccessor::StructCol(struct_name, _) => {
                matches!(*struct_name, consts::RESOURCE | consts::SCOPE)
            }
            ColumnAccessor::Attributes(AttributesIdentifier::NonRecord(_), _)
            | ColumnAccessor::NestedAttribute(AttributesIdentifier::NonRecord(_), _, _) => true,
            ColumnAccessor::Attributes(AttributesIdentifier::Record(_), _)
            | ColumnAccessor::NestedAttribute(AttributesIdentifier::Record(_), _, _) => false,
        });

        if requires_reindex {
            ParentBehavior::RequiresReindex
        } else {
            ParentBehavior::Preserves
        }
    }

    fn init_state_for_conditional_branch(
        &mut self,
        otap_batch: &OtapArrowRecords,
        exec_state: &mut ExecutionState,
    ) -> Result<()> {
        // If this instance is assigning attributes to the root record batch, the procedure
        // involves filling in any nulls that may be present in the ID column. Each instance of
        // this pipeline stage may be seeing a different subset of the overall batch, but we need
        // to ensure the IDs that are assigned are not duplicated across branches. That is why we
        // add this extension.
        if let ColumnAccessor::Attributes(attrs_id, _) = &self.dest_columns[0]
            && matches!(attrs_id, AttributesIdentifier::Record(_))
            && exec_state.get_extension::<NextIdTracker>().is_none()
        {
            let next_id_tracker = NextIdTracker::try_new(otap_batch)?;
            exec_state.set_extension(next_id_tracker);
        }

        Ok(())
    }

    fn clear_state_for_conditional_branch(
        &mut self,
        exec_state: &mut ExecutionState,
    ) -> Result<()> {
        // if we've added the NextIdTracker, we'll need to remove it. Otherwise, if the
        // ExecutionState is reused between batches, it will not be reinitialized for the next
        // incoming OTAP batch
        _ = exec_state.remove_extension::<NextIdTracker>();
        Ok(())
    }
}

/// If the eval result has a non-record attribute scope (resource/scope attrs), align it to
/// data-point row order. The attribute-to-attribute join strategies in `assign_to_attributes`
/// assume both sides share a direct parent-child ID relationship, which does not hold for the
/// grandparent relationship between resource/scope attributes and data points.
fn align_non_record_attrs_to_data_point(
    eval_result: Option<ScopedValue>,
    data_points_rb: &RecordBatch,
    otap_batch: &OtapArrowRecords,
) -> Result<Option<ScopedValue>> {
    let Some(sv) = eval_result else {
        return Ok(None);
    };

    if let DataScope::Attribute(AttributesIdentifier::NonRecord(_), _, _) = &sv.scope
        && matches!(sv.values, ColumnarValue::Array(_))
    {
        return Ok(Some(align_value_to_record(
            sv,
            RecordScope::Child(ChildRecordKind::DataPoint),
            data_points_rb,
            otap_batch,
        )?));
    }

    Ok(Some(sv))
}

struct SerializedAttributeUpdate<'a> {
    existing_key_mask: BooleanArray,
    path: &'a [SerializedValuePathElement],
    values: ColumnarValue,
}

fn mutate_serialized_attribute_values(
    attrs_record_batch: &RecordBatch,
    updates: &[SerializedAttributeUpdate<'_>],
) -> Result<RecordBatch> {
    if updates.is_empty() {
        return Ok(attrs_record_batch.clone());
    }

    let Some((ser_col_index, ser_field)) = attrs_record_batch
        .schema_ref()
        .fields()
        .find(consts::ATTRIBUTE_SER)
    else {
        return Ok(attrs_record_batch.clone());
    };

    let type_col = attrs_record_batch
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .ok_or_else(|| Error::ExecutionError {
            cause: "attribute record batch missing type column".into(),
        })?
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| Error::ExecutionError {
            cause: "attribute type column must be UInt8".into(),
        })?;

    let ser_col = attrs_record_batch.column(ser_col_index);
    let ser_values = ByteArrayAccessor::try_new(ser_col).map_err(Error::from)?;
    let mut ser_builder = BinaryArrayBuilder::new(ArrayOptions {
        optional: true,
        dictionary_options: Some(DictionaryOptions::dict16()),
        ..Default::default()
    });
    let mut mutation_indices = vec![0; updates.len()];
    let mut changed_any = false;

    for row in 0..attrs_record_batch.num_rows() {
        let original = ser_values.slice_at(row);
        let row_has_updates = updates.iter().any(|update| {
            update.existing_key_mask.is_valid(row) && update.existing_key_mask.value(row)
        });

        if !row_has_updates {
            if let Some(original) = original {
                ser_builder.append_slice(original);
            } else {
                ser_builder.append_null();
            }
            continue;
        }

        let value_type = AttributeValueType::try_from(type_col.value(row)).map_err(|e| {
            Error::ExecutionError {
                cause: format!("invalid attribute type {}: {e}", type_col.value(row)),
            }
        })?;

        if matches!(
            value_type,
            AttributeValueType::Map | AttributeValueType::Slice
        ) && let Some(original) = original
        {
            let mut mutations = Vec::new();
            for (update_index, update) in updates.iter().enumerate() {
                if update.existing_key_mask.is_valid(row) && update.existing_key_mask.value(row) {
                    let mutation_value =
                        columnar_value_to_cbor(&update.values, mutation_indices[update_index])?;
                    mutation_indices[update_index] += 1;
                    mutations.push(SerializedValuePathMutation {
                        path: update.path,
                        mutation: SerializedValueMutation::Set(mutation_value),
                    });
                }
            }

            if !mutations.is_empty()
                && let Some(updated) = mutate_cbor_bytes_many(original, &mutations)?
            {
                changed_any = true;
                ser_builder.append_slice(&updated);
                continue;
            }
        } else {
            for (update_index, update) in updates.iter().enumerate() {
                if update.existing_key_mask.is_valid(row) && update.existing_key_mask.value(row) {
                    mutation_indices[update_index] += 1;
                }
            }
        };

        if let Some(original) = original {
            ser_builder.append_slice(original);
        } else {
            ser_builder.append_null();
        }
    }

    if !changed_any {
        return Ok(attrs_record_batch.clone());
    }

    let ser_array = ser_builder.finish().ok_or_else(|| Error::ExecutionError {
        cause: "serialized attribute update produced no ser column".into(),
    })?;
    let mut fields = attrs_record_batch.schema_ref().fields.to_vec();
    fields[ser_col_index] = Arc::new(
        ser_field
            .as_ref()
            .clone()
            .with_data_type(ser_array.data_type().clone()),
    );

    let mut columns = attrs_record_batch.columns().to_vec();
    columns[ser_col_index] = ser_array;

    let schema = Arc::new(
        Schema::new(fields).with_metadata(attrs_record_batch.schema_ref().metadata().clone()),
    );
    RecordBatch::try_new(schema, columns).map_err(Error::from)
}

fn columnar_value_to_cbor(
    value: &ColumnarValue,
    index: usize,
) -> Result<SerializedAttributeScalarValue> {
    match value {
        ColumnarValue::Scalar(scalar) => scalar_value_to_cbor(scalar.clone()),
        ColumnarValue::Array(array) => {
            let scalar = ScalarValue::try_from_array(array, index)?;
            scalar_value_to_cbor(scalar)
        }
    }
}

fn scalar_value_to_cbor(value: ScalarValue) -> Result<SerializedAttributeScalarValue> {
    if value.is_null() {
        return Ok(SerializedAttributeScalarValue::Null);
    }

    match value {
        ScalarValue::Boolean(Some(value)) => Ok(SerializedAttributeScalarValue::Bool(value)),
        ScalarValue::Float64(Some(value)) => Ok(SerializedAttributeScalarValue::Float(value)),
        ScalarValue::Int64(Some(value)) => Ok(SerializedAttributeScalarValue::Integer(value)),
        ScalarValue::Utf8(Some(value)) | ScalarValue::LargeUtf8(Some(value)) => {
            Ok(SerializedAttributeScalarValue::Text(value))
        }
        ScalarValue::Binary(Some(value)) | ScalarValue::LargeBinary(Some(value)) => {
            Ok(SerializedAttributeScalarValue::Bytes(value))
        }
        other => Err(Error::NotYetSupportedError {
            message: format!(
                "setting nested serialized attribute path from value type {:?} is not supported",
                other.data_type()
            ),
        }),
    }
}

/// Extension implementation used to keep track of the next max ID when the ID column
/// nulls are filled in when assigning attributes.
struct NextIdTracker {
    curr_max: Option<u16>,
}

impl NextIdTracker {
    fn try_new(otap_batch: &OtapArrowRecords) -> Result<Self> {
        Ok(Self {
            curr_max: Self::curr_max_id(otap_batch),
        })
    }

    fn curr_max_id(otap_batch: &OtapArrowRecords) -> Option<u16> {
        let root_rb = otap_batch.root_record_batch()?;
        let id_column = root_rb
            .column_by_name(consts::ID)?
            .as_any()
            .downcast_ref::<UInt16Array>()?;
        max(id_column)
    }

    fn next_id(&mut self) -> Option<u16> {
        let next_id = match self.curr_max {
            Some(max) => max.checked_add(1)?,
            None => 0,
        };
        self.curr_max = Some(next_id);
        Some(next_id)
    }
}

/// Creates a primitive array containing the `parent_id`s which is an argument to
/// `upsert_attributes`. This is supposed to contain the `parent_id` for the attributes that will
/// be created/updated, in a specific order where all the updates are followed by all the inserts.
///
///
/// # Arguments:
///
/// - `id_bitmap_pool` - mutable ID bitmap pool (for access to reusable scratch id bitmap)
/// - `all_parent_id_set` - bitmap containing all parent IDs that should contain the attribute
/// - `update_parent_ids` - array containing that already contain the attribute and hence should
///   have their attribute value updated.
///
/// This returns an error if column type which is passed is not a valid ID column.
fn create_upsert_attrs_parent_id_array<T: ArrowPrimitiveType>(
    id_bitmap_pool: &mut IdBitmapPool,
    all_parent_id_set: &IdBitmap,
    update_parent_ids: &ArrayRef,
) -> Result<PrimitiveArray<T>>
where
    u32: From<<T as ArrowPrimitiveType>::Native>,
{
    let mut update_parent_id_set = id_bitmap_pool.acquire();
    let upsert_parent_ids_values_buffer = if let Some(parent_id_col_primitive) =
        update_parent_ids.as_primitive_opt::<T>()
    {
        update_parent_id_set.populate(parent_id_col_primitive.iter().flatten().map(|i| i.into()));
        create_upsert_attrs_values_buffer_from_iter::<T, _>(
            parent_id_col_primitive.iter(),
            all_parent_id_set,
            &update_parent_id_set,
        )
    } else if let Some(parent_id_col_dict) = update_parent_ids.as_dictionary_opt::<UInt8Type>() {
        if let Some(typed_dict) = parent_id_col_dict.downcast_dict::<PrimitiveArray<T>>() {
            update_parent_id_set.populate(typed_dict.into_iter().flatten().map(|i| i.into()));
            create_upsert_attrs_values_buffer_from_iter::<T, _>(
                typed_dict.into_iter(),
                all_parent_id_set,
                &update_parent_id_set,
            )
        } else {
            return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: update_parent_ids.data_type().clone(),
            }
            .into());
        }
    } else if let Some(parent_id_col_dict) = update_parent_ids.as_dictionary_opt::<UInt16Type>() {
        if let Some(typed_dict) = parent_id_col_dict.downcast_dict::<PrimitiveArray<T>>() {
            update_parent_id_set.populate(typed_dict.into_iter().flatten().map(|i| i.into()));
            create_upsert_attrs_values_buffer_from_iter::<T, _>(
                typed_dict.into_iter(),
                all_parent_id_set,
                &update_parent_id_set,
            )
        } else {
            return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: update_parent_ids.data_type().clone(),
            }
            .into());
        }
    } else {
        // invalid type column
        return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
            data_type: update_parent_ids.data_type().clone(),
        }
        .into());
    };

    id_bitmap_pool.release(update_parent_id_set);
    Ok(PrimitiveArray::new(upsert_parent_ids_values_buffer, None))
}

/// Creates a values buffer for the `parent_id`s which is an argument to `upsert_attributes`. This
/// is supposed containing the `parent_id` for the attributes that will be created/updated, in a
/// specific order where all the updates are followed by all the inserts.
fn create_upsert_attrs_values_buffer_from_iter<
    T: ArrowPrimitiveType,
    I: ExactSizeIterator<Item = Option<T::Native>>,
>(
    update_parent_id_col: I,
    all_parent_id_set: &IdBitmap,
    update_parent_id_set: &IdBitmap,
) -> ScalarBuffer<T::Native>
where
    u32: From<T::Native>,
{
    // update_parent_id_set may hold IDs absent from all_parent_id_set (e.g. resources with no
    // logs), so the insert count is only estimated here; push instead of indexing.
    let mut upsert_attr_parent_ids = Vec::with_capacity(
        update_parent_id_col.len()
            + all_parent_id_set
                .len()
                .saturating_sub(update_parent_id_set.len()) as usize,
    );

    // insert all the IDs to upsert first, which will be those from the existing parent_id column
    upsert_attr_parent_ids.extend(update_parent_id_col.flatten());

    for id in all_parent_id_set.iter() {
        if update_parent_id_set.contains(id) {
            continue;
        }

        upsert_attr_parent_ids.push(T::Native::usize_as(id as usize));
    }

    ScalarBuffer::from(upsert_attr_parent_ids)
}

/// Decompose an AnyValue struct result into one [`AttributeUpsert`] per distinct value type.
///
/// When an expression produces an AnyValue struct (because different rows had different input
/// types, producing different output types), we cannot pass it directly to `upsert_attributes`
/// which expects a single concrete typed value. Instead we split by type discriminant:
///
/// For each value field in the struct (e.g. `str`, `int`, `double`, `empty`):
///
/// 1. Build a type-specific `existing_key_mask` by ANDing the original key mask with
///    `existing_type_col == discriminant`. This ensures the sub-upserts have non-overlapping
///    ownership of existing rows (required by `upsert_attributes`).
///
/// 2. Filter `parent_ids` to only those whose new value has this discriminant.
///
/// 3. Extract the concrete value column for this type from the struct.
///
fn decompose_any_value_upsert<'a, T: ArrowPrimitiveType>(
    attrs_key: &'a str,
    existing_key_mask: &BooleanArray,
    any_value_arr: &ArrayRef,
    parent_ids: &PrimitiveArray<T>,
) -> Result<Vec<AttributeUpsert<'a, T>>> {
    let struct_arr = any_value_arr
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| Error::ExecutionError {
            cause: "expected AnyValue result to be a StructArray".into(),
        })?;

    // Extract the new-values type discriminant (one per aligned parent_id row).
    let new_type_col = struct_arr
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .ok_or_else(|| Error::ExecutionError {
            cause: "AnyValue struct is missing the 'type' field".into(),
        })?;
    let new_types = new_type_col
        .as_any()
        .downcast_ref::<UInt8Array>()
        .ok_or_else(|| Error::ExecutionError {
            cause: "AnyValue 'type' field is not UInt8".into(),
        })?;

    let mut upserts = Vec::new();

    // Walk each value field in the struct (skip the `type` discriminant field itself).
    for (field_idx, field) in struct_arr.fields().iter().enumerate() {
        if field.name() == consts::ATTRIBUTE_TYPE {
            continue;
        }

        // Determine the discriminant for this value field.
        let discriminant: u8 = match field.name().as_str() {
            n if n == consts::ATTRIBUTE_STR => AttributeValueType::Str as u8,
            n if n == consts::ATTRIBUTE_INT => AttributeValueType::Int as u8,
            n if n == consts::ATTRIBUTE_DOUBLE => AttributeValueType::Double as u8,
            n if n == consts::ATTRIBUTE_BOOL => AttributeValueType::Bool as u8,
            n if n == consts::ATTRIBUTE_BYTES => AttributeValueType::Bytes as u8,
            n if n == consts::ATTRIBUTE_SER => {
                return Err(Error::NotYetSupportedError {
                    message: "Inserting attribute from mixed type AnyValue \
                        column for serialized type not yet supported"
                        .into(),
                });
            }
            other => {
                return Err(Error::ExecutionError {
                    cause: format!("unexpected AnyValue field name '{other}'"),
                });
            }
        };

        let new_type_match = eq(new_types, &UInt8Array::new_scalar(discriminant))?;

        // 1. Build sub-mask: existing_key_mask AND existing_type == discriminant.
        let typed_existing_key_mask = merge(
            existing_key_mask,
            &new_type_match,
            &BooleanArray::new_scalar(false),
        )?;
        let typed_existing_key_mask = typed_existing_key_mask
            .as_any()
            .downcast_ref::<BooleanArray>()
            // safety: since the inputs to "merge" that were used to create this were boolean
            // arrays, we can safely assume this will also be a boolean array
            .expect("merged mask boolean")
            .clone();

        // 2. Filter parent_ids to those whose new value has this discriminant.
        //    new_types has one entry per parent_id row.
        let filtered_parent_ids = filter(parent_ids, &new_type_match)?;

        let filtered_parent_ids = filtered_parent_ids
            .as_any()
            .downcast_ref::<PrimitiveArray<T>>()
            .ok_or_else(|| Error::ExecutionError {
                cause: format!("filtered parent_ids is not {:?}", T::DATA_TYPE),
            })?
            .clone();

        // Skip this type if there are no rows to upsert (no existing rows with this type
        // and no new values with this type).
        if typed_existing_key_mask.true_count() == 0 && filtered_parent_ids.is_empty() {
            continue;
        }

        // 3. Extract the concrete value column and filter to matching rows.
        let value_col = struct_arr.column(field_idx);
        let filtered_values = filter(value_col.as_ref(), &new_type_match)?;

        upserts.push(AttributeUpsert {
            attrs_key,
            existing_key_mask: typed_existing_key_mask,
            new_values: ColumnarValue::Array(filtered_values),
            upsert_parent_ids: filtered_parent_ids,
        });
    }

    // handle attributes or nulls (which we'll also interpret to mean empty attribute)
    let mut empty = eq(
        &new_type_col,
        &UInt8Array::new_scalar(AttributeValueType::Empty as u8),
    )?;

    if let Some(nulls) = any_value_arr.nulls() {
        empty = and_not(
            &empty,
            &BooleanArray::new(
                BooleanBuffer::new(nulls.buffer().clone(), 0, nulls.len()),
                None,
            ),
        )?;
    }

    if empty.has_true() {
        let typed_existing_key_mask =
            merge(existing_key_mask, &empty, &BooleanArray::new_scalar(false))?;
        let typed_existing_key_mask = typed_existing_key_mask
            .as_any()
            .downcast_ref::<BooleanArray>()
            // safety: since the inputs to "merge" that were used to create this were boolean
            // arrays, we can safely assume this will also be a boolean array
            .expect("merged mask boolean")
            .clone();

        let filtered_parent_ids = filter(parent_ids, &empty)?;
        let filtered_parent_ids = filtered_parent_ids
            .as_any()
            .downcast_ref::<PrimitiveArray<T>>()
            .ok_or_else(|| Error::ExecutionError {
                cause: format!("filtered parent_ids is not of type {:?}", T::DATA_TYPE),
            })?
            .clone();

        upserts.push(AttributeUpsert {
            attrs_key,
            existing_key_mask: typed_existing_key_mask,
            new_values: ColumnarValue::Scalar(ScalarValue::Null),
            upsert_parent_ids: filtered_parent_ids,
        });
    }

    Ok(upserts)
}

/// Validate that the results of the passed expression can be assigned to the destination.
/// There are multiple validations performed:
///
/// It validates that the destination exists - e.g. that it is a known column in OTAP
///
/// It also validate the types. Specifically it will check that the type could possibly be
/// assigned to the destination. Note: it does not guarantee that the expression will produce
/// a valid type for the assignment. For example, in an expression like:
/// ```text
/// severity_text = attributes["x"]
/// ```
/// This would pass validation because `attributes["x"]` could be a string, which is what the
/// destination `severity_text` expects. However, when this is evaluated we may find that
/// `attributes["x"]` is not a string in which case this would fail at runtime.
///
/// This also validates that there is not ambiguity in the assignment based on the cardinality of
/// the relationship between source and destination. Specifically, if the dest:source relationship
/// is one:many, then we cannot do the assignment because it's unclear which of the many source
/// values should be assigned to the destination row.
///
/// Here is an example of this type of invalid assignment:
/// ```text
/// logs | set resource.attributes["x"] = severity_text
/// ```
/// Because there are many logs with possibly different severities for any given resource, we
/// consider this assignment invalid.
///
fn validate_assign(
    dest_column: &ColumnAccessor,
    dest_query_location: Option<&QueryLocation>,
    source_plan: &PlannedOp,
    record_type: &RecordType,
) -> Result<()> {
    match dest_column {
        ColumnAccessor::ColumnName(col_name) => {
            // No relationship cardinality validation needs to happen for these columns which
            // are on the root record because they are not one:many with anything else in that
            // could be assigned. Validation in this case only checks the types.
            let dest_type = match record_type {
                RecordType::Signal(ctx) => {
                    root_field_type(col_name, ctx).ok_or_else(|| Error::InvalidPipelineError {
                        cause: format!(
                            "cannot assign to field '{col_name}' for signal type {ctx:?}"
                        ),
                        query_location: dest_query_location.cloned(),
                    })?
                }
                RecordType::Attributes => {
                    attribute_field_type(col_name).ok_or_else(|| Error::InvalidPipelineError {
                        cause: format!(
                            "cannot assign to '{col_name}' in attribute pipeline; \
                             only 'key' and 'value' are available"
                        ),
                        query_location: dest_query_location.cloned(),
                    })?
                }
                RecordType::DataPoint(dp_ctx) => data_point_field_type(col_name, dp_ctx)
                    .ok_or_else(|| Error::InvalidPipelineError {
                        cause: format!(
                            "cannot assign field '{col_name}' to data point type {dp_ctx:?}"
                        ),
                        query_location: dest_query_location.cloned(),
                    })?,
            };

            let source_type = &source_plan.expr_type;
            if !can_assign_type(&dest_type, source_type) {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign expression of type {source_type:?} to type {dest_type:?}"
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }
        }
        ColumnAccessor::StructCol(struct_name, field_name) => {
            if !is_valid_struct_field(struct_name, field_name) {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign to field '{field_name}' on struct column '{struct_name}'"
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }

            let dest_type = nested_struct_field_type(field_name).ok_or_else(|| {
                Error::InvalidPipelineError {
                    cause: format!("cannot assign to non-existent struct field '{field_name}'"),
                    query_location: dest_query_location.cloned(),
                }
            })?;

            let source_type = &source_plan.expr_type;
            if !can_assign_type(&dest_type, source_type) {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign expression of type {source_type:?} to type {dest_type:?}"
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }

            validate_struct_col_assign_cardinality(
                struct_name,
                dest_query_location,
                &source_plan.expr,
            )?;
        }
        ColumnAccessor::Attributes(dest_attrs_id, _)
        | ColumnAccessor::NestedAttribute(dest_attrs_id, _, _) => {
            // Data point expressions cannot write to parent (resource/scope) attributes.
            if matches!(record_type, RecordType::DataPoint(_))
                && matches!(dest_attrs_id, AttributesIdentifier::NonRecord(_))
            {
                return Err(Error::NotYetSupportedError {
                    message:
                        "assigning to resource or scope attributes from data points is not supported"
                            .into(),
                });
            }

            if !can_assign_type(&ExprLogicalType::AnyValue, &source_plan.expr_type) {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign expression of type {:?} to type AnyValue",
                        source_plan.expr_type
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }

            validate_expr_cardinality(*dest_attrs_id, dest_query_location, &source_plan.expr)?;
        }
    }

    Ok(())
}

/// Validates that the assignment of an attribute does not involve an expression where the
/// relationship between the destination and source is one-to-many.
///
/// For example, if we had an expression like `resource.attributes["x"] = event_name`, because
/// there can be many logs with different events to a single resource, it is ambiguous what the
/// actual value should be and os we consider this an invalid expression
///
/// This walks the `ScopedExpr` tree and checks the `DataScope` at each `Eval` leaf. For non-record
/// attribute destinations, record-scoped data and bitmap operations (which produce root-scoped
/// booleans) are invalid because of the one-to-many relationship.
fn validate_expr_cardinality(
    dest_attrs_id: AttributesIdentifier,
    dest_query_location: Option<&QueryLocation>,
    expr: &ScopedExpr,
) -> Result<()> {
    if matches!(dest_attrs_id, AttributesIdentifier::Record(_)) {
        // record attributes have no 1:many relations
        return Ok(());
    }

    match expr {
        ScopedExpr::Eval { scope, .. } => {
            let is_valid = match scope {
                // always valid to assign a scalar
                DataScope::StaticScalar => true,

                // we've already determined we're not assigning to a record attribute, so the
                // destination must be something that has a one:many relationship with root like
                // resource or scope
                DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_) => false,
                DataScope::Record(RecordScope::Child(_child)) => {
                    // If we end up here, it would mean we're trying to assign to something like
                    // a resource attribute or scope attribute from the value of some nested child
                    // record like a metric data point. The planner shouldn't be creating plans like
                    // this, but we'll reject it here if that's what has been passed as an argument
                    return Err(Error::InvalidPipelineError {
                        cause: "Cannot assign non-record attribute from non-signal record".into(),
                        query_location: dest_query_location.cloned(),
                    });
                }

                DataScope::Attribute(source_attrs_id, _, _)
                | DataScope::AttributesAll(source_attrs_id) => {
                    dest_attrs_id == *source_attrs_id
                        || matches!(
                            dest_attrs_id,
                            AttributesIdentifier::NonRecord(ArrowPayloadType::ScopeAttrs)
                        ) && matches!(
                            source_attrs_id,
                            AttributesIdentifier::NonRecord(ArrowPayloadType::ResourceAttrs)
                        )
                }
            };

            if !is_valid {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign data scope {scope:?} to \
                                attributes {dest_attrs_id:?}"
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }
        }
        ScopedExpr::JoinAndEval { children, .. } => {
            for child in children {
                validate_expr_cardinality(dest_attrs_id, dest_query_location, child)?;
            }
        }
        ScopedExpr::BitmapAnd(left, right) | ScopedExpr::BitmapOr(left, right) => {
            validate_expr_cardinality(dest_attrs_id, dest_query_location, left)?;
            validate_expr_cardinality(dest_attrs_id, dest_query_location, right)?;
        }
        ScopedExpr::BitmapNot(child) => {
            validate_expr_cardinality(dest_attrs_id, dest_query_location, child)?;
        }
    }

    Ok(())
}

/// Returns true if the given field is a valid assignable field on the given struct column.
///
/// `id` fields are excluded as they are internal OTAP identifiers and should not be
/// modified by users.
fn is_valid_struct_field(struct_name: &str, field_name: &str) -> bool {
    matches!(
        (struct_name, field_name),
        (consts::RESOURCE, consts::SCHEMA_URL)
            | (consts::RESOURCE, consts::DROPPED_ATTRIBUTES_COUNT)
            | (consts::SCOPE, consts::NAME)
            | (consts::SCOPE, consts::VERSION)
            | (consts::SCOPE, consts::DROPPED_ATTRIBUTES_COUNT)
    )
}

/// Returns true if the given struct field supports dictionary encoding for the given payload type.
fn nested_struct_field_supports_dict_encoding(struct_name: &str, field_name: &str) -> bool {
    matches!(
        (struct_name, field_name),
        (consts::RESOURCE, consts::SCHEMA_URL)
            | (consts::SCOPE, consts::NAME)
            | (consts::SCOPE, consts::VERSION)
    )
}

/// Validates that assigning to a struct column field does not involve a 1:many relationship.
///
/// The hierarchy is RESOURCE (highest) > SCOPE > LOG/SPAN/METRIC (lowest).
/// Source data from a lower level cannot be assigned to a higher-level struct field because
/// one resource/scope row maps to many log rows, making the value ambiguous.
fn validate_struct_col_assign_cardinality(
    dest_struct_name: &str,
    dest_query_location: Option<&QueryLocation>,
    source_plan: &ScopedExpr,
) -> Result<()> {
    match source_plan {
        ScopedExpr::Eval { scope, .. } => {
            let is_valid = match scope {
                DataScope::StaticScalar => true,
                // root (log/span/metric level) is always lower than resource or scope
                DataScope::Record(RecordScope::Signal) => false,
                DataScope::Record(RecordScope::Child(_child)) => {
                    // If we end up here, it would mean we're trying to assign to something like
                    // a resource or scope field from the value of some nested child record like
                    // a metric data point. The planner shouldn't be creating plans like this, but
                    // we'll reject it here if that's what has been passed as an argument
                    return Err(Error::InvalidPipelineError {
                        cause: "Cannot assign struct column from non-signal record".into(),
                        query_location: dest_query_location.cloned(),
                    });
                }
                DataScope::RootParent(source_parent) => match dest_struct_name {
                    consts::RESOURCE => {
                        matches!(source_parent, RootParentStruct::Resource)
                    }
                    consts::SCOPE => matches!(
                        source_parent,
                        RootParentStruct::Resource | RootParentStruct::Scope
                    ),
                    _ => false,
                },
                DataScope::Attribute(source_attrs_id, _, _)
                | DataScope::AttributesAll(source_attrs_id) => match dest_struct_name {
                    consts::RESOURCE => matches!(
                        source_attrs_id,
                        AttributesIdentifier::NonRecord(ArrowPayloadType::ResourceAttrs)
                    ),
                    consts::SCOPE => matches!(
                        source_attrs_id,
                        AttributesIdentifier::NonRecord(ArrowPayloadType::ResourceAttrs)
                            | AttributesIdentifier::NonRecord(ArrowPayloadType::ScopeAttrs)
                    ),
                    _ => false,
                },
            };

            if !is_valid {
                return Err(Error::InvalidPipelineError {
                    cause: format!(
                        "cannot assign data scope {scope:?} to \
                        struct column {dest_struct_name}"
                    ),
                    query_location: dest_query_location.cloned(),
                });
            }
        }
        ScopedExpr::BitmapAnd(left, right) | ScopedExpr::BitmapOr(left, right) => {
            validate_struct_col_assign_cardinality(
                dest_struct_name,
                dest_query_location,
                left.as_ref(),
            )?;
            validate_struct_col_assign_cardinality(
                dest_struct_name,
                dest_query_location,
                right.as_ref(),
            )?;
        }
        ScopedExpr::BitmapNot(inverted) => {
            validate_struct_col_assign_cardinality(dest_struct_name, dest_query_location, inverted)?
        }
        ScopedExpr::JoinAndEval { children, .. } => {
            for child in children {
                validate_struct_col_assign_cardinality(
                    dest_struct_name,
                    dest_query_location,
                    child,
                )?;
            }
        }
    }

    Ok(())
}

/// Determine if the source type can be assigned to the destination.
///
/// See comments on [`validate_assign`] for more details about what types are considered compatible
fn can_assign_type(dest_type: &ExprLogicalType, source_type: &ExprLogicalType) -> bool {
    if dest_type == source_type {
        return true;
    }

    // scalar int type can be converted to any integer type
    if dest_type.is_integer() && source_type == &ExprLogicalType::AnyInt {
        return true;
    }

    match dest_type {
        ExprLogicalType::Boolean
        | ExprLogicalType::String
        | ExprLogicalType::Int64
        | ExprLogicalType::Float64 => source_type == &ExprLogicalType::AnyValue,

        ExprLogicalType::AnyValue => matches!(
            source_type,
            ExprLogicalType::Boolean
                | ExprLogicalType::String
                | ExprLogicalType::Int64
                | ExprLogicalType::Float64
                | ExprLogicalType::AnyValueNumeric
                | ExprLogicalType::AnyInt
        ),

        // TODO - handle other cases as we support a greater variety of destinations
        _ => false,
    }
}

/// Convert result of expression evaluation into an arrow array with the appropriate dict encoding
/// for the destination column.
fn eval_result_to_array(
    expr_eval_result: &ColumnarValue,
    accept_dict_encoding: bool,
    dest_num_rows: usize,
) -> Result<ArrayRef> {
    match expr_eval_result {
        ColumnarValue::Scalar(scalar_val) => {
            if accept_dict_encoding {
                // create a dictionary with a single value, and all keys selecting this value
                let dict_values = scalar_val.to_array()?;
                let dict_keys = UInt8Array::from_iter_values(std::iter::repeat_n(0, dest_num_rows));
                Ok(Arc::new(DictionaryArray::new(dict_keys, dict_values)))
            } else {
                Ok(scalar_val.to_array_of_size(dest_num_rows)?)
            }
        }
        ColumnarValue::Array(array_vals) => {
            if accept_dict_encoding {
                // here we're going to try to select the smallest dictionary key that could contain
                // all the unique values
                match array_vals.data_type() {
                    DataType::Dictionary(k, v) => match k.as_ref() {
                        DataType::UInt8 => {
                            // already smallest dict size
                            Ok(Arc::clone(array_vals))
                        }
                        DataType::UInt16 => {
                            // check if we can use a smaller dictionary key
                            let values_as_dict = array_vals
                                .as_any()
                                .downcast_ref::<DictionaryArray<UInt16Type>>()
                                .expect("can downcast to dict");
                            if values_as_dict.values().len() <= 256 {
                                // values can fit in a smaller dict
                                Ok(cast(
                                    &array_vals,
                                    &DataType::Dictionary(
                                        Box::new(DataType::UInt8),
                                        Box::new(v.as_ref().clone()),
                                    ),
                                )?)
                            } else {
                                // values already a dict, but won't fit in a smaller dict
                                Ok(Arc::clone(array_vals))
                            }
                        }
                        other_key_type => Err(Error::ExecutionError {
                            cause: format!(
                                "invalid dictionary key in evaluation result {other_key_type:?}"
                            ),
                        }),
                    },
                    _ => {
                        // array is not dictionary encoded -- determine if we should convert it
                        let field_info = FieldInfo::new_from_array(array_vals);
                        let cardinality = estimate_cardinality(&field_info);
                        let key_type = match cardinality {
                            Cardinality::WithinU8 => Some(DataType::UInt8),
                            Cardinality::WithinU16 => Some(DataType::UInt16),
                            _ => None,
                        };

                        if let Some(key_type) = key_type {
                            // convert to smallest dictionary key allowed by cardinality
                            Ok(cast(
                                &array_vals,
                                &DataType::Dictionary(
                                    Box::new(key_type),
                                    Box::new(array_vals.data_type().clone()),
                                ),
                            )?)
                        } else {
                            Ok(Arc::clone(array_vals))
                        }
                    }
                }
            } else {
                // TODO - eventually we may have to remove the dictionary encoding here.
                // however currently the only destinations we support all either support dict
                // encoding, or it's not possible to produce an expression for the column that
                // results in dictionary encoding. If eventually we support int type coercion,
                // we'll need to remove dict encoding here for expressions like:
                // dropped_attributes_count = attributes["x"] // e.g. uint32 <- dict<u16, int64>

                Ok(Arc::clone(array_vals))
            }
        }
    }
}

/// Coerce an array's dictionary encoding to match the rules for AnyValue value fields.
///
/// - `Utf8` and `Int64`: dictionary encoding is allowed but must use a `UInt16` key.
///   If the key type is smaller (e.g. `UInt8`), the array is cast to `Dictionary(UInt16, _)`.
/// - All other types: dictionary encoding is not allowed. Dict-encoded arrays are cast to
///   their plain value type.
/// - Non-dict arrays are returned as-is.
fn coerce_to_any_value_struct_column(values: ArrayRef) -> Result<ArrayRef> {
    match values.data_type() {
        DataType::Dictionary(key_type, value_type) => {
            let allows_dict = matches!(value_type.as_ref(), DataType::Utf8 | DataType::Int64);
            if allows_dict {
                // Dict is allowed but must use u16 key
                if key_type.as_ref() != &DataType::UInt16 {
                    let target =
                        DataType::Dictionary(Box::new(DataType::UInt16), value_type.clone());
                    Ok(cast(&values, &target)?)
                } else {
                    Ok(values)
                }
            } else {
                // Dict not allowed for this value type -- downcast to plain
                Ok(cast(&values, value_type.as_ref())?)
            }
        }
        _ => Ok(values), // not dict-encoded, use as-is
    }
}

/// Inserts the column into the record batch if the column does not exist, otherwise replaces the
/// existing column with the new one.
///
/// Note that if the column exists, and is not nullable, but the new column contains nulls, this
/// will return an error
fn try_upsert_column(
    column_name: &str,
    new_column: ArrayRef,
    record_batch: &RecordBatch,
) -> Result<RecordBatch> {
    let (fields, columns) = try_upsert_array_in_columns(
        column_name,
        new_column,
        record_batch.schema().fields(),
        record_batch.columns().to_vec(),
    )?;

    Ok(RecordBatch::try_new(
        Arc::new(Schema::new(fields)),
        columns,
    )?)
}

fn try_upsert_struct_col(
    struct_column_name: &str,
    field_name: &str,
    new_column: ArrayRef,
    record_batch: &RecordBatch,
) -> Result<RecordBatch> {
    let rb_schema = record_batch.schema_ref();
    let rb_fields = rb_schema.fields();
    let maybe_found_column = rb_fields.find(struct_column_name);
    let new_struct_col = if let Some((rb_col_index, current_field)) = maybe_found_column {
        // upsert the column on the existing struct field
        let struct_col = record_batch.column(rb_col_index);
        let (new_struct_fields, new_struct_columns) =
            if let DataType::Struct(struct_fields) = current_field.data_type() {
                try_upsert_array_in_columns(
                    field_name,
                    new_column,
                    struct_fields,
                    struct_col.as_struct().columns().to_vec(),
                )?
            } else {
                return Err(Error::ExecutionError {
                    cause: format!(
                        "expected struct column '{struct_column_name}' to have DataType::Struct, \
                        found {:?}",
                        current_field.data_type()
                    ),
                });
            };

        StructArray::new(
            new_struct_fields,
            new_struct_columns,
            struct_col.nulls().cloned(),
        )
    } else {
        // struct column doesn't exist yet - create it with just this one field
        let new_field = Arc::new(Field::new(field_name, new_column.data_type().clone(), true));
        StructArray::new(Fields::from(vec![new_field]), vec![new_column], None)
    };

    try_upsert_column(struct_column_name, Arc::new(new_struct_col), record_batch)
}

fn try_upsert_array_in_columns(
    column_name: &str,
    new_column: ArrayRef,
    fields: &Fields,
    mut columns: Vec<ArrayRef>,
) -> Result<(Fields, Vec<ArrayRef>)> {
    let maybe_found_column = fields.find(column_name);
    let mut fields = fields.to_vec();
    if let Some((target_col_index, current_field)) = maybe_found_column {
        // check that we're not assigning a column with nulls to a non-nullable column
        if !current_field.is_nullable() && new_column.null_count() != 0 {
            return Err(Error::ExecutionError {
                cause: format!("cannot assign null result to non-nullable column {column_name}"),
            });
        }

        // replace field if the datatype has changed. Note, we wont have changed the logical
        // type of the field, but the dictionary encoding may be what has changed
        let needs_field_update = fields[target_col_index].data_type() != new_column.data_type();
        if needs_field_update {
            fields
                .iter_mut()
                .enumerate()
                .for_each(|(curr_index, field)| {
                    if target_col_index == curr_index {
                        let new_field = field
                            .as_ref()
                            .clone()
                            .with_data_type(new_column.data_type().clone());
                        *field = Arc::new(new_field)
                    }
                });
        }

        // replace column
        columns
            .iter_mut()
            .enumerate()
            .for_each(|(curr_index, col)| {
                if target_col_index == curr_index {
                    *col = Arc::clone(&new_column)
                }
            });
    } else {
        // just insert the new column at the end
        fields.push(Arc::new(Field::new(
            column_name,
            new_column.data_type().clone(),
            // Note: here we're assuming that since the column was missing that it was an
            // optional column which means that it is nullable
            true,
        )));
        columns.push(new_column)
    }

    Ok((fields.into(), columns))
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use arrow::{
        array::{Array, StringArray, StructArray, UInt8Array, UInt16Array},
        compute::{
            filter_record_batch,
            kernels::{cast, cmp::eq},
        },
        datatypes::DataType,
    };
    use otel_arrow_contrib_data_engine_kql_parser::{KqlParser, Parser};
    use otel_arrow_dfe_engine::pdata_context::NodeBindings;
    use otel_arrow_dfe_pdata::{
        OtapArrowRecords,
        otap::Logs,
        otlp::attributes::AttributeValueType,
        proto::{
            OtlpProtoMessage,
            opentelemetry::{
                arrow::v1::ArrowPayloadType,
                common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value},
                logs::v1::{LogRecord, LogsData, ResourceLogs, ScopeLogs},
                metrics::v1::Metric,
                resource::v1::Resource,
                trace::v1::Span,
            },
        },
        schema::{consts, is_parent_id_plain_encoded},
        testing::round_trip::{
            otap_to_otlp, otlp_to_otap, to_logs_data, to_metrics_data, to_traces_data,
        },
    };
    use otel_arrow_dfe_query_engine_languages::{opl::parser::OplParser, ottl::OttlParser};

    use crate::{
        parser::default_parser_options,
        pipeline::{
            Pipeline, SignalContext, SignalKind,
            planner::{PipelinePlanner, RecordType},
            test::exec_logs_pipeline,
        },
    };

    #[tokio::test]
    async fn test_assign_result_of_binary_involving_scalar_scalar_eval_to_attr() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);
        let result = exec_logs_pipeline::<OplParser>(
            "logs | extend attributes[\"x\"] = (is Log) == true",
            logs_data,
        )
        .await;

        assert_eq!(
            result.resource_logs[0].scope_logs[0].log_records,
            &[
                LogRecord::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                    .finish(),
                LogRecord::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                    .finish(),
            ]
        );
    }

    async fn test_insert_root_column_from_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);
        let result =
            exec_logs_pipeline::<P>("logs | extend severity_text = \"ERROR\"", logs_data).await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.severity_text, "ERROR");
        }
    }

    #[tokio::test]
    async fn test_insert_root_column_from_scalar_opl_parser() {
        test_insert_root_column_from_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_root_column_from_scalar_kql_parser() {
        test_insert_root_column_from_scalar::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_insert_root_column_from_scalar_ottl_parser() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);
        let query = "set(severity_text, \"ERROR\")";
        let result = exec_logs_pipeline::<OttlParser>(query, logs_data).await;
        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.severity_text, "ERROR");
        }
    }

    #[tokio::test]
    async fn test_insert_field_from_scalar_ottl_parser() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);
        let query = r#"set(log.severity_text, "ERROR")"#;
        let result = exec_logs_pipeline::<OttlParser>(query, logs_data).await;
        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.severity_text, "ERROR");
        }
    }

    async fn test_set_multiple_root_columns<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().event_name("evant happen").finish(),
        ]);
        let result = exec_logs_pipeline::<P>(
            "logs | extend severity_text = \"ERROR\", event_name = \"ERROR happen\"",
            logs_data,
        )
        .await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.event_name, "ERROR happen");
            assert_eq!(logs_record.severity_text, "ERROR");
        }
    }

    #[tokio::test]
    async fn test_set_multiple_root_columns_opl_parser() {
        test_set_multiple_root_columns::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_multiple_root_columns_kql_parser() {
        test_set_multiple_root_columns::<KqlParser>().await
    }

    async fn test_upsert_root_column_from_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().finish(),
        ]);
        let result =
            exec_logs_pipeline::<P>("logs | extend severity_text = \"ERROR\"", logs_data).await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.severity_text, "ERROR");
        }
    }

    #[tokio::test]
    async fn test_upsert_root_column_from_scalar_opl_parser() {
        test_upsert_root_column_from_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upsert_root_column_from_scalar_kql_parser() {
        test_upsert_root_column_from_scalar::<KqlParser>().await
    }

    async fn test_insert_root_column_from_int_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);
        let result = exec_logs_pipeline::<P>("logs | extend severity_number = 1", logs_data).await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 2);
        for logs_record in logs_records {
            assert_eq!(logs_record.severity_number, 1);
        }
    }

    #[tokio::test]
    async fn test_insert_root_column_from_int_scalar_opl_parser() {
        test_insert_root_column_from_int_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_root_column_from_int_scalar_kql_parser() {
        test_insert_root_column_from_int_scalar::<KqlParser>().await
    }

    async fn test_insert_root_column_from_other_column<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("DEBUG").finish(),
        ]);

        let result =
            exec_logs_pipeline::<P>("logs | extend event_name = severity_text", logs_data).await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();

        assert_eq!(logs_records.len(), 2);
        assert_eq!(logs_records[0].event_name, "INFO");
        assert_eq!(logs_records[1].event_name, "DEBUG");
    }

    #[tokio::test]
    async fn test_insert_root_column_from_other_column_opl_parser() {
        test_insert_root_column_from_other_column::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_root_column_from_other_column_kql_parser() {
        test_insert_root_column_from_other_column::<KqlParser>().await
    }

    async fn test_upsert_root_column_from_other_column<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .severity_text("INFO")
                .event_name("event1")
                .finish(),
            LogRecord::build().severity_text("DEBUG").finish(),
        ]);

        let result =
            exec_logs_pipeline::<P>("logs | extend event_name = severity_text", logs_data).await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();

        assert_eq!(logs_records.len(), 2);
        assert_eq!(logs_records[0].event_name, "INFO");
        assert_eq!(logs_records[1].event_name, "DEBUG");
    }

    #[tokio::test]
    async fn test_upsert_root_column_from_other_column_opl_parser() {
        test_upsert_root_column_from_other_column::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upsert_root_column_from_other_column_kql_parser() {
        test_upsert_root_column_from_other_column::<KqlParser>().await
    }

    async fn test_set_root_column_from_attribute<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("event", AnyValue::new_string("hello"))])
                .finish(),
            // no event attribute, result should be ""..
            LogRecord::build().finish(),
            LogRecord::build().event_name("replaceme").finish(),
            LogRecord::build()
                .event_name("replaceme")
                .attributes(vec![KeyValue::new("event", AnyValue::new_string("world"))])
                .finish(),
        ]);

        let result = exec_logs_pipeline::<P>(
            "logs | extend event_name = attributes[\"event\"]",
            logs_data,
        )
        .await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();

        assert_eq!(logs_records.len(), 4);
        assert_eq!(logs_records[0].event_name, "hello");
        assert_eq!(logs_records[1].event_name, "");
        assert_eq!(logs_records[2].event_name, "");
        assert_eq!(logs_records[3].event_name, "world");
    }

    #[tokio::test]
    async fn test_set_root_column_from_attribute_opl_parser() {
        test_set_root_column_from_attribute::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_from_attribute_kql_parser() {
        test_set_root_column_from_attribute::<KqlParser>().await
    }

    async fn test_set_root_column_from_arithmetic_expression<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .severity_number(2)
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(1))])
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build().event_name("replaceme").finish(),
            LogRecord::build()
                .severity_number(3)
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(2))])
                .finish(),
        ]);

        // kind of a weird expression in practice, but this is just checking if the expr evaluates
        let result = exec_logs_pipeline::<P>(
            "logs | extend severity_number = 5 + severity_number * 10",
            logs_data,
        )
        .await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();

        assert_eq!(logs_records.len(), 4);
        assert_eq!(logs_records[0].severity_number, 25);
        assert_eq!(logs_records[1].severity_number, 0);
        assert_eq!(logs_records[2].severity_number, 0);
        assert_eq!(logs_records[3].severity_number, 35);
    }

    #[tokio::test]
    async fn test_set_root_column_from_arithmetic_expression_opl_parser() {
        test_set_root_column_from_arithmetic_expression::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_from_arithmetic_expression_kql_parser() {
        test_set_root_column_from_arithmetic_expression::<KqlParser>().await
    }

    async fn test_set_root_column_from_non_root_attribute<P: Parser>() {
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::build().finish(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("attr1", AnyValue::new_string("a"))])
                        .finish(),
                    vec![LogRecord::build().finish()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("attr1", AnyValue::new_string("b"))])
                        .finish(),
                    vec![LogRecord::build().finish()],
                ),
            ],
        )]);

        let result = exec_logs_pipeline::<P>(
            "logs | extend event_name = instrumentation_scope.attributes[\"attr1\"]",
            logs_data,
        )
        .await;

        let logs_records = result.resource_logs[0].scope_logs[0].log_records.clone();
        assert_eq!(logs_records.len(), 1);
        assert_eq!(logs_records[0].event_name, "a");
        let logs_records = result.resource_logs[0].scope_logs[1].log_records.clone();
        assert_eq!(logs_records.len(), 1);
        assert_eq!(logs_records[0].event_name, "b");
    }

    #[tokio::test]
    async fn test_set_root_column_from_non_root_attribute_opl_parser() {
        test_set_root_column_from_non_root_attribute::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_from_non_root_attribute_kql_parser() {
        test_set_root_column_from_non_root_attribute::<KqlParser>().await
    }

    async fn test_set_root_column_rejects_invalid_type_during_planning<P: Parser>() {
        let pipeline = P::parse("logs | extend event_name = 1").unwrap().pipeline;
        let session_ctx = Pipeline::create_session_context();
        let otap_batch = OtapArrowRecords::Logs(Logs::default());
        let node_bindings = NodeBindings::default();
        let planner = PipelinePlanner::new(
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
            &node_bindings,
        );
        let result = planner.plan_stages(&pipeline, &session_ctx, &otap_batch);
        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("cannot assign expression of type AnyInt to type String"),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        };
    }

    #[tokio::test]
    async fn test_set_root_column_rejects_invalid_type_during_planning_opl_parser() {
        test_set_root_column_rejects_invalid_type_during_planning::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_rejects_invalid_type_during_planning_kql_parser() {
        test_set_root_column_rejects_invalid_type_during_planning::<KqlParser>().await
    }

    async fn test_set_root_column_rejects_invalid_column_during_planning<P: Parser>() {
        let pipeline = P::parse("logs | extend bad_column = 1").unwrap().pipeline;
        let session_ctx = Pipeline::create_session_context();
        let otap_batch = OtapArrowRecords::Logs(Logs::default());
        let node_bindings = NodeBindings::default();
        let planner = PipelinePlanner::new(
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
            &node_bindings,
        );
        let result = planner.plan_stages(&pipeline, &session_ctx, &otap_batch);
        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("cannot assign to field 'bad_column' for signal type"),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        };
    }

    #[tokio::test]
    async fn test_set_root_column_rejects_invalid_column_during_planning_opl_parser() {
        test_set_root_column_rejects_invalid_column_during_planning::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_rejects_invalid_column_during_planning_kql_parser() {
        test_set_root_column_rejects_invalid_column_during_planning::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_set_root_column_rejects_nested_selector() {
        let pipeline = OplParser::parse("logs | extend severity_text.foo = \"x\"")
            .unwrap()
            .pipeline;
        let session_ctx = Pipeline::create_session_context();
        let otap_batch = OtapArrowRecords::Logs(Logs::default());
        let node_bindings = NodeBindings::default();
        let planner = PipelinePlanner::new(
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
            &node_bindings,
        );
        let result = planner.plan_stages(&pipeline, &session_ctx, &otap_batch);
        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("unsupported nested selector on column severity_text"),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        };
    }

    #[tokio::test]
    async fn test_set_struct_field_rejects_nested_selector() {
        let pipeline = OplParser::parse("logs | extend resource.schema_url.bar = \"x\"")
            .unwrap()
            .pipeline;
        let session_ctx = Pipeline::create_session_context();
        let otap_batch = OtapArrowRecords::Logs(Logs::default());
        let node_bindings = NodeBindings::default();
        let planner = PipelinePlanner::new(
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
            &node_bindings,
        );
        let result = planner.plan_stages(&pipeline, &session_ctx, &otap_batch);
        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains(
                        "unsupported nested selector on struct field resource.schema_url"
                    ),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        };
    }

    async fn test_set_root_invalid_expr_result_type_rejected_at_runtime<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_int(1))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_int(1))])
                .finish(),
        ]);

        let pipeline_expr = P::parse("logs | extend event_name = attributes[\"attr\"]")
            .unwrap()
            .pipeline;
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await;

        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains(
                        "Pipeline execution error: cannot assign expression result of type Dictionary(UInt16, Int64) to column expecting type Utf8"
                    ),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        }
    }

    #[tokio::test]
    async fn test_set_root_invalid_expr_result_type_rejected_at_runtime_opl_parser() {
        test_set_root_invalid_expr_result_type_rejected_at_runtime::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_root_invalid_expr_result_type_rejected_at_runtime_kql_parser() {
        test_set_root_invalid_expr_result_type_rejected_at_runtime::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_assign_empty_batch() {
        let pipeline_expr = OplParser::parse("logs | set severity_number = 1")
            .unwrap()
            .pipeline;
        let input = OtapArrowRecords::Logs(Logs::default());
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();
        assert_eq!(result, input)
    }

    #[tokio::test]
    async fn test_attribute_to_empty_batch() {
        let pipeline_expr = OplParser::parse("logs | set attributes[\"x\"] = 1")
            .unwrap()
            .pipeline;
        let input = OtapArrowRecords::Logs(Logs::default());
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();
        assert_eq!(result, input)
    }

    #[tokio::test]
    async fn test_assign_scalar_to_dict_column_produces_correct_type() {
        let logs_data = to_logs_data(vec![LogRecord::build().finish()]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let pipeline_expr = OplParser::parse("logs | extend event_name = \"event\"")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::EVENT_NAME).unwrap().data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_assign_scalar_to_non_dict_column_produces_correct_type() {
        let logs_data = to_logs_data(vec![LogRecord::build().finish()]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let pipeline_expr = OplParser::parse("logs | extend dropped_attributes_count = 1")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::DROPPED_ATTRIBUTES_COUNT)
                .unwrap()
                .data_type(),
            &DataType::UInt32
        )
    }

    #[tokio::test]
    async fn test_assign_dict_u8_to_dict_column_produces_correct_type() {
        let logs_data = to_logs_data(vec![LogRecord::build().event_name("hello").finish()]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // double check the input column has the expected type
        let logs = otap_batch.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::EVENT_NAME).unwrap().data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        );
        let pipeline_expr = OplParser::parse("logs | extend severity_text = event_name")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::SEVERITY_TEXT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_assign_dict_u16_to_dict_column_reduces_to_dict_u8_when_possible() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr1", AnyValue::new_string("hello"))])
                .finish(),
        ]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // double check the input column has the expected type
        let logs = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::ATTRIBUTE_STR)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
        );
        let pipeline_expr = OplParser::parse("logs | extend severity_text = attributes[\"attr1\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::SEVERITY_TEXT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_assign_dict_u16_to_dict_column_keeps_dict_u16_when_reduction_not_possible() {
        let mut log_records = vec![];
        for i in 0..300 {
            log_records.push(
                LogRecord::build()
                    .attributes(vec![KeyValue::new(
                        "attr1",
                        AnyValue::new_string(format!("{i}")),
                    )])
                    .finish(),
            )
        }

        let logs_data = to_logs_data(log_records);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // double check the input column has the expected type
        let log_attrs = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(
            log_attrs
                .column_by_name(consts::ATTRIBUTE_STR)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
        );
        let pipeline_expr = OplParser::parse("logs | extend severity_text = attributes[\"attr1\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::SEVERITY_TEXT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_assign_non_dict_to_dict_casts_to_dict_u8_when_possible() {
        let mut log_records = vec![];
        for i in 0..128 {
            log_records.push(
                LogRecord::build()
                    .attributes(vec![KeyValue::new(
                        "attr1",
                        AnyValue::new_string(format!("{i}")),
                    )])
                    .finish(),
            )
        }

        let logs_data = to_logs_data(log_records);
        let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // double check the input column has the expected type
        let log_attrs = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();
        let str_val = log_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap();
        let log_attrs = super::try_upsert_column(
            consts::ATTRIBUTE_STR,
            cast(&str_val, &DataType::Utf8).unwrap(),
            log_attrs,
        )
        .unwrap();
        otap_batch
            .set(ArrowPayloadType::LogAttrs, log_attrs)
            .unwrap();

        let pipeline_expr = OplParser::parse("logs | extend severity_text = attributes[\"attr1\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::SEVERITY_TEXT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_assign_non_dict_to_dict_casts_to_dict_u16_when_possible() {
        let mut log_records = vec![];
        for i in 0..300 {
            log_records.push(
                LogRecord::build()
                    .attributes(vec![KeyValue::new(
                        "attr1",
                        AnyValue::new_string(format!("{i}")),
                    )])
                    .finish(),
            )
        }

        let logs_data = to_logs_data(log_records);
        let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        // double check the input column has the expected type
        let log_attrs = otap_batch.get(ArrowPayloadType::LogAttrs).unwrap();
        let str_val = log_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap();
        let log_attrs = super::try_upsert_column(
            consts::ATTRIBUTE_STR,
            cast(&str_val, &DataType::Utf8).unwrap(),
            log_attrs,
        )
        .unwrap();
        otap_batch
            .set(ArrowPayloadType::LogAttrs, log_attrs)
            .unwrap();

        let pipeline_expr = OplParser::parse("logs | extend severity_text = attributes[\"attr1\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert_eq!(
            logs.column_by_name(consts::SEVERITY_TEXT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
        )
    }

    #[tokio::test]
    async fn test_insert_root_column_handles_null_coercion_by_removing_column() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("DEBUG").finish(),
        ]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let pipeline_expr = OplParser::parse("logs | set severity_text = attributes[\"x\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();

        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert!(
            logs.column_by_name(consts::SEVERITY_TEXT).is_none(),
            "expected severity_text column to have been removed"
        )
    }

    #[tokio::test]
    async fn test_assign_logs_body_when_source_is_non_any_value_col() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("INFO").finish(),
            LogRecord::build().severity_text("DEBUG").finish(),
        ]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let pipeline_expr = OplParser::parse("logs | set body = severity_text")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap_batch).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![
            LogRecord::build()
                .body(AnyValue::new_string("INFO"))
                .severity_text("INFO")
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("DEBUG"))
                .severity_text("DEBUG")
                .finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_logs_body_when_source_is_single_type_of_anyvalue() {
        // test all scalar types
        let sources = [
            AnyValue::new_int(5),
            AnyValue::new_string("hello"),
            AnyValue::new_bytes(b"world"),
            AnyValue::new_double(5.14),
            AnyValue::new_bool(true),
            AnyValue { value: None },
        ];

        let query = "logs | extend body = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        for input_any_val in sources {
            let logs_data = to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("x", input_any_val.clone())])
                    .finish(),
            ]);

            let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
            let result = pipeline.execute(input).await.unwrap();

            // assert we've inserted a struct column with all the correct args
            let logs_rb = result.get(ArrowPayloadType::Logs).unwrap();
            let logs_body = logs_rb.column_by_name(consts::BODY).unwrap();
            let DataType::Struct(struct_fields) = logs_body.data_type() else {
                panic!(
                    "invalid data type for logs body {:?}",
                    logs_body.data_type()
                )
            };
            if input_any_val.value.is_some() {
                assert_eq!(struct_fields.len(), 2); // type & val
            } else {
                assert_eq!(struct_fields.len(), 1); // just type - empty values  = no column
            }

            let expected = vec![
                LogRecord::build()
                    .body(input_any_val.clone())
                    .attributes(vec![KeyValue::new("x", input_any_val.clone())])
                    .finish(),
            ];
            let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
                panic!("invalid signal type");
            };

            assert_eq!(
                &result_logs_data.resource_logs[0].scope_logs[0].log_records,
                &expected,
            );
        }
    }

    #[tokio::test]
    async fn test_assign_logs_body_when_source_is_anyval_with_mixed_types() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_double(5.14))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue { value: None })])
                .finish(),
        ]);

        let query = "logs | extend body = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // assert we've inserted a struct column with all the correct args
        let logs_rb = result.get(ArrowPayloadType::Logs).unwrap();
        let logs_body = logs_rb.column_by_name(consts::BODY).unwrap();
        let DataType::Struct(struct_fields) = logs_body.data_type() else {
            panic!(
                "invalid data type for logs body {:?}",
                logs_body.data_type()
            )
        };
        assert!(struct_fields.find(consts::ATTRIBUTE_TYPE).is_some());
        assert!(struct_fields.find(consts::ATTRIBUTE_STR).is_some());
        assert!(struct_fields.find(consts::ATTRIBUTE_INT).is_some());
        assert!(struct_fields.find(consts::ATTRIBUTE_DOUBLE).is_some());
        assert!(struct_fields.find(consts::ATTRIBUTE_BYTES).is_some());
        assert!(struct_fields.find(consts::ATTRIBUTE_BOOL).is_some());

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![
            LogRecord::build()
                .body(AnyValue::new_int(5))
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_bytes(b"world"))
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_double(5.14))
                .attributes(vec![KeyValue::new("x", AnyValue::new_double(5.14))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_bool(true))
                .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                .finish(),
            LogRecord::build()
                .body(AnyValue { value: None })
                .attributes(vec![KeyValue::new("x", AnyValue { value: None })])
                .finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_logs_body_from_attr_mixed_types_where_some_rows_dont_have_attr() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .event_name("3")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_bytes(b"world"))])
                .event_name("4")
                .finish(),
        ]);

        let query = "logs | extend body = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        // because of the join we do between the attribute parent_ids and
        let expected = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .body(AnyValue::new_int(5))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .body(AnyValue::new_bytes(b"world"))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_bytes(b"world"))])
                .event_name("4")
                .finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_logs_body_from_attr_uniform_type_where_some_rows_dont_have_attr() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(6))])
                .event_name("3")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_int(7))])
                .event_name("4")
                .finish(),
        ]);

        let query = "logs | extend body = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        // because of the join we do between the attribute parent_ids and
        let expected = vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .body(AnyValue::new_int(5))
                .event_name("1")
                .finish(),
            LogRecord::build()
                .attributes(vec![])
                .event_name("2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(6))])
                .body(AnyValue::new_int(6))
                .event_name("3")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_int(7))])
                .event_name("4")
                .finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_attribute_from_logs_body_when_mixed_types() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().body(AnyValue::new_int(5)).finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_bytes(b"world"))
                .finish(),
            LogRecord::build().finish(),
            LogRecord::build().body(AnyValue::new_double(5.14)).finish(),
            LogRecord::build().body(AnyValue::new_bool(true)).finish(),
        ]);

        let query = "logs | extend attributes[\"x\"] = body";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![
            LogRecord::build()
                .body(AnyValue::new_int(5))
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_bytes(b"world"))
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue { value: None })])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_double(5.14))
                .attributes(vec![KeyValue::new("x", AnyValue::new_double(5.14))])
                .finish(),
            LogRecord::build()
                .body(AnyValue::new_bool(true))
                .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                .finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_expressions_when_any_value_mixed_types() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().body(AnyValue::new_int(2)).finish(),
            LogRecord::build().body(AnyValue::new_double(5.14)).finish(),
            LogRecord::build().body(AnyValue::new_int(4)).finish(),
            LogRecord::build().body(AnyValue::new_double(4.18)).finish(),
        ]);

        let query = "logs | extend body = body + body";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![
            LogRecord::build().body(AnyValue::new_int(4)).finish(),
            LogRecord::build()
                .body(AnyValue::new_double(10.28))
                .finish(),
            LogRecord::build().body(AnyValue::new_int(8)).finish(),
            LogRecord::build().body(AnyValue::new_double(8.36)).finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_set_body_with_null_rows() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .severity_text("INFO")
                .event_name("1")
                .finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build()
                .severity_text("DEBUG")
                .event_name("3")
                .finish(),
            LogRecord::build().event_name("4").finish(),
        ]);

        let query = "logs | extend body = severity_text";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // check the structure of the actual column
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        let body_column = logs
            .column_by_name("body")
            .unwrap()
            .as_any()
            .downcast_ref::<StructArray>()
            .unwrap();

        assert!(body_column.is_valid(0));
        assert!(body_column.is_null(1));
        assert!(body_column.is_valid(2));

        // check that we correctly put "empty" for the type
        let type_field = body_column
            .column_by_name(consts::ATTRIBUTE_TYPE)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt8Array>()
            .unwrap();
        let expected_types = UInt8Array::from_iter_values([
            AttributeValueType::Str as u8,
            AttributeValueType::Empty as u8,
            AttributeValueType::Str as u8,
            AttributeValueType::Empty as u8,
        ]);
        assert_eq!(type_field, &expected_types);

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![
            LogRecord::build()
                .body(AnyValue::new_string("INFO"))
                .severity_text("INFO")
                .event_name("1")
                .finish(),
            LogRecord::build().event_name("2").finish(),
            LogRecord::build()
                .body(AnyValue::new_string("DEBUG"))
                .severity_text("DEBUG")
                .event_name("3")
                .finish(),
            LogRecord::build().event_name("4").finish(),
        ];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_assign_set_body_with_all_nulls() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .body(AnyValue::new_string("hello"))
                .event_name("1")
                .finish(),
        ]);

        let query = "logs | extend body = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // check the structure of the actual column
        let logs = result.get(ArrowPayloadType::Logs).unwrap();
        assert!(logs.column_by_name("body").is_none());

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let expected = vec![LogRecord::build().event_name("1").finish()];

        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &expected,
        );
    }

    #[tokio::test]
    async fn test_insert_root_column_wont_assign_null_to_non_nullable_column() {
        let traces_data = to_traces_data(vec![
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("event"))])
                .name("hello")
                .finish(),
            // this one doesn't have the attribute, so it will evaluate to null and the assignment
            // should fail
            Span::build().name("world").finish(),
        ]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));

        let pipeline_expr = OplParser::parse("traces | set name = attributes[\"x\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        match pipeline.execute(otap_batch).await {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("cannot assign null result to non-nullable column name"),
                    "unexpected error message {:?}",
                    err_msg
                );
            }
            Ok(_) => {
                panic!("expected error, received Ok")
            }
        }
    }

    #[tokio::test]
    async fn test_insert_root_column_handles_null_coercion_to_non_null_column_with_error() {
        let traces_data = to_traces_data(vec![Span::build().finish()]);
        let otap_batch = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));

        let pipeline_expr = OplParser::parse("traces | set name = attributes[\"x\"]")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        match pipeline.execute(otap_batch).await {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("cannot assign null result to non-nullable column name"),
                    "unexpected error message {:?}",
                    err_msg
                );
            }
            Ok(_) => {
                panic!("expected error, received Ok")
            }
        }
    }

    async fn test_insert_scalar_to_struct_col<P: Parser>() {
        let logs_data = LogsData {
            resource_logs: vec![ResourceLogs::new(
                Resource::default(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope1").finish(),
                        vec![LogRecord::build().event_name("event1").finish()],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope2").finish(),
                        vec![LogRecord::build().event_name("event2").finish()],
                    ),
                ],
            )],
        };

        let input_batch = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let pipeline_expr = P::parse("logs | extend instrumentation_scope.name = \"new_name\"")
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input_batch).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build().name("new_name").finish(),
                vec![LogRecord::build().event_name("event1").finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build().name("new_name").finish(),
                vec![LogRecord::build().event_name("event2").finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_insert_scalar_to_struct_col_opl_parser() {
        test_insert_scalar_to_struct_col::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_scalar_to_struct_col_kql_parser() {
        test_insert_scalar_to_struct_col::<KqlParser>().await
    }

    async fn test_struct_str_assign_from_actual_bigger_struct_str<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::default(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope1").finish(),
                        vec![LogRecord::build().event_name("event1").finish()],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope2").finish(),
                        vec![LogRecord::build().event_name("event2").finish()],
                    ),
                ],
            )
            .set_schema_url("schema_url_1"),
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope3").finish(),
                    vec![LogRecord::build().event_name("event3").finish()],
                )],
            )
            .set_schema_url("schema_url_2"),
        ]);

        let query = "logs | extend instrumentation_scope.name = resource.schema_url";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build().name("schema_url_1").finish(),
                vec![LogRecord::build().event_name("event1").finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build().name("schema_url_1").finish(),
                vec![LogRecord::build().event_name("event2").finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);

        let resource_1 = &result_logs_data.resource_logs[1];
        let expected = vec![ScopeLogs::new(
            InstrumentationScope::build().name("schema_url_2").finish(),
            vec![LogRecord::build().event_name("event3").finish()],
        )];
        assert_eq!(resource_1.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_actual_bigger_struct_str_opl_parser() {
        test_struct_str_assign_from_actual_bigger_struct_str::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_actual_bigger_struct_str_kql_parser() {
        test_struct_str_assign_from_actual_bigger_struct_str::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_struct_str_assign_fails_from_smaller_struct_str() {
        let logs_data = to_logs_data(vec![LogRecord::build().event_name("event1").finish()]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend resource.schema_url = instrumentation_scope.name";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot assign data scope RootParent(Scope) to struct column resource"),
            "unexpected error: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_struct_str_assign_fails_from_root_str() {
        let logs_data = to_logs_data(vec![LogRecord::build().event_name("event1").finish()]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend instrumentation_scope.name = event_name";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot assign data scope Record(Signal) to struct column scope"),
            "unexpected error: {}",
            err
        );
    }

    async fn test_struct_str_assign_from_self_attribute<P: Parser>() {
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("scope1")
                        .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                        .finish(),
                    vec![LogRecord::build().event_name("event1").finish()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name("scope2")
                        .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                        .finish(),
                    vec![LogRecord::build().event_name("event2").finish()],
                ),
            ],
        )]);

        let query =
            "logs | extend instrumentation_scope.name = instrumentation_scope.attributes[\"key\"]";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("val1")
                    .attributes(vec![KeyValue::new("key", AnyValue::new_string("val1"))])
                    .finish(),
                vec![LogRecord::build().event_name("event1").finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("val2")
                    .attributes(vec![KeyValue::new("key", AnyValue::new_string("val2"))])
                    .finish(),
                vec![LogRecord::build().event_name("event2").finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_self_attribute_opl_parser() {
        test_struct_str_assign_from_self_attribute::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_self_attribute_kql_parser() {
        test_struct_str_assign_from_self_attribute::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_struct_str_assign_fails_from_smaller_attribute() {
        let logs_data = to_logs_data(vec![LogRecord::build().event_name("event1").finish()]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend resource.schema_url = instrumentation_scope.attributes[\"key\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input).await.unwrap_err();
        assert!(
            err.to_string().contains(
                "cannot assign data scope Attribute(NonRecord(ScopeAttrs), \"key\", []) to struct column resource"
            ),
            "unexpected error: {}",
            err
        );
    }

    async fn test_struct_str_assign_from_bigger_struct_str<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "name",
                        AnyValue::new_string("resource1"),
                    )])
                    .finish(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope1").finish(),
                        vec![LogRecord::build().event_name("event1").finish()],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope2").finish(),
                        vec![LogRecord::build().event_name("event2").finish()],
                    ),
                ],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "name",
                        AnyValue::new_string("resource2"),
                    )])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope3").finish(),
                    vec![LogRecord::build().event_name("event3").finish()],
                )],
            ),
        ]);

        let query = "logs | extend instrumentation_scope.name = resource.attributes[\"name\"]";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build().name("resource1").finish(),
                vec![LogRecord::build().event_name("event1").finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build().name("resource1").finish(),
                vec![LogRecord::build().event_name("event2").finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);

        let resource_1 = &result_logs_data.resource_logs[1];
        let expected = vec![ScopeLogs::new(
            InstrumentationScope::build().name("resource2").finish(),
            vec![LogRecord::build().event_name("event3").finish()],
        )];
        assert_eq!(resource_1.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_bigger_struct_str_opl_parser() {
        test_struct_str_assign_from_bigger_struct_str::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_str_assign_from_bigger_struct_str_kql_parser() {
        test_struct_str_assign_from_bigger_struct_str::<KqlParser>().await
    }

    async fn test_struct_col_assign_fails_on_wrong_type<P: Parser>() {
        let logs_data = to_logs_data(vec![LogRecord::build().finish()]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend instrumentation_scope.name = 42";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot assign expression of type AnyInt to type String"),
            "unexpected error: {}",
            err
        );
    }

    #[tokio::test]
    async fn test_struct_col_assign_fails_on_wrong_type_opl_parser() {
        test_struct_col_assign_fails_on_wrong_type::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_fails_on_wrong_type_kql_parser() {
        test_struct_col_assign_fails_on_wrong_type::<KqlParser>().await
    }

    async fn test_struct_col_assign_uint32_field<P: Parser>() {
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build().name("scope1").finish(),
                    vec![LogRecord::build().finish()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build().name("scope2").finish(),
                    vec![LogRecord::build().finish()],
                ),
            ],
        )]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend instrumentation_scope.dropped_attributes_count = 42";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("scope1")
                    .dropped_attributes_count(42u32)
                    .finish(),
                vec![LogRecord::build().finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("scope2")
                    .dropped_attributes_count(42u32)
                    .finish(),
                vec![LogRecord::build().finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_col_assign_uint32_field_opl_parser() {
        test_struct_col_assign_uint32_field::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_uint32_field_kql_parser() {
        test_struct_col_assign_uint32_field::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_null_removes_nullable_field() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            )
            .set_schema_url("existing_url"),
        ]);

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        // resource has no attributes so resource.attributes["x"] evaluates to None,
        // which triggers assign_null_struct_field for the nullable schema_url field
        let query = "logs | extend resource.schema_url = resource.attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        // null assigned to nullable schema_url removes the field "" in OTLP
        assert_eq!(result_logs_data.resource_logs[0].schema_url, "");
    }

    async fn test_struct_col_assign_from_func_call_expr<P: Parser>() {
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(
                    InstrumentationScope::build().name("scope1_full").finish(),
                    vec![LogRecord::build().finish()],
                ),
                ScopeLogs::new(
                    InstrumentationScope::build().name("scope2_full").finish(),
                    vec![LogRecord::build().finish()],
                ),
            ],
        )]);

        let query = "logs | extend instrumentation_scope.name = substring(instrumentation_scope.name, 0, 6)";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build().name("scope1").finish(),
                vec![LogRecord::build().finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build().name("scope2").finish(),
                vec![LogRecord::build().finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_col_assign_from_func_call_expr_opl_parser() {
        test_struct_col_assign_from_func_call_expr::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_from_func_call_expr_kql_parser() {
        test_struct_col_assign_from_func_call_expr::<KqlParser>().await
    }

    #[test]
    fn test_try_upsert_struct_col_when_struct_col_absent() {
        use std::sync::Arc;

        use arrow::array::RecordBatch;
        use arrow::datatypes::{Field, Schema};

        let schema = Arc::new(Schema::new(vec![Field::new(
            "event_name",
            DataType::Utf8,
            true,
        )]));
        let event_names: Arc<dyn Array> = Arc::new(StringArray::from(vec!["event1", "event2"]));
        let rb = RecordBatch::try_new(schema, vec![event_names]).unwrap();

        let new_col: Arc<dyn Array> = Arc::new(StringArray::from(vec!["url1", "url2"]));
        let result = super::try_upsert_struct_col("resource", "schema_url", new_col, &rb).unwrap();

        let resource_col = result
            .column_by_name("resource")
            .expect("resource struct column should have been created");
        let DataType::Struct(struct_fields) = resource_col.data_type() else {
            panic!(
                "expected Struct data type, got {:?}",
                resource_col.data_type()
            );
        };
        assert!(
            struct_fields.find("schema_url").is_some(),
            "schema_url field should exist in the newly created resource struct"
        );
        let resource_struct = resource_col.as_any().downcast_ref::<StructArray>().unwrap();
        let url_values = resource_struct
            .column_by_name("schema_url")
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(url_values.value(0), "url1");
        assert_eq!(url_values.value(1), "url2");
    }

    async fn test_struct_col_assign_when_field_absent<P: Parser>() {
        // default ResourceLogs has no schema_url, so the resource struct will not have a
        // schema_url field; assigning to it should add the field
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend resource.schema_url = \"new_url\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        assert_eq!(
            result_logs_data.resource_logs[0].schema_url, "new_url",
            "schema_url should have been added to the existing resource struct"
        );
    }

    #[tokio::test]
    async fn test_struct_col_assign_when_field_absent_opl_parser() {
        test_struct_col_assign_when_field_absent::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_when_field_absent_kql_parser() {
        test_struct_col_assign_when_field_absent::<KqlParser>().await
    }

    async fn test_assign_to_schema_url<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            )
            .set_schema_url("old_url"),
        ]);

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend resource.schema_url = \"new_url\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        assert_eq!(result_logs_data.resource_logs[0].schema_url, "new_url");
    }

    #[tokio::test]
    async fn test_assign_to_schema_url_opl_parser() {
        test_assign_to_schema_url::<OplParser>().await
    }

    #[tokio::test]
    async fn test_assign_to_schema_url_kql_parser() {
        test_assign_to_schema_url::<KqlParser>().await
    }

    async fn test_assign_multiple_struct_cols<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::default(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("old_name").finish(),
                    vec![LogRecord::build().finish()],
                )],
            )
            .set_schema_url("old_url"),
        ]);

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend instrumentation_scope.name = \"new_name\", resource.schema_url = \"new_url\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource_0 = &result_logs_data.resource_logs[0];
        let expected_schema_url = "new_url";
        assert_eq!(resource_0.schema_url, expected_schema_url);
        let expected = vec![ScopeLogs::new(
            InstrumentationScope::build().name("new_name").finish(),
            vec![LogRecord::build().finish()],
        )];
        assert_eq!(resource_0.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_assign_multiple_struct_cols_opl_parser() {
        test_assign_multiple_struct_cols::<OplParser>().await
    }

    #[tokio::test]
    async fn test_assign_multiple_struct_cols_kql_parser() {
        test_assign_multiple_struct_cols::<KqlParser>().await
    }

    async fn test_struct_col_assign_from_anyvalue<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "url",
                        AnyValue::new_string("resource_url_1"),
                    )])
                    .finish(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope1").finish(),
                        vec![LogRecord::build().finish()],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("scope2").finish(),
                        vec![LogRecord::build().finish()],
                    ),
                ],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new(
                        "url",
                        AnyValue::new_string("resource_url_2"),
                    )])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope3").finish(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend instrumentation_scope.name = resource.attributes[\"url\"]";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let resource_0 = &result_logs_data.resource_logs[0];
        let expected = vec![
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("resource_url_1")
                    .finish(),
                vec![LogRecord::build().finish()],
            ),
            ScopeLogs::new(
                InstrumentationScope::build()
                    .name("resource_url_1")
                    .finish(),
                vec![LogRecord::build().finish()],
            ),
        ];
        assert_eq!(resource_0.scope_logs, expected);

        let resource_1 = &result_logs_data.resource_logs[1];
        let expected = vec![ScopeLogs::new(
            InstrumentationScope::build()
                .name("resource_url_2")
                .finish(),
            vec![LogRecord::build().finish()],
        )];
        assert_eq!(resource_1.scope_logs, expected);
    }

    #[tokio::test]
    async fn test_struct_col_assign_from_anyvalue_opl_parser() {
        test_struct_col_assign_from_anyvalue::<OplParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_from_anyvalue_kql_parser() {
        test_struct_col_assign_from_anyvalue::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_struct_col_assign_on_empty_batch() {
        let query = "logs | extend instrumentation_scope.name = \"new_name\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let input = OtapArrowRecords::Logs(Logs::default());
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input.clone()).await.unwrap();
        assert_eq!(result, input);
    }

    async fn test_upserts_attribute_computed_from_root<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("y"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = event_name";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("event1")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("event2")),]
        );
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_root_opl_parser() {
        test_upserts_attribute_computed_from_root::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_root_kql_parser() {
        test_upserts_attribute_computed_from_root::<KqlParser>().await
    }

    async fn test_upserts_attribute_computed_from_existing_attr<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("b1")),
                ])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("b2"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"x\"] = attributes[\"y\"]";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("b1")),
                KeyValue::new("y", AnyValue::new_string("b1")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("b2")),
                KeyValue::new("x", AnyValue::new_string("b2")),
            ]
        );
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_existing_attr_opl_parser() {
        test_upserts_attribute_computed_from_existing_attr::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_existing_attr_kql_parser() {
        test_upserts_attribute_computed_from_existing_attr::<KqlParser>().await
    }

    async fn test_upserts_attribute_computed_from_self<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(14))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"x\"] = attributes[\"x\"] * 2";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("x", AnyValue::new_int(10)),]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("x", AnyValue::new_int(28)),]
        );
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_self_opl_parser() {
        test_upserts_attribute_computed_from_self::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_self_kql_parser() {
        test_upserts_attribute_computed_from_self::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_inserting_attribute_when_source_is_anyval_with_mixed_types() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bytes(b"world"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_double(5.14))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_bool(true))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(5)),
                KeyValue::new("y", AnyValue::new_int(5)),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("hello")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
        let log_2 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[2];
        assert_eq!(
            log_2.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_bytes(b"world")),
                KeyValue::new("y", AnyValue::new_bytes(b"world")),
            ]
        );
        let log_3 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[3];
        assert_eq!(
            log_3.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_double(5.14)),
                KeyValue::new("y", AnyValue::new_double(5.14)),
            ]
        );
        let log_4 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[4];
        assert_eq!(
            log_4.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_bool(true)),
                KeyValue::new("y", AnyValue::new_bool(true)),
            ]
        );
    }

    async fn test_set_attributes_on_spans<P: Parser>() {
        let traces_data = to_traces_data(vec![
            Span::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("coffee"))])
                .finish(),
            Span::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("arrow"))])
                .finish(),
        ]);
        let query = "traces | extend attributes[\"x\"] = \"hello\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Traces(result_spans_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let span_0 = &result_spans_data.resource_spans[0].scope_spans[0].spans[0];
        assert_eq!(
            span_0.attributes,
            vec![KeyValue::new("x", AnyValue::new_string("hello")),]
        );
        let span_1 = &result_spans_data.resource_spans[0].scope_spans[0].spans[1];
        assert_eq!(
            span_1.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("arrow")),
                KeyValue::new("x", AnyValue::new_string("hello")),
            ]
        );
    }

    #[tokio::test]
    async fn test_set_attributes_on_spans_opl_parser() {
        test_set_attributes_on_spans::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_attributes_on_spans_kql_parser() {
        test_set_attributes_on_spans::<KqlParser>().await
    }

    async fn test_set_attributes_on_metrics<P: Parser>() {
        let metrics_data = to_metrics_data(vec![
            Metric::build()
                .metadata(vec![KeyValue::new("x", AnyValue::new_string("coffee"))])
                .finish(),
            Metric::build()
                .metadata(vec![KeyValue::new("y", AnyValue::new_string("arrow"))])
                .finish(),
        ]);
        let query = "metrics | extend attributes[\"x\"] = \"hello\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Metrics(metrics_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Metrics(resource_metric_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let metric_0 = &resource_metric_data.resource_metrics[0].scope_metrics[0].metrics[0];
        assert_eq!(
            metric_0.metadata,
            vec![KeyValue::new("x", AnyValue::new_string("hello")),]
        );
        let metric_1 = &resource_metric_data.resource_metrics[0].scope_metrics[0].metrics[1];
        assert_eq!(
            metric_1.metadata,
            vec![
                KeyValue::new("y", AnyValue::new_string("arrow")),
                KeyValue::new("x", AnyValue::new_string("hello")),
            ]
        );
    }

    #[tokio::test]
    async fn test_set_attributes_on_metrics_opl_parser() {
        test_set_attributes_on_metrics::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_attributes_on_metrics_kql_parser() {
        test_set_attributes_on_metrics::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_inserts_attributes_when_eval_result_null() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(14))])
                .event_name("event2")
                .finish(),
        ]);

        // there is no attribute z
        let query = "logs | extend attributes[\"y\"] = attributes[\"z\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(5)),
                KeyValue::new("y", AnyValue { value: None }),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(14)),
                KeyValue::new("y", AnyValue { value: None }),
            ]
        );
    }

    #[tokio::test]
    async fn test_inserts_attributes_when_eval_result_null_and_no_existing_attrs() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);

        // there is no attribute z
        let query = "logs | extend attributes[\"y\"] = attributes[\"z\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("y", AnyValue { value: None }),]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue { value: None }),]
        );
    }

    #[tokio::test]
    async fn test_inserts_attributes_when_eval_result_null_for_only_some_rows() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("z", AnyValue::new_int(14))])
                .event_name("event2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(514))])
                .event_name("event2")
                .finish(),
            LogRecord::build().event_name("event3").finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = attributes[\"x\"] * 2";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(5)),
                KeyValue::new("y", AnyValue::new_int(10)),
            ]
        );

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("z", AnyValue::new_int(14)),
                KeyValue::new("y", AnyValue { value: None }),
            ]
        );

        let log_2 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[2];
        assert_eq!(
            log_2.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(514)),
                KeyValue::new("y", AnyValue::new_int(1028)),
            ]
        );

        let log_3 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[3];
        assert_eq!(
            log_3.attributes,
            vec![KeyValue::new("y", AnyValue { value: None }),]
        );
    }

    #[tokio::test]
    async fn test_updates_attributes_when_eval_result_null_for_only_some_rows() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("z", AnyValue::new_int(14)),
                    KeyValue::new("x", AnyValue::new_int(5)),
                ])
                .event_name("event2")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_int(5))])
                .event_name("event3")
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_int(5)),
                    KeyValue::new("z", AnyValue::new_int(514)),
                ])
                .event_name("event4")
                .finish(),
        ]);

        // there is no attribute z
        let query = "logs | extend attributes[\"x\"] = attributes[\"z\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("x", AnyValue { value: None }),]
        );

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("z", AnyValue::new_int(14)),
                KeyValue::new("x", AnyValue::new_int(14)),
            ]
        );

        let log_2 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[2];
        assert_eq!(
            log_2.attributes,
            vec![KeyValue::new("x", AnyValue { value: None }),]
        );
        let log_3 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[3];
        assert_eq!(
            log_3.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_int(514)),
                KeyValue::new("z", AnyValue::new_int(514)),
            ]
        );
    }

    async fn test_insert_attribute_non_string_types<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .event_name("event1")
                .finish(),
        ]);
        let query = "logs |
            extend attributes[\"k_int\"] = 5,
            attributes[\"k_bool\"] = true,
            attributes[\"k_double\"] = 4.0
        ";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // double check the columns that were inserted have the correct types
        // (here we're concerned mostly about whether they're dict encoded or not)
        let attrs_rb = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .unwrap()
                .data_type(),
            &DataType::Boolean
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_DOUBLE)
                .unwrap()
                .data_type(),
            &DataType::Float64
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_INT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64))
        );

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("k_int", AnyValue::new_int(5)),
                KeyValue::new("k_bool", AnyValue::new_bool(true)),
                KeyValue::new("k_double", AnyValue::new_double(4.0)),
            ]
        )
    }

    #[tokio::test]
    async fn test_insert_attribute_non_string_types_opl_parser() {
        test_insert_attribute_non_string_types::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_non_string_types_kql_parser() {
        test_insert_attribute_non_string_types::<KqlParser>().await
    }

    /// this test is different than the insert test above because we're inserting into new
    /// values columns instead of creating new ones
    async fn test_upserts_attribute_non_string_types_from_static<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("k_int", AnyValue::new_int(9)),
                    KeyValue::new("k_bool", AnyValue::new_bool(false)),
                    KeyValue::new("k_double", AnyValue::new_double(2)),
                ])
                .event_name("event1")
                .finish(),
        ]);
        let query = "logs |
            extend attributes[\"k_int\"] = 5,
            attributes[\"k_bool\"] = true,
            attributes[\"k_double\"] = 4.0,
            attributes[\"k_int2\"] = 5,
            attributes[\"k_bool2\"] = false,
            attributes[\"k_double2\"] = 6.0
        ";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // double check the columns that were inserted have the correct types
        // (here we're concerned mostly about whether they're dict encoded or not)
        let attrs_rb = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .unwrap()
                .data_type(),
            &DataType::Boolean
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_DOUBLE)
                .unwrap()
                .data_type(),
            &DataType::Float64
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_INT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64))
        );

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("k_int", AnyValue::new_int(5)),
                KeyValue::new("k_bool", AnyValue::new_bool(true)),
                KeyValue::new("k_double", AnyValue::new_double(4.0)),
                KeyValue::new("k_int2", AnyValue::new_int(5)),
                KeyValue::new("k_bool2", AnyValue::new_bool(false)),
                KeyValue::new("k_double2", AnyValue::new_double(6.0)),
            ]
        )
    }

    #[tokio::test]
    async fn test_upserts_attribute_non_string_types_opl_parser() {
        test_upserts_attribute_non_string_types_from_static::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upsert_attribute_non_string_types_kql_parser() {
        test_upserts_attribute_non_string_types_from_static::<KqlParser>().await
    }

    async fn test_upserts_attribute_non_string_types_from_expr<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("k_int", AnyValue::new_int(9)),
                    KeyValue::new("k_int2", AnyValue::new_int(10)),
                    KeyValue::new("k_bool", AnyValue::new_bool(false)),
                    KeyValue::new("k_double", AnyValue::new_double(2)),
                    KeyValue::new("k_double2", AnyValue::new_double(4)),
                ])
                .event_name("event1")
                .finish(),
        ]);
        let query = "logs |
            extend
                attributes[\"k_int2\"] = attributes[\"k_int\"],
                attributes[\"k_bool2\"] = attributes[\"k_bool\"],
                attributes[\"k_double2\"] = attributes[\"k_double\"]
        ";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // double check the columns that were inserted have the correct types
        // (here we're concerned mostly about whether they're dict encoded or not)
        let attrs_rb = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_BOOL)
                .unwrap()
                .data_type(),
            &DataType::Boolean
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_DOUBLE)
                .unwrap()
                .data_type(),
            &DataType::Float64
        );
        assert_eq!(
            attrs_rb
                .column_by_name(consts::ATTRIBUTE_INT)
                .unwrap()
                .data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64))
        );

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("k_int", AnyValue::new_int(9)),
                KeyValue::new("k_int2", AnyValue::new_int(9)),
                KeyValue::new("k_bool", AnyValue::new_bool(false)),
                KeyValue::new("k_double", AnyValue::new_double(2.0)),
                KeyValue::new("k_double2", AnyValue::new_double(2.0)),
                KeyValue::new("k_bool2", AnyValue::new_bool(false)),
            ]
        )
    }

    #[tokio::test]
    async fn test_upserts_attribute_non_string_types_from_expr_opl_parser() {
        test_upserts_attribute_non_string_types_from_expr::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upserts_attribute_non_string_types_from_expr_kql_parser() {
        test_upserts_attribute_non_string_types_from_expr::<KqlParser>().await
    }

    async fn test_upserts_attribute_computed_from_existing_non_root_attr<P: Parser>() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("b1"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![
                        LogRecord::build()
                            .attributes(vec![
                                KeyValue::new("x", AnyValue::new_string("a")),
                                KeyValue::new("y", AnyValue::new_string("b")),
                            ])
                            .finish(),
                        LogRecord::build()
                            .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                            .finish(),
                    ],
                )],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("b2"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![
                        LogRecord::build()
                            .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                            .finish(),
                    ],
                )],
            ),
        ]);

        let query = "logs | extend attributes[\"y\"] = resource.attributes[\"x\"]";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("y", AnyValue::new_string("b1")),
            ]
        );
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("y", AnyValue::new_string("b1")),
            ]
        );
        let log = &result_logs_data.resource_logs[1].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("y", AnyValue::new_string("b2")),
            ]
        );
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_existing_non_root_attr_opl_parser() {
        test_upserts_attribute_computed_from_existing_non_root_attr::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upserts_attribute_computed_from_existing_non_root_attr_kql_parser() {
        test_upserts_attribute_computed_from_existing_non_root_attr::<KqlParser>().await
    }

    async fn test_insert_attribute_computed_from_root<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = event_name";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("event1")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("event2")),
            ]
        );
    }

    #[tokio::test]
    async fn test_insert_attribute_computed_from_root_opl_parser() {
        test_insert_attribute_computed_from_root::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_computed_from_root_kql_parser() {
        test_insert_attribute_computed_from_root::<KqlParser>().await
    }

    async fn test_insert_attribute_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
    }

    #[tokio::test]
    async fn test_insert_attribute_scalar_opl_parser() {
        test_insert_attribute_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_scalar_kql_parser() {
        test_insert_attribute_scalar::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_upsert_non_root_attribute_from_scalar() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("a"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend resource.attributes[\"y\"] = \"b\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = &result_logs_data.resource_logs[0].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("y", AnyValue::new_string("b")),
            ]
        );
        let resource = &result_logs_data.resource_logs[1].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("b")),]
        );
    }

    /// Scenario: resources with no logs carry the target attribute while the only populated
    /// resource lacks it (#5147), so more resources have the key than appear in the logs batch.
    /// Guarantees: the assignment does not underflow or index out of bounds, and the populated
    /// resource receives the attribute.
    #[tokio::test]
    async fn test_upsert_resource_attribute_with_empty_resources() {
        let empty_with_x = |v: &str| {
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string(v))])
                    .finish(),
                vec![],
            )
        };
        let logs_data = LogsData::new(vec![
            empty_with_x("a0"),
            empty_with_x("a1"),
            ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend resource.attributes[\"x\"] = \"b\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = result_logs_data.resource_logs.last().unwrap();
        assert_eq!(
            resource.resource.as_ref().unwrap().attributes,
            vec![KeyValue::new("x", AnyValue::new_string("b"))]
        );
    }

    #[tokio::test]
    async fn test_upsert_non_root_attribute_from_other_attribute() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![
                        KeyValue::new("x", AnyValue::new_string("a")),
                        KeyValue::new("y", AnyValue::new_string("b1")),
                    ])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("b2"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend resource.attributes[\"x\"] = resource.attributes[\"y\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = &result_logs_data.resource_logs[0].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("b1")),
                KeyValue::new("y", AnyValue::new_string("b1")),
            ]
        );
        let resource = &result_logs_data.resource_logs[1].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("b2")),
                KeyValue::new("x", AnyValue::new_string("b2")),
            ]
        );
    }

    #[tokio::test]
    async fn test_can_assign_scope_attribute_from_resource_attribute() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![
                        KeyValue::new("x", AnyValue::new_string("a")),
                        KeyValue::new("y", AnyValue::new_string("b1")),
                    ])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("s"))])
                        .finish(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("b2"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build()
                        .attributes(vec![KeyValue::new("z", AnyValue::new_string("s"))])
                        .finish(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query =
            "logs | extend instrumentation_scope.attributes[\"x\"] = resource.attributes[\"y\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let scope_0 = &result_logs_data.resource_logs[0].scope_logs[0]
            .scope
            .as_ref()
            .unwrap();
        assert_eq!(
            scope_0.attributes,
            vec![KeyValue::new("x", AnyValue::new_string("b1")),]
        );
        let scope_1 = &result_logs_data.resource_logs[1].scope_logs[0]
            .scope
            .as_ref()
            .unwrap();
        assert_eq!(
            scope_1.attributes,
            vec![
                KeyValue::new("z", AnyValue::new_string("s")),
                KeyValue::new("x", AnyValue::new_string("b2")),
            ]
        );
    }

    #[tokio::test]
    async fn test_insert_non_root_attribute_from_scalar() {
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            // ensure we handle inserting when the non-root attr has no attributes
            ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend resource.attributes[\"y\"] = \"b\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = &result_logs_data.resource_logs[0].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("a")),
                KeyValue::new("y", AnyValue::new_string("b")),
            ]
        );
        let resource = &result_logs_data.resource_logs[1].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("b")),]
        );
    }

    /// Scenario: inserting an attribute to the root record when there are no existing attributes
    /// Guarantees: a new attribute record batch is created containing the new attributes and with
    /// the correct ID column encoding to ensure attrs can be decoded to OTLP.
    #[tokio::test]
    async fn test_insert_root_attribute_no_existing_batch() {
        // use three logs - these should get assigned ids [0, 1, 2], so if for some reason the
        // new attrs parent_id column wasn't plain encoded, we'd have trouble associating the IDs
        // because the decoder may consider them delta encoded.
        let log_records = vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ];
        let query = "logs
            | extend attributes[\"x\"] = \"a\"
            | extend attributes[\"y\"] = \"b\"
            | extend attributes[\"z\"] = \"c\"
            ";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(log_records)));
        assert!(input.get(ArrowPayloadType::LogAttrs).is_none());

        let result = pipeline.execute(input).await.unwrap();
        let log_attrs = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(is_parent_id_plain_encoded(log_attrs));

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let result_log_records = &result_logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(result_log_records.len(), 3);
        for log_record in result_log_records {
            assert_eq!(
                log_record.attributes,
                vec![
                    KeyValue::new("x", AnyValue::new_string("a")),
                    KeyValue::new("y", AnyValue::new_string("b")),
                    KeyValue::new("z", AnyValue::new_string("c")),
                ]
            )
        }
    }

    /// Scenario: inserting an attribute to the root record when there are no existing attributes
    /// Guarantees: a new attribute record batch is created containing the new attributes and with
    /// the correct ID column encoding to ensure attrs can be decoded to OTLP.
    #[tokio::test]
    async fn test_insert_non_root_attribute_no_existing_batch() {
        // use three resources - these should get assigned ids [0, 1, 2], so if for some reason the
        // new attrs parent_id column wasn't plain encoded, we'd have trouble associating the IDs
        // because the decoder may consider them delta encoded.
        let logs_data = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
            ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    vec![LogRecord::build().finish()],
                )],
            ),
        ]);

        let query = "logs | extend resource.attributes[\"y\"] = \"b\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        assert!(input.get(ArrowPayloadType::ResourceAttrs).is_none());
        let result = pipeline.execute(input).await.unwrap();

        let resource_attrs = result.get(ArrowPayloadType::ResourceAttrs).unwrap();
        assert!(is_parent_id_plain_encoded(resource_attrs));
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = &result_logs_data.resource_logs[0].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("b")),]
        );
        let resource = &result_logs_data.resource_logs[1].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("b")),]
        );
        let resource = &result_logs_data.resource_logs[2].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("b")),]
        );
    }

    async fn test_insert_attribute_scalar_where_some_target_has_no_attrs<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("hello")),]
        );
    }

    #[tokio::test]
    async fn test_insert_attribute_scalar_where_some_target_has_no_attrs_opl_parser() {
        test_insert_attribute_scalar_where_some_target_has_no_attrs::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_scalar_where_some_target_has_no_attrs_kql_parser() {
        test_insert_attribute_scalar_where_some_target_has_no_attrs::<KqlParser>().await
    }

    async fn test_insert_attribute_from_root_where_some_target_has_no_attrs<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = event_name";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("event1")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("event2")),]
        );
    }

    #[tokio::test]
    async fn test_insert_attribute_from_root_where_some_target_has_no_attrs_opl_parser() {
        test_insert_attribute_from_root_where_some_target_has_no_attrs::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_from_root_where_some_target_has_no_attrs_kql_parser() {
        test_insert_attribute_from_root_where_some_target_has_no_attrs::<KqlParser>().await
    }

    async fn test_insert_attribute_some_target_has_no_attrs_with_null_results<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build().event_name("event2").finish(),
            LogRecord::build().finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = event_name";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("event1")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("event2")),]
        );
    }

    #[tokio::test]
    async fn test_insert_attribute_some_target_has_no_attrs_with_null_results_opl_parser() {
        test_insert_attribute_some_target_has_no_attrs_with_null_results::<OplParser>().await
    }

    #[tokio::test]
    async fn test_insert_attribute_some_target_has_no_attrs_with_null_resultskql_parser() {
        test_insert_attribute_some_target_has_no_attrs_with_null_results::<KqlParser>().await
    }

    async fn test_upsert_attribute_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("y"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("y")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("hello"))]
        );
    }

    #[tokio::test]
    async fn test_upsert_attribute_scalar_opl_parser() {
        test_upsert_attribute_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upsert_attribute_scalar_kql_parser() {
        test_upsert_attribute_scalar::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_set_nested_map_attribute_path() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![
                        KeyValue::new("existing", AnyValue::new_string("old")),
                        KeyValue::new(
                            "child",
                            AnyValue::new_kvlist(vec![KeyValue::new(
                                "name",
                                AnyValue::new_string("before"),
                            )]),
                        ),
                    ]),
                )])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].child.name = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![
                    KeyValue::new("existing", AnyValue::new_string("old")),
                    KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("after"),
                        )]),
                    ),
                ]),
            )]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_rejects_dynamic_bracket_selector() {
        let pipeline = OplParser::parse("logs | extend attributes[key].child = \"after\"")
            .unwrap()
            .pipeline;
        let session_ctx = Pipeline::create_session_context();
        let otap_batch = OtapArrowRecords::Logs(Logs::default());
        let node_bindings = NodeBindings::default();
        let planner = PipelinePlanner::new(
            RecordType::Signal(SignalContext::Single(SignalKind::Logs)),
            &node_bindings,
        );

        let result = planner.plan_stages(&pipeline, &session_ctx, &otap_batch);
        match result {
            Err(e) => {
                let err_msg = e.to_string();
                assert!(
                    err_msg.contains("unsupported attributes key"),
                    "unexpected error message: {err_msg:?}"
                )
            }
            Ok(_) => {
                panic!("expected error")
            }
        };
    }

    #[tokio::test]
    async fn test_set_nested_array_attribute_path() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "items",
                        AnyValue::new_array(vec![AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("before"),
                        )])]),
                    )]),
                )])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].items[0].name = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new(
                    "items",
                    AnyValue::new_array(vec![AnyValue::new_kvlist(vec![KeyValue::new(
                        "name",
                        AnyValue::new_string("after"),
                    )])]),
                )]),
            )]
        );
    }

    #[tokio::test]
    async fn test_set_multiple_nested_paths_decodes_once_per_row() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![
                            KeyValue::new("name", AnyValue::new_string("before")),
                            KeyValue::new("count", AnyValue::new_int(1)),
                        ]),
                    )]),
                )])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].child.name = \"after\", attributes[\"complex\"].child.count = 2";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new(
                    "child",
                    AnyValue::new_kvlist(vec![
                        KeyValue::new("name", AnyValue::new_string("after")),
                        KeyValue::new("count", AnyValue::new_int(2)),
                    ]),
                )]),
            )]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_missing_top_level_key_is_noop() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("source", AnyValue::new_string("value"))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"missing\"].child = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new("source", AnyValue::new_string("value"))]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_missing_intermediate_path_is_noop() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("before"),
                        )]),
                    )]),
                )])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].missing.name = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new(
                    "child",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "name",
                        AnyValue::new_string("before"),
                    )]),
                )]),
            )]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_from_attribute_rhs() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new(
                        "complex",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "child",
                            AnyValue::new_kvlist(vec![KeyValue::new(
                                "name",
                                AnyValue::new_string("before"),
                            )]),
                        )]),
                    ),
                    KeyValue::new("source", AnyValue::new_string("after")),
                ])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].child.name = attributes[\"source\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![
                KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("after"),
                        )]),
                    )]),
                ),
                KeyValue::new("source", AnyValue::new_string("after")),
            ]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_from_mixed_attribute_rhs_after_alignment() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new(
                        "complex",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "child",
                            AnyValue::new_kvlist(vec![KeyValue::new(
                                "name",
                                AnyValue::new_string("before"),
                            )]),
                        )]),
                    ),
                    KeyValue::new("source", AnyValue::new_string("after")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("source", AnyValue::new_int(7))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].child.name = attributes[\"source\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let records = &result_logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(
            records[0].attributes,
            vec![
                KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("after"),
                        )]),
                    )]),
                ),
                KeyValue::new("source", AnyValue::new_string("after")),
            ]
        );
        assert_eq!(
            records[1].attributes,
            vec![KeyValue::new("source", AnyValue::new_int(7))]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_from_mixed_attribute_rhs_errors_when_still_mixed_after_alignment()
    {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new(
                        "complex",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "child",
                            AnyValue::new_kvlist(vec![KeyValue::new(
                                "name",
                                AnyValue::new_string("before"),
                            )]),
                        )]),
                    ),
                    KeyValue::new("source", AnyValue::new_string("after")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new(
                        "complex",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "child",
                            AnyValue::new_kvlist(vec![KeyValue::new(
                                "name",
                                AnyValue::new_string("before"),
                            )]),
                        )]),
                    ),
                    KeyValue::new("source", AnyValue::new_int(7)),
                ])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].child.name = attributes[\"source\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let err = pipeline.execute(input).await.expect_err("mixed RHS errors");
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("setting nested serialized attribute path from value type Struct"),
            "unexpected error message: {err_msg:?}"
        );
    }

    #[tokio::test]
    async fn test_set_nested_negative_int_round_trips_to_otlp() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("count", AnyValue::new_int(1))]),
                )])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"complex\"].count = 0 - 1";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new("count", AnyValue::new_int(-1))]),
            )]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_ignores_bytes_attribute() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("raw", AnyValue::new_bytes(b"before"))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"raw\"].name = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log.attributes,
            vec![KeyValue::new("raw", AnyValue::new_bytes(b"before"))]
        );
    }

    #[tokio::test]
    async fn test_set_nested_path_on_resource_attribute() {
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "child",
                        AnyValue::new_kvlist(vec![KeyValue::new(
                            "name",
                            AnyValue::new_string("before"),
                        )]),
                    )]),
                )])
                .finish(),
            vec![ScopeLogs::new(
                InstrumentationScope::default(),
                vec![LogRecord::build().finish()],
            )],
        )]);

        let query = "logs | set resource.attributes[\"complex\"].child.name = \"after\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let resource = result_logs_data.resource_logs[0].resource.as_ref().unwrap();
        assert_eq!(
            resource.attributes,
            vec![KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new(
                    "child",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "name",
                        AnyValue::new_string("after"),
                    )]),
                )]),
            )]
        );
    }

    fn sorted_attributes(mut attributes: Vec<KeyValue>) -> Vec<KeyValue> {
        attributes.sort_by(|left, right| left.key.cmp(&right.key));
        attributes
    }

    /// Scenario: Assign every supported scalar type from nested map and array paths.
    /// Guarantees: Nested scalar leaves retain their types and values during assignment.
    #[tokio::test]
    async fn test_read_nested_scalar_attribute_paths() {
        let complex = AnyValue::new_kvlist(vec![
            KeyValue::new("text", AnyValue::new_string("value")),
            KeyValue::new("int", AnyValue::new_int(7)),
            KeyValue::new("double", AnyValue::new_double(1.5)),
            KeyValue::new("bool", AnyValue::new_bool(true)),
            KeyValue::new("bytes", AnyValue::new_bytes(b"raw")),
            KeyValue::new(
                "items",
                AnyValue::new_array(vec![AnyValue::new_string("first"), AnyValue::new_int(2)]),
            ),
        ]);
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("complex", complex.clone())])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["text"] = attributes["complex"]["text"],
            attributes["int"] = attributes["complex"]["int"],
            attributes["double"] = attributes["complex"]["double"],
            attributes["bool"] = attributes["complex"]["bool"],
            attributes["bytes"] = attributes["complex"]["bytes"],
            attributes["first"] = attributes["complex"]["items"][0],
            attributes["second"] = attributes["complex"]["items"][1]"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;

        assert_eq!(
            sorted_attributes(
                result.resource_logs[0].scope_logs[0].log_records[0]
                    .attributes
                    .clone()
            ),
            vec![
                KeyValue::new("bool", AnyValue::new_bool(true)),
                KeyValue::new("bytes", AnyValue::new_bytes(b"raw")),
                KeyValue::new("complex", complex),
                KeyValue::new("double", AnyValue::new_double(1.5)),
                KeyValue::new("first", AnyValue::new_string("first")),
                KeyValue::new("int", AnyValue::new_int(7)),
                KeyValue::new("second", AnyValue::new_int(2)),
                KeyValue::new("text", AnyValue::new_string("value")),
            ]
        );
    }

    /// Scenario: Assign missing, container, null, mismatched and out-of-bounds nested paths.
    /// Guarantees: Nested paths that do not resolve to a scalar leaf read as null.
    #[tokio::test]
    async fn test_read_unresolved_nested_attribute_paths_as_null() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![
                        KeyValue::new("child", AnyValue::new_kvlist(vec![])),
                        KeyValue::new("items", AnyValue::new_array(vec![])),
                        KeyValue::new("empty", AnyValue::default()),
                    ]),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("complex", AnyValue::new_string("text"))])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["missing"] = attributes["complex"]["missing"],
            attributes["container"] = attributes["complex"]["child"],
            attributes["null"] = attributes["complex"]["empty"],
            attributes["wrong_container"] = attributes["complex"][0],
            attributes["out_of_bounds"] = attributes["complex"]["items"][0]"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;

        for log_record in &result.resource_logs[0].scope_logs[0].log_records {
            for key in [
                "missing",
                "container",
                "null",
                "wrong_container",
                "out_of_bounds",
            ] {
                let attribute = log_record
                    .attributes
                    .iter()
                    .find(|attribute| attribute.key == key)
                    .unwrap();
                assert_eq!(attribute.value, Some(AnyValue::default()), "{key}");
            }
        }
    }

    /// Scenario: Combine two nested paths read from the same serialized attribute.
    /// Guarantees: Each path resolves independently, and a missing leaf yields null.
    #[tokio::test]
    async fn test_read_multiple_nested_paths_from_same_attribute() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![
                        KeyValue::new("x", AnyValue::new_int(2)),
                        KeyValue::new("y", AnyValue::new_int(3)),
                    ]),
                )])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("x", AnyValue::new_int(5))]),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["sum"] = attributes["complex"]["x"] + attributes["complex"]["y"]"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;
        let log_records = &result.resource_logs[0].scope_logs[0].log_records;

        assert_eq!(
            log_records[0].attributes[1],
            KeyValue::new("sum", AnyValue::new_int(5))
        );
        assert_eq!(
            log_records[1].attributes[1],
            KeyValue::new("sum", AnyValue::default())
        );
    }

    /// Scenario: Assign a nested path read from instrumentation scope attributes.
    /// Guarantees: Each log receives the leaf from its own scope.
    #[tokio::test]
    async fn test_read_nested_scope_attribute_path() {
        let scope = |name| {
            InstrumentationScope::build()
                .attributes(vec![KeyValue::new(
                    "custom",
                    AnyValue::new_kvlist(vec![KeyValue::new(
                        "componentName",
                        AnyValue::new_string(name),
                    )]),
                )])
                .finish()
        };
        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::default(),
            vec![
                ScopeLogs::new(scope("receiver"), vec![LogRecord::build().finish()]),
                ScopeLogs::new(scope("exporter"), vec![LogRecord::build().finish()]),
            ],
        )]);

        let query = r#"logs | extend attributes["componentName"] = instrumentation_scope.attributes["custom"]["componentName"]"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;

        for (scope_logs, expected) in result.resource_logs[0]
            .scope_logs
            .iter()
            .zip(["receiver", "exporter"])
        {
            assert_eq!(
                scope_logs.log_records[0].attributes,
                vec![KeyValue::new(
                    "componentName",
                    AnyValue::new_string(expected)
                )]
            );
        }
    }

    /// Scenario: Assign a span attribute from a nested serialized span attribute leaf.
    /// Guarantees: Each span receives the leaf from its own nested attribute.
    #[tokio::test]
    async fn test_read_nested_span_attribute_path() {
        let complex = |name| {
            KeyValue::new(
                "complex",
                AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string(name))]),
            )
        };
        let traces_data = to_traces_data(vec![
            Span::build().attributes(vec![complex("a")]).finish(),
            Span::build().attributes(vec![complex("b")]).finish(),
        ]);

        let query = r#"traces | extend attributes["name"] = attributes["complex"]["name"]"#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Traces(traces_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Traces(result_traces_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        for (span, expected) in result_traces_data.resource_spans[0].scope_spans[0]
            .spans
            .iter()
            .zip(["a", "b"])
        {
            assert_eq!(
                span.attributes,
                vec![
                    complex(expected),
                    KeyValue::new("name", AnyValue::new_string(expected)),
                ]
            );
        }
    }

    /// Scenario: Read a nested path from a serialized attribute holding invalid CBOR.
    /// Guarantees: The pipeline returns an error naming the attribute key and path.
    #[tokio::test]
    async fn test_read_nested_path_from_invalid_cbor_returns_error() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "complex",
                    AnyValue::new_kvlist(vec![KeyValue::new("name", AnyValue::new_string("a"))]),
                )])
                .finish(),
        ]);
        let mut input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let log_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        let log_attrs = super::try_upsert_column(
            consts::ATTRIBUTE_SER,
            std::sync::Arc::new(arrow::array::BinaryArray::from(vec![Some(
                b"not cbor".as_slice(),
            )])),
            log_attrs,
        )
        .unwrap();
        input.set(ArrowPayloadType::LogAttrs, log_attrs).unwrap();

        let query = r#"logs | extend attributes["name"] = attributes["complex"]["name"]"#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input).await.unwrap_err().to_string();

        assert!(
            err.contains("failed to read serialized attribute \"complex\" at path [Key(\"name\")]"),
            "unexpected error message: {err:?}"
        );
    }

    async fn test_upsert_multi_attribute_scalar<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("y"))])
                .event_name("event2")
                .finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\", attributes[\"x\"] = \"world\"";
        let pipeline_expr = P::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("x", AnyValue::new_string("world")),
                KeyValue::new("y", AnyValue::new_string("hello")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("hello")),
                KeyValue::new("x", AnyValue::new_string("world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_upsert_multi_attribute_scalar_opl_parser() {
        test_upsert_multi_attribute_scalar::<OplParser>().await
    }

    #[tokio::test]
    async fn test_upsert_multi_attribute_scalar_kql_parser() {
        test_upsert_multi_attribute_scalar::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_inserting_scalar_root_attribute_when_no_attrs_exist() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        assert!(input.get(ArrowPayloadType::LogAttrs).is_none());
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("hello")),]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("y", AnyValue::new_string("hello")),]
        );
    }

    #[tokio::test]
    async fn test_inserting_multiple_scalar_root_attribute_when_no_attrs_exist() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);

        let query = "logs | extend attributes[\"y\"] = \"hello\", attributes[\"x\"] = \"world\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        assert!(input.get(ArrowPayloadType::LogAttrs).is_none());
        let result = pipeline.execute(input).await.unwrap();

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("hello")),
                KeyValue::new("x", AnyValue::new_string("world")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("hello")),
                KeyValue::new("x", AnyValue::new_string("world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_assigning_to_resource_attributes_invalid_assignments() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend resource.attributes[\"y\"] = event_name";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains(
                "cannot assign data scope Record(Signal) to attributes NonRecord(ResourceAttrs)"
            ),
            "unexpected error message {}",
            err_msg
        );

        // ensure we can't assign from attributes
        let query = "logs | extend resource.attributes[\"y\"] = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("cannot assign data scope Attribute(Record(Signal), \"x\", []) to attributes NonRecord(ResourceAttrs)"),
            "unexpected error message {}",
            err_msg
        );

        // ensure we can't assign from attributes
        let query =
            "logs | extend resource.attributes[\"y\"] = instrumentation_scope.attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("cannot assign data scope Attribute(NonRecord(ScopeAttrs), \"x\", []) to attributes NonRecord(ResourceAttrs)"),
            "unexpected error message {}",
            err_msg
        );

        // ensure we detect invalid assignments if the assignment is somehow deeply nested in some
        // expression requiring join
        let query = "logs | extend resource.attributes[\"y\"] = resource.attributes[\"x\"] * attributes[\"y\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("cannot assign data scope Attribute(Record(Signal), \"y\", []) to attributes NonRecord(ResourceAttrs)"),
            "unexpected error message {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_assigning_to_scope_attributes_invalid_assignments() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend instrumentation_scope.attributes[\"y\"] = event_name";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains(
                "cannot assign data scope Record(Signal) to attributes NonRecord(ScopeAttrs)"
            ),
            "unexpected error message {}",
            err_msg
        );

        // ensure we can't assign from attributes
        let query = "logs | extend instrumentation_scope.attributes[\"y\"] = attributes[\"x\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let err = pipeline.execute(input.clone()).await.unwrap_err();
        let err_msg = err.to_string();
        assert!(
            err_msg.contains(
                "cannot assign data scope Attribute(Record(Signal), \"x\", []) to attributes NonRecord(ScopeAttrs)"
            ),
            "unexpected error message {}",
            err_msg
        );
    }

    #[tokio::test]
    async fn test_assigning_same_attribute_key_twice() {
        let logs_data = to_logs_data(vec![
            LogRecord::build().event_name("event1").finish(),
            LogRecord::build().event_name("event2").finish(),
        ]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let query = "logs | extend attributes[\"x\"] = \"a\", attributes[\"x\"] = \"b\"";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(input).await.unwrap();

        // assert the end result is from the 2nd assignment
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("x", AnyValue::new_string("b")),]
        );

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![KeyValue::new("x", AnyValue::new_string("b")),]
        );
    }

    async fn test_assigning_reassigning_attr_value_then_using_as_source<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("a"))])
                .event_name("event1")
                .finish(),
        ]);
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        // test both queries as they basically get parsed to the same thing
        let queries = [
            "logs | extend attributes[\"x\"] = \"b\", attributes[\"y\"] = attributes[\"x\"]",
            "logs | extend attributes[\"x\"] = \"b\" | extend attributes[\"y\"] = attributes[\"x\"]",
        ];

        for query in queries {
            let pipeline_expr = P::parse(query).unwrap().pipeline;
            let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
            let result = pipeline.execute(input.clone()).await.unwrap();

            let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
                panic!("invalid signal type");
            };
            let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
            assert_eq!(
                log_0.attributes,
                vec![
                    KeyValue::new("x", AnyValue::new_string("b")),
                    KeyValue::new("y", AnyValue::new_string("b"))
                ]
            );
        }
    }

    #[tokio::test]
    async fn test_assigning_reassigning_attr_value_then_using_as_source_opl_parser() {
        test_assigning_reassigning_attr_value_then_using_as_source::<OplParser>().await
    }

    #[tokio::test]
    async fn test_assigning_reassigning_attr_value_then_using_as_source_kql_parser() {
        test_assigning_reassigning_attr_value_then_using_as_source::<OplParser>().await
    }

    #[tokio::test]
    async fn test_assign_attribute_after_if_condition_rearranges_rows() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("w", AnyValue::new_string("a")),
                    KeyValue::new("x", AnyValue::new_string("a")),
                ])
                .event_name("event1")
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("w", AnyValue::new_string("a")),
                    KeyValue::new("x", AnyValue::new_string("b")),
                ])
                .event_name("event2")
                .finish(),
        ]);

        let query = r#"logs |
            if (event_name == "event2") {
                set attributes["y"] = "b2"
            } else {
                set attributes["y"] = "b1"
            } |
            set attributes["z"] = attributes["y"], attributes["w"] = attributes["y"]
        "#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();

        // Ordinarily (for readability) we'd just deserialize to OTLP and assert on all the
        // attributes for each log, but there's currently a bug in the OTLP deserialization so
        // for now we'll assert on the arrow batches manually:

        let logs = result.get(ArrowPayloadType::Logs).unwrap();

        let event_names = cast(
            logs.column_by_name(consts::EVENT_NAME).unwrap(),
            &DataType::Utf8,
        )
        .unwrap();
        let event_names_str = event_names.as_any().downcast_ref::<StringArray>().unwrap();
        let ids = logs
            .column_by_name(consts::ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();

        assert_eq!(event_names_str.value(0), "event2");
        assert_eq!(ids.value(0), 1);
        assert_eq!(event_names_str.value(1), "event1");
        assert_eq!(ids.value(1), 0);

        let log_attrs = result.get(ArrowPayloadType::LogAttrs).unwrap();

        let parent_id = log_attrs.column_by_name(consts::PARENT_ID).unwrap();

        let log_0_filter = eq(&parent_id, &UInt16Array::new_scalar(0)).unwrap();
        let log_0_attrs = filter_record_batch(log_attrs, &log_0_filter).unwrap();
        let log_1_filter = eq(&parent_id, &UInt16Array::new_scalar(1)).unwrap();
        let log_1_attrs = filter_record_batch(log_attrs, &log_1_filter).unwrap();

        let log0_keys = cast(
            log_0_attrs.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
            &DataType::Utf8,
        )
        .unwrap();
        let log0_vals = cast(
            log_0_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap(),
            &DataType::Utf8,
        )
        .unwrap();
        assert_eq!(
            log0_keys.as_ref(),
            &StringArray::from_iter_values(["w", "x", "y", "z"])
        );
        assert_eq!(
            log0_vals.as_ref(),
            &StringArray::from_iter_values(["b1", "a", "b1", "b1"])
        );

        let log_1_keys = cast(
            log_1_attrs.column_by_name(consts::ATTRIBUTE_KEY).unwrap(),
            &DataType::Utf8,
        )
        .unwrap();
        let log_1_vals = cast(
            log_1_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap(),
            &DataType::Utf8,
        )
        .unwrap();
        assert_eq!(
            log_1_keys.as_ref(),
            &StringArray::from_iter_values(["w", "x", "y", "z"])
        );
        assert_eq!(
            log_1_vals.as_ref(),
            &StringArray::from_iter_values(["b2", "b", "b2", "b2"])
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_new_type_removes_old_column_if_all_null() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"x\"] = 1.0";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();

        let result_attrs = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(result_attrs.column_by_name(consts::ATTRIBUTE_STR).is_none());

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("x", AnyValue::new_double(1.0)),]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_null_removes_old_column_if_all_null() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("y"))])
                .finish(),
        ]);

        let query = "logs | extend attributes[\"x\"] = attributes[\"z\"]";
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();

        let result_attrs = result.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(result_attrs.column_by_name(consts::ATTRIBUTE_STR).is_none());

        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("x", AnyValue { value: None })]
        );
    }

    async fn test_update_attr_to_hash_function_call_result_all_supported_types<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("str_attr", AnyValue::new_string("y")),
                    KeyValue::new("binary_attr", AnyValue::new_bytes(b"418")),
                ])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["str_attr"] = encode(sha256(attributes["str_attr"]), "hex"),
            attributes["binary_attr"] = encode(sha256(attributes["binary_attr"]), "hex")
        "#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new(
                    "str_attr",
                    AnyValue::new_string(
                        "a1fce4363854ff888cff4b8e7875d600c2682390412a8cf79b37d0b11148b0fa"
                    )
                ),
                KeyValue::new(
                    "binary_attr",
                    AnyValue::new_string(
                        "4c8d5b6c695d265fb63dd73f275a21043a5887b37cb4fea0552ecc7b417c8f88"
                    )
                )
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_hash_function_call_result_all_supported_types_opl_parser() {
        test_update_attr_to_hash_function_call_result_all_supported_types::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_hash_function_call_result_all_supported_types_kql_parser() {
        test_update_attr_to_hash_function_call_result_all_supported_types::<KqlParser>().await
    }

    async fn test_update_attr_to_md5_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("str_attr", AnyValue::new_string("y")),
                    KeyValue::new("binary_attr", AnyValue::new_bytes(b"418")),
                ])
                .finish(),
        ]);
        let query = r#"logs | extend
          attributes["str_attr"] = md5(attributes["str_attr"]),
          attributes["binary_attr"] = md5(attributes["binary_attr"])
      "#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("415290769594460e2e485922904f345d")
                ),
                KeyValue::new(
                    "binary_attr",
                    AnyValue::new_string("d1f255a373a3cef72e03aa9d980c7eca")
                )
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_md5_function_call_result_opl_parser() {
        test_update_attr_to_md5_function_call_result::<OplParser>().await
    }
    #[tokio::test]
    async fn test_update_attr_to_md5_function_call_result_kql_parser() {
        test_update_attr_to_md5_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_fnv_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["str_attr"] = fnv(attributes["str_attr"])"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                // FNV-1a 64-bit of "hello" interpreted as i64
                AnyValue::new_int(-6615550055289275125_i64)
            )]
        );
    }

    async fn test_update_attr_to_log_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("duration_ms", AnyValue::new_double(10.0)),
                    KeyValue::new("ratio", AnyValue::new_double(100.0)),
                ])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["log10_duration_ms"] = log10(attributes["duration_ms"]),
            attributes["log10_ratio"] = log10(attributes["ratio"])
        "#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(log_0.attributes.len(), 4);

        let log_duration_ms = log_0
            .attributes
            .iter()
            .find(|kv| kv.key == "log10_duration_ms")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|value| value.value.as_ref());
        let Some(any_value::Value::DoubleValue(log_duration_ms)) = log_duration_ms else {
            panic!("expected log10_duration_ms to be a double attribute");
        };
        assert_eq!(*log_duration_ms, 10.0f64.log10());

        let log_ratio = log_0
            .attributes
            .iter()
            .find(|kv| kv.key == "log10_ratio")
            .and_then(|kv| kv.value.as_ref())
            .and_then(|value| value.value.as_ref());
        let Some(any_value::Value::DoubleValue(log_ratio)) = log_ratio else {
            panic!("expected log10_ratio to be a double attribute");
        };
        assert_eq!(*log_ratio, 100.0f64.log10());
    }

    #[tokio::test]
    async fn test_update_attr_to_fnv_hash_function_call_result_opl_parser() {
        test_update_attr_to_fnv_hash_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_fnv_hash_function_call_result_kql_parser() {
        test_update_attr_to_fnv_hash_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_murmur3_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["str_attr"] = murmur3(attributes["str_attr"])"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                // MurmurHash3 32-bit of "hello" with seed=0
                AnyValue::new_int(613_153_351_i64)
            )]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_murmur3_hash_function_call_result_opl_parser() {
        test_update_attr_to_murmur3_hash_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_murmur3_hash_function_call_result_kql_parser() {
        test_update_attr_to_murmur3_hash_function_call_result::<KqlParser>().await
    }

    #[cfg(feature = "sha1-hash")]
    async fn test_update_attr_to_sha1_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query =
            r#"logs | extend attributes["str_attr"] = encode(sha1(attributes["str_attr"]), "hex")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                AnyValue::new_string("aaf4c61ddcc5e8a2dabede0f3b482cd9aea9434d")
            )]
        );
    }

    #[cfg(feature = "sha1-hash")]
    #[tokio::test]
    async fn test_update_attr_to_sha1_hash_function_call_result_opl_parser() {
        test_update_attr_to_sha1_hash_function_call_result::<OplParser>().await
    }

    #[cfg(feature = "sha1-hash")]
    #[tokio::test]
    async fn test_update_attr_to_sha1_hash_function_call_result_kql_parser() {
        test_update_attr_to_sha1_hash_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_sha512_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["str_attr"] = encode(sha512(attributes["str_attr"]), "hex")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                AnyValue::new_string(
                    "9b71d224bd62f3785d96d46ad3ea3d73319bfbc2890caadae2dff72519673ca72323c3d99ba5c11d7c7acc6e14b8c5da0c4663475c2e5c3adef46f73bcdec043"
                )
            )]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_sha512_hash_function_call_result_opl_parser() {
        test_update_attr_to_sha512_hash_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_sha512_hash_function_call_result_kql_parser() {
        test_update_attr_to_sha512_hash_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_xxh3_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["str_attr"] = xxh3(attributes["str_attr"])"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                AnyValue::new_int(-7685981735718036227_i64)
            )]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_xxh3_hash_function_call_result_opl_parser() {
        test_update_attr_to_xxh3_hash_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_xxh3_hash_function_call_result_kql_parser() {
        test_update_attr_to_xxh3_hash_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_xxh128_hash_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "str_attr",
                    AnyValue::new_string("hello"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["str_attr"] = encode(xxh128(attributes["str_attr"]), "hex")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new(
                "str_attr",
                AnyValue::new_string("b5e9c1ad071b3e7fc779cfaa5e523818")
            )]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_xxh128_hash_function_call_result_opl_parser() {
        test_update_attr_to_xxh128_hash_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_xxh128_hash_function_call_result_kql_parser() {
        test_update_attr_to_xxh128_hash_function_call_result::<KqlParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_log_function_call_result_opl_parser() {
        test_update_attr_to_log_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_log_function_call_result_kql_parser() {
        test_update_attr_to_log_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_substring_function_call_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["s1"] = substring(attributes["attr"], 0, 5),
            attributes["s2"] = substring(attributes["attr"], 6, 5),
            attributes["attr"] = substring(attributes["attr"], 4, 4)
        "#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("o wo")),
                KeyValue::new("s1", AnyValue::new_string("hello")),
                KeyValue::new("s2", AnyValue::new_string("world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_substring_function_call_result_opl_parser() {
        test_update_attr_to_substring_function_call_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_substring_function_call_result_kql_parser() {
        test_update_attr_to_substring_function_call_result::<KqlParser>().await
    }

    async fn test_update_attr_to_substring_function_call_result_with_no_end_index<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend
            attributes["s1"] = substring(attributes["attr"], 1),
            attributes["s2"] = substring(attributes["attr"], 6),
            attributes["attr"] = substring(attributes["attr"], 4)
        "#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("o world")),
                KeyValue::new("s1", AnyValue::new_string("ello world")),
                KeyValue::new("s2", AnyValue::new_string("world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_substring_function_call_result_with_no_end_index_opl_parser() {
        test_update_attr_to_substring_function_call_result_with_no_end_index::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_substring_function_call_result_with_no_end_index_kql_parser() {
        test_update_attr_to_substring_function_call_result_with_no_end_index::<KqlParser>().await
    }

    async fn test_set_attr_to_uuid_function_call_result<P: Parser>(
        fn_name: &str,
        expected_version: usize,
    ) {
        use std::collections::HashSet;

        let logs_data = to_logs_data(vec![
            LogRecord::build().finish(),
            LogRecord::build().finish(),
            LogRecord::build().finish(),
        ]);

        let query = format!(r#"logs | extend attributes["my.log.id"] = {fn_name}()"#);
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let log_records = &result_logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(log_records.len(), 3);

        let mut seen = HashSet::new();
        for log in log_records {
            let attrs = &log.attributes;
            assert_eq!(attrs.len(), 1, "expected one attribute on log: {attrs:?}");
            assert_eq!(attrs[0].key, "my.log.id");
            let any_value = attrs[0].value.as_ref().expect("attribute value");
            let str_value = match &any_value.value {
                Some(any_value::Value::StringValue(s)) => s.clone(),
                other => panic!("expected string value, got {other:?}"),
            };
            let parsed = ::uuid::Uuid::parse_str(&str_value)
                .unwrap_or_else(|e| panic!("expected valid UUID, got {str_value}: {e}"));
            assert_eq!(
                parsed.get_version_num(),
                expected_version,
                "expected v{expected_version} UUID, got {str_value}"
            );
            assert!(
                seen.insert(str_value.clone()),
                "expected distinct UUIDs per row, but {str_value} appeared twice"
            );
        }
    }

    #[tokio::test]
    async fn test_set_attr_to_uuid_v4_function_call_result_opl_parser() {
        test_set_attr_to_uuid_function_call_result::<OplParser>("uuid", 4).await
    }

    #[tokio::test]
    async fn test_set_attr_to_uuid_v4_function_call_result_kql_parser() {
        test_set_attr_to_uuid_function_call_result::<KqlParser>("uuid", 4).await
    }

    #[tokio::test]
    async fn test_set_attr_to_uuid_v7_function_call_result_opl_parser() {
        test_set_attr_to_uuid_function_call_result::<OplParser>("uuidv7", 7).await
    }

    #[tokio::test]
    async fn test_set_attr_to_uuid_v7_function_call_result_kql_parser() {
        test_set_attr_to_uuid_function_call_result::<KqlParser>("uuidv7", 7).await
    }

    async fn test_update_attr_to_concat_with_scalars<P: Parser>(concat_fn_name: &str) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("hello"))])
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend
            attributes["s1"] = {concat_fn_name}(attributes["attr"], " arrow"),
            attributes["s2"] = {concat_fn_name}(attributes["attr"], " ", "otel")
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello")),
                KeyValue::new("s1", AnyValue::new_string("hello arrow")),
                KeyValue::new("s2", AnyValue::new_string("hello otel")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_scalars_opl_parser() {
        test_update_attr_to_concat_with_scalars::<OplParser>("concat").await
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_scalars_parser() {
        test_update_attr_to_concat_with_scalars::<KqlParser>("strcat").await
    }

    async fn test_update_attr_to_concat_non_scalar_args<P: Parser>(concat_fn_name: &str) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .severity_text("ERROR")
                .event_name("error happen")
                .finish(),
            LogRecord::build()
                .severity_text("INFO")
                .event_name("info happen")
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend
            event_name = {concat_fn_name}(severity_text, " event: ", event_name)
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(log_0.event_name, "ERROR event: error happen");

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(log_1.event_name, "INFO event: info happen");
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_non_scalar_args_opl_parser() {
        test_update_attr_to_concat_non_scalar_args::<OplParser>("concat").await;
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_non_scalar_args_kql_parser() {
        test_update_attr_to_concat_non_scalar_args::<KqlParser>("strcat").await
    }

    #[tokio::test]
    async fn test_concat_nooargs_produces_empty_string() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("hello"))])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["s1"] = concat()"#;
        let pipeline_expr = OplParser::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello")),
                KeyValue::new("s1", AnyValue::new_string("")),
            ]
        );
    }

    #[tokio::test]
    async fn test_assign_containing_logical_expr() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("hello"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("world"))])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["result"] = attributes["attr"] == "hello""#;
        let pipeline_expr = OplParser::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello")),
                KeyValue::new("result", AnyValue::new_bool(true)),
            ]
        );

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("world")),
                KeyValue::new("result", AnyValue::new_bool(false)),
            ]
        );
    }

    async fn test_update_attr_to_concat_with_delim_with_scalars<P: Parser>(concat_fn_name: &str) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("hello"))])
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend
            attributes["s1"] = {concat_fn_name}(" ", attributes["attr"], "arrow"),
            attributes["s2"] = {concat_fn_name}(" ", attributes["attr"], "otel", "and", "datafusion")
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello")),
                KeyValue::new("s1", AnyValue::new_string("hello arrow")),
                KeyValue::new("s2", AnyValue::new_string("hello otel and datafusion")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_delim_with_scalars_opl_parser() {
        test_update_attr_to_concat_with_delim_with_scalars::<OplParser>("concat_ws").await;

        // also double check that "join" is an alias for "concat_ws"
        test_update_attr_to_concat_with_delim_with_scalars::<OplParser>("join").await;
    }

    async fn test_update_attr_to_concat_with_delim_with_non_scalar_args<P: Parser>(
        concat_fn_name: &str,
    ) {
        let logs_data = to_logs_data(vec![
            LogRecord::build().severity_text("ERROR").finish(),
            LogRecord::build().severity_text("INFO").finish(),
        ]);

        let query = format!(
            r#"logs | extend
            event_name = {concat_fn_name}(" ", "event with severity", severity_text, "happened")
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(log_0.event_name, "event with severity ERROR happened");

        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(log_1.event_name, "event with severity INFO happened");
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_delim_with_non_scalar_args_opl_parser() {
        test_update_attr_to_concat_with_delim_with_non_scalar_args::<OplParser>("concat_ws").await;
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_delim_with_non_scalar_args_kql_parser() {
        test_update_attr_to_concat_with_delim_with_non_scalar_args::<KqlParser>("strcat_delim")
            .await
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_delim_with_scalars_kql_parser() {
        test_update_attr_to_concat_with_delim_with_scalars::<KqlParser>("strcat_delim").await
    }

    #[tokio::test]
    async fn test_update_attr_to_concat_with_delim_no_strings() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr", AnyValue::new_string("hello"))])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["s1"] = concat_ws(" ")"#;
        let pipeline_expr = OplParser::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let input_attrs = input.get(ArrowPayloadType::LogAttrs).unwrap();
        assert!(input_attrs.column_by_name(consts::ATTRIBUTE_STR).is_some());

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello")),
                KeyValue::new("s1", AnyValue::new_string("")),
            ]
        );
    }

    async fn test_update_attr_to_replace_with_scalars<P: Parser>(replace_fn_name: &str) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend
            attributes["s1"] = {replace_fn_name}(attributes["attr"], "world", "arrow"),
            attributes["s2"] = {replace_fn_name}(attributes["attr"], "hello", "bonjour")
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello world")),
                KeyValue::new("s1", AnyValue::new_string("hello arrow")),
                KeyValue::new("s2", AnyValue::new_string("bonjour world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_replace_with_scalars_opl_parser() {
        test_update_attr_to_replace_with_scalars::<OplParser>("replace").await
    }

    #[tokio::test]
    async fn test_update_attr_to_replace_with_scalars_kql_parser() {
        test_update_attr_to_replace_with_scalars::<KqlParser>("replace_string").await
    }

    async fn test_update_attr_to_replace_with_non_scalar_args<P: Parser>(replace_fn_name: &str) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .severity_text("INFO")
                .event_name("event with severity {severity} happened")
                .finish(),
            LogRecord::build()
                .event_name("event with severity {severity} happened")
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend
            event_name = {replace_fn_name}(event_name, "{{severity}}", severity_text)
        "#
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(log_0.event_name, "event with severity INFO happened");
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(log_1.event_name, "");
    }

    #[tokio::test]
    async fn test_update_attr_to_replace_with_non_scalar_args_opl_parser() {
        test_update_attr_to_replace_with_non_scalar_args::<OplParser>("replace").await
    }

    #[tokio::test]
    async fn test_update_attr_to_replace_with_non_scalar_args_kql_parser() {
        test_update_attr_to_replace_with_non_scalar_args::<KqlParser>("replace_string").await
    }

    async fn test_update_attr_to_regexp_capture_with_scalars<P: Parser>(
        fn_name: &str,
        args: &[&str],
    ) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend attributes["s1"] = {fn_name}({})"#,
            args.join(", ")
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello world")),
                KeyValue::new("s1", AnyValue::new_string("world")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_scalars_opl_parser() {
        test_update_attr_to_regexp_capture_with_scalars::<OplParser>(
            "regexp_capture",
            &["attributes[\"attr\"]", "\".*hello (.*)$\"", "1"],
        )
        .await
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_scalars_kql_parser() {
        test_update_attr_to_regexp_capture_with_scalars::<KqlParser>(
            "extract",
            &["\".*hello (.*)$\"", "1", "attributes[\"attr\"]"],
        )
        .await
    }

    async fn test_update_attr_to_regexp_capture_with_named_group<P: Parser>(
        fn_name: &str,
        args: &[&str],
    ) {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend attributes["s1"] = {fn_name}({})"#,
            args.join(", ")
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello world")),
                KeyValue::new("s1", AnyValue::new_string("hello")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_named_group_parser() {
        test_update_attr_to_regexp_capture_with_named_group::<OplParser>(
            "regexp_capture",
            &[
                "attributes[\"attr\"]",
                "\".*(?P<greeting>.....+) \"",
                "\"greeting\"",
            ],
        )
        .await
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_named_group_kql_parser() {
        test_update_attr_to_regexp_capture_with_named_group::<KqlParser>(
            "extract",
            &[
                "\".*(?P<greeting>.....+) \"",
                "\"greeting\"",
                "attributes[\"attr\"]",
            ],
        )
        .await
    }

    async fn test_update_attr_to_regexp_capture_with_non_scalar_args<P: Parser>(
        fn_name: &str,
        args: &[&str],
    ) {
        // clearly this isn't a well formed batch of logs, but the test here is just to ensure
        // that some non-scalar args can be passed into the function call
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .event_name("hello world")
                .severity_text("(.).*")
                .severity_number(1)
                .finish(),
            LogRecord::build()
                .event_name("hello world")
                .severity_text(".(.)(..).*")
                .severity_number(2)
                .finish(),
        ]);

        let query = format!(
            r#"logs | extend event_name = {fn_name}({})"#,
            args.join(", ")
        );
        let pipeline_expr = P::parse_with_options(&query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        assert_eq!(
            &result_logs_data.resource_logs[0].scope_logs[0].log_records,
            &[
                LogRecord::build()
                    .event_name("h")
                    .severity_text("(.).*")
                    .severity_number(1)
                    .finish(),
                LogRecord::build()
                    .event_name("ll")
                    .severity_text(".(.)(..).*")
                    .severity_number(2)
                    .finish(),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_non_scalar_args_opl_parser() {
        test_update_attr_to_regexp_capture_with_non_scalar_args::<OplParser>(
            "regexp_capture",
            &["event_name", "severity_text", "severity_number"],
        )
        .await
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_capture_with_non_scalar_args_kql_parser() {
        test_update_attr_to_regexp_capture_with_non_scalar_args::<KqlParser>(
            "extract",
            &["severity_text", "severity_number", "event_name"],
        )
        .await
    }

    async fn test_update_attr_to_regexp_substring_func_call_with_scalars<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query =
            r#"logs | extend attributes["s1"] = regexp_substr(attributes["attr"], "hell.")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr", AnyValue::new_string("hello world")),
                KeyValue::new("s1", AnyValue::new_string("hello")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_regexp_substring_func_call_with_scalars_opl_parser() {
        test_update_attr_to_regexp_substring_func_call_with_scalars::<OplParser>().await
    }
    async fn test_set_attr_to_format_datetime_result<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .time_unix_nano(1_000_000_000_000_000_000u64) // 2001-09-09 01:46:40 UTC
                .finish(),
        ]);

        let query =
            r#"logs | extend attributes["date"] = format_datetime(time_unix_nano, "%Y-%m-%d")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("date", AnyValue::new_string("2001-09-09"))]
        );
    }

    #[tokio::test]
    async fn test_set_attr_to_format_datetime_result_opl_parser() {
        test_set_attr_to_format_datetime_result::<OplParser>().await
    }

    #[tokio::test]
    async fn test_set_attr_to_format_datetime_result_kql_parser() {
        test_set_attr_to_format_datetime_result::<KqlParser>().await
    }

    async fn test_update_attr_to_upper_case_function_call<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["attr"] = upper_case(attributes["attr"])"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("attr", AnyValue::new_string("HELLO WORLD"))]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_upper_case_function_call_opl_parser() {
        test_update_attr_to_upper_case_function_call::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_upper_case_function_call_kql_parser() {
        test_update_attr_to_upper_case_function_call::<KqlParser>().await
    }

    /// `extend` with `coalesce` across two attribute keys (see #2905).
    ///
    /// The second log uses explicit null `attr1` so the `attr1` attribute batch still has a row
    /// for that log (MultiJoin follows the first attribute argument's row set).
    ///
    /// The third log uses explicit null `attr1` and `attr2` so the join still has rows before
    /// the literal default `"foo"`.
    async fn test_update_attr_coalesce_function_call<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("attr1", AnyValue::new_string("X")),
                    KeyValue::new("attr2", AnyValue::new_string("Y")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("attr1", AnyValue { value: None }),
                    KeyValue::new("attr2", AnyValue::new_string("Z")),
                ])
                .finish(),
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("attr1", AnyValue { value: None }),
                    KeyValue::new("attr2", AnyValue { value: None }),
                ])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["attr3"] = coalesce(attributes["attr1"], attributes["attr2"], "foo")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![
                KeyValue::new("attr1", AnyValue::new_string("X")),
                KeyValue::new("attr2", AnyValue::new_string("Y")),
                KeyValue::new("attr3", AnyValue::new_string("X")),
            ]
        );
        let log_1 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[1];
        assert_eq!(
            log_1.attributes,
            vec![
                KeyValue::new("attr1", AnyValue { value: None }),
                KeyValue::new("attr2", AnyValue::new_string("Z")),
                KeyValue::new("attr3", AnyValue::new_string("Z")),
            ]
        );

        let log_2 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[2];
        assert_eq!(
            log_2.attributes,
            vec![
                KeyValue::new("attr1", AnyValue { value: None }),
                KeyValue::new("attr2", AnyValue { value: None }),
                KeyValue::new("attr3", AnyValue::new_string("foo")),
            ]
        );
    }

    #[tokio::test]
    async fn test_update_attr_coalesce_function_call_opl_parser() {
        test_update_attr_coalesce_function_call::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_coalesce_function_call_kql_parser() {
        test_update_attr_coalesce_function_call::<KqlParser>().await
    }

    /// `coalesce` must use an outer join so spans entirely missing the first attribute
    /// (no key present, not even an explicit null) are not dropped.
    async fn test_update_attr_coalesce_missing_attributes<P: Parser>() {
        let logs_data = to_logs_data(vec![
            // log 0: has attr1 -- coalesce picks attr1
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("attr1", AnyValue::new_string("X")),
                    KeyValue::new("attr2", AnyValue::new_string("Y")),
                ])
                .finish(),
            // log 1: attr1 absent entirely (no key), only attr2 -- coalesce must pick attr2
            LogRecord::build()
                .attributes(vec![KeyValue::new("attr2", AnyValue::new_string("Z"))])
                .finish(),
            // log 2: both absent -- coalesce falls through to the literal "foo"
            LogRecord::build().attributes(vec![]).finish(),
        ]);

        let query = r#"logs | extend attributes["attr3"] = coalesce(attributes["attr1"], attributes["attr2"], "foo")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };

        let records = &result_logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(records.len(), 3, "no logs should be dropped");

        assert_eq!(
            records[0].attributes,
            vec![
                KeyValue::new("attr1", AnyValue::new_string("X")),
                KeyValue::new("attr2", AnyValue::new_string("Y")),
                KeyValue::new("attr3", AnyValue::new_string("X")),
            ]
        );
        assert_eq!(
            records[1].attributes,
            vec![
                KeyValue::new("attr2", AnyValue::new_string("Z")),
                KeyValue::new("attr3", AnyValue::new_string("Z")),
            ]
        );
        assert_eq!(
            records[2].attributes,
            vec![KeyValue::new("attr3", AnyValue::new_string("foo"))]
        );
    }

    #[tokio::test]
    async fn test_update_attr_coalesce_missing_attributes_opl_parser() {
        test_update_attr_coalesce_missing_attributes::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_coalesce_missing_attributes_kql_parser() {
        test_update_attr_coalesce_missing_attributes::<KqlParser>().await
    }

    /// Runs `query` on `logs_data` and returns the log records of the first scope.
    async fn exec_coalesce_query<P: Parser>(query: &str, logs_data: LogsData) -> Vec<LogRecord> {
        let mut result = exec_logs_pipeline::<P>(query, logs_data).await;
        std::mem::take(&mut result.resource_logs[0].scope_logs[0].log_records)
    }

    /// Two logs where no record has the attribute `missing` (and the resource has no
    /// attributes): the first has attribute `y = "y0"` and body `"b0"`, the second only has
    /// body `"b1"`.
    fn logs_for_coalesce_absent_arg() -> LogsData {
        to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new("y", AnyValue::new_string("y0"))])
                .body(AnyValue::new_string("b0"))
                .finish(),
            LogRecord::build().body(AnyValue::new_string("b1")).finish(),
        ])
    }

    /// Asserts the result of `coalesce(<absent>, attributes["y"], body)` assigned to
    /// `attributes["x"]` on [`logs_for_coalesce_absent_arg`].
    fn assert_coalesce_fell_back_to_y_then_body(records: &[LogRecord]) {
        assert_eq!(records.len(), 2, "no logs should be dropped");
        assert_eq!(
            records[0].attributes,
            vec![
                KeyValue::new("y", AnyValue::new_string("y0")),
                KeyValue::new("x", AnyValue::new_string("y0")),
            ]
        );
        assert_eq!(
            records[1].attributes,
            vec![KeyValue::new("x", AnyValue::new_string("b1"))]
        );
    }

    /// Scenario: `coalesce` whose first argument is a record attribute that no record in the
    /// batch has, followed by a present attribute and the body (see #4300).
    /// Guarantees: the absent argument is treated as null for every record, so each record
    /// falls back to the first later argument that has a value (`y0` from the attribute on
    /// the first record, `b1` from the body on the second) instead of the result being null.
    async fn test_update_attr_coalesce_record_attr_absent_from_batch<P: Parser>() {
        let query = r#"logs | extend attributes["x"] = coalesce(attributes["missing"], attributes["y"], body)"#;
        let records = exec_coalesce_query::<P>(query, logs_for_coalesce_absent_arg()).await;
        assert_coalesce_fell_back_to_y_then_body(&records);
    }

    /// Scenario: Run the absent-record-attribute `coalesce` test with the OPL parser.
    /// Guarantees: OPL planning/evaluation falls back past the absent attribute.
    #[tokio::test]
    async fn test_update_attr_coalesce_record_attr_absent_from_batch_opl_parser() {
        test_update_attr_coalesce_record_attr_absent_from_batch::<OplParser>().await
    }

    /// Scenario: Run the absent-record-attribute `coalesce` test with the KQL parser.
    /// Guarantees: KQL planning/evaluation falls back past the absent attribute.
    #[tokio::test]
    async fn test_update_attr_coalesce_record_attr_absent_from_batch_kql_parser() {
        test_update_attr_coalesce_record_attr_absent_from_batch::<KqlParser>().await
    }

    /// Scenario: `coalesce` whose first argument is a resource attribute when the resource has
    /// no attributes at all, followed by a record attribute and the body.
    /// Guarantees: an absent resource attribute is treated as null, so each record falls back
    /// to the record attribute or the body.
    async fn test_update_attr_coalesce_resource_attr_absent_from_batch<P: Parser>() {
        let query = r#"logs | extend attributes["x"] = coalesce(resource.attributes["missing"], attributes["y"], body)"#;
        let records = exec_coalesce_query::<P>(query, logs_for_coalesce_absent_arg()).await;
        assert_coalesce_fell_back_to_y_then_body(&records);
    }

    /// Scenario: Run the absent-resource-attribute `coalesce` test with the OPL parser.
    /// Guarantees: OPL planning/evaluation falls back past the absent resource attribute.
    #[tokio::test]
    async fn test_update_attr_coalesce_resource_attr_absent_from_batch_opl_parser() {
        test_update_attr_coalesce_resource_attr_absent_from_batch::<OplParser>().await
    }

    /// Scenario: Run the absent-resource-attribute `coalesce` test with the KQL parser.
    /// Guarantees: KQL planning/evaluation falls back past the absent resource attribute.
    #[tokio::test]
    async fn test_update_attr_coalesce_resource_attr_absent_from_batch_kql_parser() {
        test_update_attr_coalesce_resource_attr_absent_from_batch::<KqlParser>().await
    }

    /// Scenario: `coalesce` whose first argument is a nested path under a record attribute
    /// that no record in the batch has.
    /// Guarantees: an absent nested attribute path is treated as null, so each record falls
    /// back to the record attribute or the body.
    #[tokio::test]
    async fn test_update_attr_coalesce_nested_attr_absent_from_batch() {
        let query = r#"logs | extend attributes["x"] = coalesce(attributes["missing"]["k"], attributes["y"], body)"#;
        let records = exec_coalesce_query::<OplParser>(query, logs_for_coalesce_absent_arg()).await;
        assert_coalesce_fell_back_to_y_then_body(&records);
    }

    /// Scenario: `coalesce` whose first argument is the body when no record in the batch has a
    /// body, followed by a record attribute present on every record (arguments joined across
    /// scopes), or only by root fields and literals (arguments evaluated in the record's own
    /// scope): another root field, a literal, or a root field and then a literal.
    /// Guarantees: an absent body is treated as null, so each record gets its own value from
    /// the next argument that has one.
    async fn test_update_attr_coalesce_body_absent_from_batch<P: Parser>() {
        for (query, expected) in [
            (
                r#"logs | extend attributes["x"] = coalesce(body, attributes["y"])"#,
                ["y0", "y1"],
            ),
            (
                r#"logs | extend attributes["x"] = coalesce(body, severity_text)"#,
                ["s0", "s1"],
            ),
            (
                r#"logs | extend attributes["x"] = coalesce(body, "foo")"#,
                ["foo", "foo"],
            ),
            (
                r#"logs | extend attributes["x"] = coalesce(body, event_name, "unknown")"#,
                ["e0", "unknown"],
            ),
        ] {
            let logs_data = to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("y0"))])
                    .severity_text("s0")
                    .event_name("e0")
                    .finish(),
                LogRecord::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("y1"))])
                    .severity_text("s1")
                    .finish(),
            ]);
            let records = exec_coalesce_query::<P>(query, logs_data).await;
            assert_eq!(records.len(), 2, "no logs should be dropped: {query}");
            for (i, record) in records.iter().enumerate() {
                assert_eq!(
                    record.attributes,
                    vec![
                        KeyValue::new("y", AnyValue::new_string(format!("y{i}"))),
                        KeyValue::new("x", AnyValue::new_string(expected[i])),
                    ],
                    "{query}"
                );
            }
        }
    }

    /// Scenario: Run the absent-body `coalesce` test with the OPL parser.
    /// Guarantees: OPL planning/evaluation falls back past the absent body.
    #[tokio::test]
    async fn test_update_attr_coalesce_body_absent_from_batch_opl_parser() {
        test_update_attr_coalesce_body_absent_from_batch::<OplParser>().await
    }

    /// Scenario: Run the absent-body `coalesce` test with the KQL parser.
    /// Guarantees: KQL planning/evaluation falls back past the absent body.
    #[tokio::test]
    async fn test_update_attr_coalesce_body_absent_from_batch_kql_parser() {
        test_update_attr_coalesce_body_absent_from_batch::<KqlParser>().await
    }

    /// Scenario: `coalesce` where every argument is absent from the whole batch, with two
    /// arguments (record and resource attributes) and with three (adding the body, which no
    /// record has).
    /// Guarantees: the pipeline does not fail and the result is null, so every record gets
    /// `attributes["x"]` with an empty value.
    async fn test_update_attr_coalesce_all_args_absent_from_batch<P: Parser>() {
        for query in [
            r#"logs | extend attributes["x"] = coalesce(attributes["missing"], resource.attributes["missing"])"#,
            r#"logs | extend attributes["x"] = coalesce(attributes["missing"], resource.attributes["missing"], body)"#,
        ] {
            let logs_data = to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("y0"))])
                    .finish(),
                LogRecord::build().finish(),
            ]);
            let records = exec_coalesce_query::<P>(query, logs_data).await;
            assert_eq!(records.len(), 2, "no logs should be dropped: {query}");
            assert_eq!(
                records[0].attributes,
                vec![
                    KeyValue::new("y", AnyValue::new_string("y0")),
                    KeyValue::new("x", AnyValue { value: None }),
                ],
                "{query}"
            );
            assert_eq!(
                records[1].attributes,
                vec![KeyValue::new("x", AnyValue { value: None })],
                "{query}"
            );
        }
    }

    /// Scenario: Run the all-absent `coalesce` test with the OPL parser.
    /// Guarantees: OPL planning/evaluation returns null without an error.
    #[tokio::test]
    async fn test_update_attr_coalesce_all_args_absent_from_batch_opl_parser() {
        test_update_attr_coalesce_all_args_absent_from_batch::<OplParser>().await
    }

    /// Scenario: Run the all-absent `coalesce` test with the KQL parser.
    /// Guarantees: KQL planning/evaluation returns null without an error.
    #[tokio::test]
    async fn test_update_attr_coalesce_all_args_absent_from_batch_kql_parser() {
        test_update_attr_coalesce_all_args_absent_from_batch::<KqlParser>().await
    }

    /// Scenario: `coalesce` where every argument before a trailing string literal is absent from
    /// the whole batch: a single record or resource attribute (evaluated in that attribute's own
    /// scope), two attribute arguments, or a nested `coalesce` whose own arguments are all
    /// absent.
    /// Guarantees: the absent arguments are treated as null, so every record gets the literal
    /// default instead of a null or an error.
    async fn test_update_attr_coalesce_absent_args_then_literal<P: Parser>() {
        for query in [
            r#"logs | extend attributes["x"] = coalesce(attributes["missing"], "foo")"#,
            r#"logs | extend attributes["x"] = coalesce(resource.attributes["missing"], "foo")"#,
            r#"logs | extend attributes["x"] = coalesce(attributes["missing1"], attributes["missing2"], "foo")"#,
            r#"logs | extend attributes["x"] = coalesce(coalesce(attributes["missing"], resource.attributes["missing"]), "foo")"#,
        ] {
            let logs_data = to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("y0"))])
                    .finish(),
                LogRecord::build().finish(),
            ]);
            let records = exec_coalesce_query::<P>(query, logs_data).await;
            assert_eq!(records.len(), 2, "no logs should be dropped: {query}");
            assert_eq!(
                records[0].attributes,
                vec![
                    KeyValue::new("y", AnyValue::new_string("y0")),
                    KeyValue::new("x", AnyValue::new_string("foo")),
                ],
                "{query}"
            );
            assert_eq!(
                records[1].attributes,
                vec![KeyValue::new("x", AnyValue::new_string("foo"))],
                "{query}"
            );
        }
    }

    /// Scenario: Run the absent-then-literal `coalesce` test with the OPL parser.
    /// Guarantees: OPL planning/evaluation falls back to the literal.
    #[tokio::test]
    async fn test_update_attr_coalesce_absent_args_then_literal_opl_parser() {
        test_update_attr_coalesce_absent_args_then_literal::<OplParser>().await
    }

    /// Scenario: Run the absent-then-literal `coalesce` test with the KQL parser.
    /// Guarantees: KQL planning/evaluation falls back to the literal.
    #[tokio::test]
    async fn test_update_attr_coalesce_absent_args_then_literal_kql_parser() {
        test_update_attr_coalesce_absent_args_then_literal::<KqlParser>().await
    }

    /// Scenario: assign `coalesce(resource.attributes[...], "foo")` back to a resource attribute
    /// on a batch with two resources and several logs per resource, both when every resource
    /// has the attribute and when no resource has it.
    /// Guarantees: each resource gets its own attribute value (the value stays in the resource's
    /// scope rather than being aligned to the logs), and when the attribute is absent from the
    /// whole batch every resource gets the literal.
    #[tokio::test]
    async fn test_set_resource_attr_coalesce_resource_attr_then_literal() {
        let logs_data = |r0: Vec<KeyValue>, r1: Vec<KeyValue>| {
            LogsData::new(vec![
                ResourceLogs::new(
                    Resource::build().attributes(r0).finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![LogRecord::build().finish(), LogRecord::build().finish()],
                    )],
                ),
                ResourceLogs::new(
                    Resource::build().attributes(r1).finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![
                            LogRecord::build().finish(),
                            LogRecord::build().finish(),
                            LogRecord::build().finish(),
                        ],
                    )],
                ),
            ])
        };
        let x_of = |logs_data: &LogsData| -> Vec<Option<KeyValue>> {
            logs_data
                .resource_logs
                .iter()
                .map(|r| {
                    r.resource
                        .as_ref()
                        .and_then(|r| r.attributes.iter().find(|kv| kv.key == "x").cloned())
                })
                .collect()
        };
        let x = |v: &str| Some(KeyValue::new("x", AnyValue::new_string(v)));

        let query =
            r#"logs | set resource.attributes["x"] = coalesce(resource.attributes["r"], "foo")"#;
        let result = exec_logs_pipeline::<OplParser>(
            query,
            logs_data(
                vec![KeyValue::new("r", AnyValue::new_string("r0"))],
                vec![KeyValue::new("r", AnyValue::new_string("r1"))],
            ),
        )
        .await;
        assert_eq!(x_of(&result), vec![x("r0"), x("r1")]);

        let query = r#"logs | set resource.attributes["x"] = coalesce(resource.attributes["missing"], "foo")"#;
        let result = exec_logs_pipeline::<OplParser>(
            query,
            logs_data(vec![KeyValue::new("q", AnyValue::new_string("q0"))], vec![]),
        )
        .await;
        assert_eq!(x_of(&result), vec![x("foo"), x("foo")]);
    }

    /// Scenario: assign `coalesce` over multiple resource attributes and a literal fallback to a
    /// resource attribute after filtering out an earlier resource so log IDs and resource IDs are
    /// no longer aligned.
    /// Guarantees: the coalesced result is not aligned to the root log ID space, so the resource
    /// attribute receives the fallback value rather than null.
    #[tokio::test]
    async fn test_set_resource_attr_coalesce_fallback_with_ids_not_aligned() {
        let mut logs_data1 = to_logs_data(vec![
            LogRecord::build()
                .event_name("hello.world")
                .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
                .finish(),
            LogRecord::build()
                .event_name("hello.world")
                .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
                .event_name("hello.world")
                .finish(),
        ]);
        logs_data1.resource_logs[0].resource = Some(
            Resource::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("baz1"))])
                .finish(),
        );

        let mut logs_data2 = to_logs_data(vec![
            LogRecord::build()
                .event_name("hello.world")
                .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
                .finish(),
            LogRecord::build()
                .attributes(vec![KeyValue::new("foo", AnyValue::new_string("baz"))])
                .event_name("hello.world")
                .finish(),
        ]);
        logs_data2.resource_logs[0].resource = Some(
            Resource::build()
                .attributes(vec![KeyValue::new("x", AnyValue::new_string("baz2"))])
                .finish(),
        );

        let batch = LogsData {
            resource_logs: vec![
                logs_data1.resource_logs.pop().unwrap(),
                logs_data2.resource_logs.pop().unwrap(),
            ],
        };

        let query = r#"signals |
            where resource.attributes["x"] == "baz2" |
            set resource.attributes["missing"] = coalesce(
                resource.attributes["albert"],
                resource.attributes["albert2"],
                "unknown"
            )"#;

        let result = exec_logs_pipeline::<OplParser>(query, batch).await;
        assert_eq!(result.resource_logs.len(), 1);
        for resource_log in result.resource_logs {
            let attr = resource_log
                .resource
                .as_ref()
                .unwrap()
                .attributes
                .iter()
                .find(|attr| attr == &&KeyValue::new("missing", AnyValue::new_string("unknown")));
            assert!(
                attr.is_some(),
                "expected missing=\"unknown\", got {:?}",
                resource_log.resource
            );
        }
    }

    /// Scenario: assign `coalesce` over multiple resource attributes and a literal fallback when
    /// log IDs are not aligned with resource IDs and resources have different combinations of
    /// present/absent attributes (including mixed types and missing first arg across the batch).
    /// Guarantees: each resource receives its own coalesced value without losing rows or
    /// misaligning against log IDs.
    #[tokio::test]
    async fn test_set_resource_attr_coalesce_partial_presence_with_ids_not_aligned() {
        let make_rl = |res_attrs: Vec<KeyValue>, num_logs: usize| {
            ResourceLogs::new(
                Resource::build().attributes(res_attrs).finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::default(),
                    (0..num_logs)
                        .map(|_| LogRecord::build().event_name("e").finish())
                        .collect::<Vec<_>>(),
                )],
            )
        };
        let batch = LogsData::new(vec![
            // Filtered out to shift remaining log IDs ([3..8]) away from resource IDs ([1..4])
            make_rl(vec![KeyValue::new("x", AnyValue::new_string("drop"))], 3),
            make_rl(
                vec![
                    KeyValue::new("x", AnyValue::new_string("keep")),
                    KeyValue::new("a", AnyValue::new_string("a1")),
                ],
                2,
            ),
            make_rl(
                vec![
                    KeyValue::new("x", AnyValue::new_string("keep")),
                    KeyValue::new("b", AnyValue::new_string("b2")),
                ],
                2,
            ),
            make_rl(vec![KeyValue::new("x", AnyValue::new_string("keep"))], 1),
        ]);

        let out_of = |logs: &LogsData| -> Vec<Option<AnyValue>> {
            logs.resource_logs
                .iter()
                .map(|rl| {
                    rl.resource
                        .as_ref()
                        .unwrap()
                        .attributes
                        .iter()
                        .find(|kv| kv.key == "out")
                        .and_then(|kv| kv.value.clone())
                })
                .collect()
        };

        // Partial presence across both a and b + literal fallback (with mixed int/string types)
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set resource.attributes["out"] = coalesce(
                resource.attributes["a"],
                resource.attributes["b"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch.clone()).await;
        assert_eq!(result.resource_logs.len(), 3);
        assert_eq!(
            out_of(&result),
            vec![
                Some(AnyValue::new_string("a1")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue::new_string("unknown")),
            ]
        );

        // First arg absent from whole batch, second arg present on only one resource
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set resource.attributes["out"] = coalesce(
                resource.attributes["missing"],
                resource.attributes["b"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch.clone()).await;
        assert_eq!(
            out_of(&result),
            vec![
                Some(AnyValue::new_string("unknown")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue::new_string("unknown")),
            ]
        );

        // No literal fallback: resource without a or b gets empty AnyValue
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set resource.attributes["out"] = coalesce(
                resource.attributes["a"],
                resource.attributes["b"]
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch.clone()).await;
        assert_eq!(
            out_of(&result),
            vec![
                Some(AnyValue::new_string("a1")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue { value: None }),
            ]
        );

        // Nested coalesce on resource attributes
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set resource.attributes["out"] = coalesce(
                coalesce(resource.attributes["missing"], resource.attributes["a"]),
                resource.attributes["b"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch.clone()).await;
        assert_eq!(
            out_of(&result),
            vec![
                Some(AnyValue::new_string("a1")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue::new_string("unknown")),
            ]
        );

        // Assigning resource-attribute coalesce to log attributes also propagates to every log
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set attributes["out"] = coalesce(
                resource.attributes["a"],
                resource.attributes["b"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch).await;
        let log_outs: Vec<Option<AnyValue>> = result
            .resource_logs
            .iter()
            .flat_map(|rl| rl.scope_logs.iter())
            .flat_map(|sl| sl.log_records.iter())
            .map(|lr| {
                lr.attributes
                    .iter()
                    .find(|kv| kv.key == "out")
                    .and_then(|kv| kv.value.clone())
            })
            .collect();
        assert_eq!(
            log_outs,
            vec![
                Some(AnyValue::new_string("a1")),
                Some(AnyValue::new_string("a1")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue::new_string("b2")),
                Some(AnyValue::new_string("unknown")),
            ]
        );
    }

    /// Scenario: assign `coalesce` over scope and resource attributes with a literal fallback to
    /// `instrumentation_scope.attributes` after filtering so scope, resource, and log IDs differ.
    /// Guarantees: scope attributes receive the coalesced scope/resource/fallback values in the
    /// scope ID space without misaligning to root log IDs.
    #[tokio::test]
    async fn test_set_scope_attr_coalesce_with_resource_fallback_and_ids_not_aligned() {
        let batch = LogsData::new(vec![
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("drop"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("s0").finish(),
                    vec![
                        LogRecord::build().event_name("e").finish(),
                        LogRecord::build().event_name("e").finish(),
                        LogRecord::build().event_name("e").finish(),
                    ],
                )],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![
                        KeyValue::new("x", AnyValue::new_string("keep")),
                        KeyValue::new("rb", AnyValue::new_string("from_res")),
                    ])
                    .finish(),
                vec![
                    ScopeLogs::new(
                        InstrumentationScope::build()
                            .name("s1")
                            .attributes(vec![KeyValue::new("sa", AnyValue::new_string("from_s1"))])
                            .finish(),
                        vec![
                            LogRecord::build().event_name("e").finish(),
                            LogRecord::build().event_name("e").finish(),
                        ],
                    ),
                    ScopeLogs::new(
                        InstrumentationScope::build().name("s2").finish(),
                        vec![LogRecord::build().event_name("e").finish()],
                    ),
                ],
            ),
            ResourceLogs::new(
                Resource::build()
                    .attributes(vec![KeyValue::new("x", AnyValue::new_string("keep"))])
                    .finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("s3").finish(),
                    vec![LogRecord::build().event_name("e").finish()],
                )],
            ),
        ]);

        let scope_out = |logs: &LogsData| -> Vec<(String, Option<AnyValue>)> {
            logs.resource_logs
                .iter()
                .flat_map(|rl| rl.scope_logs.iter())
                .map(|sl| {
                    let scope = sl.scope.as_ref().unwrap();
                    let val = scope
                        .attributes
                        .iter()
                        .find(|kv| kv.key == "out")
                        .and_then(|kv| kv.value.clone());
                    (scope.name.clone(), val)
                })
                .collect()
        };

        // Scope attrs + resource attr + literal fallback
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set instrumentation_scope.attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                resource.attributes["rb"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch.clone()).await;
        assert_eq!(
            scope_out(&result),
            vec![
                ("s1".into(), Some(AnyValue::new_string("from_s1"))),
                ("s2".into(), Some(AnyValue::new_string("from_res"))),
                ("s3".into(), Some(AnyValue::new_string("unknown"))),
            ]
        );

        // All scope attrs absent -> literal fallback
        let query = r#"signals |
            where resource.attributes["x"] == "keep" |
            set instrumentation_scope.attributes["out"] = coalesce(
                instrumentation_scope.attributes["m1"],
                instrumentation_scope.attributes["m2"],
                "unknown"
            )"#;
        let result = exec_logs_pipeline::<OplParser>(query, batch).await;
        assert_eq!(
            scope_out(&result),
            vec![
                ("s1".into(), Some(AnyValue::new_string("unknown"))),
                ("s2".into(), Some(AnyValue::new_string("unknown"))),
                ("s3".into(), Some(AnyValue::new_string("unknown"))),
            ]
        );
    }

    /// Scenario: two different resources share the same deduplicated `InstrumentationScope` (and
    /// thus the same `scope.id` in OTAP) while having different `resource.attributes["rb"]` values.
    /// Guarantees: assigning `coalesce(instrumentation_scope.attributes["missing"],
    /// resource.attributes["rb"], "unknown")` to log attributes preserves each log's own resource
    /// value instead of collapsing both resources onto a single shared scope row.
    #[tokio::test]
    async fn test_set_log_attr_coalesce_shared_scope_id_across_resources() {
        use std::sync::Arc;

        use arrow::array::{
            ArrayRef, AsArray, RecordBatch, StringArray, StructArray, UInt8Array, UInt16Array,
        };
        use arrow::datatypes::{DataType, Field, Fields, Schema, UInt16Type};
        use otel_arrow_dfe_pdata::OtapArrowRecords;
        use otel_arrow_dfe_pdata::otap::Logs;
        use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
        use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
        use otel_arrow_dfe_pdata::schema::consts::metadata;
        use otel_arrow_dfe_pdata::schema::update_field_metadata;

        // Build an OTAP logs batch where two logs belong to different resources (0 and 1)
        // that share the same deduplicated scope.id (0).
        let resource_struct = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]),
            vec![Arc::new(UInt16Array::from(vec![0u16, 1u16])) as ArrayRef],
            None,
        );
        let scope_struct = StructArray::new(
            Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]),
            vec![Arc::new(UInt16Array::from(vec![0u16, 0u16])) as ArrayRef],
            None,
        );
        let root_rb = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ID, DataType::UInt16, true),
                Field::new(consts::EVENT_NAME, DataType::Utf8, true),
                Field::new(consts::RESOURCE, resource_struct.data_type().clone(), true),
                Field::new(consts::SCOPE, scope_struct.data_type().clone(), true),
            ])),
            vec![
                Arc::new(UInt16Array::from(vec![10u16, 11u16])),
                Arc::new(StringArray::from(vec!["log0", "log1"])),
                Arc::new(resource_struct),
                Arc::new(scope_struct),
            ],
        )
        .unwrap();

        let res_attrs_schema = update_field_metadata(
            &Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ]),
            consts::PARENT_ID,
            metadata::COLUMN_ENCODING,
            metadata::encodings::PLAIN,
        );
        let res_attrs = RecordBatch::try_new(
            Arc::new(res_attrs_schema),
            vec![
                Arc::new(UInt16Array::from(vec![0u16, 1u16])),
                Arc::new(StringArray::from(vec!["rb", "rb"])),
                Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8; 2])),
                Arc::new(StringArray::from(vec!["r0", "r1"])),
            ],
        )
        .unwrap();

        let mut otap = OtapArrowRecords::Logs(Logs::default());
        otap.set(ArrowPayloadType::Logs, root_rb).unwrap();
        otap.set(ArrowPayloadType::ResourceAttrs, res_attrs)
            .unwrap();

        let query = r#"logs | set attributes["out"] = coalesce(
            instrumentation_scope.attributes["missing"],
            resource.attributes["rb"],
            "unknown"
        )"#;
        let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
        let result = pipeline.execute(otap).await.unwrap();

        let log_attrs = result.get(ArrowPayloadType::LogAttrs).unwrap();
        let pids = log_attrs
            .column_by_name(consts::PARENT_ID)
            .unwrap()
            .as_primitive::<UInt16Type>();
        let strs = log_attrs.column_by_name(consts::ATTRIBUTE_STR).unwrap();
        let mut outs: Vec<(u16, String)> = (0..log_attrs.num_rows())
            .map(|i| {
                let v = match strs.data_type() {
                    DataType::Utf8 => strs.as_string::<i32>().value(i).to_string(),
                    DataType::Dictionary(_, _) => {
                        let d = strs.as_dictionary::<UInt16Type>();
                        d.values()
                            .as_string::<i32>()
                            .value(d.keys().value(i) as usize)
                            .to_string()
                    }
                    other => panic!("unexpected str type {other:?}"),
                };
                (pids.value(i), v)
            })
            .collect();
        outs.sort_by_key(|(id, _)| *id);
        assert_eq!(outs, vec![(10, "r0".to_string()), (11, "r1".to_string())]);
    }

    /// Scenario: assign `coalesce` over scope (or mixed scope + resource) attributes when the root
    /// batch's `scope.id` column is partially null (`[7, null]`), all-null (`[null, null]`), or
    /// missing entirely — both when assigning to log attributes and when assigning to scope
    /// attributes.
    /// Guarantees: rows with null or missing parent IDs still receive fallback (or present
    /// resource-attribute) values when assigning to log attributes, and non-null scope IDs still
    /// receive their coalesced values when assigning to scope attributes.
    #[tokio::test]
    async fn test_coalesce_with_partially_null_all_null_and_missing_parent_ids() {
        use std::sync::Arc;

        use arrow::array::{
            Array, ArrayRef, AsArray, RecordBatch, StringArray, StructArray, UInt8Array,
            UInt16Array,
        };
        use arrow::datatypes::{DataType, Field, Fields, Schema, UInt8Type, UInt16Type};
        use otel_arrow_dfe_pdata::OtapArrowRecords;
        use otel_arrow_dfe_pdata::otap::Logs;
        use otel_arrow_dfe_pdata::otlp::attributes::AttributeValueType;
        use otel_arrow_dfe_pdata::proto::opentelemetry::arrow::v1::ArrowPayloadType;
        use otel_arrow_dfe_pdata::schema::consts::metadata;
        use otel_arrow_dfe_pdata::schema::update_field_metadata;

        let build_attrs_batch = |parent_ids: Vec<u16>, keys: Vec<&str>, vals: Vec<&str>| {
            let n = parent_ids.len();
            let schema = Arc::new(update_field_metadata(
                &Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                    Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
                ]),
                consts::PARENT_ID,
                metadata::COLUMN_ENCODING,
                metadata::encodings::PLAIN,
            ));
            RecordBatch::try_new(
                schema,
                vec![
                    Arc::new(UInt16Array::from(parent_ids)),
                    Arc::new(StringArray::from(keys)),
                    Arc::new(UInt8Array::from(vec![AttributeValueType::Str as u8; n])),
                    Arc::new(StringArray::from(vals)),
                ],
            )
            .unwrap()
        };

        let build_otap = |log_ids: Vec<u16>,
                          resource_ids: Option<Vec<Option<u16>>>,
                          scope_ids: Option<Vec<Option<u16>>>,
                          res_attrs: Option<RecordBatch>,
                          scope_attrs: Option<RecordBatch>| {
            let mut fields = vec![Field::new(consts::ID, DataType::UInt16, true)];
            let mut cols: Vec<ArrayRef> = vec![Arc::new(UInt16Array::from(log_ids))];

            if let Some(r_ids) = resource_ids {
                let id_arr: ArrayRef = Arc::new(UInt16Array::from(r_ids));
                let struct_arr = StructArray::new(
                    Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]),
                    vec![id_arr],
                    None,
                );
                fields.push(Field::new(
                    consts::RESOURCE,
                    struct_arr.data_type().clone(),
                    true,
                ));
                cols.push(Arc::new(struct_arr));
            }

            if let Some(s_ids) = scope_ids {
                let id_arr: ArrayRef = Arc::new(UInt16Array::from(s_ids));
                let struct_arr = StructArray::new(
                    Fields::from(vec![Field::new(consts::ID, DataType::UInt16, true)]),
                    vec![id_arr],
                    None,
                );
                fields.push(Field::new(
                    consts::SCOPE,
                    struct_arr.data_type().clone(),
                    true,
                ));
                cols.push(Arc::new(struct_arr));
            }

            let root_rb = RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap();
            let mut records = OtapArrowRecords::Logs(Logs::default());
            records.set(ArrowPayloadType::Logs, root_rb).unwrap();
            if let Some(rb) = res_attrs {
                records.set(ArrowPayloadType::ResourceAttrs, rb).unwrap();
            }
            if let Some(rb) = scope_attrs {
                records.set(ArrowPayloadType::ScopeAttrs, rb).unwrap();
            }
            records
        };

        let attr_str_by_parent = |records: &OtapArrowRecords,
                                  pt: ArrowPayloadType,
                                  key: &str|
         -> Vec<(u16, Option<String>)> {
            let rb = records.get(pt).unwrap();
            let pids = rb
                .column_by_name(consts::PARENT_ID)
                .unwrap()
                .as_primitive::<UInt16Type>();
            let keys = rb.column_by_name(consts::ATTRIBUTE_KEY).unwrap();
            let strs = rb.column_by_name(consts::ATTRIBUTE_STR);
            let mut pairs = Vec::new();
            for i in 0..rb.num_rows() {
                let k = match keys.data_type() {
                    DataType::Utf8 => keys.as_string::<i32>().value(i),
                    DataType::Dictionary(_, _) => {
                        let d = keys.as_dictionary::<UInt8Type>();
                        d.values()
                            .as_string::<i32>()
                            .value(d.keys().value(i) as usize)
                    }
                    other => panic!("unexpected key type {other:?}"),
                };
                if k == key {
                    let v = strs.and_then(|col| {
                        if col.is_null(i) {
                            None
                        } else {
                            match col.data_type() {
                                DataType::Utf8 => Some(col.as_string::<i32>().value(i).to_string()),
                                DataType::Dictionary(_, _) => {
                                    let d = col.as_dictionary::<UInt16Type>();
                                    Some(
                                        d.values()
                                            .as_string::<i32>()
                                            .value(d.keys().value(i) as usize)
                                            .to_string(),
                                    )
                                }
                                other => panic!("unexpected str type {other:?}"),
                            }
                        }
                    });
                    pairs.push((pids.value(i), v));
                }
            }
            pairs.sort_by_key(|(id, _)| *id);
            pairs
        };

        async fn run(query: &str, input: OtapArrowRecords) -> OtapArrowRecords {
            let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
            let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
            pipeline.execute(input).await.unwrap()
        }

        // 1. Partially null scope IDs [7, null], log IDs [10, 11]:
        //    - Assigning to log attributes gives log 10 "from_7" and log 11 "unknown".
        //    - Assigning to scope attributes gives scope 7 "from_7" without misaligning to log IDs.
        let partial_null_batch = || {
            build_otap(
                vec![10, 11],
                Some(vec![Some(0), Some(0)]),
                Some(vec![Some(7), None]),
                Some(build_attrs_batch(vec![0], vec!["rb"], vec!["from_res"])),
                Some(build_attrs_batch(vec![7], vec!["sa"], vec!["from_7"])),
            )
        };

        let res = run(
            r#"logs | set attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                instrumentation_scope.attributes["sb"],
                "unknown"
            )"#,
            partial_null_batch(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
            vec![
                (10, Some("from_7".to_string())),
                (11, Some("unknown".to_string())),
            ]
        );

        let res = run(
            r#"logs | set instrumentation_scope.attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                instrumentation_scope.attributes["sb"],
                "unknown"
            )"#,
            partial_null_batch(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::ScopeAttrs, "out"),
            vec![(7, Some("from_7".to_string()))]
        );

        // Partially null scope IDs [7, 8, null] where only scope 8 has "sa":
        // scope 7 gets "unknown", scope 8 gets "from_8", and log with null scope gets "unknown".
        let partial_null_3 = || {
            build_otap(
                vec![10, 11, 12],
                Some(vec![Some(0), Some(0), Some(0)]),
                Some(vec![Some(7), Some(8), None]),
                None,
                Some(build_attrs_batch(vec![8], vec!["sa"], vec!["from_8"])),
            )
        };
        let res = run(
            r#"logs | set instrumentation_scope.attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                instrumentation_scope.attributes["sb"],
                "unknown"
            )"#,
            partial_null_3(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::ScopeAttrs, "out"),
            vec![
                (7, Some("unknown".to_string())),
                (8, Some("from_8".to_string())),
            ]
        );

        // 2. All-null scope IDs [null, null] (even with orphan ScopeAttrs rows):
        //    - Scope-only coalesce falls back to "unknown" for both logs.
        //    - Mixed scope + resource coalesce preserves the present resource attribute value.
        let all_null_scope = || {
            build_otap(
                vec![10, 11],
                Some(vec![Some(0), Some(0)]),
                Some(vec![None, None]),
                Some(build_attrs_batch(vec![0], vec!["rb"], vec!["from_res"])),
                Some(build_attrs_batch(vec![99], vec!["sa"], vec!["orphan"])),
            )
        };
        let res = run(
            r#"logs | set attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                instrumentation_scope.attributes["sb"],
                "unknown"
            )"#,
            all_null_scope(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
            vec![
                (10, Some("unknown".to_string())),
                (11, Some("unknown".to_string())),
            ]
        );

        let res = run(
            r#"logs | set attributes["out"] = coalesce(
                instrumentation_scope.attributes["sa"],
                resource.attributes["rb"],
                "unknown"
            )"#,
            all_null_scope(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
            vec![
                (10, Some("from_res".to_string())),
                (11, Some("from_res".to_string())),
            ]
        );

        // 3. Missing scope column entirely (both without and with orphan ScopeAttrs rows):
        //    - Scope-only coalesce falls back to "unknown".
        //    - Mixed scope + resource coalesce preserves the present resource attribute value.
        for orphan_scope in [
            None,
            Some(build_attrs_batch(vec![99], vec!["sa"], vec!["orphan"])),
        ] {
            let missing_scope = || {
                build_otap(
                    vec![10, 11],
                    Some(vec![Some(0), Some(0)]),
                    None,
                    Some(build_attrs_batch(vec![0], vec!["rb"], vec!["from_res"])),
                    orphan_scope.clone(),
                )
            };

            let res = run(
                r#"logs | set attributes["out"] = coalesce(
                    instrumentation_scope.attributes["sa"],
                    instrumentation_scope.attributes["sb"],
                    "unknown"
                )"#,
                missing_scope(),
            )
            .await;
            assert_eq!(
                attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
                vec![
                    (10, Some("unknown".to_string())),
                    (11, Some("unknown".to_string())),
                ]
            );

            let res = run(
                r#"logs | set attributes["out"] = coalesce(
                    instrumentation_scope.attributes["sa"],
                    resource.attributes["rb"],
                    "unknown"
                )"#,
                missing_scope(),
            )
            .await;
            assert_eq!(
                attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
                vec![
                    (10, Some("from_res".to_string())),
                    (11, Some("from_res".to_string())),
                ]
            );
        }

        // 4. Partially null resource IDs [7, null] with misaligned log IDs [10, 11]:
        let partial_null_res = || {
            build_otap(
                vec![10, 11],
                Some(vec![Some(7), None]),
                Some(vec![Some(0), Some(0)]),
                Some(build_attrs_batch(vec![7], vec!["a"], vec!["from_r7"])),
                None,
            )
        };
        let res = run(
            r#"logs | set attributes["out"] = coalesce(
                resource.attributes["a"],
                resource.attributes["b"],
                "unknown"
            )"#,
            partial_null_res(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::LogAttrs, "out"),
            vec![
                (10, Some("from_r7".to_string())),
                (11, Some("unknown".to_string())),
            ]
        );
        let res = run(
            r#"logs | set resource.attributes["out"] = coalesce(
                resource.attributes["a"],
                resource.attributes["b"],
                "unknown"
            )"#,
            partial_null_res(),
        )
        .await;
        assert_eq!(
            attr_str_by_parent(&res, ArrowPayloadType::ResourceAttrs, "out"),
            vec![(7, Some("from_r7".to_string()))]
        );
    }

    /// Scenario: reuse a single pipeline assigning `coalesce(resource.attributes["a"],
    /// resource.attributes["b"], "unknown")` to a resource attribute across batches where the
    /// attributes are absent in one batch and present (with mixed types) in another, in both
    /// orders.
    /// Guarantees: cached physical expressions from an all-absent batch do not corrupt or fail
    /// subsequent batches where the attributes are present, and vice versa.
    #[tokio::test]
    async fn test_set_resource_attr_coalesce_absent_then_present_across_batches() {
        let absent = || {
            LogsData::new(vec![
                ResourceLogs::new(
                    Resource::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("drop"))])
                        .finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![LogRecord::build().finish(), LogRecord::build().finish()],
                    )],
                ),
                ResourceLogs::new(
                    Resource::build()
                        .attributes(vec![KeyValue::new("x", AnyValue::new_string("keep"))])
                        .finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![LogRecord::build().finish()],
                    )],
                ),
            ])
        };
        let present = || {
            LogsData::new(vec![
                ResourceLogs::new(
                    Resource::build()
                        .attributes(vec![
                            KeyValue::new("x", AnyValue::new_string("keep")),
                            KeyValue::new("a", AnyValue::new_string("a0")),
                        ])
                        .finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![LogRecord::build().finish()],
                    )],
                ),
                ResourceLogs::new(
                    Resource::build()
                        .attributes(vec![
                            KeyValue::new("x", AnyValue::new_string("keep")),
                            KeyValue::new("b", AnyValue::new_string("b1")),
                        ])
                        .finish(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![LogRecord::build().finish()],
                    )],
                ),
            ])
        };
        let out_of = |logs: LogsData| -> Vec<Option<AnyValue>> {
            logs.resource_logs
                .iter()
                .map(|rl| {
                    rl.resource
                        .as_ref()
                        .unwrap()
                        .attributes
                        .iter()
                        .find(|kv| kv.key == "out")
                        .and_then(|kv| kv.value.clone())
                })
                .collect()
        };

        for (query, when_absent, when_present) in [
            (
                r#"signals |
                    where resource.attributes["x"] == "keep" |
                    set resource.attributes["out"] = coalesce(
                        resource.attributes["a"],
                        resource.attributes["b"],
                        "unknown"
                    )"#,
                vec![Some(AnyValue::new_string("unknown"))],
                vec![
                    Some(AnyValue::new_string("a0")),
                    Some(AnyValue::new_string("b1")),
                ],
            ),
            (
                r#"signals |
                    where resource.attributes["x"] == "keep" |
                    set resource.attributes["out"] = coalesce(
                        resource.attributes["a"],
                        resource.attributes["b"]
                    )"#,
                vec![Some(AnyValue { value: None })],
                vec![
                    Some(AnyValue::new_string("a0")),
                    Some(AnyValue::new_string("b1")),
                ],
            ),
        ] {
            for absent_first in [true, false] {
                let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
                let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
                let batches = if absent_first {
                    vec![(absent(), &when_absent), (present(), &when_present)]
                } else {
                    vec![(present(), &when_present), (absent(), &when_absent)]
                };

                for (input, expected) in batches {
                    let result = pipeline
                        .execute(otlp_to_otap(&OtlpProtoMessage::Logs(input)))
                        .await
                        .unwrap();
                    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
                        panic!("invalid signal type");
                    };
                    assert_eq!(
                        &out_of(result),
                        expected,
                        "{query} absent_first={absent_first}"
                    );
                }
            }
        }
    }

    /// Scenario: one pipeline runs `coalesce` on a batch where an argument is absent and then on
    /// a batch where it is present, and the reverse, for arguments joined across scopes, root
    /// fields only, and an attribute with a literal.
    /// Guarantees: every batch gets its own correct result: evaluating a batch where an argument
    /// is absent (as a null column or a null row) doesn't change how a later batch with the
    /// argument present is evaluated, and vice versa.
    #[tokio::test]
    async fn test_update_attr_coalesce_absent_then_present_across_batches() {
        let absent = || {
            to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("y", AnyValue::new_string("y0"))])
                    .severity_text("s0")
                    .finish(),
                LogRecord::build().severity_text("s1").finish(),
            ])
        };
        let present = || {
            to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("a", AnyValue::new_string("a0"))])
                    .body(AnyValue::new_string("b0"))
                    .finish(),
                LogRecord::build()
                    .attributes(vec![KeyValue::new("a", AnyValue::new_int(7))])
                    .body(AnyValue::new_int(3))
                    .finish(),
            ])
        };
        let x_of = |logs_data: LogsData| -> Vec<Option<AnyValue>> {
            logs_data.resource_logs[0].scope_logs[0]
                .log_records
                .iter()
                .map(|l| {
                    l.attributes
                        .iter()
                        .find(|kv| kv.key == "x")
                        .and_then(|kv| kv.value.clone())
                })
                .collect()
        };
        let s = |v: &str| Some(AnyValue::new_string(v));
        let null = || Some(AnyValue { value: None });

        for (query, when_absent, when_present) in [
            (
                r#"logs | set attributes["x"] = coalesce(attributes["a"], attributes["y"], body)"#,
                vec![s("y0"), null()],
                vec![s("a0"), Some(AnyValue::new_int(7))],
            ),
            (
                r#"logs | set attributes["x"] = coalesce(body, severity_text)"#,
                vec![s("s0"), s("s1")],
                vec![s("b0"), Some(AnyValue::new_int(3))],
            ),
            (
                r#"logs | set attributes["x"] = coalesce(attributes["a"], "foo")"#,
                vec![s("foo"), s("foo")],
                vec![s("a0"), Some(AnyValue::new_int(7))],
            ),
        ] {
            for absent_first in [true, false] {
                let pipeline_expr = OplParser::parse(query).unwrap().pipeline;
                let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
                let order = if absent_first {
                    [(absent(), &when_absent), (present(), &when_present)]
                } else {
                    [(present(), &when_present), (absent(), &when_absent)]
                };
                for (input, expected) in order {
                    let result = pipeline
                        .execute(otlp_to_otap(&OtlpProtoMessage::Logs(input)))
                        .await
                        .unwrap();
                    let OtlpProtoMessage::Logs(result) = otap_to_otlp(&result) else {
                        panic!("invalid signal type");
                    };
                    assert_eq!(
                        &x_of(result),
                        expected,
                        "{query} absent_first={absent_first}"
                    );
                }
            }
        }
    }

    /// Scenario: assign `coalesce` to the root `severity_text` column where every argument is
    /// absent from the whole batch, and where absent arguments are followed by a literal.
    /// Guarantees: the all-absent result is assigned as null (clearing `severity_text`) without
    /// a type error, and the literal fallback is assigned to every record.
    #[tokio::test]
    async fn test_set_root_column_coalesce_absent_args() {
        for (query, expected) in [
            (
                r#"logs | set severity_text = coalesce(attributes["missing"], resource.attributes["missing"])"#,
                "",
            ),
            (
                r#"logs | set severity_text = coalesce(attributes["missing"], "foo")"#,
                "foo",
            ),
        ] {
            let logs_data = to_logs_data(vec![
                LogRecord::build().severity_text("s0").finish(),
                LogRecord::build().severity_text("s1").finish(),
            ]);
            let records = exec_coalesce_query::<OplParser>(query, logs_data).await;
            assert_eq!(records.len(), 2, "no logs should be dropped: {query}");
            assert!(
                records.iter().all(|r| r.severity_text == expected),
                "{query}: {records:?}"
            );
        }
    }

    /// Scenario: assign `coalesce` to the `instrumentation_scope.name` struct field where every
    /// argument is absent from the whole batch, and where absent arguments are followed by a
    /// literal.
    /// Guarantees: the all-absent result is assigned as null (clearing the scope name) without
    /// a type error, and the literal fallback is assigned to the scope.
    #[tokio::test]
    async fn test_set_struct_field_coalesce_absent_args() {
        for (query, expected) in [
            (
                r#"logs | set instrumentation_scope.name = coalesce(instrumentation_scope.attributes["missing"], resource.attributes["missing"])"#,
                "",
            ),
            (
                r#"logs | set instrumentation_scope.name = coalesce(instrumentation_scope.attributes["missing"], "foo")"#,
                "foo",
            ),
        ] {
            let logs_data = LogsData::new(vec![ResourceLogs::new(
                Resource::build().finish(),
                vec![ScopeLogs::new(
                    InstrumentationScope::build().name("scope1").finish(),
                    vec![
                        LogRecord::build().event_name("event1").finish(),
                        LogRecord::build().event_name("event2").finish(),
                    ],
                )],
            )]);
            let result = exec_logs_pipeline::<OplParser>(query, logs_data).await;
            let scope_logs = &result.resource_logs[0].scope_logs[0];
            assert_eq!(
                scope_logs.log_records.len(),
                2,
                "no logs should be dropped: {query}"
            );
            let scope_name = scope_logs
                .scope
                .as_ref()
                .map(|s| s.name.as_str())
                .unwrap_or_default();
            assert_eq!(scope_name, expected, "{query}");
        }
    }

    async fn test_update_attr_to_lower_case_function_call<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("HELLO WORLD"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["attr"] = lower_case(attributes["attr"])"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));
        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("attr", AnyValue::new_string("hello world"))]
        );
    }

    #[tokio::test]
    async fn test_update_attr_to_lower_case_function_call_opl_parser() {
        test_update_attr_to_lower_case_function_call::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_to_lower_case_function_call_kql_parser() {
        test_update_attr_to_lower_case_function_call::<KqlParser>().await
    }

    async fn test_update_attr_using_ltrim<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("   hello world"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["attr"] = ltrim(attributes["attr"], " ")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("attr", AnyValue::new_string("hello world"))]
        );
    }

    #[tokio::test]
    async fn test_update_attr_using_ltrim_opl_parser() {
        test_update_attr_using_ltrim::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_using_ltrim_kql_parser() {
        test_update_attr_using_ltrim::<KqlParser>().await
    }

    async fn test_update_attr_using_rtrim<P: Parser>() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "attr",
                    AnyValue::new_string("hello world\n\n"),
                )])
                .finish(),
        ]);

        let query = r#"logs | extend attributes["attr"] = rtrim(attributes["attr"], "\n")"#;
        let pipeline_expr = P::parse_with_options(query, default_parser_options())
            .unwrap()
            .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let input = otlp_to_otap(&OtlpProtoMessage::Logs(logs_data));

        let result = pipeline.execute(input).await.unwrap();
        let OtlpProtoMessage::Logs(result_logs_data) = otap_to_otlp(&result) else {
            panic!("invalid signal type");
        };
        let log_0 = &result_logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert_eq!(
            log_0.attributes,
            vec![KeyValue::new("attr", AnyValue::new_string("hello world"))]
        );
    }

    #[tokio::test]
    async fn test_update_attr_using_rtrim_opl_parser() {
        test_update_attr_using_rtrim::<OplParser>().await
    }

    #[tokio::test]
    async fn test_update_attr_using_rtrim_kql_parser() {
        test_update_attr_using_rtrim::<KqlParser>().await
    }

    /// When a logs batch spans multiple scopes and only *some* records carry root
    /// attributes, `extend attributes[...]` fills the null root-id column with `max+1`
    /// ids. That can place a larger id on an earlier-visited scope than a later one,
    /// breaking the monotonic-id invariant the OTLP decoder's attribute-join cursor
    /// relies on -- silently dropping *all* attributes from an unrelated record.
    ///
    /// Each record here lives under its own scope; the `error` attribute follows the
    /// pattern `[present, absent, present]`. Every record must keep its original
    /// attributes AND gain the newly-assigned `eventName`.
    async fn test_extend_attrs_sparse_multi_scope<P: Parser>() {
        // err_pattern controls whether each record has a pre-existing `error` attribute.
        let err_pattern = [true, false, true];

        let scope_logs: Vec<ScopeLogs> = err_pattern
            .iter()
            .enumerate()
            .map(|(i, has_err)| {
                let event_name = format!("evt{i}");
                let mut builder = LogRecord::build().event_name(event_name.clone());
                if *has_err {
                    builder =
                        builder.attributes(vec![KeyValue::new("error", AnyValue::new_string("E"))]);
                }
                ScopeLogs::new(
                    InstrumentationScope::build()
                        .name(format!("scope{i}"))
                        .finish(),
                    vec![builder.finish()],
                )
            })
            .collect();

        let logs_data = LogsData::new(vec![ResourceLogs::new(
            Resource::build().finish(),
            scope_logs,
        )]);

        let result = exec_logs_pipeline::<P>(
            "logs | extend attributes[\"eventName\"] = event_name",
            logs_data,
        )
        .await;

        // Collect (event_name -> attribute keys) across every scope/record.
        let mut by_event: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for rl in &result.resource_logs {
            for sl in &rl.scope_logs {
                for lr in &sl.log_records {
                    let keys: Vec<String> = lr.attributes.iter().map(|kv| kv.key.clone()).collect();
                    let _ = by_event.insert(lr.event_name.clone(), keys);
                }
            }
        }

        assert_eq!(by_event.len(), 3, "expected 3 records, got {by_event:?}");

        for (i, has_err) in err_pattern.iter().enumerate() {
            let event_name = format!("evt{i}");
            let keys = by_event
                .get(&event_name)
                .unwrap_or_else(|| panic!("missing record {event_name}"));
            assert!(
                keys.contains(&"eventName".to_string()),
                "record {event_name} lost the newly-assigned eventName attribute: {keys:?}"
            );
            if *has_err {
                assert!(
                    keys.contains(&"error".to_string()),
                    "record {event_name} lost its original error attribute: {keys:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn test_extend_attrs_sparse_multi_scope_opl_parser() {
        test_extend_attrs_sparse_multi_scope::<OplParser>().await
    }

    #[tokio::test]
    async fn test_extend_attrs_sparse_multi_scope_kql_parser() {
        test_extend_attrs_sparse_multi_scope::<KqlParser>().await
    }

    /// Scenario: call the `now()` UDF and assign the value to a timestamp column. Doing this for
    /// multiple batches with a slight delay.
    /// Guarantees: the current time is assigned, and we don't inadvertently fold the current time
    /// to an inlined static during planning.
    #[tokio::test]
    async fn test_set_timestamps_to_current_time() {
        let log_records = vec![LogRecord::build().finish()];
        assert_eq!(log_records[0].time_unix_nano, 0);

        let pipeline_expr = OplParser::parse_with_options(
            "logs | set time_unix_nano = now()",
            default_parser_options(),
        )
        .unwrap()
        .pipeline;
        let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();

        let result = pipeline
            .execute(otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(
                log_records.clone(),
            ))))
            .await
            .unwrap();

        let OtlpProtoMessage::Logs(logs_data) = otap_to_otlp(&result) else {
            panic!("Invalid signal type")
        };

        let log_record = &logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert!(log_record.time_unix_nano > 0);

        // execute again a moment later, and ensure we get a newer timestamp
        tokio::time::sleep(Duration::from_millis(1)).await;
        let result = pipeline
            .execute(otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(
                log_records.clone(),
            ))))
            .await
            .unwrap();

        let OtlpProtoMessage::Logs(logs_data) = otap_to_otlp(&result) else {
            panic!("Invalid signal type")
        };
        let log_record2 = &logs_data.resource_logs[0].scope_logs[0].log_records[0];
        assert!(log_record2.time_unix_nano > 0);

        assert!(log_record2.time_unix_nano > log_record.time_unix_nano);
    }

    // Scenario: cast timestamps to int64
    // Guarantees: timestamp can be casted to int64
    #[tokio::test]
    async fn test_assign_attr_from_casted_timestamp_literal() {
        let logs_data = to_logs_data(vec![LogRecord::build().time_unix_nano(5u64).finish()]);

        fn assert_result(result: LogsData, expected: AnyValue) {
            assert_eq!(result.resource_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs[0].log_records.len(), 1);

            let log_record = &result.resource_logs[0].scope_logs[0].log_records[0];
            let result = log_record
                .attributes
                .iter()
                .find(|kv| kv.key == "result")
                .unwrap();
            assert_eq!(result.value.as_ref().unwrap(), &expected);
        }

        // test from literal as cast source
        let query =
            r#"logs | set attributes["result"] = timestamp"1970-01-01T00:00:01.1" as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(1100000000));

        // test from field as cast source
        let query = r#"logs | set attributes["result"] = time_unix_nano as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(5));

        let query = r#"logs | set attributes["result"] = time_unix_nano as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(5.0));

        // Timestamp columns are UTC, so the string rendering carries the "Z"
        // zone designator.
        let query = r#"logs | set attributes["result"] = time_unix_nano as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(
            result,
            AnyValue::new_string("1970-01-01T00:00:00.000000005Z"),
        );

        // test cast from result of function call
        let query = r#"logs | set attributes["result"] = now() as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        let log_record = &result.resource_logs[0].scope_logs[0].log_records[0];
        let result = log_record
            .attributes
            .iter()
            .find(|kv| kv.key == "result")
            .map(|kv| kv.value.clone().unwrap().value.unwrap())
            .unwrap();
        let any_value::Value::IntValue(value) = result else {
            panic!("invalid anyvalue {result:?} expected int variant")
        };
        assert!(value > 0);
    }

    /// Scenario: cast various types of primitives to other primitives
    /// Guarantees: casting behaviour is as expected
    #[tokio::test]
    async fn test_cast_success_different_types() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("bool_attr", AnyValue::new_bool(true)),
                    KeyValue::new("bool_false", AnyValue::new_bool(false)),
                    KeyValue::new("int_attr", AnyValue::new_int(5)),
                    KeyValue::new("int_zero", AnyValue::new_int(0)),
                    KeyValue::new("double_attr", AnyValue::new_double(6.2)),
                    KeyValue::new("double_zero", AnyValue::new_double(0.0)),
                    KeyValue::new("str_attr_numeric", AnyValue::new_string("5")),
                    KeyValue::new("str_attr_decimal", AnyValue::new_string("6.7")),
                    KeyValue::new("str_attr_bool", AnyValue::new_string("true")),
                    KeyValue::new("str_attr_non_numeric", AnyValue::new_string("hello2")),
                ])
                .finish(),
        ]);

        fn assert_result(result: LogsData, expected: AnyValue) {
            assert_eq!(result.resource_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs[0].log_records.len(), 1);

            let log_record = &result.resource_logs[0].scope_logs[0].log_records[0];
            let result = log_record
                .attributes
                .iter()
                .find(|kv| kv.key == "result")
                .unwrap();
            assert_eq!(result.value.as_ref().unwrap(), &expected);
        }

        // from bool
        let query = r#"logs | set attributes["result"] = attributes["bool_attr"] as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(1));

        let query = r#"logs | set attributes["result"] = attributes["bool_attr"] as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_string("true"));

        let query = r#"logs | set attributes["result"] = attributes["bool_attr"] as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(1.0));

        // from false bool
        let query = r#"logs | set attributes["result"] = attributes["bool_false"] as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(0));

        let query = r#"logs | set attributes["result"] = attributes["bool_false"] as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_string("false"));

        let query = r#"logs | set attributes["result"] = attributes["bool_false"] as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(0.0));

        // from int
        let query = r#"logs | set attributes["result"] = attributes["int_attr"] as Boolean"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_bool(true));

        let query = r#"logs | set attributes["result"] = attributes["int_zero"] as Boolean"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_bool(false));

        let query = r#"logs | set attributes["result"] = attributes["int_attr"] as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_string("5"));

        let query = r#"logs | set attributes["result"] = attributes["int_attr"] as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(5.0));

        // from double
        let query = r#"logs | set attributes["result"] = attributes["double_attr"] as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(6));

        let query = r#"logs | set attributes["result"] = attributes["double_attr"] as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_string("6.2"));

        let query = r#"logs | set attributes["result"] = attributes["double_attr"] as Boolean"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_bool(true));

        let query = r#"logs | set attributes["result"] = attributes["double_zero"] as Boolean"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_bool(false));

        // from numberic string
        let query =
            r#"logs | set attributes["result"] = attributes["str_attr_numeric"] as Integer"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_int(5));

        let query = r#"logs | set attributes["result"] = attributes["str_attr_numeric"] as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(5.0));

        // from decimal string
        let query = r#"logs | set attributes["result"] = attributes["str_attr_decimal"] as Double"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_double(6.7));
    }

    /// Scenario: cast a string column to some type requiring parsing but the string is unparsable
    /// Guarantees: handled by producing execution error
    #[tokio::test]
    async fn test_cast_unparsable_strings() {
        async fn assert_cast_error(query: &str, expected_error: &str) {
            let logs_data = to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![
                        KeyValue::new("str_attr_numeric", AnyValue::new_string("5")),
                        KeyValue::new("str_attr_decimal", AnyValue::new_string("6.7")),
                        KeyValue::new("str_attr_bool", AnyValue::new_string("true")),
                        KeyValue::new("str_attr_non_numeric", AnyValue::new_string("hello")),
                    ])
                    .finish(),
            ]);

            let pipeline_expr = OplParser::parse_with_options(query, default_parser_options())
                .unwrap()
                .pipeline;
            let mut pipeline = Pipeline::try_new(pipeline_expr).unwrap();
            let err = pipeline
                .execute(otlp_to_otap(&OtlpProtoMessage::Logs(logs_data)))
                .await
                .unwrap_err();
            let err_msg = err.to_string();
            assert!(
                err_msg.contains(expected_error),
                "unexpected error: {err_msg} - {err:?}",
            )
        }

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_numeric"] as Boolean"#,
            "Cannot cast value '5' to value of Boolean type",
        )
        .await;

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_non_numeric"] as Boolean"#,
            "Cannot cast value 'hello' to value of Boolean type",
        )
        .await;

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_decimal"] as Integer"#,
            "Cannot cast string '6.7' to value of Int64 type",
        )
        .await;

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_non_numeric"] as Double"#,
            "Cannot cast string 'hello' to value of Float64 type",
        )
        .await;

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_bool"] as Double"#,
            "Cannot cast string 'true' to value of Float64 type",
        )
        .await;

        assert_cast_error(
            r#"logs | set attributes["result"] = attributes["str_attr_bool"] as Integer"#,
            "Cannot cast string 'true' to value of Int64 type",
        )
        .await;
    }

    /// Scenario: cast the boolean array produced by expressions that will be planned as either a
    /// bitmap and, or something with a predicate applied to the batch
    /// Guarantees: the cast will be applied to the results of these expression evaluations
    #[tokio::test]
    async fn test_cast_boolean_from_non_df_expr_evaluations() {
        let logs_data = to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![
                    KeyValue::new("foo", AnyValue::new_string("hello")),
                    KeyValue::new("bar", AnyValue::new_string("world")),
                ])
                .finish(),
        ]);

        fn assert_result(result: LogsData, expected: AnyValue) {
            assert_eq!(result.resource_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs.len(), 1);
            assert_eq!(result.resource_logs[0].scope_logs[0].log_records.len(), 1);

            let log_record = &result.resource_logs[0].scope_logs[0].log_records[0];
            let result = log_record
                .attributes
                .iter()
                .find(|kv| kv.key == "result")
                .unwrap();
            assert_eq!(result.value.as_ref().unwrap(), &expected);
        }

        let query = r#"logs | set attributes["result"] = (attributes["foo"] == "hello" and attributes["bar"] == "world") as String"#;
        let result = exec_logs_pipeline::<OplParser>(query, logs_data.clone()).await;
        assert_result(result, AnyValue::new_string("true"));
    }
}
