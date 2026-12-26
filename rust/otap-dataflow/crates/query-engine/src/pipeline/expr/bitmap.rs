// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Implementation of `execute_as_id_mask` for each `ScopedExpr` variant.
//!
//! This module contains the logic for evaluating a `ScopedExpr` tree and producing an
//! `IdMask` result. This is the efficient path for boolean predicates: the result stays
//! in bitmap space, avoiding unnecessary materialization of intermediate arrays.

use arrow::array::{Array, ArrayRef, AsArray, UInt16Array, UInt32Array};
use arrow::datatypes::{DataType, UInt8Type, UInt16Type, UInt32Type};
use arrow::util::bit_iterator::BitSliceIterator;
use datafusion::common::cast::as_boolean_array;
use datafusion::logical_expr::ColumnarValue;
use datafusion::scalar::ScalarValue;
use otel_arrow_dfe_pdata::otap::filter::{IdBitmap, IdBitmapPool};
use otel_arrow_dfe_pdata::schema::consts;
use otel_arrow_dfe_pdata::{OtapArrowRecords, OtapPayloadHelpers};

use crate::error::{Error, Result};
use crate::pipeline::expr::eval::EvalContext;
use crate::pipeline::expr::{DataScope, RecordScope};
use crate::pipeline::id_mask::IdMask;

use super::eval::{eval_datafusion_expr_value, invert_id_mask, join_and_eval_value};
use super::{LeafEval, ScopedExpr, ScopedValue, ShortCircuitStrategy};

#[derive(Debug)]
pub struct ScopedIdMask {
    pub scope: Option<DataScope>,
    pub mask: IdMask,
}

impl ScopedExpr {
    /// Produce an `IdMask` (bitmap of IDs that matched).
    ///
    /// Used when the consumer only needs membership information -- e.g., for row filtering,
    /// or as input to a boolean combination (`BitmapAnd`/`BitmapOr`/`BitmapNot`).
    #[allow(dead_code)]
    pub(crate) fn execute_as_id_mask(
        &mut self,
        otap_batch: &OtapArrowRecords,
        eval_ctx: &EvalContext<'_>,
        pool: &mut IdBitmapPool,
    ) -> Result<ScopedIdMask> {
        match self {
            Self::Eval { scope, eval } => {
                execute_eval_as_id_mask(scope, eval, otap_batch, eval_ctx, pool)
            }
            Self::JoinAndEval {
                children,
                eval,
                default_null_children,
                align_children_to_record,
                short_circuit,
            } => execute_join_and_eval_as_id_mask(
                children.as_mut_slice(),
                eval,
                *default_null_children,
                *align_children_to_record,
                short_circuit.as_ref(),
                otap_batch,
                eval_ctx,
                pool,
            ),
            Self::BitmapAnd(left, right) => {
                let left_result = left.execute_as_id_mask(otap_batch, eval_ctx, pool)?;

                // short-circuit: if left is None, the AND result is None regardless of right
                if left_result.mask == IdMask::None {
                    return Ok(ScopedIdMask {
                        mask: IdMask::None,
                        scope: None,
                    });
                }

                let right_result = right.execute_as_id_mask(otap_batch, eval_ctx, pool)?;
                let scope = combine_scope(left_result.scope, right_result.scope);
                Ok(ScopedIdMask {
                    scope,
                    mask: left_result.mask.combine_and(right_result.mask, pool),
                })
            }
            Self::BitmapOr(left, right) => {
                let left_result = left.execute_as_id_mask(otap_batch, eval_ctx, pool)?;

                // short-circuit: if left is All, the OR result is All regardless of right
                // TODO - might be worth to check Some/NotSome variants as well?
                if left_result.mask == IdMask::All {
                    return Ok(ScopedIdMask {
                        mask: IdMask::All,
                        scope: None,
                    });
                }

                let right_result = right.execute_as_id_mask(otap_batch, eval_ctx, pool)?;
                let scope = combine_scope(left_result.scope, right_result.scope);
                Ok(ScopedIdMask {
                    scope,
                    mask: left_result.mask.combine_or(right_result.mask, pool),
                })
            }
            Self::BitmapNot(child) => {
                let child_result = child.execute_as_id_mask(otap_batch, eval_ctx, pool)?;
                Ok(ScopedIdMask {
                    mask: invert_id_mask(child_result.mask),
                    scope: child_result.scope,
                })
            }
        }
    }
}

pub fn combine_scope(left: Option<DataScope>, right: Option<DataScope>) -> Option<DataScope> {
    if left.is_none() {
        return right;
    }

    if right.is_none() {
        return left;
    }

    // if left != right, we've got a planning error because we shouldn't be trying to combine
    // ID bitmaps from different scopes. This would mean we're combining IdMasks for parent IDs
    // that are associated with different ID columns (e.g. parent_ids from Root Attrs/Scope Attrs
    // which point to different ID columns on the root record batch).
    #[cfg(debug_assertions)]
    {
        if let (
            Some(DataScope::Attribute(l_attr_id, _, _) | DataScope::AttributesAll(l_attr_id)),
            Some(DataScope::Attribute(r_attr_id, _, _) | DataScope::AttributesAll(r_attr_id)),
        ) = (&left, &right)
        {
            debug_assert!(l_attr_id == r_attr_id);
        }
    }

    left
}

/// Execute an `Eval` node as an IdMask.
fn execute_eval_as_id_mask(
    scope: &DataScope,
    eval: &mut LeafEval,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
    pool: &mut IdBitmapPool,
) -> Result<ScopedIdMask> {
    let (mask, scope) = match eval {
        LeafEval::BatchEval(eval) => {
            let eval_result = eval.evaluate(Some(otap_batch.signal_type()), eval_ctx)?;
            match eval_result {
                None => (
                    IdMask::None, // missing data, nothing matches
                    None,
                ),
                Some(sv) => {
                    let mask = scalar_value_to_id_mask(&sv)?;
                    (mask, None)
                }
            }
        }
        LeafEval::DatafusionExpr { .. } => {
            // evaluate as value first, then convert to IdMask
            let value_result = eval_datafusion_expr_value(scope, eval, otap_batch, eval_ctx)?;

            match value_result {
                None => (
                    IdMask::None, // missing data, nothing matches
                    None,
                ),
                Some(sv) => {
                    let scope = sv.scope.clone();
                    let mask = scoped_value_to_id_mask(sv, otap_batch, pool)?;
                    (mask, Some(scope))
                }
            }
        }
    };

    Ok(ScopedIdMask { scope, mask })
}

/// Execute a `JoinAndEval` node as an IdMask.
fn execute_join_and_eval_as_id_mask(
    children: &mut [ScopedExpr],
    eval: &mut LeafEval,
    default_null_children: bool,
    align_children_to_root: bool,
    short_circuit: Option<&ShortCircuitStrategy>,
    otap_batch: &OtapArrowRecords,
    eval_ctx: &EvalContext<'_>,
    pool: &mut IdBitmapPool,
) -> Result<ScopedIdMask> {
    // JoinAndEval always materializes values (the join requires actual arrays),
    // then converts the boolean result to an IdMask.
    let value_result = join_and_eval_value(
        children,
        eval,
        default_null_children,
        align_children_to_root,
        short_circuit,
        otap_batch,
        eval_ctx,
    )?;

    let (mask, scope) = match value_result {
        None => (IdMask::None, None),
        Some(sv) => {
            let scope = sv.scope.clone();
            let mask = scoped_value_to_id_mask(sv, otap_batch, pool)?;
            (mask, Some(scope))
        }
    };

    Ok(ScopedIdMask { scope, mask })
}

fn scalar_value_to_id_mask(scalar: &ScalarValue) -> Result<IdMask> {
    match scalar {
        ScalarValue::Boolean(Some(true)) => Ok(IdMask::All),
        ScalarValue::Boolean(Some(false)) | ScalarValue::Boolean(None) | ScalarValue::Null => {
            Ok(IdMask::None)
        }
        other => Err(Error::ExecutionError {
            cause: format!(
                "expected boolean result for IdMask conversion, found {:?}",
                other.data_type()
            ),
        }),
    }
}

/// Convert a `ScopedValue` containing a boolean result into an `IdMask`.
fn scoped_value_to_id_mask(
    sv: ScopedValue,
    otap_batch: &OtapArrowRecords,
    pool: &mut IdBitmapPool,
) -> Result<IdMask> {
    // handle scalar results
    if let ColumnarValue::Scalar(scalar) = &sv.values {
        // For attribute-scoped scalars, "all true" means "all rows that matched
        // the key filter pass", not ALL rows in the batch. We need to build an
        // IdMask from the parent_ids of the matching rows.
        if matches!(scalar, ScalarValue::Boolean(Some(true)))
            && matches!(sv.scope, DataScope::Attribute(_, _, _))
            && let Some(parent_ids) = &sv.parent_ids
        {
            let mut bitmap = pool.acquire();
            bitmap.try_populate_from_id_column(parent_ids)?;

            return Ok(IdMask::Some(bitmap));
        }
        return scalar_value_to_id_mask(scalar);
    }

    // handle array results
    let arr = match &sv.values {
        ColumnarValue::Array(arr) => arr,
        _ => unreachable!("handled scalar case above"),
    };

    let boolean_arr = as_boolean_array(arr).map_err(|_| Error::ExecutionError {
        cause: format!(
            "expected boolean array for IdMask conversion, found {}",
            arr.data_type()
        ),
    })?;

    match &sv.scope {
        DataScope::Record(RecordScope::Signal) | DataScope::RootParent(_) => {
            // root-scoped: use the root batch's id column to build the IdMask
            let root_rb = otap_batch
                .root_record_batch()
                .ok_or_else(|| Error::ExecutionError {
                    cause: "root batch not present".into(),
                })?;

            let id_col = root_rb
                .column_by_name(consts::ID)
                .and_then(|c| c.as_any().downcast_ref::<UInt16Array>());

            match id_col {
                Some(id_col) => {
                    // check if all or none pass first
                    if boolean_arr.true_count() == boolean_arr.len() {
                        return Ok(IdMask::All);
                    }
                    if boolean_arr.false_count() == boolean_arr.len() {
                        return Ok(IdMask::None);
                    }

                    // create a bitmap of the IDs that pass the filter
                    let bool_values = boolean_arr.values();
                    let mut bitmap = pool.acquire();
                    for (start, end) in
                        BitSliceIterator::new(bool_values.inner().as_slice(), 0, boolean_arr.len())
                    {
                        for idx in start..end {
                            bitmap.insert(id_col.value(idx) as u32);
                        }
                    }
                    Ok(IdMask::Some(bitmap))
                }
                None => {
                    if boolean_arr.true_count() == boolean_arr.len() {
                        Ok(IdMask::All)
                    } else if boolean_arr.false_count() == boolean_arr.len() {
                        Ok(IdMask::None)
                    } else {
                        // This shouldn't happen, unless we somehow got an invalid batch. Basically it
                        // means we did some filtering on a child batch that was present, but there is
                        // no ID column to join with it
                        Err(Error::InvalidPipelineError {
                            cause: "materialize_id_mask_to_value expected id column for 
                                materializing id bitmap"
                                .into(),
                            query_location: None,
                        })
                    }
                }
            }
        }

        DataScope::Record(RecordScope::Child(_child)) => {
            // we don't yet support expression evaluation that would need to convert
            // the ID column from record batch representing a repeated child type
            // (like metric data points) into an ID bitmap.
            Err(Error::NotYetSupportedError {
                message: "conversion of child record scoped expression values to bitmap".into(),
            })
        }
        DataScope::Attribute(_, _, _) | DataScope::AttributesAll(_) => {
            // attribute-scoped: use parent_ids to populate an IdBitmap
            let parent_ids = sv
                .parent_ids
                .as_ref()
                .ok_or_else(|| Error::ExecutionError {
                    cause: "attribute-scoped result missing parent_id column for IdMask conversion"
                        .into(),
                })?;

            let bool_values = boolean_arr.values();
            let mut bitmap = pool.acquire();
            for (start, end) in
                BitSliceIterator::new(bool_values.inner().as_slice(), 0, boolean_arr.len())
            {
                insert_slice_into_id_bitmap(start, end, &mut bitmap, parent_ids)?;
            }
            Ok(IdMask::Some(bitmap))
        }
        DataScope::StaticScalar => {
            // scalar-scoped: shouldn't normally happen for arrays, but handle defensively
            if boolean_arr.true_count() == boolean_arr.len() {
                Ok(IdMask::All)
            } else {
                Ok(IdMask::None)
            }
        }
    }
}

fn insert_slice_into_id_bitmap(
    start: usize,
    end: usize,
    id_bitmap: &mut IdBitmap,
    parent_id_col: &ArrayRef,
) -> Result<()> {
    match parent_id_col.data_type() {
        DataType::UInt16 => {
            let prim_arr = parent_id_col.as_primitive::<UInt16Type>();
            prim_arr
                .slice(start, end - start)
                .iter()
                .flatten()
                .for_each(|i| id_bitmap.insert(i as u32));
            Ok(())
        }
        DataType::UInt32 => {
            let prim_arr = parent_id_col.as_primitive::<UInt32Type>();
            prim_arr
                .slice(start, end - start)
                .iter()
                .flatten()
                .for_each(|i| id_bitmap.insert(i));
            Ok(())
        }
        DataType::Dictionary(k, _) => match k.as_ref() {
            DataType::UInt8 => {
                let dict_arr = parent_id_col
                    .as_dictionary::<UInt8Type>()
                    .slice(start, end - start);
                let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() else {
                    return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                        data_type: parent_id_col.data_type().clone(),
                    }
                    .into());
                };
                typed_dict
                    .into_iter()
                    .flatten()
                    .for_each(|i| id_bitmap.insert(i));
                Ok(())
            }
            DataType::UInt16 => {
                let dict_arr = parent_id_col
                    .as_dictionary::<UInt16Type>()
                    .slice(start, end - start);
                let Some(typed_dict) = dict_arr.downcast_dict::<UInt32Array>() else {
                    return Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                        data_type: parent_id_col.data_type().clone(),
                    }
                    .into());
                };
                typed_dict
                    .into_iter()
                    .flatten()
                    .for_each(|i| id_bitmap.insert(i));

                Ok(())
            }
            other => Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
                data_type: other.clone(),
            }
            .into()),
        },
        other => Err(otel_arrow_dfe_pdata::error::Error::InvalidIdColumnType {
            data_type: other.clone(),
        }
        .into()),
    }
}
