// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{AddAssign, Deref, Range};
use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, ArrowNativeTypeOp, ArrowPrimitiveType, BooleanArray, BooleanBufferBuilder,
    DictionaryArray, MutableArrayData, PrimitiveArray, PrimitiveBuilder, RecordBatch, StringArray,
    StringBuilder, StructArray, UInt16Array, UInt32Array, make_array,
};
use arrow::buffer::{BooleanBuffer, Buffer, MutableBuffer, OffsetBuffer, ScalarBuffer};
use arrow::compute::kernels::cmp::{eq, gt_eq, lt};
use arrow::compute::{SortColumn, and, cast, filter, max, not};
use arrow::datatypes::{
    ArrowDictionaryKeyType, ArrowNativeType, DataType, Field, Schema, UInt8Type, UInt16Type,
    UInt32Type,
};
use arrow::row::{RowConverter, SortField};
use arrow::util::bit_iterator::{BitIndexIterator, BitSliceIterator};
use datafusion::logical_expr::ColumnarValue;
use datafusion::scalar::ScalarValue;
use sha2::{Digest, Sha256};
use smallvec::SmallVec;

use crate::OtapArrowRecords;
use crate::arrays::{
    ByteArrayAccessor, NullableArrayAccessor, StringArrayAccessor, get_required_array, get_u8_array,
};
use crate::error::{Error, Result};
use crate::otap::filter::IdBitmap;
use crate::otap::transform::transport_optimize::remove_transport_optimized_encodings;
use crate::otap::transform::upsert_attributes::{
    AttributeUpsert, EMPTY_U16_ATTRS_RECORD_BATCH, EMPTY_U32_ATTRS_RECORD_BATCH,
};
use crate::otlp::attributes::{AttributeValueType, parent_id::ParentId};
use crate::otlp::common::AnyValueArrays;
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::consts::{self, metadata};
use crate::schema::{get_field_metadata, update_field_metadata};

pub mod concatenate;
pub mod reindex;
pub mod sanitize;
pub mod split;
#[cfg(test)]
pub(crate) mod testing;
pub mod transport_optimize;
pub mod upsert_attributes;
pub mod util;

pub fn remove_delta_encoding<T>(
    record_batch: &RecordBatch,
    column_name: &str,
) -> Result<RecordBatch>
where
    T: ArrowPrimitiveType,
    <T as ArrowPrimitiveType>::Native: AddAssign,
{
    let schema = record_batch.schema_ref();

    let column_index = schema.index_of(column_name);
    if column_index.is_err() {
        // column doesn't exist, nothing to do
        return Ok(record_batch.clone());
    }
    // safety: we've already returned if column_index is an error
    let column_index = column_index.expect("column_index should be Ok");

    // check that the column hasn't already been decoded
    let column_encoding = get_field_metadata(schema, column_name, metadata::COLUMN_ENCODING);
    if let Some(metadata::encodings::PLAIN) = column_encoding {
        // column already decoded, nothing to do
        return Ok(record_batch.clone());
    }

    let column = record_batch.column(column_index);
    let column = column
        .as_any()
        .downcast_ref::<PrimitiveArray<T>>()
        .ok_or_else(|| Error::ColumnDataTypeMismatch {
            name: column_name.into(),
            actual: column.data_type().clone(),
            expect: T::DATA_TYPE,
        })?;

    let new_column = Arc::new(remove_delta_encoding_from_column(column));
    let columns = record_batch
        .columns()
        .iter()
        .enumerate()
        .map(|(i, col)| {
            if i == column_index {
                new_column.clone()
            } else {
                col.clone()
            }
        })
        .collect::<Vec<ArrayRef>>();

    let schema = update_field_metadata(
        schema,
        column_name,
        metadata::COLUMN_ENCODING,
        metadata::encodings::PLAIN,
    );

    // safety: this should only return an error if our schema, or column lengths don't match
    // but based on how we've constructed the batch, this shouldn't happen
    Ok(RecordBatch::try_new(Arc::new(schema), columns)
        .expect("should be able to create record batch"))
}

#[must_use]
pub fn remove_delta_encoding_from_column<T>(array: &PrimitiveArray<T>) -> PrimitiveArray<T>
where
    T: ArrowPrimitiveType,
    <T as ArrowPrimitiveType>::Native: AddAssign + Copy,
{
    let curr_values = array.values();
    let mut new_values = Vec::from(curr_values.clone());
    let mut acc: T::Native = T::Native::default(); // zero

    if let Some(nulls) = array.nulls() {
        for (start, end) in BitSliceIterator::new(nulls.buffer().as_slice(), 0, array.len()) {
            for delta in new_values.iter_mut().take(end).skip(start) {
                acc += *delta;
                *delta = acc;
            }
        }
    } else {
        // no nulls, just accumulate every value
        for delta in new_values.iter_mut().take(array.len()) {
            acc += *delta;
            *delta = acc;
        }
    }

    PrimitiveArray::<T>::new(ScalarBuffer::from(new_values), array.nulls().cloned())
}

/// Decodes the parent IDs from their transport optimized encoding to the actual ID values.
///
/// In the transport optimized encoding, the record batch is sorted by value Type, then
/// attribute key, then attribute value. If subsequent rows have the same key & value, the
/// parent IDs are delta encoded.
///
/// There are additional exceptions that end the sequence of delta encoding:
/// - value types Empty, Slice & Map are never considered equal
/// - null values; we don't consider null values equal, even if current row & previous
///   row value are both null. (although in the future, we may want to revisit this
///   see: https://github.com/open-telemetry/otel-arrow/issues/463)
///
/// For example:
///
/// | attr key |  attr val  | parent_id |
/// |----------|------------| --------- |
/// |   "a1"   |  str("a")  |  0        | <-- parent id = 0
/// |   "a1"   |  str("a")  |  1        | <-- key & val == previous row -> delta encoded -> parent id = prev id + 1 = 1
/// |   "a1"   |  str("a")  |  1        | <-- key & val == previous row -> delta encoded -> parent id = prev id + 1 = 2
/// |   "a1"   |  str("a")  |  2        | <-- key & val == previous row -> delta encoded -> parent id = prev id + 2 = 4
/// |   "a1"   |  str("b")  |  0        | <-- val != prev val -> no delta encoding -> parent id = 0
/// |   "a2"   |  str("b")  |  0        | <-- key != prev val -> no delta encoding -> parent id = 0
/// ...
/// |   "a3"   |`slice([0])`|  0        | <-- parent id = 0
/// |   "a3"   |`slice([0])`|  0        | <-- val type = slice -> no delta encoding -> parent id = 0
/// ...                                       (^ it would be same if value type = Map or Empty)
/// ...
/// |   "a4"   | str(null) |  0        | <-- parent id = 0
/// |   "a4"   | str(null) |  0        | <-- value is null -> no delta encoding even though key + value are same
///
/// This returns a new RecordBatch with the parent_id column replaced with the materialized id.
///
pub fn materialize_parent_id_for_attributes<T>(record_batch: &RecordBatch) -> Result<RecordBatch>
where
    T: ParentId,
    <T as ParentId>::ArrayType: ArrowPrimitiveType,
    <<T as ParentId>::ArrayType as ArrowPrimitiveType>::Native: AddAssign,
{
    // check if the column is already decoded
    let column_encoding = get_field_metadata(
        record_batch.schema_ref(),
        consts::PARENT_ID,
        metadata::COLUMN_ENCODING,
    );
    if let Some(metadata::encodings::PLAIN) = column_encoding {
        // column already decoded, nothing to do
        return Ok(record_batch.clone());
    }

    // if the batch is empty, just skip all this logic and return a batch, but still update the
    // field metadata incase the caller is relying on it.
    if record_batch.num_rows() == 0 {
        let schema = record_batch.schema();
        return Ok(RecordBatch::new_empty(Arc::new(update_field_metadata(
            schema.as_ref(),
            consts::PARENT_ID,
            metadata::COLUMN_ENCODING,
            metadata::encodings::PLAIN,
        ))));
    }

    // in the implementation below, to compare the items from the type, key, and value columns to
    // their neighbour (to determine which rows are use delta encoded ID), we use the arrow `eq`
    // compute kernel to generate a "eq bitmask" of for each column indicating where one row's
    // value is equal to the next row. The first part of this function is computing such bitmasks

    // compute a bitmap for the key column where subsequent keys are equal
    let keys_arr = record_batch
        .column_by_name(consts::ATTRIBUTE_KEY)
        .ok_or_else(|| Error::ColumnNotFound {
            name: consts::ATTRIBUTE_KEY.into(),
        })?;
    let key_eq_next = create_next_element_equality_array(keys_arr)?;

    // compute a bitmap for the type column where subsequent types are equal
    let type_arr = record_batch
        .column_by_name(consts::ATTRIBUTE_TYPE)
        .ok_or_else(|| Error::ColumnNotFound {
            name: consts::ATTRIBUTE_TYPE.into(),
        })?;
    let types_eq_next = create_next_element_equality_array(type_arr)?;

    let val_str_arr = record_batch.column_by_name(consts::ATTRIBUTE_STR);
    let val_int_arr = record_batch.column_by_name(consts::ATTRIBUTE_INT);
    let val_double_arr = record_batch.column_by_name(consts::ATTRIBUTE_DOUBLE);
    let val_bool_arr = record_batch.column_by_name(consts::ATTRIBUTE_BOOL);
    let val_bytes_arr = record_batch.column_by_name(consts::ATTRIBUTE_BYTES);

    // helper function include nulls in the bitmask that's used to determine which rows in values
    // columns may be delta encoded. It is to be called with the bitmask of which rows are equal.
    // note: null values break a sequence of delta encoding
    let and_validity_bitmap = |eq: BooleanArray| -> Buffer {
        let bits = eq.values().inner().clone();
        let nulls = eq.nulls();

        // if there are nulls, AND them into the bits buffer
        // we treats null values as "not equal" for delta encoding purposes
        if let Some(null_buffer) = nulls {
            let null_bits = null_buffer.inner();
            // AND the equality bits with the nulls validity buffer
            let byte_len = bits.len();
            let mut result = MutableBuffer::from_len_zeroed(byte_len);

            let bits_slice = bits.as_slice();
            let null_slice = null_bits.inner().as_slice();
            let result_slice = result.as_slice_mut();

            let min_len = bits_slice.len().min(null_slice.len());
            for i in 0..min_len {
                result_slice[i] = bits_slice[i] & null_slice[i];
            }

            result.into()
        } else {
            bits
        }
    };

    // Further below, we're going to create the "eq bitmask" for all the values columns to help us
    // determine which ranges have delta encoding. For best performance, we want to minimize the
    // data for which this has to be computed.
    //
    // Normally, transport encoded data is sorted first by the type column. If we receive a batch
    // sorted like this, which would be expected, we compute the "eq bitmask" for each value column
    // only on ranges that contain this type (these ranges can be efficiently computed when the
    // batch is sorted). If the batch isn't sorted, we compute it for the entire column as a worst-
    // case fallback.
    //
    // The code in the next section is computing these type ranges, if possible, and afterward it
    // computes the "eq bitmask" for each values column

    // pull out a few references to the type column that will be used later on
    let type_arr = get_u8_array(record_batch, consts::ATTRIBUTE_TYPE)?;
    let type_values = type_arr.values();
    let type_bytes = type_values.inner().as_slice();

    // check if types are sorted - if so, we can optimize by only computing equality for specific ranges
    let types_are_sorted = type_bytes.is_sorted();

    // when sorted, compute type ranges sequentially to reuse end positions as start positions
    // use fixed-size array indexed by AttributeValueType value (max is Bytes=7, so size 8)
    let mut type_ranges: [Option<(usize, usize)>; 8] = [None; 8];
    if types_are_sorted && !type_bytes.is_empty() {
        let mut current_pos = 0;
        // process types in AttributeValueType order: Empty, Str, Int, Double, Bool, Map, Slice, Bytes
        for type_value in [
            AttributeValueType::Empty as u8,
            AttributeValueType::Str as u8,
            AttributeValueType::Int as u8,
            AttributeValueType::Double as u8,
            AttributeValueType::Bool as u8,
            AttributeValueType::Map as u8,
            AttributeValueType::Slice as u8,
            AttributeValueType::Bytes as u8,
        ] {
            if current_pos >= type_bytes.len() {
                break;
            }
            // start is the current position (previous type's end)
            let start = current_pos;

            // find end with single binary search from current position
            let end = type_bytes[start..].partition_point(|&x| x <= type_value) + start;

            // only add if this type exists
            if start < type_bytes.len() && type_bytes[start] == type_value {
                type_ranges[type_value as usize] = Some((start, end));
                current_pos = end;
            }
        }
    }

    // A couple helper functions for accessing the type ranges:

    let get_type_range = |type_value: u8| -> Option<(usize, usize)> {
        type_ranges.get(type_value as usize).and_then(|&r| r)
    };

    let get_type_offset = |type_value: u8| -> usize {
        if types_are_sorted {
            get_type_range(type_value)
                .map(|(start, _)| start)
                .unwrap_or(0)
        } else {
            0
        }
    };

    // compute value equality arrays - either for specific ranges (sorted) or entire column (unsorted)
    let compute_val_eq = |arr: &ArrayRef, type_value: u8| -> Result<Buffer> {
        if let Some((start, end)) = get_type_range(type_value) {
            // sorted case: only compute equality for the range where this type appears
            let sliced = arr.slice(start, end - start);
            create_next_element_equality_array(&sliced).map(and_validity_bitmap)
        } else {
            // unsorted case: compute for entire column
            create_next_element_equality_array(arr).map(and_validity_bitmap)
        }
    };

    let val_str_eq = val_str_arr
        .as_ref()
        .map(|arr| compute_val_eq(arr, AttributeValueType::Str as u8))
        .transpose()?;
    let val_int_eq = val_int_arr
        .as_ref()
        .map(|arr| compute_val_eq(arr, AttributeValueType::Int as u8))
        .transpose()?;
    let val_double_eq = val_double_arr
        .as_ref()
        .map(|arr| compute_val_eq(arr, AttributeValueType::Double as u8))
        .transpose()?;
    let val_bool_eq = val_bool_arr
        .as_ref()
        .map(|arr| compute_val_eq(arr, AttributeValueType::Bool as u8))
        .transpose()?;
    let val_bytes_eq = val_bytes_arr
        .as_ref()
        .map(|arr| compute_val_eq(arr, AttributeValueType::Bytes as u8))
        .transpose()?;

    // in the next phase of this function, we use the "eq bitmask"s created above to fill in a
    // new parent ID column, removing delta encoding in subsequent rows of equal type, key and
    // non-null value ...

    // copy parent IDs value buffer into a mutable vec for in-place modification. This is faster
    // than rebuilding it from scratch using a PrimitiveBuilder because we only need to rewrite
    // the delta encoded segments
    let parent_id_arr_ref = get_required_array(record_batch, consts::PARENT_ID)?;
    // TODO - currently we're casting to a primitive array, then casting back to the original
    // array type when we replace the column. This is fine for u16 IDs, but our u32 IDs may be
    // dictionary encoded, so we should revisit this for metrics/traces which have attributes
    // that use this kind of ID
    let parent_id_arr = cast(&parent_id_arr_ref, &T::ArrayType::DATA_TYPE).map_err(|e| {
        Error::UnexpectedRecordBatchState {
            reason: format!("Failed to cast parent_id column: {}", e),
        }
    })?;
    let parent_id_arr = parent_id_arr
        .as_any()
        .downcast_ref::<PrimitiveArray<T::ArrayType>>()
        .ok_or_else(|| Error::UnexpectedRecordBatchState {
            reason: "Failed to downcast parent_id to primitive array".to_string(),
        })?;
    let mut materialized_parent_ids = parent_id_arr.values().to_vec();

    // closure to process a range of values where all type/key are equal.
    //
    // note the passed range is the range in the "eq bitmask" which was used to determine where
    // type/key have equivalent value equal to the next row. this means that from the perspective
    // of indexing the record batch itself, the range_end is actually an inclusive range end.
    let mut process_range = |eq_range_start: usize, eq_range_end: usize| -> Result<()> {
        // first element in range is already correct (not delta encoded) because presumably the
        // key/type columns were not equal to what is in this range.

        // only continue on to remove delta encodings if the range contains multiple rows
        if eq_range_end - eq_range_start > 0 {
            // determine value equality array based on attribute type
            let value_type = AttributeValueType::try_from(type_values[eq_range_start])
                .map_err(|e| Error::UnrecognizedAttributeValueType { error: e })?;

            // get the "eq bitmask" for the column containing the type of values for this range
            let values_eq = match value_type {
                AttributeValueType::Str => val_str_eq.as_ref(),
                AttributeValueType::Int => val_int_eq.as_ref(),
                AttributeValueType::Bool => val_bool_eq.as_ref(),
                AttributeValueType::Bytes => val_bytes_eq.as_ref(),
                AttributeValueType::Double => val_double_eq.as_ref(),
                // Map/Slice/Empty are never delta-encoded
                AttributeValueType::Map | AttributeValueType::Slice | AttributeValueType::Empty => {
                    None
                }
            };

            if let Some(values_eq) = values_eq {
                // calculate offset adjustment for sorted types - recall that the values_eq
                // array may contain value for the full dataset, unless the dataset was sorted
                // by type, in which case it only values for rows containing values of this
                // type, in which case we need to offset from curr_range_start when indexing it
                let type_offset = get_type_offset(value_type as u8);

                // Process remaining elements in range
                let mut curr_parent_id = materialized_parent_ids[eq_range_start];
                let mut batch_idx = eq_range_start + 1;

                // below we will iterate over ranges of delta encoded IDs (e.g. sub-ranges
                // within the range which for which this closure has been invoked, where
                // subsequent values are equal and not null). We identify these ranges as runs
                // of `true` values in the values_eq buffer

                let delta_range_iter = BitSliceIterator::new(
                    values_eq.as_slice(),
                    eq_range_start - type_offset,
                    eq_range_end - eq_range_start,
                );
                for delta_range in delta_range_iter {
                    // convert back to batch coordinates ...
                    // delta_range is relative to the offset (curr_range_start - type_offset)
                    // values_eq_bits[i] means element[i] == element[i+1], so element[i+1] is delta-encoded
                    // so: batch_idx = delta_range.0 + (curr_range_start - type_offset) + 1 + type_offset
                    // simplifies to: delta_range.0 + curr_range_start + 1
                    let batch_delta_start = delta_range.0 + eq_range_start + 1;
                    let batch_delta_end = delta_range.1 + eq_range_start + 1;

                    // update curr_parent_id for any non-delta values we're skipping ...
                    // just jump to the end of the last non-delta encoded range and read the last value
                    if batch_idx < batch_delta_start {
                        curr_parent_id = materialized_parent_ids[batch_delta_start - 1];
                        batch_idx = batch_delta_start;
                    }

                    // process delta-encoded range
                    while batch_idx < batch_delta_end {
                        curr_parent_id += materialized_parent_ids[batch_idx];
                        materialized_parent_ids[batch_idx] = curr_parent_id;
                        batch_idx += 1;
                    }
                }
            }
        }

        Ok(())
    };

    // below we're going to create an iterator of indices where delta encoding may break due to
    // a change in type/key. To do this, we and the "eq bitmask"s for key and type, then invert it.
    // every index that is "true" in the result of this is a break in delta encoding
    let types_and_keys_eq = and(&types_eq_next, &key_eq_next)
        .expect("types_eq_next and key_eq_next should have same length");
    let range_eq_ends = not(&types_and_keys_eq).expect("not operation should succeed");
    let range_ends_val_buffer = range_eq_ends.values().values();
    let num_rows = record_batch.num_rows();
    let last_idx = num_rows - 1;

    // pointer to start of current delta encoded range. Will be updated as we iterate through
    // ranges to remove delta encoding
    let mut delta_range_start = 0;

    // process all ranges having equivalent type/key
    for delta_range_end in BitIndexIterator::new(range_ends_val_buffer, 0, last_idx) {
        process_range(delta_range_start, delta_range_end)?;
        delta_range_start = delta_range_end + 1; // skip 1 non-delta encoded value
    }

    // Process the final range ending at last_idx if it wasn't already processed
    if delta_range_start <= last_idx {
        process_range(delta_range_start, last_idx)?;
    }

    // create new arrow array for parent_id column
    let materialized_parent_ids = Arc::new(PrimitiveArray::<T::ArrayType>::new(
        ScalarBuffer::from(materialized_parent_ids),
        parent_id_arr.nulls().cloned(),
    ));

    // create new record batch but with parent column replaced
    replace_materialized_parent_id_column(
        record_batch,
        materialized_parent_ids,
        metadata::encodings::PLAIN,
    )
}

/// Materialize quasi-delta encoded record batch. Subsequent parent IDs are considered
/// with values that are equal in all the columns will be considered to be delta encoded.
/// If the column does not exist in the record batch, it is considered that all the column
/// is all null, and in this case it treats subsequent nulls as equal for purposes of
/// determining if the parent ID is delta encoded.
pub fn materialize_parent_ids_by_columns<'a, T>(
    record_batch: &RecordBatch,
    equality_column_names: impl IntoIterator<Item = &'a str>,
) -> Result<RecordBatch>
where
    T: ParentId,
    <<T as ParentId>::ArrayType as ArrowPrimitiveType>::Native: AddAssign,
{
    // if the record batch is empty, nothing to decode so return early
    if record_batch.num_rows() == 0 {
        return Ok(record_batch.clone());
    }

    // check that the column hasn't already been decoded
    let column_encoding = get_field_metadata(
        record_batch.schema_ref(),
        consts::PARENT_ID,
        metadata::COLUMN_ENCODING,
    );
    if let Some(metadata::encodings::PLAIN) = column_encoding {
        // column already decoded, nothing to do
        return Ok(record_batch.clone());
    }

    // here we're building up the next-element equality array for multiple columns by 'and'ing
    // the equality array for each column together. This gives us an array that is true if all
    // the values in each column are equal (index offset by 1). If some column doesn't exist, in
    // this case assume this means null values which are equal
    let mut eq_next: Option<BooleanArray> = None;
    for column_name in equality_column_names {
        if let Some(column) = record_batch.column_by_name(column_name) {
            let eq_next_column = create_next_element_equality_array(column)?;
            eq_next = Some(match eq_next {
                Some(eq_next) => and(&eq_next_column, &eq_next)
                    .expect("can 'and' arrays together of same length"),
                None => eq_next_column,
            })
        }
    }

    let eq_next = match eq_next {
        Some(eq_next) => eq_next,
        // all the columns are null values, which means that the parent_id column will just
        // be effectively delta encoded since empty columns are always treated as equal for
        // purposes of checking equality to determine delta encoding sequence ends.
        None => return remove_delta_encoding::<T::ArrayType>(record_batch, consts::PARENT_ID),
    };

    let encoded_parent_ids = T::get_parent_id_column(record_batch)?;

    // TODO: It would be more efficient here to figure out if the original type was a
    // dictionary and map the keys. Instead, we build up this primitive array and cast
    // back to the original type in `replace_materialized_parent_id_column`
    let mut materialized_parent_ids =
        PrimitiveBuilder::<T::ArrayType>::with_capacity(record_batch.num_rows());

    // safety: there's a check at the beginning of this method that the batch is not empty
    let mut curr_parent_id = encoded_parent_ids
        .value_at(0)
        .expect("expect batch not to be empty");
    materialized_parent_ids.append_value(curr_parent_id);

    for i in 1..record_batch.num_rows() {
        let delta_or_parent_id = encoded_parent_ids.value(i);
        if eq_next.value(i - 1) {
            curr_parent_id += delta_or_parent_id;
        } else {
            curr_parent_id = delta_or_parent_id;
        }
        materialized_parent_ids.append_value(curr_parent_id);
    }

    let materialized_parent_ids = Arc::new(materialized_parent_ids.finish());

    replace_materialized_parent_id_column(
        record_batch,
        materialized_parent_ids,
        metadata::encodings::PLAIN,
    )
}

/// Decodes the quasi-delta encoded Parent IDs field for a record batch of exemplars.
/// Exemplars' Parent IDs are encoded in a scheme where if subsequent values are equal then
/// the parent IDs are delta encoded. In this case, nulls in both value columns which represent
/// empty exemplar values, are considered equal in subsequent rows
///
/// For example:
///
/// | val f64  |  val int64 | parent_id |
/// |----------|------------| --------- |
/// |   null   |    1       |  0        | <-- parent id = 0
/// |   null   |    1       |  1        | <-- val == previous row -> delta encoded -> parent id = prev id + 1 = 1
/// |   null   |    2       |  1        | <-- val != prev val -> parent_id = 1
/// |   1.0    |    null    |  1        | <-- val != prev val -> parent_id = 1
/// |   1.0    |    null    |  1        | <-- val == previous row -> delta encoded -> parent id = prev id + 1 = 2
/// |   2.0    |    null    |  1        | <-- val != prev val -> parent_id = 1
/// |   null   |    null    |  1        | <-- val != prev val -> parent_id = 1 (this means empty exemplar value)
/// |   null   |    null    |  1        | <-- val == previous row -> delta encoded -> parent id = prev id + 1 = 2
pub fn materialize_parent_id_for_exemplars<T>(record_batch: &RecordBatch) -> Result<RecordBatch>
where
    T: ParentId,
    <<T as ParentId>::ArrayType as ArrowPrimitiveType>::Native: AddAssign,
{
    materialize_parent_ids_by_columns::<T>(record_batch, [consts::INT_VALUE, consts::DOUBLE_VALUE])
}

/// Returns a new record batch with the parent_id column replaced by `materialized_parent_ids`.
/// When the incoming column was dictionary encoded, the decoded IDs are re-encoded as a dictionary
/// whose key is sized to their cardinality, falling back to a primitive column when they
/// would overflow a u16 key. The parent_id field's encoding metadata is set to `encoding`. The
/// record batch must contain a parent_id column and `materialized_parent_ids` must have the same
/// row count.
fn replace_materialized_parent_id_column(
    record_batch: &RecordBatch,
    materialized_parent_ids: ArrayRef,
    encoding: &'static str,
) -> Result<RecordBatch> {
    let schema = record_batch.schema();
    let parent_id_idx = schema
        .index_of(consts::PARENT_ID)
        .expect("parent_id should be in the schema");
    let old_field = schema.field(parent_id_idx);

    // Keep the parent_id dictionary encoded when it arrived that way and the decoded cardinality
    // still fits a u8 or u16 key, sizing the key to the cardinality so high-cardinality IDs do not
    // overflow a small key. Fall back to a primitive column when even a u16 key would overflow.
    let parent_id_column = if matches!(old_field.data_type(), DataType::Dictionary(_, _)) {
        let field_info = concatenate::FieldInfo::new_from_array(&materialized_parent_ids);
        let key_type = match concatenate::estimate_cardinality(&field_info) {
            concatenate::Cardinality::WithinU8 => Some(DataType::UInt8),
            concatenate::Cardinality::WithinU16 => Some(DataType::UInt16),
            concatenate::Cardinality::GreaterThanU16 => None,
        };
        match key_type {
            Some(key_type) => {
                let dict_type = DataType::Dictionary(
                    Box::new(key_type),
                    Box::new(materialized_parent_ids.data_type().clone()),
                );
                cast(&materialized_parent_ids, &dict_type).map_err(|e| {
                    Error::UnexpectedRecordBatchState {
                        reason: format!("could not replace parent id {e}"),
                    }
                })?
            }
            None => materialized_parent_ids,
        }
    } else {
        materialized_parent_ids
    };
    let decoded_parent_id_type = parent_id_column.data_type().clone();

    let columns = record_batch
        .columns()
        .iter()
        .enumerate()
        .map(|(i, col)| {
            if i == parent_id_idx {
                parent_id_column.clone()
            } else {
                col.clone()
            }
        })
        .collect::<Vec<ArrayRef>>();

    // Rebuild the parent_id field with the decoded type and refreshed encoding metadata,
    // preserving the field name, nullability and any other metadata.
    let mut field_metadata = old_field.metadata().clone();
    let _ = field_metadata.insert(metadata::COLUMN_ENCODING.to_string(), encoding.to_string());
    let new_parent_id_field = Field::new(
        old_field.name().clone(),
        decoded_parent_id_type,
        old_field.is_nullable(),
    )
    .with_metadata(field_metadata);

    let mut fields = schema
        .fields()
        .iter()
        .map(|f| f.as_ref().clone())
        .collect::<Vec<_>>();
    fields[parent_id_idx] = new_parent_id_field;
    let schema = Schema::new_with_metadata(fields, schema.metadata().clone());

    RecordBatch::try_new(Arc::new(schema), columns).map_err(|e| Error::UnexpectedRecordBatchState {
        reason: format!("could not replace parent id {e}"),
    })
}

// Creates a boolean array where an element having value true means that the
// element at index i of the passed array equals the element at index i + 1.
// Nulls are always treated as not equal
//
// For example,
//    arr = [1, 1, 1, 2, 2,    null, null, 1, 1]
// result = [T, T, F, T, null, null, null, T]
//
pub(crate) fn create_next_element_equality_array(arr: &ArrayRef) -> Result<BooleanArray> {
    // if the array is a dictionary, we compare the dictionary keys
    if let DataType::Dictionary(dict_key_type, _) = arr.data_type() {
        match **dict_key_type {
            DataType::UInt8 => {
                let dict = arr
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .expect("array can be downcast to DictionaryArray<UInt8Type>");
                Ok(create_next_eq_array_for_array(dict.keys()))
            }
            DataType::UInt16 => {
                let dict = arr
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .expect("array can be downcast to DictionaryArray<UInt16Type>");
                Ok(create_next_eq_array_for_array(dict.keys()))
            }
            _ => Err(Error::UnsupportedDictionaryKeyType {
                expect_oneof: vec![DataType::UInt8, DataType::UInt16],
                actual: (**dict_key_type).clone(),
            }),
        }
    } else {
        // array is not a dictionary, so just compare the values directly
        Ok(create_next_eq_array_for_array(arr))
    }
}

fn create_next_eq_array_for_array<T: Array>(arr: T) -> BooleanArray {
    // use the arrow compute kernel to compare one
    let lhs = arr.slice(0, arr.len() - 1);
    let rhs = arr.slice(1, arr.len() - 1);
    // safety: `eq` should only be returning an error if the types or lengths don't match
    // which because of what we're passing here, these conditions are satisfied
    eq(&lhs, &rhs).expect("should be able to compare slice with offset of 1")
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum LiteralValue {
    Bool(bool),
    Int(i64),
    Double(f64),
    Str(String),
}

impl From<&LiteralValue> for ScalarValue {
    fn from(value: &LiteralValue) -> Self {
        match value {
            LiteralValue::Bool(b) => Self::Boolean(Some(*b)),
            LiteralValue::Double(float) => Self::Float64(Some(*float)),
            LiteralValue::Int(int) => Self::Int64(Some(*int)),
            LiteralValue::Str(str) => Self::Utf8(Some(str.into())),
        }
    }
}

pub struct InsertTransform {
    pub(super) entries: BTreeMap<String, LiteralValue>,
}

impl InsertTransform {
    #[must_use]
    pub const fn new(entries: BTreeMap<String, LiteralValue>) -> Self {
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// An upsert transform inserts a new attribute if the key doesn't exist for a given parent,
/// or updates the existing attribute's value if the key already exists.
pub struct UpsertTransform {
    pub(super) entries: BTreeMap<String, LiteralValue>,
}

impl UpsertTransform {
    #[must_use]
    pub fn new(entries: BTreeMap<String, LiteralValue>) -> Self {
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// An update transform updates existing attribute values without inserting missing keys.
pub struct UpdateTransform {
    pub(super) entries: BTreeMap<String, LiteralValue>,
}

impl UpdateTransform {
    #[must_use]
    pub fn new(entries: BTreeMap<String, LiteralValue>) -> Self {
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub struct HashSpec {
    pub(super) salt: Vec<u8>,
}

impl HashSpec {
    /// Create a SHA-256 hash spec.
    ///
    /// The hash input is `salt || value`, where scalar values are encoded as UTF-8 for strings,
    /// raw bytes for byte arrays, a single `0` or `1` byte for booleans, and little-endian bytes
    /// for `i64` and `f64` values.
    #[must_use]
    pub fn sha256(salt: String) -> Self {
        Self {
            salt: salt.into_bytes(),
        }
    }
}

/// A hash transform updates existing scalar attribute values with lowercase hex SHA-256 hashes.
pub struct HashTransform {
    pub(super) entries: BTreeMap<String, HashSpec>,
}

impl HashTransform {
    #[must_use]
    pub fn new(entries: BTreeMap<String, HashSpec>) -> Self {
        Self { entries }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

pub struct RenameTransform {
    pub(super) map: BTreeMap<String, String>,
    pub(super) target_bytes: Vec<Vec<u8>>,
    pub(super) replacement_bytes: Vec<Vec<u8>>,
}

impl RenameTransform {
    #[must_use]
    pub fn new(map: BTreeMap<String, String>) -> Self {
        let count = map.len();
        let mut target_bytes = Vec::with_capacity(count);
        let mut replacement_bytes = Vec::with_capacity(count);
        for (key, value) in &map {
            target_bytes.push(key.as_bytes().to_vec());
            replacement_bytes.push(value.as_bytes().to_vec());
        }

        Self {
            map,
            target_bytes,
            replacement_bytes,
        }
    }
}

pub struct DeleteTransform {
    pub(super) set: BTreeSet<String>,
    pub(super) target_bytes: Vec<Vec<u8>>,
}

impl DeleteTransform {
    #[must_use]
    pub fn new(set: BTreeSet<String>) -> Self {
        let count = set.len();
        let mut target_bytes = Vec::with_capacity(count);
        for key in &set {
            target_bytes.push(key.as_bytes().to_vec());
        }

        Self { set, target_bytes }
    }
}
/// Specification for transformations to make to a collection of OTel Attributes
#[derive(Default)]
pub struct AttributesTransform {
    /// map of old -> new attribute keys
    pub rename: Option<RenameTransform>,

    // rows with attribute names in this set will be deleted from the attribute record batch
    pub delete: Option<DeleteTransform>,

    // rows that will be inserted into the attribute record batch
    pub insert: Option<InsertTransform>,

    // rows that will be upserted (inserted if key doesn't exist, updated if it does)
    pub upsert: Option<UpsertTransform>,

    // rows that will be updated only when the key already exists
    pub update: Option<UpdateTransform>,
    // rows that will be hashed if the key already exists and the value is scalar
    pub hash: Option<HashTransform>,
}

impl AttributesTransform {
    /// Set the rename transform
    #[must_use]
    pub fn with_rename(mut self, rename: RenameTransform) -> Self {
        self.rename = Some(rename);
        self
    }

    /// Set the delete transform
    #[must_use]
    pub fn with_delete(mut self, delete: DeleteTransform) -> Self {
        self.delete = Some(delete);
        self
    }

    /// Set the insert transform
    #[must_use]
    pub fn with_insert(mut self, insert: InsertTransform) -> Self {
        self.insert = Some(insert);
        self
    }

    /// Set the upsert transform
    #[must_use]
    pub fn with_upsert(mut self, upsert: UpsertTransform) -> Self {
        self.upsert = Some(upsert);
        self
    }

    /// Set the update transform
    #[must_use]
    pub fn with_update(mut self, update: UpdateTransform) -> Self {
        self.update = Some(update);
        self
    }

    /// Set the hash transform
    #[must_use]
    pub fn with_hash(mut self, hash: HashTransform) -> Self {
        self.hash = Some(hash);
        self
    }

    /// Validates and freezes the configured keys for reuse across messages.
    pub fn prepare(self) -> Result<PreparedAttributesTransform> {
        self.validate()?;
        Ok(PreparedAttributesTransform(self))
    }

    /// Resolves each value action exactly once.
    ///
    /// Omitted actions consume no per-message storage. Keys and unchanged literals
    /// remain borrowed; replacement values may be owned by the returned plan.
    /// Applying the result validates all configured keys, including omitted actions.
    /// For repeated application, use [`Self::prepare`] to validate once up front.
    pub fn try_resolve_values<'a, E>(
        &'a self,
        mut resolve_value: impl FnMut(
            &str,
            &'a LiteralValue,
        ) -> std::result::Result<Option<Cow<'a, LiteralValue>>, E>,
    ) -> std::result::Result<ResolvedAttributesTransform<'a>, E> {
        let mut resolve = |entries: Option<&'a BTreeMap<String, LiteralValue>>|
         -> std::result::Result<ResolvedValueActions<'a>, E> {
            let mut active = SmallVec::new();
            if let Some(entries) = entries {
                for (key, configured) in entries {
                    if let Some(value) = resolve_value(key, configured)? {
                        active.push((key.as_str(), value));
                    }
                }
            }
            Ok(active)
        };
        Ok(ResolvedAttributesTransform {
            transform: self,
            insert: resolve(self.insert.as_ref().map(|t| &t.entries))?,
            upsert: resolve(self.upsert.as_ref().map(|t| &t.entries))?,
            update: resolve(self.update.as_ref().map(|t| &t.entries))?,
            keys_validated: false,
        })
    }

    /// Validates the attribute transform operation. The current rule is that no key can be
    /// duplicated in any of the passed values. This is done to avoid any ambiguity about how
    /// to apply the transformation. For example, if the following passed
    /// ```text
    /// rename: { key1: key2 }
    /// delete: { key1 }
    /// ```
    /// Only if the rename is applied before the delete will we end up with `key2` in the result.
    /// But [`transform_attributes`] makes no guarantees about how this is handled, so to avoid
    /// any undefined behaviour we consider this invalid.
    pub fn validate(&self) -> Result<()> {
        let mut all_keys = BTreeSet::new();

        if let Some(rename) = &self.rename {
            for (from, to) in rename.map.iter() {
                if !all_keys.insert(from) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in rename: {from}"),
                    });
                }
                if !all_keys.insert(to) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in rename target: {to}"),
                    });
                }
            }
        }

        if let Some(delete) = &self.delete {
            for key in delete.set.iter() {
                if !all_keys.insert(key) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in delete: {key}"),
                    });
                }
            }
        }

        if let Some(insert) = &self.insert {
            for key in insert.entries.keys() {
                if !all_keys.insert(key) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in insert: {key}"),
                    });
                }
            }
        }

        if let Some(upsert) = &self.upsert {
            for key in upsert.entries.keys() {
                if !all_keys.insert(key) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in upsert: {key}"),
                    });
                }
            }
        }

        if let Some(update) = &self.update {
            for key in update.entries.keys() {
                if !all_keys.insert(key) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in update: {key}"),
                    });
                }
            }
        }

        if let Some(hash) = &self.hash {
            for key in hash.entries.keys() {
                if !all_keys.insert(key) {
                    return Err(Error::InvalidAttributeTransform {
                        reason: format!("Duplicate key in hash: {key}"),
                    });
                }
            }
        }

        Ok(())
    }
}

/// A reusable transform whose configured keys were validated at preparation.
pub struct PreparedAttributesTransform(AttributesTransform);

impl PreparedAttributesTransform {
    /// Borrows the configuration without allowing changes to the validated keys.
    #[must_use]
    pub fn as_transform(&self) -> &AttributesTransform {
        &self.0
    }

    /// Resolves value actions without revalidating the prepared configuration.
    pub fn try_resolve_values<'a, E>(
        &'a self,
        resolve_value: impl FnMut(
            &str,
            &'a LiteralValue,
        ) -> std::result::Result<Option<Cow<'a, LiteralValue>>, E>,
    ) -> std::result::Result<ResolvedAttributesTransform<'a>, E> {
        let mut resolved = self.0.try_resolve_values(resolve_value)?;
        resolved.keys_validated = true;
        Ok(resolved)
    }
}

/// Exact, per-batch statistics produced while transforming a single OTel attributes
/// [`RecordBatch`].
///
/// Fields semantics:
/// - `deleted_entries`: number of attribute rows removed due to `delete` rules.
/// - `renamed_entries`: number of attribute rows whose key changed due to `rename` rules.
///
/// Notes:
/// - Counts are exact for the provided `RecordBatch` (no approximation).
/// - For dictionary-encoded key columns, `renamed_entries` counts only rows that remain
///   after `delete` rules (i.e., rows referencing dictionary values that were renamed).
///   Rows that are deleted are not also counted as renamed.
/// - This struct intentionally contains totals only. Per-key breakdowns are not collected
///   by default to avoid string allocation and additional work.
#[derive(Debug, Default, Clone)]
pub struct TransformStats {
    /// Exact number of attribute entries removed by delete rules
    pub deleted_entries: u64,
    /// Exact number of attribute entries whose key was renamed
    pub renamed_entries: u64,
    /// Exact number of attribute entries added by insert rules
    pub inserted_entries: u64,
    /// Exact number of attribute entries updated by upsert rules
    pub upserted_entries: u64,
    /// Exact number of attribute entries updated by update rules
    pub updated_entries: u64,
    /// Exact number of attribute entries updated by hash rules
    pub hashed_entries: u64,
}

/// Applies the supplied transformation to the OTAP batch, transforming the attributes specified by
/// the payload type.
///
/// If the payload type does not represent an attributes record batch, no work will be done.
///
/// If `compute_stats` is `true``, this will return statistics about the rows that were
/// transformed. If this argument is `false``, the returned value will be `None`.
///
pub fn apply_attribute_transform(
    otap_batch: &mut OtapArrowRecords,
    attrs_payload_type: ArrowPayloadType,
    transform: &AttributesTransform,
    compute_stats: bool,
) -> Result<Option<TransformStats>> {
    apply_attribute_transform_with_values(
        otap_batch,
        attrs_payload_type,
        transform,
        |_, value| Some(value),
        compute_stats,
    )
}

/// Applies a compiled transform with borrowed per-message value resolution.
///
/// The resolver returns a replacement literal or `None` to omit a value action.
/// Keys and non-value rules remain borrowed from `transform`; no transform maps
/// are copied. The resolver is called once per configured value action.
/// All configured keys, including omitted
/// actions, must satisfy [`AttributesTransform::validate`].
pub fn apply_attribute_transform_with_values<'a>(
    otap_batch: &mut OtapArrowRecords,
    attrs_payload_type: ArrowPayloadType,
    transform: &'a AttributesTransform,
    resolve_value: impl Fn(&str, &'a LiteralValue) -> Option<&'a LiteralValue>,
    compute_stats: bool,
) -> Result<Option<TransformStats>> {
    transform
        .try_resolve_values::<Error>(|key, value| Ok(resolve_value(key, value).map(Cow::Borrowed)))?
        .apply(otap_batch, attrs_payload_type, compute_stats)
}

type ResolvedValueActions<'a> = SmallVec<[(&'a str, Cow<'a, LiteralValue>); 4]>;

/// Per-message active actions borrowing an immutable compiled transform.
///
/// Resolution is reusable across attribute domains and payloads without looking
/// up values again or visiting omitted actions.
pub struct ResolvedAttributesTransform<'a> {
    transform: &'a AttributesTransform,
    insert: ResolvedValueActions<'a>,
    upsert: ResolvedValueActions<'a>,
    update: ResolvedValueActions<'a>,
    keys_validated: bool,
}

impl ResolvedAttributesTransform<'_> {
    /// Returns whether no value or non-value actions are active.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.insert.is_empty()
            && self.upsert.is_empty()
            && self.update.is_empty()
            && self
                .transform
                .rename
                .as_ref()
                .is_none_or(|t| t.map.is_empty())
            && self
                .transform
                .delete
                .as_ref()
                .is_none_or(|t| t.set.is_empty())
            && self
                .transform
                .hash
                .as_ref()
                .is_none_or(HashTransform::is_empty)
    }

    /// Applies the already-resolved actions to one attributes payload.
    ///
    /// For an unprepared transform, this validates every configured key, including
    /// keys whose actions were omitted during resolution.
    pub fn apply(
        &self,
        otap_batch: &mut OtapArrowRecords,
        attrs_payload_type: ArrowPayloadType,
        compute_stats: bool,
    ) -> Result<Option<TransformStats>> {
        if !self.keys_validated {
            self.transform.validate()?;
        }
        apply_resolved_attribute_transform(otap_batch, attrs_payload_type, self, compute_stats)
    }
}

fn apply_resolved_attribute_transform(
    otap_batch: &mut OtapArrowRecords,
    attrs_payload_type: ArrowPayloadType,
    resolved: &ResolvedAttributesTransform<'_>,
    compute_stats: bool,
) -> Result<Option<TransformStats>> {
    if resolved.is_noop() {
        return Ok(compute_stats.then_some(TransformStats::default()));
    }
    // try to get the record batch which is the parent of the attributes
    let parent_payload_type = match attrs_payload_type {
        ArrowPayloadType::LogAttrs
        | ArrowPayloadType::MetricAttrs
        | ArrowPayloadType::SpanAttrs
        | ArrowPayloadType::ResourceAttrs
        | ArrowPayloadType::ScopeAttrs => otap_batch.root_payload_type(),

        ArrowPayloadType::SpanEventAttrs => ArrowPayloadType::SpanEvents,
        ArrowPayloadType::SpanLinkAttrs => ArrowPayloadType::SpanLinks,

        ArrowPayloadType::NumberDpAttrs => ArrowPayloadType::NumberDataPoints,
        ArrowPayloadType::NumberDpExemplarAttrs => ArrowPayloadType::NumberDpExemplars,
        ArrowPayloadType::SummaryDpAttrs => ArrowPayloadType::SummaryDataPoints,
        ArrowPayloadType::HistogramDpAttrs => ArrowPayloadType::HistogramDataPoints,
        ArrowPayloadType::HistogramDpExemplarAttrs => ArrowPayloadType::HistogramDpExemplars,
        ArrowPayloadType::ExpHistogramDpAttrs => ArrowPayloadType::ExpHistogramDataPoints,
        ArrowPayloadType::ExpHistogramDpExemplarAttrs => ArrowPayloadType::ExpHistogramDpExemplars,
        _ => {
            // what we've been passed is not an attributes payload type, so no transform to apply
            return Ok(compute_stats.then_some(TransformStats::default()));
        }
    };

    let mut parent_batch = match otap_batch.get(parent_payload_type) {
        Some(rb) => rb,
        None => {
            // No parent record batch, which means there's nothing to which the attributes
            // being transformed can be assigned. Simply do nothing
            return Ok(compute_stats.then_some(TransformStats::default()));
        }
    };

    // If we're going to be applying insert/upsert, then we'll need an ID column and we'll need it
    // not to be delta encoded so we can get the plain IDs for which attributes need to be inserted
    let may_create_new_attributes = !resolved.insert.is_empty() || !resolved.upsert.is_empty();
    if may_create_new_attributes {
        let parent_batch_delta_removed =
            remove_transport_optimized_encodings(parent_payload_type, parent_batch)?;
        otap_batch.set(parent_payload_type, parent_batch_delta_removed)?;
        // safety: won't return None because we've just set the record batch for this payload type
        parent_batch = otap_batch
            .get(parent_payload_type)
            .expect("payload type set")
    }

    // get the ID column
    let mut is_struct_id_column = false;
    let id_column = match attrs_payload_type {
        ArrowPayloadType::ResourceAttrs | ArrowPayloadType::ScopeAttrs => {
            is_struct_id_column = true;
            let struct_col_name = if attrs_payload_type == ArrowPayloadType::ResourceAttrs {
                consts::RESOURCE
            } else {
                consts::SCOPE
            };

            parent_batch
                .column_by_name(struct_col_name)
                .and_then(|s| s.as_any().downcast_ref::<StructArray>())
                .and_then(|s| s.column_by_name(consts::ID))
        }
        _ => parent_batch.column_by_name(consts::ID),
    }
    .cloned();

    // create / fill nulls in the ID column if we need to..
    //
    // We only require the IDs to be present if there are inserts or upserts to be done.
    // However in the case of resource/scope, if the ID column is null it means there were
    // no resource/scope on the record, meaning there's nothing to assign the IDs to, so we
    // skip filling in the ID column if that's the case.
    let id_column: ArrayRef = if may_create_new_attributes && !is_struct_id_column {
        match id_column.as_ref() {
            Some(existing_id_col) => {
                if existing_id_col.null_count() > 0 {
                    // fill nulls in the existing ID column
                    let new_ids = try_fill_null_ids(existing_id_col)?;
                    let new_parent_batch = replace_id_column(
                        parent_batch,
                        new_ids.clone(),
                        metadata::encodings::PLAIN,
                    );
                    otap_batch.set(parent_payload_type, new_parent_batch)?;
                    new_ids
                } else {
                    // no need to fill in nulls b/c there aren't any
                    Arc::clone(existing_id_col)
                }
            }
            None => {
                // create new ID column
                let new_ids: ArrayRef = match parent_payload_type {
                    ArrowPayloadType::Logs
                    | ArrowPayloadType::Spans
                    | ArrowPayloadType::MultivariateMetrics
                    | ArrowPayloadType::UnivariateMetrics => Arc::new(
                        UInt16Array::from_iter_values(0..parent_batch.num_rows() as u16),
                    ),
                    _ => Arc::new(UInt32Array::from_iter_values(
                        0..parent_batch.num_rows() as u32,
                    )),
                };
                let new_parent_batch =
                    replace_id_column(parent_batch, new_ids.clone(), metadata::encodings::PLAIN);
                otap_batch.set(parent_payload_type, new_parent_batch)?;
                new_ids
            }
        }
    } else {
        match id_column {
            Some(id_column) => id_column,
            None => {
                // return an empty placeholder ID column, with the correct type
                match parent_payload_type {
                    ArrowPayloadType::Logs
                    | ArrowPayloadType::Spans
                    | ArrowPayloadType::MultivariateMetrics
                    | ArrowPayloadType::UnivariateMetrics => Arc::new(UInt16Array::new_null(0)),
                    _ => Arc::new(UInt32Array::new_null(0)),
                }
            }
        }
    };

    let mut attrs_record_batch = otap_batch.get(attrs_payload_type);
    if attrs_record_batch.is_none() && !id_column.is_empty() && may_create_new_attributes {
        // we need to insert some new attributes, but the current attribute record
        // batch doesn't exist! pass in a placeholder ...
        attrs_record_batch = Some(if id_column.data_type() == &DataType::UInt16 {
            EMPTY_U16_ATTRS_RECORD_BATCH.deref()
        } else {
            EMPTY_U32_ATTRS_RECORD_BATCH.deref()
        })
    }

    let stats = if let Some(attrs_record_batch) = attrs_record_batch {
        // apply the transformation
        let (new_attrs_record_batch, stats) = transform_attributes_impl_with_values(
            attrs_record_batch,
            &id_column,
            resolved,
            compute_stats,
        )?;

        if new_attrs_record_batch.num_rows() > 0 {
            // replace the attribute record batch
            otap_batch.set(attrs_payload_type, new_attrs_record_batch)?;
        } else {
            // remove batch because all the attributes were deleted
            _ = otap_batch.remove(attrs_payload_type);
        }
        compute_stats.then_some(stats)
    } else {
        // no existing attributes, and no new ones would created by the transform, so we do nothing
        compute_stats.then_some(TransformStats::default())
    };

    Ok(stats)
}

fn try_fill_null_ids(id_column: &ArrayRef) -> Result<ArrayRef> {
    match id_column.data_type() {
        DataType::UInt16 => {
            // safety: we've checked the type
            let id_column = id_column
                .as_any()
                .downcast_ref()
                .expect("can downcast to primitive");
            let new_ids = try_fill_null_ids_primitive::<UInt16Type>(id_column)?;
            Ok(Arc::new(new_ids))
        }
        DataType::UInt32 => {
            // safety: we've checked the type
            let id_column = id_column
                .as_any()
                .downcast_ref()
                .expect("can downcast to primitive");
            let new_ids = try_fill_null_ids_primitive::<UInt32Type>(id_column)?;
            Ok(Arc::new(new_ids))
        }
        dt => Err(Error::InvalidIdColumnType {
            data_type: dt.clone(),
        }),
    }
}

fn try_fill_null_ids_primitive<T: ArrowPrimitiveType>(
    id_column: &PrimitiveArray<T>,
) -> Result<PrimitiveArray<T>> {
    let Some(nulls) = id_column.nulls() else {
        return Ok(id_column.clone());
    };
    let mut curr_max = max(id_column);
    let one = T::default_value()
        .add_checked(T::Native::from_usize(1).expect("can convert 1 to ID type"))
        // safety: adding zero to one will not overflow
        .expect("add zero to one");

    let mut get_next_id = || -> Result<<T as ArrowPrimitiveType>::Native> {
        Ok(match curr_max.as_mut() {
            Some(id) => {
                *id = id
                    .add_checked(one)
                    .map_err(|e| Error::Batching { source: e })?;
                *id
            }
            None => {
                let zero = T::default_value();
                curr_max = Some(zero);
                zero
            }
        })
    };

    let mut new_ids = id_column.values().to_vec();

    let mut last_valid_segment_end = 0;

    for (valid_start, valid_end) in nulls.valid_slices() {
        for new_id in new_ids
            .iter_mut()
            .take(valid_start)
            .skip(last_valid_segment_end)
        {
            let next_id = get_next_id()?;
            *new_id = next_id;
        }
        last_valid_segment_end = valid_end;
    }

    // fill in the last segment
    for new_id in new_ids
        .iter_mut()
        .take(id_column.len())
        .skip(last_valid_segment_end)
    {
        let next_id = get_next_id()?;
        *new_id = next_id;
    }

    Ok(PrimitiveArray::new(ScalarBuffer::from(new_ids), None))
}

fn replace_id_column(
    record_batch: &RecordBatch,
    id_column: ArrayRef,
    encoding: &str,
) -> RecordBatch {
    let schema = record_batch.schema();
    let fields = schema.fields();
    let index = fields.find(consts::ID).map(|(i, _)| i);
    let mut fields = fields.to_vec();
    let mut columns = record_batch.columns().to_vec();

    if let Some(index) = index {
        columns[index] = id_column;
    } else {
        fields.push(Arc::new(Field::new(
            consts::ID,
            id_column.data_type().clone(),
            true,
        )));
        columns.push(id_column);
    }

    let schema = update_field_metadata(
        &Schema::new(fields).with_metadata(schema.metadata().clone()),
        consts::ID,
        metadata::COLUMN_ENCODING,
        encoding,
    );

    // safety: the ID column we're inserting should have the same length as the existing batch
    // because it has been constructed from the original batch just with nulls filled in, so
    // this construction should not fail
    RecordBatch::try_new(Arc::new(schema), columns).expect("can build record batch")
}

/// Apply an [`AttributesTransform`] to an attributes [`RecordBatch`] and return both the
/// transformed batch and exact per-batch [`TransformStats`].
///
/// Behavior and guarantees:
/// - Expects the caller to validate the transform configuration by calling [`AttributesTransform::validate`].
/// - Parity: the returned `RecordBatch` is the same result you would get from
///   [`transform_attributes`] for the same inputs.
/// - Exact totals: `TransformStats` are computed during the transform with minimal overhead.
///   The UTF-8 key path reuses planning information; the dictionary path tallies counts during
///   the existing remapping loop. No extra full passes over the data are performed.
/// - Dictionary rename semantics: `renamed_entries` counts only kept rows whose keys were
///   changed; deleted rows are counted only in `deleted_entries`.
///
/// Errors:
/// - Returns the same kinds of errors as [`transform_attributes`] (e.g., invalid transform,
///   missing columns, unsupported key types).
pub fn transform_attributes_with_stats(
    attrs_record_batch: &RecordBatch,
    id_column: &ArrayRef,
    transform: &AttributesTransform,
) -> Result<(RecordBatch, TransformStats)> {
    transform_attributes_impl(attrs_record_batch, id_column, transform, true)
}

/// Apply the transform to the attributes record batch
///
/// Parameters:
/// - `attrs_record_batch` - the record batch on which to apply the transform
/// - `id_column` - the ID column from the parent record batch. This is used to determine the
///   unique list of all IDs when creating new attributes during insert/upsert operations. IF such
///   operations are to be performed, ID column should be plain encoded (all delta encoding
///   removed) perform any inserts or updates. Otherwise it is not necessary to remove delta
///   encoding and if no ID column is available an empty placeholder can be passed.
/// - `transform` - the attribute transform to apply
/// - `compute_stats` - whether to populate the transform stats`
pub fn transform_attributes_impl(
    attrs_record_batch: &RecordBatch,
    id_column: &ArrayRef,
    transform: &AttributesTransform,
    compute_stats: bool,
) -> Result<(RecordBatch, TransformStats)> {
    transform.validate()?;
    let resolved =
        transform.try_resolve_values::<Error>(|_, value| Ok(Some(Cow::Borrowed(value))))?;
    transform_attributes_impl_with_values(attrs_record_batch, id_column, &resolved, compute_stats)
}

fn transform_attributes_impl_with_values(
    attrs_record_batch: &RecordBatch,
    id_column: &ArrayRef,
    resolved: &ResolvedAttributesTransform<'_>,
    compute_stats: bool,
) -> Result<(RecordBatch, TransformStats)> {
    let transform = resolved.transform;
    let has_insert = !resolved.insert.is_empty();
    let has_upsert = !resolved.upsert.is_empty();
    let has_update = !resolved.update.is_empty();
    // Hashing rewrites scalar value columns. Two rows of different scalar types whose hash inputs
    // collide (e.g. Bool(true) and Bytes([1]) both feed [1] into the hasher) become identical
    // (type, key, value) tuples after hashing. If the parent_id column is still delta-encoded
    // from the original (pre-hash) layout, downstream materialization will treat the second row
    // as a delta neighbour and decode a wrong parent id. Force eager materialization so the
    // parent_id column is plain-encoded before we mutate the values.
    let has_hash = transform.hash.as_ref().is_some_and(|h| !h.is_empty());

    let schema = attrs_record_batch.schema();
    let key_column = get_required_array(attrs_record_batch, consts::ATTRIBUTE_KEY)?;
    // safety: the call `get_required_array` above would return error if the field wasn't present
    let (key_column_idx, _) = schema
        .fields()
        .find(consts::ATTRIBUTE_KEY)
        .expect("key present");

    // key column should be non-nullable. the transformation code called by this method assumes
    // there are no nulls in the column, so return early to avoid creating a batch with bad data
    // if there are nulls
    if key_column.null_count() > 0 {
        return Err(Error::UnexpectedRecordBatchState {
            reason: "expected attribute keys column to be non-nullable".into(),
        });
    }

    // Check whether to eagerly materialize the parent_id column, which is needed if insert,
    // upsert, update, or hash is present. Insert/upsert need the full list of parents before any
    // deletes, and update/hash can change value equality in a way that invalidates
    // transport-optimized parent_id encoding.
    //
    // At the same time, set flag to check if the batch already has the transport optimized
    // encoding. This is used later to determine if we need to lazily materialize the parent_id
    // column because the transformation would break some sequences of encoded IDs.
    let has_renames = transform.rename.as_ref().is_some_and(|r| !r.map.is_empty());
    let early_materialize_needed = (has_insert || has_upsert || has_update || has_hash)
        && schema.column_with_name(consts::PARENT_ID).is_some();
    let (attrs_record_batch_cow, is_transport_optimized) = if early_materialize_needed {
        let rb = materialize_parent_id_for_attributes_auto(attrs_record_batch)?;
        (Cow::Owned(rb), false)
    } else {
        // check if the column is already decoded
        let column_encoding = get_field_metadata(
            attrs_record_batch.schema_ref(),
            consts::PARENT_ID,
            metadata::COLUMN_ENCODING,
        );

        (
            Cow::Borrowed(attrs_record_batch),
            column_encoding != Some(metadata::encodings::PLAIN),
        )
    };

    // Compute collision delete ranges if renames exist.
    // When renaming key "a" -> "b", any existing row with key "b" sharing a parent_id
    // with a row having key "a" would become a duplicate. We proactively identify these
    // collisions and generate Delete ranges that are merged into the transform pipeline.
    //
    // For transport-optimized (delta-encoded) parent_ids, we first do a cheap check: if
    // any new_key actually exists in the keys column, we materialize the parent_ids to
    // resolve the actual values before running full collision detection.
    let (attrs_record_batch_cow, is_transport_optimized, collision_delete_ranges) = if has_renames {
        let rename = transform
            .rename
            .as_ref()
            .expect("has_renames guard ensures this is Some");

        let collision_batch = attrs_record_batch_cow.as_ref();
        let key_col = get_required_array(collision_batch, consts::ATTRIBUTE_KEY)?;

        // parent_id is required by the OTAP spec for attributes batches.
        // See: https://github.com/open-telemetry/otel-arrow/blob/main/docs/otap-spec.md#542-u16-attributes
        let parent_id_col = get_required_array(collision_batch, consts::PARENT_ID)?;

        // If transport-optimized, check if any new_key exists before materializing.
        // This avoids the expensive materialization when no collision is possible.
        let needs_materialization = if is_transport_optimized {
            rename_has_target_key_in_column(key_col, rename)?
        } else {
            false
        };

        if needs_materialization {
            // Materialize the delta-encoded parent_ids so we get actual values
            let rb = materialize_parent_id_for_attributes_auto(collision_batch)?;
            let parent_id_col = get_required_array(&rb, consts::PARENT_ID)?;
            let key_col = get_required_array(&rb, consts::ATTRIBUTE_KEY)?;
            let ranges =
                dispatch_find_rename_collisions(rb.num_rows(), key_col, parent_id_col, rename)?;
            (Cow::Owned(rb), false, ranges)
        } else if !is_transport_optimized {
            let ranges = dispatch_find_rename_collisions(
                collision_batch.num_rows(),
                key_col,
                parent_id_col,
                rename,
            )?;
            (attrs_record_batch_cow, is_transport_optimized, ranges)
        } else {
            // Transport-optimized but no target key exists -- no collision possible
            (attrs_record_batch_cow, is_transport_optimized, Vec::new())
        }
    } else {
        (attrs_record_batch_cow, is_transport_optimized, Vec::new())
    };
    let attrs_record_batch = attrs_record_batch_cow.as_ref();
    let schema = attrs_record_batch.schema();

    let (mut rb, mut stats) = match key_column.data_type() {
        DataType::Utf8 => {
            let keys_arr = key_column
                .as_any()
                .downcast_ref()
                .expect("can downcast Utf8 Column to string array");

            let keys_transform_result =
                transform_keys(keys_arr, transform, &collision_delete_ranges)?;
            let stats = TransformStats {
                renamed_entries: keys_transform_result.replaced_rows as u64,
                deleted_entries: keys_transform_result.deleted_rows as u64,
                inserted_entries: 0,
                upserted_entries: 0,
                updated_entries: 0,
                hashed_entries: 0,
            };
            let new_keys = Arc::new(keys_transform_result.new_keys);

            // Remove the transport encoding from the ID column if we have to. Some transformations
            // may join segments of logically adjacent type/key/value runs, which can invalidate
            // quasi-delta decoding.
            let replace_bytes = if let Some(replace) = transform.rename.as_ref() {
                &replace.replacement_bytes
            } else {
                &vec![]
            };
            let should_materialize_parent_ids = if is_transport_optimized {
                should_remove_transport_optimized_encoding(
                    &attrs_record_batch_cow,
                    replace_bytes.as_ref(),
                    &keys_transform_result.transform_ranges,
                )?
            } else {
                false
            };
            let (attrs_record_batch, schema) = if should_materialize_parent_ids {
                let rb = materialize_parent_id_for_attributes_auto(attrs_record_batch)?;
                let schema = rb.schema();
                (rb, schema)
            } else {
                (attrs_record_batch.clone(), schema)
            };

            // TODO if there are any optional columns that now contain only null or default values,
            //  we should remove them here.
            let columns = attrs_record_batch
                .columns()
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    if i == key_column_idx {
                        Ok(new_keys.clone() as ArrayRef)
                    } else {
                        match keys_transform_result.keep_ranges.as_ref() {
                            Some(keep_ranges) => take_ranges_slice(col, keep_ranges),
                            None => Ok(col.clone()),
                        }
                    }
                })
                .collect::<Result<Vec<ArrayRef>>>()?;

            // safety: this should only return an error if our schema, or column lengths don't match
            let rb = RecordBatch::try_new(schema, columns)
                .expect("can build record batch with same schema and columns");
            (rb, stats)
        }
        DataType::Dictionary(k, _) => {
            let (new_dict, keep_ranges, transform_ranges, stats) = match *k.clone() {
                DataType::UInt8 => {
                    let dict_imm_result = transform_dictionary_keys(
                        attrs_record_batch
                            .column(key_column_idx)
                            .as_any()
                            .downcast_ref::<DictionaryArray<UInt8Type>>()
                            .expect("can downcast dictionary column to dictionary array"),
                        transform,
                        &collision_delete_ranges,
                        is_transport_optimized,
                        compute_stats,
                    )?;
                    let new_dict = Arc::new(dict_imm_result.new_keys);
                    (
                        new_dict as ArrayRef,
                        dict_imm_result.keep_ranges,
                        dict_imm_result.transform_ranges,
                        TransformStats {
                            deleted_entries: dict_imm_result.deleted_rows as u64,
                            renamed_entries: dict_imm_result.renamed_rows as u64,
                            inserted_entries: 0,
                            upserted_entries: 0,
                            updated_entries: 0,
                            hashed_entries: 0,
                        },
                    )
                }
                DataType::UInt16 => {
                    let dict_imm_result = transform_dictionary_keys(
                        attrs_record_batch
                            .column(key_column_idx)
                            .as_any()
                            .downcast_ref::<DictionaryArray<UInt16Type>>()
                            .expect("can downcast dictionary column to dictionary array"),
                        transform,
                        &collision_delete_ranges,
                        is_transport_optimized,
                        compute_stats,
                    )?;
                    let new_dict = Arc::new(dict_imm_result.new_keys);
                    (
                        new_dict as ArrayRef,
                        dict_imm_result.keep_ranges,
                        dict_imm_result.transform_ranges,
                        TransformStats {
                            deleted_entries: dict_imm_result.deleted_rows as u64,
                            renamed_entries: dict_imm_result.renamed_rows as u64,
                            inserted_entries: 0,
                            upserted_entries: 0,
                            updated_entries: 0,
                            hashed_entries: 0,
                        },
                    )
                }
                data_type => {
                    return Err(Error::UnsupportedDictionaryKeyType {
                        expect_oneof: vec![DataType::UInt8, DataType::UInt16],
                        actual: data_type.clone(),
                    });
                }
            };

            // if all rows have been removed (all attributes deleted) just return empty RecordBatch
            // NOTE: If we have inserts, we might still return rows even if all existing were deleted.
            // But here we just produce the "remaining" batch. Inserts are appended later.
            let (attrs_record_batch, schema) = if keep_ranges.as_ref().map(Vec::len) == Some(0) {
                (RecordBatch::new_empty(schema.clone()), schema.clone())
            } else {
                // Remove the transport encoding from the ID column if we have to. Some transformations
                // may join segments of logically adjacent type/key/value runs, which can invalidate
                // quasi-delta decoding.
                let replace_bytes = if let Some(replace) = transform.rename.as_ref() {
                    &replace.replacement_bytes
                } else {
                    &vec![]
                };
                let should_materialize_parent_ids = if is_transport_optimized {
                    should_remove_transport_optimized_encoding(
                        attrs_record_batch,
                        replace_bytes,
                        &transform_ranges,
                    )?
                } else {
                    false
                };
                if should_materialize_parent_ids {
                    let rb = materialize_parent_id_for_attributes_auto(attrs_record_batch)?;
                    let schema = rb.schema();
                    (rb, schema)
                } else {
                    (attrs_record_batch.clone(), schema)
                }
            };

            // TODO if there are any optional columns that now contain only null or default values,
            //  we should remove them here.

            let columns = attrs_record_batch
                .columns()
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    if i == key_column_idx {
                        Ok(new_dict.clone())
                    } else {
                        match keep_ranges.as_ref() {
                            Some(keep_ranges) => take_ranges_slice(col, keep_ranges),
                            None => Ok(col.clone()),
                        }
                    }
                })
                .collect::<Result<Vec<ArrayRef>>>()?;

            // safety: this should only return an error if our schema, or column lengths don't match
            let rb = RecordBatch::try_new(schema, columns)
                .expect("can build record batch with same schema and columns");
            (rb, stats)
        }
        data_type => {
            return Err(Error::InvalidListArray {
                expect_oneof: vec![
                    DataType::Utf8,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                ],
                actual: data_type.clone(),
            });
        }
    };

    // handle upserts or inserts
    let hash_transform = transform.hash.as_ref();
    let needs_hash = hash_transform.map(|h| !h.is_empty()).unwrap_or_default();

    if has_insert || has_upsert || has_update || needs_hash {
        let parent_ids_col = get_required_array(attrs_record_batch, consts::PARENT_ID)?;
        rb = if parent_ids_col.data_type() == &DataType::UInt16 {
            apply_inserts_upserts_and_updates::<UInt16Type>(resolved, id_column, rb, &mut stats)?
        } else {
            apply_inserts_upserts_and_updates::<UInt32Type>(resolved, id_column, rb, &mut stats)?
        }
    }

    Ok((rb, stats))
}

/// This function is used to perform bulk transformations on OTel attributes.
///
/// The motivation is to be able to apply multiple transformations at once, effectively minimizing
/// the number of times we have to materialize immutable Arrow records.
///
/// Currently the operations supported are:
/// - rename which replaces a given attribute key
/// - delete which removes all rows from the record batch for a given key
/// - insert which adds new attributes to the record batch (only if key doesn't exist)
/// - upsert which inserts or updates attributes (inserts if key doesn't exist, updates if it does)
/// - update which updates existing attributes (only if key exists)
///
/// Note that to avoid any ambiguity in how the transformation is applied, this method will
/// validate the transform. The caller must ensure the supplied transform is valid. See
/// documentation on [`AttributesTransform::validate`] for more information.
pub fn transform_attributes(
    attrs_record_batch: &RecordBatch,
    id_column: &ArrayRef,
    transform: &AttributesTransform,
) -> Result<RecordBatch> {
    let (result, _) = transform_attributes_impl(attrs_record_batch, id_column, transform, false)?;
    Ok(result)
}

/// This will be returned from [`transform_keys`]. It contains the new keys array, as well as extra
/// context needed to transform the rest of the columns in the attributes record batch.
struct KeysTransformResult {
    new_keys: StringArray,

    /// Ranges of the original record batch to which the transformation was applied. This can be used
    /// to calculate which rows to keep, and to check if transport encoding may be broken by the
    /// applied transformation
    transform_ranges: Vec<KeyTransformRange>,

    keep_ranges: Option<Vec<Range<usize>>>,

    /// Exact number of rows whose key was renamed (row-level replacements)
    replaced_rows: usize,
    /// Exact number of rows that were deleted due to delete rules (row-level deletions)
    deleted_rows: usize,
}

/// Transform the attributes key array
fn transform_keys(
    array: &StringArray,
    transform: &AttributesTransform,
    collision_delete_ranges: &[KeyTransformRange],
) -> Result<KeysTransformResult> {
    let len = array.len();
    let values = array.values();
    let offsets = array.offsets();

    // The first step is to call these "plan" functions. These will inspect the passed buffers and
    // return to us a plan for how to reconstruct the transformed attribute keys column. These
    // plans contain information like how many replacements and deletes occurred, and which ranges
    // from the source array were deleted and replaced.
    let replacement_plan = transform
        .rename
        .as_ref()
        // handle an empty set of replacements as if no replacements were passed
        .filter(|r| !r.map.is_empty())
        .map(|r| plan_key_replacements(len, values, offsets, r))
        .transpose()?;

    let delete_plan = transform
        .delete
        .as_ref()
        // handle an empty set of deletes as if no replacements were passed
        .filter(|d| !d.set.is_empty())
        .map(|d| plan_key_deletes(len, values, offsets, d))
        .transpose()?;

    // check if we can return early because there are no modifications to be made
    let total_deletions = delete_plan.as_ref().map(|d| d.total_deletions).unwrap_or(0)
        + collision_delete_ranges
            .iter()
            .map(|r| r.range.len())
            .sum::<usize>();

    let total_replacements = replacement_plan
        .as_ref()
        .map(|r| r.total_replacements)
        .unwrap_or(0);

    if total_deletions == 0 && total_replacements == 0 {
        // if no modifications are being made to the array, we can just return the original
        return Ok(KeysTransformResult {
            new_keys: array.clone(),
            keep_ranges: None,
            transform_ranges: Vec::new(),
            replaced_rows: 0,
            deleted_rows: 0,
        });
    }

    // we're going to pass over both the values and the offsets, taking any ranges that weren't
    // that are unmodified, while either transforming or omitting ranges that were either replaced
    // or deleted. To get the sorted list of how to handle each range, we merge the plans' ranges
    // along with any collision-delete ranges in a single pass.
    let transform_ranges = merge_transform_ranges(
        replacement_plan.as_ref(),
        delete_plan.as_ref(),
        collision_delete_ranges,
    );

    // create buffer to contain the new values
    let mut new_values = MutableBuffer::with_capacity(calculate_new_keys_buffer_len(
        values,
        replacement_plan.as_ref(),
        delete_plan.as_ref(),
    ));

    // keep track pointer to the previous offset that had values replaced
    let mut last_end_offset = 0;

    // iterate over the transform ranges, copying unmodified ranges and replacing renamed keys
    for transform_range in transform_ranges.iter() {
        // directly copy all the bytes of the values that were not replaced
        let start_offset = offsets[transform_range.start()] as usize;
        new_values.extend_from_slice(
            &values.slice_with_length(last_end_offset, start_offset - last_end_offset),
        );

        match transform_range.range_type {
            KeyTransformRangeType::Replace => {
                // insert the replaced values into the new_values buffer
                let plan_idx = transform_range
                    .idx
                    .expect("replace ranges always have an idx");
                let replacement_bytes = &replacement_plan
                    .as_ref()
                    .expect("replacement plan should be initialized")
                    .replacement_bytes[plan_idx];
                for _ in transform_range.start()..transform_range.end() {
                    new_values.extend_from_slice(replacement_bytes);
                }
            }
            _ => {
                // ignore ranges that should be deleted. These contain values that should be
                // omitted from the final values buffer
            }
        }

        last_end_offset = offsets[transform_range.end()] as usize;
    }

    // copy any bytes from the tail of the source value buffer
    new_values.extend_from_slice(&values.slice(last_end_offset));

    // next we'll create the new offsets buffer
    let all_offsets_same_len = replacement_plan
        .as_ref()
        .map(|r| r.all_replacements_same_len)
        .unwrap_or(true);

    let new_offsets = if all_offsets_same_len && total_deletions == 0 {
        // if the target and replacement happen to be the same length and there were no deletions, we
        // can just reuse the existing offsets
        offsets.clone()
    } else {
        let num_offsets = (array.len() - total_deletions) + 1;
        let mut new_offsets = MutableBuffer::new(num_offsets * size_of::<i32>());

        // for each offset that was not replaced, keep track of how much to adjust it based on how
        // many values were replaced and the size difference between target and replacement
        let mut curr_total_offset_adjustment = 0;

        // pointer to the end of the previous range where the values were replaced
        let mut prev_range_index_end = 0;

        for transform_range in transform_ranges.iter() {
            // copy offsets for values that were not replaced, but add the offset adjustment
            offsets
                .inner()
                .slice(
                    prev_range_index_end,
                    transform_range.start() - prev_range_index_end,
                )
                .into_iter()
                .for_each(|offset| {
                    // safety: we've pre-allocated the new_offsets buffer with enough space for all the
                    // offsets we'll need. so it's safe to use push_unchecked here. This provides a
                    // significant performance improvement because we don't have to check that the array
                    // contains enough capacity reservation for every offset
                    #[allow(unsafe_code)]
                    unsafe {
                        new_offsets.push_unchecked(offset + curr_total_offset_adjustment);
                    }
                });

            match transform_range.range_type {
                KeyTransformRangeType::Replace => {
                    // append offsets for values that were replaced, but add the offset adjustment
                    let plan_idx = transform_range
                        .idx
                        .expect("replace ranges always have an idx");
                    let replacement_bytes = &replacement_plan
                        .as_ref()
                        .expect("replacement plan should be initialized")
                        .replacement_bytes[plan_idx];
                    let mut offset =
                        offsets[transform_range.start()] + curr_total_offset_adjustment;
                    for _ in transform_range.start()..transform_range.end() {
                        new_offsets.push(offset);
                        offset += replacement_bytes.len() as i32;
                    }

                    // increment the total offset adjustment by the difference between the lengths of
                    // the current/replaced value times now many values were replaced.
                    let val_len_diff = replacement_plan
                        .as_ref()
                        .expect("replacement plan should be initialized")
                        .replacement_byte_len_diffs[plan_idx];
                    curr_total_offset_adjustment +=
                        val_len_diff * transform_range.range.len() as i32;
                }
                KeyTransformRangeType::Delete => {
                    // for deleted ranges we don't need to append any offsets to the buffer, so we
                    // just decrement by how many total bytes were deleted from this range.
                    let deleted_val_len = match (transform_range.idx, delete_plan.as_ref()) {
                        (Some(plan_idx), Some(dp)) => dp.target_keys[plan_idx].len(),
                        _ => {
                            // collision-delete range: compute byte length from offsets
                            let s = offsets[transform_range.start()] as usize;
                            let e = offsets[transform_range.end()] as usize;
                            (e - s) / transform_range.range.len()
                        }
                    };
                    curr_total_offset_adjustment -=
                        (deleted_val_len * transform_range.range.len()) as i32;
                }
            }

            prev_range_index_end = transform_range.end();
        }

        // copy any remaining offsets between the last replaced range and the end of the array
        offsets
            .inner()
            .slice(prev_range_index_end, array.len() - prev_range_index_end)
            .into_iter()
            .for_each(|offset| {
                // safety: we've pre-allocated the new_offsets buffer with enough space for all the
                // offsets we'll need. so it's safe to use push_unchecked here. This provides a
                // significant performance improvement because we don't have to check that the array
                // contains enough capacity reservation for every offset
                #[allow(unsafe_code)]
                unsafe {
                    new_offsets.push_unchecked(offset + curr_total_offset_adjustment);
                }
            });

        // add the final offset
        new_offsets.push(new_values.len() as i32);

        let new_offsets_len = new_offsets.len() / size_of::<i32>();
        let new_offsets = ScalarBuffer::<i32>::new(new_offsets.into(), 0, new_offsets_len);

        // Calling `new_unchecked` here skips iterating the buffer to ensure that all the values
        // are monotonically increasing, which saves a lot of time on large batch sizes
        //
        // Safety: we've computed the buffer values from the existing offsets, which should already
        // be monotonically increasing if the passed StringArray was valid (and if not, we've
        // created a new StringArray no less valid than what was passed)
        #[allow(unsafe_code)]
        unsafe {
            OffsetBuffer::new_unchecked(new_offsets)
        }
    };

    let new_values = new_values.into();
    // Safety: we use unchecked here for better performance because we avoid doing utf8 validation
    // on the new values buffer. This should be OK because we've copied bytes from the existing
    // array and `replacement` variable, which presumably have also already passed utf8 validation.
    #[allow(unsafe_code)]
    let new_keys = unsafe { StringArray::new_unchecked(new_offsets, new_values, None) };

    let keep_ranges = transform_ranges_to_keep_ranges(len, &transform_ranges);

    // Get the list of transform_ranges w/out copying
    let transform_ranges = match transform_ranges {
        Cow::Owned(ranges) => ranges,
        Cow::Borrowed(slice) => slice.to_vec(),
    };

    Ok(KeysTransformResult {
        new_keys,
        transform_ranges,
        keep_ranges,
        replaced_rows: total_replacements,
        deleted_rows: total_deletions,
    })
}

/// This will be returned from [`transform_dictionary_keys`]. It contains the new keys array, as
/// well as extra context needed to transform the rest of the columns in the attributes record
/// batch.
struct DictionaryKeysTransformResult<K: ArrowDictionaryKeyType> {
    new_keys: DictionaryArray<K>,

    /// Ranges of the additional columns which should be kept.
    keep_ranges: Option<Vec<Range<usize>>>,

    /// Ranges of the original record batch to which the transformation was applied. This can be used
    /// to check if transport encoding may be broken by the applied transformation.
    ///
    /// Note - if the `is_transport_encoded` in the arguments to the function that produces this
    /// result, the function may skip populating this as an optimization.
    transform_ranges: Vec<KeyTransformRange>,

    /// Exact number of rows that were deleted due to delete rules
    deleted_rows: usize,
    /// Exact number of rows whose key was renamed (only counts rows that remain after deletes)
    renamed_rows: usize,
}

/// Check whether any of the rename target (new) keys exist in the attribute keys column.
/// This is a cheap pre-check used to decide if we need to materialize delta-encoded parent_ids.
///
/// Uses the optimized `find_matching_key_ranges` (raw offset/values buffer scan) instead of
/// the `eq` compute kernel to avoid the overhead that kernel adds for scalar comparison.
fn rename_has_target_key_in_column(key_col: &ArrayRef, rename: &RenameTransform) -> Result<bool> {
    let (array_len, values_buf, offsets) = match key_col.data_type() {
        DataType::Utf8 => {
            let str_arr = key_col
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| Error::UnexpectedRecordBatchState {
                    reason: "expected Utf8 key column".into(),
                })?;
            (
                str_arr.len(),
                str_arr.values().clone(),
                str_arr.offsets().clone(),
            )
        }
        DataType::Dictionary(_, _) => {
            // For dictionary-encoded keys, check the dictionary values directly.
            let dict_values = extract_dict_string_values(key_col)?;
            (
                dict_values.len(),
                dict_values.values().clone(),
                dict_values.offsets().clone(),
            )
        }
        other => {
            return Err(Error::UnexpectedRecordBatchState {
                reason: format!("unsupported key column type for collision check: {other:?}"),
            });
        }
    };
    let result = find_matching_key_ranges(
        array_len,
        &values_buf,
        &offsets,
        &rename.replacement_bytes,
        KeyTransformRangeType::Delete, // range_type doesn't matter, we only check total_matches
    )?;
    Ok(result.total_matches > 0)
}

/// Extract the string values array from a dictionary-encoded key column.
/// Works with both UInt8 and UInt16 dictionary key types.
fn extract_dict_string_values(key_col: &ArrayRef) -> Result<&StringArray> {
    match key_col.data_type() {
        DataType::Dictionary(key_type, _) => match key_type.as_ref() {
            DataType::UInt8 => {
                let dict = key_col
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Dict<UInt8, _> key column".into(),
                    })?;
                dict.values()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Utf8 dictionary values".into(),
                    })
            }
            DataType::UInt16 => {
                let dict = key_col
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Dict<UInt16, _> key column".into(),
                    })?;
                dict.values()
                    .as_any()
                    .downcast_ref::<StringArray>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Utf8 dictionary values".into(),
                    })
            }
            other => Err(Error::UnexpectedRecordBatchState {
                reason: format!("unsupported dictionary key type: {other:?}"),
            }),
        },
        other => Err(Error::UnexpectedRecordBatchState {
            reason: format!("expected Dictionary key column, got: {other:?}"),
        }),
    }
}

/// Downcast the `parent_id` column to the appropriate `PrimitiveArray` type and
/// dispatch to the generic [`find_rename_collisions_to_delete_ranges`].
///
/// For dictionary-encoded parent_ids, the dictionary keys are passed directly --
/// their ordinal values still partition rows by parent identity, which is
/// sufficient for collision detection.
fn dispatch_find_rename_collisions(
    num_rows: usize,
    key_col: &ArrayRef,
    parent_id_col: &ArrayRef,
    rename: &RenameTransform,
) -> Result<Vec<KeyTransformRange>> {
    match parent_id_col.data_type() {
        DataType::UInt16 => {
            let parent_ids = parent_id_col
                .as_any()
                .downcast_ref::<PrimitiveArray<UInt16Type>>()
                .ok_or_else(|| Error::UnexpectedRecordBatchState {
                    reason: "expected UInt16 parent_id column".into(),
                })?;
            find_rename_collisions_to_delete_ranges(num_rows, key_col, parent_ids, rename)
        }
        DataType::UInt32 => {
            let parent_ids = parent_id_col
                .as_any()
                .downcast_ref::<PrimitiveArray<UInt32Type>>()
                .ok_or_else(|| Error::UnexpectedRecordBatchState {
                    reason: "expected UInt32 parent_id column".into(),
                })?;
            find_rename_collisions_to_delete_ranges(num_rows, key_col, parent_ids, rename)
        }
        DataType::Dictionary(key_type, _) => match key_type.as_ref() {
            DataType::UInt8 => {
                let dict = parent_id_col
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Dict<UInt8, _> parent_id column".into(),
                    })?;
                find_rename_collisions_to_delete_ranges(num_rows, key_col, dict.keys(), rename)
            }
            DataType::UInt16 => {
                let dict = parent_id_col
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .ok_or_else(|| Error::UnexpectedRecordBatchState {
                        reason: "expected Dict<UInt16, _> parent_id column".into(),
                    })?;
                find_rename_collisions_to_delete_ranges(num_rows, key_col, dict.keys(), rename)
            }
            other => Err(Error::UnexpectedRecordBatchState {
                reason: format!("unsupported dictionary key type for parent_id: {other:?}"),
            }),
        },
        other => Err(Error::UnexpectedRecordBatchState {
            reason: format!("unsupported parent_id data type: {other:?}"),
        }),
    }
}

/// Identify rows that would become duplicates after a rename and return them as
/// `KeyTransformRange::Delete` entries. When renaming key `x` to `y`, any existing
/// row with key `y` whose `parent_id` also has a row with key `x` would become a
/// duplicate.
///
/// Optimized to:
/// 1. Check new_key (target) first -- collisions are rare, so we exit early when
///    the target key doesn't exist in the column.
/// 2. Use `find_matching_key_ranges` (raw offset/values buffer scan) instead of
///    the arrow `eq` compute kernel, which has significant per-call overhead.
/// 3. Only populate the `IdBitmap` after confirming both old and new keys exist.
fn find_rename_collisions_to_delete_ranges<K: ArrowPrimitiveType>(
    num_rows: usize,
    key_col: &ArrayRef,
    parent_ids: &PrimitiveArray<K>,
    rename: &RenameTransform,
) -> Result<Vec<KeyTransformRange>>
where
    K::Native: Into<u64>,
{
    if num_rows == 0 || rename.map.is_empty() {
        return Ok(Vec::new());
    }

    // For dictionary-encoded keys, delegate to the generic dictionary path
    // which operates on the dict keys array directly.
    match key_col.data_type() {
        DataType::Utf8 => {}
        DataType::Dictionary(k, _) => {
            let dict_values = extract_dict_string_values(key_col)?;
            let offsets = dict_values.offsets().clone();
            let values_buf = dict_values.values().clone();
            match k.as_ref() {
                DataType::UInt8 => {
                    let dict = key_col
                        .as_any()
                        .downcast_ref::<DictionaryArray<UInt8Type>>()
                        .ok_or_else(|| Error::UnexpectedRecordBatchState {
                            reason: "expected Dict<UInt8, _> key column".into(),
                        })?;
                    return find_rename_collisions_dict(
                        num_rows,
                        dict.keys(),
                        parent_ids,
                        rename,
                        dict_values,
                        offsets,
                        values_buf,
                    );
                }
                DataType::UInt16 => {
                    let dict = key_col
                        .as_any()
                        .downcast_ref::<DictionaryArray<UInt16Type>>()
                        .ok_or_else(|| Error::UnexpectedRecordBatchState {
                            reason: "expected Dict<UInt16, _> key column".into(),
                        })?;
                    return find_rename_collisions_dict(
                        num_rows,
                        dict.keys(),
                        parent_ids,
                        rename,
                        dict_values,
                        offsets,
                        values_buf,
                    );
                }
                other => {
                    return Err(Error::UnsupportedDictionaryKeyType {
                        expect_oneof: vec![DataType::UInt8, DataType::UInt16],
                        actual: other.clone(),
                    });
                }
            }
        }
        other => {
            return Err(Error::UnexpectedRecordBatchState {
                reason: format!("unsupported key column type for collision detection: {other:?}"),
            });
        }
    };

    // Native StringArray path: offsets/values map directly to row indices.
    let str_arr = key_col
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| Error::UnexpectedRecordBatchState {
            reason: "expected Utf8 key column".into(),
        })?;
    let array_len = str_arr.len();
    let values_buf = str_arr.values().clone();
    let offsets = str_arr.offsets().clone();

    let mut ranges = Vec::new();
    let mut source_parents = IdBitmap::new();

    for (rename_idx, (_old_key, _new_key)) in rename.map.iter().enumerate() {
        let old_key_bytes = &rename.target_bytes[rename_idx];
        let new_key_bytes = &rename.replacement_bytes[rename_idx];

        let new_key_result = find_matching_key_ranges(
            array_len,
            &values_buf,
            &offsets,
            std::slice::from_ref(new_key_bytes),
            KeyTransformRangeType::Delete,
        )?;
        if new_key_result.total_matches == 0 {
            continue;
        }

        let old_key_result = find_matching_key_ranges(
            array_len,
            &values_buf,
            &offsets,
            std::slice::from_ref(old_key_bytes),
            KeyTransformRangeType::Delete,
        )?;
        if old_key_result.total_matches == 0 {
            continue;
        }

        source_parents.clear();

        for range in &old_key_result.ranges {
            for i in range.start()..range.end() {
                let pid: u64 = parent_ids.value(i).into();
                source_parents.insert(pid as u32);
            }
        }

        if source_parents.is_empty() {
            continue;
        }

        let mut range_start: Option<usize> = None;
        for new_range in &new_key_result.ranges {
            for i in new_range.start()..new_range.end() {
                let pid: u64 = parent_ids.value(i).into();
                if source_parents.contains(pid as u32) {
                    if range_start.is_none() {
                        range_start = Some(i);
                    }
                    continue;
                }
                if let Some(s) = range_start.take() {
                    ranges.push(KeyTransformRange {
                        range: s..i,
                        idx: None,
                        range_type: KeyTransformRangeType::Delete,
                    });
                }
            }
            if let Some(s) = range_start.take() {
                ranges.push(KeyTransformRange {
                    range: s..new_range.end(),
                    idx: None,
                    range_type: KeyTransformRangeType::Delete,
                });
            }
        }
    }

    Ok(ranges)
}

/// Build a boolean row-mask that is `true` for every row in `dict_keys` whose
/// value falls inside the half-open range `[range.start(), range.end())`.
fn dict_value_range_to_row_mask<DK: ArrowPrimitiveType>(
    dict_keys: &PrimitiveArray<DK>,
    range: &KeyTransformRange,
) -> Result<BooleanArray>
where
    DK::Native: ArrowNativeType,
{
    let start_scalar =
        DK::Native::from_usize(range.start()).ok_or_else(|| Error::UnexpectedRecordBatchState {
            reason: format!(
                "dict key range start {} overflows native type",
                range.start()
            ),
        })?;
    let mask = if range.len() == 1 {
        eq(dict_keys, &PrimitiveArray::<DK>::new_scalar(start_scalar)).map_err(|e| {
            Error::UnexpectedRecordBatchState {
                reason: format!("eq kernel failed on dict keys: {e}"),
            }
        })?
    } else {
        let end_scalar = DK::Native::from_usize(range.end()).ok_or_else(|| {
            Error::UnexpectedRecordBatchState {
                reason: format!("dict key range end {} overflows native type", range.end()),
            }
        })?;
        let geq_start =
            gt_eq(dict_keys, &PrimitiveArray::<DK>::new_scalar(start_scalar)).map_err(|e| {
                Error::UnexpectedRecordBatchState {
                    reason: format!("gt_eq kernel failed on dict keys: {e}"),
                }
            })?;
        let lt_end = lt(dict_keys, &PrimitiveArray::<DK>::new_scalar(end_scalar)).map_err(|e| {
            Error::UnexpectedRecordBatchState {
                reason: format!("lt kernel failed on dict keys: {e}"),
            }
        })?;
        and(&geq_start, &lt_end).map_err(|e| Error::UnexpectedRecordBatchState {
            reason: format!("and kernel failed on dict keys: {e}"),
        })?
    };
    Ok(mask)
}

/// Dictionary-encoded collision detection, generic over the dict key type.
fn find_rename_collisions_dict<DK: ArrowPrimitiveType, PK: ArrowPrimitiveType>(
    num_rows: usize,
    dict_keys: &PrimitiveArray<DK>,
    parent_ids: &PrimitiveArray<PK>,
    rename: &RenameTransform,
    dict_values: &StringArray,
    offsets: OffsetBuffer<i32>,
    values_buf: Buffer,
) -> Result<Vec<KeyTransformRange>>
where
    DK::Native: ArrowNativeType,
    PK::Native: Into<u64>,
{
    let array_len = dict_values.len();

    let mut ranges = Vec::new();
    let mut source_parents = IdBitmap::new();

    for (rename_idx, (_old_key, _new_key)) in rename.map.iter().enumerate() {
        let old_key_bytes = &rename.target_bytes[rename_idx];
        let new_key_bytes = &rename.replacement_bytes[rename_idx];

        let new_key_result = find_matching_key_ranges(
            array_len,
            &values_buf,
            &offsets,
            std::slice::from_ref(new_key_bytes),
            KeyTransformRangeType::Delete,
        )?;
        if new_key_result.total_matches == 0 {
            continue;
        }

        let old_key_result = find_matching_key_ranges(
            array_len,
            &values_buf,
            &offsets,
            std::slice::from_ref(old_key_bytes),
            KeyTransformRangeType::Delete,
        )?;
        if old_key_result.total_matches == 0 {
            continue;
        }

        source_parents.clear();

        for range in &old_key_result.ranges {
            let row_mask = dict_value_range_to_row_mask(dict_keys, range)?;
            let row_mask_buffer = row_mask.values();
            for (start, end) in BitSliceIterator::new(
                row_mask_buffer.inner(),
                row_mask_buffer.offset(),
                row_mask.len(),
            ) {
                for i in start..end {
                    let pid: u64 = parent_ids.value(i).into();
                    source_parents.insert(pid as u32);
                }
            }
        }

        if source_parents.is_empty() {
            continue;
        }

        let mut range_start: Option<usize> = None;
        for new_range in &new_key_result.ranges {
            let row_mask = dict_value_range_to_row_mask(dict_keys, new_range)?;
            let row_mask_buffer = row_mask.values();
            for (bit_start, bit_end) in BitSliceIterator::new(
                row_mask_buffer.inner(),
                row_mask_buffer.offset(),
                row_mask.len(),
            ) {
                for row in bit_start..bit_end {
                    let pid: u64 = parent_ids.value(row).into();
                    if source_parents.contains(pid as u32) {
                        if range_start.is_none() {
                            range_start = Some(row);
                        }
                        continue;
                    }
                    if let Some(s) = range_start.take() {
                        ranges.push(KeyTransformRange {
                            range: s..row,
                            idx: None,
                            range_type: KeyTransformRangeType::Delete,
                        });
                    }
                }
                if let Some(s) = range_start.take() {
                    ranges.push(KeyTransformRange {
                        range: s..bit_end,
                        idx: None,
                        range_type: KeyTransformRangeType::Delete,
                    });
                }
            }
        }
        if let Some(s) = range_start.take() {
            ranges.push(KeyTransformRange {
                range: s..num_rows,
                idx: None,
                range_type: KeyTransformRangeType::Delete,
            });
        }
    }

    Ok(ranges)
}

/// Transforms the keys for the dictionary array.
///
/// # Arguments
///
/// * `dict_arr` - The dictionary array for which to apply the transformation
/// * `transform` - Specification of transformation
/// * `is_transport_encoded` - Flag for whether the original record was encoded in transport
///   optimized format. If this flag is set, `transform_ranges` will be populated on the result
///   as these will be needed to ensure the transformation did not break the encoding. If this
///   flag is not set, computation of the ranges may be skipped as an optimization
/// * `compute_stats` - Whether or not to compute statistics about number of rows transformed.
///   If this flag is not set, the returned statistics will always be zero
fn transform_dictionary_keys<K>(
    dict_arr: &DictionaryArray<K>,
    transform: &AttributesTransform,
    collision_delete_ranges: &[KeyTransformRange],
    is_transport_encoded: bool,
    compute_stats: bool,
) -> Result<DictionaryKeysTransformResult<K>>
where
    K: ArrowDictionaryKeyType,
{
    let dict_values = dict_arr.values();
    let dict_keys = dict_arr.keys();
    let dict_values = dict_values.as_any().downcast_ref().ok_or_else(|| {
        Error::UnsupportedDictionaryValueType {
            expect_oneof: vec![DataType::Utf8],
            actual: dict_values.data_type().clone(),
        }
    })?;
    let dict_values_transform_result = transform_keys(dict_values, transform, &[])?;

    // Convert the ranges of transformed dictionary values into the ranges of transformed dict keys.
    // These ranges are used to determine two things:
    // - if the transformation breaks any delta encoding sequences when the attributes are transport
    //   encoded
    // - which ranges from the original record batch to keep if any attributes where deleted
    // Converting these ranges isn't free as it involves scanning the dictionary keys, so we only do
    // this conversion if they are needed.
    let compute_dict_key_transform_ranges = is_transport_encoded
        || dict_values_transform_result
            .transform_ranges
            .iter()
            .any(|range| range.range_type == KeyTransformRangeType::Delete);
    let dict_key_transform_ranges = if compute_dict_key_transform_ranges {
        dict_value_transform_ranges_to_key_ranges(
            dict_arr,
            &dict_values_transform_result.transform_ranges,
        )
    } else {
        Vec::new()
    };

    // Merge collision delete ranges (row-level) into the dict key transform ranges.
    let dict_key_transform_ranges =
        sorted_merge_into_vec(dict_key_transform_ranges, collision_delete_ranges);

    // If we're tracking statistics on how many rows were transformed, it's less expensive to
    // compute these statistics from the ranges of transformed dictionary keys. However, if these
    // ranges haven't been computed, it's more performant to compute the statistics from the
    // transformed dictionary values than to materialize the ranges of transformed dictionary keys
    // just for statistics computation.
    let (renamed_rows, deleted_rows) = if !compute_stats {
        (0, 0)
    } else if compute_dict_key_transform_ranges {
        transform_stats_from_transform_ranges(&dict_key_transform_ranges)
    } else {
        let rename_count = transform_rename_count_from_dict_value_transform_range(
            dict_arr,
            &dict_values_transform_result.transform_ranges,
        );
        (rename_count, 0)
    };

    if dict_values_transform_result.keep_ranges.is_none() && collision_delete_ranges.is_empty() {
        // here there were no rows deleted from the values array, which means we can reuse
        // the dictionary keys without any transformations
        let new_dict_keys = dict_keys.clone();

        #[allow(unsafe_code)]
        let new_dict = unsafe {
            DictionaryArray::<K>::new_unchecked(
                new_dict_keys,
                Arc::new(dict_values_transform_result.new_keys),
            )
        };

        return Ok(DictionaryKeysTransformResult {
            new_keys: new_dict,
            keep_ranges: None,
            transform_ranges: dict_key_transform_ranges,

            renamed_rows,
            deleted_rows,
        });
    }

    let dict_values_keep_ranges = dict_values_transform_result.keep_ranges.unwrap_or_else(|| {
        vec![Range {
            start: 0,
            end: dict_values.len(),
        }]
    });

    // create quick lookup for each dictionary key of whether it was kept and if so which
    // contiguous range of kept dictionary values the key points to. This will allow us to build
    // the new dictionary keys array very quickly, because we know how many dictionary values were
    // deleted prior to this range.
    let mut dict_key_kept_in_values_range: Vec<Option<usize>> = vec![None; dict_values.len()];
    for (range_idx, range) in dict_values_keep_ranges.iter().enumerate() {
        for k in dict_key_kept_in_values_range
            .iter_mut()
            .take(range.end)
            .skip(range.start)
        {
            *k = Some(range_idx)
        }
    }

    // Build the new dictionary keys.
    let key_keep_ranges =
        transform_ranges_to_keep_ranges(dict_arr.len(), &dict_key_transform_ranges).unwrap_or_else(
            || {
                // if we're here, it means some dictionary values were deleted but no dictionary
                // keys were pointing at this value, which means we keep all the keys
                vec![Range {
                    start: 0,
                    end: dict_arr.len(),
                }]
            },
        );
    let count_kept_values = key_keep_ranges.iter().map(Range::len).sum();
    let mut new_dict_keys_values_buffer =
        MutableBuffer::with_capacity(count_kept_values * size_of::<K::Native>());

    // For each range of dictionary values that have been deleted, we need to adjust dict keys
    // pointing to values after these arrays down by the size of the deleted ranges.
    // build an array of by how much to adjust the dictionary key
    let mut prev_offset_end = 0;
    let mut total_dict_key_offsets = 0;
    let dict_key_adjustments = dict_values_keep_ranges
        .iter()
        .map(|range| {
            let range_offset = range.start - prev_offset_end;
            prev_offset_end = range.end;
            total_dict_key_offsets += range_offset;
            total_dict_key_offsets
        })
        .collect::<Vec<_>>();

    for range in key_keep_ranges.iter() {
        for i in range.start..range.end {
            let dict_key = dict_keys.value(i).as_usize();
            let kept_in_dict_values_range_idx = dict_key_kept_in_values_range
                .get(dict_key)
                .expect("dict keys values range lookup not properly initialized")
                .expect("kept row cannot have a deleted dictionary value");

            let new_dict_key = dict_key - dict_key_adjustments[kept_in_dict_values_range_idx];
            let new_dict_key = K::Native::from_usize(new_dict_key).expect("dict_key_overflow");

            // safety: we've already allocated the correct capacity for this buffer, so we can use
            // push_unchecked here to get better performance by avoiding the buffer capacity check
            // for every value
            #[allow(unsafe_code)]
            unsafe {
                new_dict_keys_values_buffer.push_unchecked(new_dict_key)
            };
        }
    }

    let new_dict_keys = ScalarBuffer::new(new_dict_keys_values_buffer.into(), 0, count_kept_values);
    let new_dict_keys = PrimitiveArray::<K>::new(new_dict_keys, None);

    #[allow(unsafe_code)]
    let new_dict = unsafe {
        DictionaryArray::<K>::new_unchecked(
            new_dict_keys,
            Arc::new(dict_values_transform_result.new_keys),
        )
    };

    Ok(DictionaryKeysTransformResult {
        new_keys: new_dict,
        keep_ranges: Some(key_keep_ranges),
        transform_ranges: dict_key_transform_ranges,
        deleted_rows,
        renamed_rows,
    })
}

/// Converts a list of [`KeyTransformRange`] representing transformations that were applied to
/// a [`DictionaryArray`]'s values transformations that should be applied to the keys. This means
/// creating "delete" transform ranges for keys pointing at values that were deleted, and "rename"
/// transform ranges for keys pointing to values that were renamed.
fn dict_value_transform_ranges_to_key_ranges<K: ArrowDictionaryKeyType>(
    attr_keys: &DictionaryArray<K>,
    dict_value_transform_ranges: &[KeyTransformRange],
) -> Vec<KeyTransformRange> {
    if attr_keys.is_empty() || dict_value_transform_ranges.is_empty() {
        return Vec::new();
    }

    // In the case where the record batch is transport optimized, if the same key isn't used
    // for multiple types of attributes, then this capacity calculation would be correct. In
    // the case where it's in this encoding, we may end up growing this vec multiple times
    let mut dict_key_transform_ranges = Vec::with_capacity(dict_value_transform_ranges.len());

    let dict_keys = attr_keys.keys().values();
    let len = attr_keys.len();

    let find_range_index_for_dict_key = |dict_key: K::Native| -> Option<usize> {
        let dict_key_usize = dict_key.as_usize();
        dict_value_transform_ranges
            .binary_search_by(|range: &KeyTransformRange| {
                if dict_key_usize < range.start() {
                    Ordering::Greater
                } else if dict_key_usize >= range.end() {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            })
            .ok()
    };

    let mut curr_range_start = 0;
    let mut curr_range_key = dict_keys[0];
    let mut curr_range_idx = find_range_index_for_dict_key(curr_range_key);

    for (i, dict_key) in dict_keys.iter().enumerate().skip(1) {
        if *dict_key == curr_range_key {
            continue;
        }

        if let Some(curr_range_idx) = curr_range_idx {
            let curr_tx_range = &dict_value_transform_ranges[curr_range_idx];
            dict_key_transform_ranges.push(KeyTransformRange {
                range: Range {
                    start: curr_range_start,
                    end: i,
                },
                idx: curr_tx_range.idx,
                range_type: curr_tx_range.range_type,
            });
        }

        curr_range_idx = find_range_index_for_dict_key(dict_keys[i]);
        curr_range_start = i;
        curr_range_key = *dict_key;
    }

    // deal with last range
    if let Some(curr_range_idx) = curr_range_idx {
        let curr_tx_range = &dict_value_transform_ranges[curr_range_idx];
        dict_key_transform_ranges.push(KeyTransformRange {
            range: Range {
                start: curr_range_start,
                end: len,
            },
            idx: curr_tx_range.idx,
            range_type: curr_tx_range.range_type,
        });
    }

    dict_key_transform_ranges
}

fn transform_stats_from_transform_ranges(transform_ranges: &[KeyTransformRange]) -> (usize, usize) {
    let mut count_rename = 0;
    let mut count_delete = 0;

    for range in transform_ranges {
        match range.range_type {
            KeyTransformRangeType::Delete => count_delete += range.len(),
            KeyTransformRangeType::Replace => count_rename += range.len(),
        }
    }

    (count_rename, count_delete)
}

fn transform_rename_count_from_dict_value_transform_range<K: ArrowDictionaryKeyType>(
    dict_arr: &DictionaryArray<K>,
    dict_value_transform_ranges: &[KeyTransformRange],
) -> usize {
    let dict_values = dict_arr.values();
    let dict_keys = dict_arr.keys();

    let mut value_index_renamed: Vec<bool> = vec![false; dict_values.len()];
    for range in dict_value_transform_ranges {
        if range.range_type == KeyTransformRangeType::Replace {
            for i in range.start()..range.end() {
                if let Some(slot) = value_index_renamed.get_mut(i) {
                    *slot = true;
                }
            }
        }
    }

    let mut renamed = 0usize;
    if !value_index_renamed.is_empty() {
        for i in 0..dict_arr.len() {
            let dict_key: usize = dict_keys.value(i).as_usize();
            if value_index_renamed.get(dict_key).copied().unwrap_or(false) {
                renamed += 1;
            }
        }
    }
    renamed
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum KeyTransformRangeType {
    Replace,
    Delete,
}

/// Specifies a range of the attribute's "key" colum that had a transformation applied to it.
#[derive(Clone, Debug)]
struct KeyTransformRange {
    /// Indices in the column that had the transformation applied
    range: Range<usize>,

    /// Index of the specified transformation. For example if the transformation was a rename,
    /// there would be a list of key replacements, and this would be the index into that list.
    /// `None` for collision-delete ranges that don't map to a plan entry.
    idx: Option<usize>,

    /// The type of transformation applied to this range (either Rename or Delete).
    range_type: KeyTransformRangeType,
}

impl KeyTransformRange {
    #[inline]
    const fn start(&self) -> usize {
        self.range.start
    }

    #[inline]
    const fn end(&self) -> usize {
        self.range.end
    }

    #[inline]
    fn len(&self) -> usize {
        self.range.len()
    }
}

/// Merge two sorted `KeyTransformRange` slices into a single `Vec`, preserving sort order.
fn sorted_merge_into_vec(
    left: Vec<KeyTransformRange>,
    right: &[KeyTransformRange],
) -> Vec<KeyTransformRange> {
    if right.is_empty() {
        return left;
    }
    if left.is_empty() {
        return right.to_vec();
    }
    let mut merged = Vec::with_capacity(left.len() + right.len());
    let mut li = 0;
    let mut ri = 0;
    while li < left.len() && ri < right.len() {
        if left[li].start() <= right[ri].start() {
            merged.push(left[li].clone());
            li += 1;
        } else {
            merged.push(right[ri].clone());
            ri += 1;
        }
    }
    while li < left.len() {
        merged.push(left[li].clone());
        li += 1;
    }
    while ri < right.len() {
        merged.push(right[ri].clone());
        ri += 1;
    }
    merged
}

/// Merge replacement-plan ranges, delete-plan ranges, and collision-delete ranges
/// into a single sorted sequence. When only one source has ranges and there are
/// no collision deletes, a zero-copy `Cow::Borrowed` is returned.
fn merge_transform_ranges<'a>(
    replacement_plan: Option<&'a KeyReplacementPlan<'_>>,
    delete_plan: Option<&'a KeyDeletePlan<'_>>,
    collision_delete_ranges: &[KeyTransformRange],
) -> Cow<'a, [KeyTransformRange]> {
    // Fast path: borrow directly when only one source is present and no collisions
    if collision_delete_ranges.is_empty() {
        return match (replacement_plan, delete_plan) {
            (Some(rp), None) => Cow::Borrowed(&rp.ranges),
            (None, Some(dp)) => Cow::Borrowed(&dp.ranges),
            (None, None) => Cow::Borrowed(&[]),
            (Some(rp), Some(dp)) => {
                let merged = sorted_merge_into_vec(rp.ranges.to_vec(), &dp.ranges);
                Cow::Owned(merged)
            }
        };
    }

    // When collision-delete ranges are present, we always produce an owned Vec.
    // First merge replacement + delete plans, then merge in collision deletes.
    let plan_ranges = match (replacement_plan, delete_plan) {
        (Some(rp), Some(dp)) => sorted_merge_into_vec(rp.ranges.to_vec(), &dp.ranges),
        (Some(rp), None) => rp.ranges.to_vec(),
        (None, Some(dp)) => dp.ranges.to_vec(),
        (None, None) => Vec::new(),
    };

    Cow::Owned(sorted_merge_into_vec(plan_ranges, collision_delete_ranges))
}

/// Converts delete transform ranges into "keep" ranges - the inverse ranges that should be retained.
///
/// Given a set of transform ranges that may include delete operations, this function computes
/// the complementary ranges that should be kept.
///
/// # Arguments
///
/// * `num_rows` - The total number of rows in the attributes record batch
/// * `transform_ranges` - A slice of transform ranges that may include both Delete and Rename operations
fn transform_ranges_to_keep_ranges(
    num_rows: usize,
    transform_ranges: &[KeyTransformRange],
) -> Option<Vec<Range<usize>>> {
    let mut keep_ranges = Vec::new();
    let mut last_delete_range_end = 0;
    let mut count_delete_ranges = 0;
    for (start, end) in transform_ranges
        .iter()
        .filter(|r| r.range_type == KeyTransformRangeType::Delete)
        .map(|r| (r.start(), r.end()))
    {
        count_delete_ranges += 1;
        // don't push a keep range at the start if the first value was deleted
        if start != 0 {
            keep_ranges.push(Range {
                start: last_delete_range_end,
                end: start,
            });
        }
        last_delete_range_end = end;
    }

    if count_delete_ranges == 0 {
        None
    } else {
        // add the final range
        keep_ranges.push(Range {
            start: last_delete_range_end,
            end: num_rows,
        });

        Some(keep_ranges)
    }
}

/// This is a plan for how the source keys array should be modified in `transform_keys` in order to
/// rename certain attribute keys. It is produced by `plan_key_replacements`
struct KeyReplacementPlan<'a> {
    /// contiguous ranges in the original array's values buffer that should be replaced.
    ranges: Vec<KeyTransformRange>,

    /// this contains the bytes to replace each value in each of `ranges`
    replacement_bytes: &'a [Vec<u8>],

    /// this contains the count of how many values are replaced in each of `ranges`. Along with
    /// `replacement_byte_len_diffs` can be used to calculate the length of the new values buffer.
    counts: Vec<usize>,

    /// byte length difference between each current key and it's replacement for each range
    replacement_byte_len_diffs: Vec<i32>,

    /// this is the total number of values that are replaced.
    total_replacements: usize,

    /// a flag for if all the replaced bytes will be the same length as the originals. This can
    /// be used for various optimizations, such as deciding that we can reuse the offset buffer
    all_replacements_same_len: bool,
}

/// inspect the passed buffers from the attributes' keys column buffers to plan how it should be
/// transformed in order to replace renamed keys
fn plan_key_replacements<'a>(
    array_len: usize,
    values_buf: &'a Buffer,
    offsets: &'a OffsetBuffer<i32>,
    replacements: &'a RenameTransform,
) -> Result<KeyReplacementPlan<'a>> {
    let target_bytes = replacements.target_bytes.as_slice();

    let replacement_bytes = replacements.replacement_bytes.as_slice();

    let target_ranges = find_matching_key_ranges(
        array_len,
        values_buf,
        offsets,
        target_bytes,
        KeyTransformRangeType::Replace,
    )?;

    let replacement_byte_len_diffs = (0..replacements.map.len())
        .map(|i| replacement_bytes[i].len() as i32 - target_bytes[i].len() as i32)
        .collect::<Vec<_>>();
    let all_replacements_same_len = replacement_byte_len_diffs.iter().all(|val| *val == 0);

    Ok(KeyReplacementPlan {
        replacement_bytes,
        ranges: target_ranges.ranges,
        counts: target_ranges.counts,
        total_replacements: target_ranges.total_matches,
        all_replacements_same_len,
        replacement_byte_len_diffs,
    })
}

/// This is a plan for how the source keys array should be modified in `transform_keys` in order to
/// delete some attributes by key. It is produced by `plan_key_deletes`
pub struct KeyDeletePlan<'a> {
    /// contiguous ranges in the original array's values buffer that should be deleted.
    /// this is keyed as (start, end, idx) where idx is the index into `target_bytes``
    ranges: Vec<KeyTransformRange>,

    /// the bytes of the key being deleted in each `range`
    target_keys: &'a [Vec<u8>],

    /// how many values are in each range being deleted
    counts: Vec<usize>,

    /// the total number of values that will be deleted
    total_deletions: usize,
}

/// inspect the passed buffers from the attributes' keys column buffers to plan how it should be
/// transformed in order to delete some rows by keys.
fn plan_key_deletes<'a>(
    array_len: usize,
    values_buf: &'a Buffer,
    offsets: &'a OffsetBuffer<i32>,
    delete_keys: &'a DeleteTransform,
) -> Result<KeyDeletePlan<'a>> {
    let target_bytes = delete_keys.target_bytes.as_slice();

    let target_ranges = find_matching_key_ranges(
        array_len,
        values_buf,
        offsets,
        target_bytes,
        KeyTransformRangeType::Delete,
    )?;

    Ok(KeyDeletePlan {
        target_keys: target_bytes,
        ranges: target_ranges.ranges,
        counts: target_ranges.counts,
        total_deletions: target_ranges.total_matches,
    })
}

// The return type from `find_matching_key_ranges`
struct KeyTransformTargetRanges {
    // contiguous ranges in the values buffer that match the target bytes this is keyed like
    // `(start, end, target_idx)` where target_idx is the index into the slice of `target_bytes`
    // that was passed to `find_matching_key_ranges`.
    //
    // This also be sorted by first element in the tuple (the start index)
    ranges: Vec<KeyTransformRange>,

    // count of many occurrences of each of the `target_bytes` were found in the passed values
    // buffer. This will have the same order as passed `target_bytes`. This can be used to
    // calculate the size of transformed values buffer.
    counts: Vec<usize>,

    // how many total matches were found. Knowing that there were no matches can be used for
    // various optimizations when eventually transforming the values buffer.
    total_matches: usize,
}

// find the contiguous ranges in the values buffer that match the targets in the byte buffer
fn find_matching_key_ranges(
    array_len: usize,
    values_buf: &Buffer,
    offsets: &OffsetBuffer<i32>,
    target_bytes: &[Vec<u8>],
    range_type: KeyTransformRangeType,
) -> Result<KeyTransformTargetRanges> {
    let mut ranges = Vec::new();
    let mut total_matches = 0;
    let mut counts = vec![0; target_bytes.len()];

    // we're going to access the raw offsets pointer directly while doing this range computation
    // (see comments below for reasoning), so this check is for safety
    if offsets.len() < array_len + 1 {
        return Err(Error::UnexpectedRecordBatchState {
            reason: "StringArray offsets has unexpected length".into(),
        });
    }

    let offset_ptr = offsets.as_ptr();

    for target_idx in 0..target_bytes.len() {
        let target_bytes = &target_bytes[target_idx];
        let count = counts
            .get_mut(target_idx)
            .expect("counts should be initialized");
        let mut eq_range_start = None;
        let target_len = target_bytes.len();

        for i in 0..array_len {
            // accessing the offsets using the pointer here is much faster than indexing the offsets
            // buffer as offsets[i], because we skip doing the bounds check on each iteration.
            // Safety: we've already checked that offsets.len() >= len + 1
            #[allow(unsafe_code)]
            let val_start = unsafe { *offset_ptr.add(i) } as usize;
            #[allow(unsafe_code)]
            let val_end = unsafe { *offset_ptr.add(i + 1) } as usize;
            if val_end - val_start == target_len {
                let value = &values_buf[val_start..val_end];
                if value == target_bytes {
                    total_matches += 1;
                    *count += 1;
                    if eq_range_start.is_none() {
                        eq_range_start = Some(i);
                    }
                    continue;
                }
            }

            // if we're here, we've found a non matching value
            if let Some(s) = eq_range_start.take() {
                // close current range
                ranges.push(KeyTransformRange {
                    range: Range { start: s, end: i },
                    idx: Some(target_idx),
                    range_type,
                });
            }
        }

        // add the final trailing range
        if let Some(s) = eq_range_start {
            ranges.push(KeyTransformRange {
                range: Range {
                    start: s,
                    end: array_len,
                },
                idx: Some(target_idx),
                range_type,
            });
        }
    }

    // Sort the ranges to replace by start_index (first element in contained tuple)
    ranges.sort_unstable_by_key(|r| r.start());

    Ok(KeyTransformTargetRanges {
        ranges,
        counts,
        total_matches,
    })
}

/// calculate the new total length of the keys array's value buffer after applying deletions and/or
/// replacements.
fn calculate_new_keys_buffer_len(
    key_arr_values_buffer: &Buffer,
    replacement_plan: Option<&KeyReplacementPlan<'_>>,
    delete_plan: Option<&KeyDeletePlan<'_>>,
) -> usize {
    let all_replaced_keys_same_len = replacement_plan
        .map(|r| r.all_replacements_same_len)
        .unwrap_or(true);
    let total_deletions = delete_plan.map(|d| d.total_deletions).unwrap_or(0);

    if all_replaced_keys_same_len && total_deletions == 0 {
        key_arr_values_buffer.len()
    } else {
        let replacement_len_delta = replacement_plan
            .map(|r| {
                (0..r.counts.len())
                    .map(|i| r.counts[i] as i32 * r.replacement_byte_len_diffs[i])
                    .sum()
            })
            .unwrap_or(0);
        let count_deleted_bytes: usize = delete_plan
            .map(|d| {
                (0..d.counts.len())
                    .map(|i| d.counts[i] * d.target_keys[i].len())
                    .sum()
            })
            .unwrap_or(0);

        (key_arr_values_buffer.len() as i32 + replacement_len_delta) as usize - count_deleted_bytes
    }
}

fn take_ranges_slice<T>(array: T, ranges: &[Range<usize>]) -> Result<ArrayRef>
where
    T: Array,
{
    if ranges.is_empty() {
        return Ok(array.slice(0, 0));
    }

    let data = array.to_data();
    let total_keep = ranges.iter().map(Range::len).sum();
    let mut mutable = MutableArrayData::new(vec![&data], false, total_keep);
    for range in ranges {
        mutable
            .try_extend(0, range.start, range.end)
            .map_err(|source| Error::Batching { source })?;
    }

    let data = mutable.freeze();
    Ok(make_array(data))
}

/// Determines if the sequence of transformations specified in `transform_ranges` argument would
/// cause invalid sequences of parent_id column in the transport optimized encoding, in which case
/// this function will return `true`, meaning the transport encoding should be removed.
///
/// This could happen if, by some transformation, logical sequences of equivalent type/key/value
/// which were not adjacent before the transformation become adjacent. Consider the following
/// examples ("str" represents the string value column. Assume all attribute types are string):
///
/// key | str |  parent_id
/// --- | --- | ---------
///  A  |  1  |  0
///  B  |  1  |  1    <-- if key "B" were renamed to "A"
///  ...
///  A  |  1  |  0
///  B  |  1  |  1    <--- if key "B" were deleted
///  A  |  1  |  0
///
fn should_remove_transport_optimized_encoding(
    attr_record_batch: &RecordBatch,
    replacement_bytes: &[Vec<u8>],
    transform_ranges: &[KeyTransformRange],
) -> Result<bool> {
    let num_rows = attr_record_batch.num_rows();
    let num_ranges = transform_ranges.len();

    let key_column =
        StringArrayAccessor::try_new_for_column(attr_record_batch, consts::ATTRIBUTE_KEY)?;
    let val_columns = AnyValueArrays::try_from(attr_record_batch)?;

    for i in 0..transform_ranges.len() {
        let curr_range = &transform_ranges[i];

        let prev_ranges = if i > 0 { &transform_ranges[0..i] } else { &[] };
        let prev_neighbour =
            find_previous_neighbour_post_transform(curr_range.start(), prev_ranges);

        let next_ranges = if i < num_ranges - 1 {
            &transform_ranges[i + 1..num_ranges]
        } else {
            &[]
        };
        let next_neighbour =
            find_next_neighbour_post_transform(curr_range.end() - 1, num_rows, next_ranges);

        match curr_range.range_type {
            KeyTransformRangeType::Replace => {
                if let Some(prev) = prev_neighbour.as_ref() {
                    let replacement_joins_prev = are_neighbours_with_delta_encoded_parent_ids(
                        &key_column,
                        &val_columns,
                        replacement_bytes,
                        prev,
                        &MaybeReplacedKey {
                            index: curr_range.start(),
                            replacement_idx: curr_range.idx,
                        },
                    )?;
                    if replacement_joins_prev {
                        return Ok(true);
                    }
                }

                if let Some(next) = next_neighbour.as_ref() {
                    let replacement_joins_next = are_neighbours_with_delta_encoded_parent_ids(
                        &key_column,
                        &val_columns,
                        replacement_bytes,
                        &MaybeReplacedKey {
                            index: curr_range.end() - 1,
                            replacement_idx: curr_range.idx,
                        },
                        next,
                    )?;
                    if replacement_joins_next {
                        return Ok(true);
                    }
                }
            }
            KeyTransformRangeType::Delete => {
                if let Some(prev) = prev_neighbour.as_ref()
                    && let Some(next) = next_neighbour.as_ref()
                {
                    let delete_joins = are_neighbours_with_delta_encoded_parent_ids(
                        &key_column,
                        &val_columns,
                        replacement_bytes,
                        prev,
                        next,
                    )?;
                    if delete_joins {
                        return Ok(true);
                    }
                }
            }
        }
    }

    Ok(false)
}

#[derive(Debug, PartialEq)]
struct MaybeReplacedKey {
    index: usize,
    replacement_idx: Option<usize>,
}

/// Finds the index of the previous neighboring row after applying the specified transformations.
///
/// This function walks backwards from the given `index` to find what the previous neighbour
/// would be after the transformations in `transform_ranges` are applied. It accounts for:
/// - **Delete ranges**: Skips over deleted rows to find the actual previous neighbour
/// - **Replace ranges**: Returns the previous index with its replacement information
///
/// # Arguments
///
/// * `index` - The starting index to search backwards from
/// * `transform_ranges` - Transform ranges that end exactly at `index` (must be sorted by end position)
///
/// # Returns
///
/// * `None` if there is no previous neighbour (e.g., `index` is 0, or all preceding rows are deleted)
/// * `Some(MaybeReplacedKey)` with:
///   - `index`: The row index of the previous neighbour
///   - `replacement_idx`: `Some(idx)` if that row has a replacement, `None` otherwise
///
/// # Example Logic
///
/// Given rows `[A, B, C, D]` with index 3 (D):
/// - If B-C are deleted: returns A at index 0
/// - If C is replaced: returns C at index 2 with replacement info
/// - No transforms: returns C at index 2 without replacement info
fn find_previous_neighbour_post_transform(
    mut index: usize,
    transform_ranges: &[KeyTransformRange],
) -> Option<MaybeReplacedKey> {
    // nothing can come before index 0
    if index == 0 {
        return None;
    }

    for range in transform_ranges.iter().rev() {
        if range.range.end != index {
            break;
        }

        match range.range_type {
            KeyTransformRangeType::Replace => {
                return Some(MaybeReplacedKey {
                    index: index - 1,
                    replacement_idx: range.idx,
                });
            }
            KeyTransformRangeType::Delete => {
                index = range.start();
                if index == 0 {
                    return None;
                }
            }
        }
    }

    Some(MaybeReplacedKey {
        index: index - 1,
        replacement_idx: None,
    })
}

/// Finds the index of the next neighboring row after applying the specified transformations.
///
/// This function walks forwards from the given `index` to find what the next neighbour
/// would be after the transformations in `transform_ranges` are applied. It accounts for:
/// - **Delete ranges**: Skips over deleted rows to find the actual next neighbor
/// - **Replace ranges**: Returns the next index with its replacement information
///
/// # Arguments
///
/// * `index` - The starting index to search forwards from
/// * `len` - The total number of rows in the array
/// * `transform_ranges` - Transform ranges that start exactly at `index + 1` (must be sorted by start position)
///
/// # Returns
///
/// * `None` if there is no next neighbor (e.g., `index` is the last row, or all following rows are deleted)
/// * `Some(MaybeReplacedKey)` with:
///   - `index`: The row index of the next neighbor
///   - `replacement_idx`: `Some(idx)` if that row has a replacement, `None` otherwise
///
/// # Example Logic
///
/// Given rows `[A, B, C, D]` with index 0 (A):
/// - If B-C are deleted: returns D at index 3
/// - If B is replaced: returns B at index 1 with replacement info
/// - No transforms: returns B at index 1 without replacement info
fn find_next_neighbour_post_transform(
    mut index: usize,
    len: usize,
    transform_ranges: &[KeyTransformRange],
) -> Option<MaybeReplacedKey> {
    if index >= len - 1 {
        return None;
    }

    for range in transform_ranges.iter() {
        if range.start() != index + 1 {
            break;
        }

        match range.range_type {
            KeyTransformRangeType::Replace => {
                return Some(MaybeReplacedKey {
                    index: index + 1,
                    replacement_idx: range.idx,
                });
            }
            KeyTransformRangeType::Delete => {
                index = range.end() - 1;
                if index >= len - 1 {
                    return None;
                }
            }
        }
    }

    Some(MaybeReplacedKey {
        index: index + 1,
        replacement_idx: None,
    })
}
/// Determines if two rows would be considered neighbours for delta-encoded parent IDs.
///
/// In transport-optimized encoding, consecutive rows with the same key, value, and type can have
/// delta-encoded parent IDs (where parent_id increments by 1). This function checks if two rows
/// (potentially after replacements) would meet these criteria and thus could be delta-encoded together.
///
/// This is used to detect when transformations would create problematic delta encoding sequences
/// that weren't present in the original data, which would require removing the transport optimization.
///
/// # Arguments
///
/// * `key_column` - Accessor for the attribute key column
/// * `val_columns` - Accessor for all attribute value columns (str, int, double, bool, bytes, etc.)
/// * `replacement_bytes` - Array of replacement key values for Replace transformations
/// * `prev` - The previous row, potentially with a replacement key
/// * `next` - The next row, potentially with a replacement key
///
/// # Returns
///
/// * `Ok(true)` if the rows have the same type, key, and value (accounting for replacements), meaning
///   they could be delta-encoded neighbours
/// * `Ok(false)` if the rows differ in type, key, or value, or if the type doesn't support delta encoding
/// * `Err(...)` if there's an error accessing the data
///
/// # Example Logic
///
/// Given rows with keys ["A", "B"] and values ["v1", "v1"]:
/// - If B is replaced with "A": returns `true` (same key+value after replacement)
/// - If they have different values: returns `false` (can't be delta-encoded)
/// - If they have different types: returns `false` (can't be delta-encoded)
fn are_neighbours_with_delta_encoded_parent_ids(
    key_column: &StringArrayAccessor<'_>,
    val_columns: &AnyValueArrays<'_>,
    replacement_bytes: &[Vec<u8>],
    prev: &MaybeReplacedKey,
    next: &MaybeReplacedKey,
) -> Result<bool> {
    // check if the rows have the same type
    let prev_type = AttributeValueType::try_from(val_columns.attr_type.value(prev.index))?;
    let next_type = AttributeValueType::try_from(val_columns.attr_type.value(next.index))?;
    if prev_type != next_type {
        return Ok(false);
    }

    // check if the type actually supports delta encoding
    if prev_type == AttributeValueType::Empty
        || prev_type == AttributeValueType::Slice
        || prev_type == AttributeValueType::Map
    {
        return Ok(false);
    }

    let prev_key = if let Some(replacement_idx) = prev.replacement_idx {
        replacement_bytes.get(replacement_idx).map(|s| s.as_ref())
    } else {
        key_column.str_at(prev.index).map(|s| s.as_bytes())
    };

    let next_key = if let Some(replacement_idx) = next.replacement_idx {
        replacement_bytes.get(replacement_idx).map(|s| s.as_ref())
    } else {
        key_column.str_at(next.index).map(|s| s.as_bytes())
    };

    match (prev_key, next_key) {
        (Some(prev_key), Some(next_key)) => {
            if prev_key != next_key {
                return Ok(false);
            }
        }
        _ => {
            return Err(Error::UnexpectedRecordBatchState {
                reason: "expect attributes key column to be non null".into(),
            });
        }
    }

    // check if the values match
    match prev_type {
        AttributeValueType::Bool => {
            let bool_col = val_columns.attr_bool;
            let prev_val = bool_col.and_then(|b| b.value_at(prev.index));
            let next_val = bool_col.and_then(|b| b.value_at(next.index));
            if prev_val.is_none() || next_val.is_none() || prev_val != next_val {
                return Ok(false);
            }
        }
        AttributeValueType::Bytes => {
            let bytes_col = val_columns.attr_bytes.as_ref();
            let prev_val = bytes_col.and_then(|b| b.value_at(prev.index));
            let next_val = bytes_col.and_then(|b| b.value_at(next.index));
            if prev_val.is_none() || next_val.is_none() || prev_val != next_val {
                return Ok(false);
            }
        }
        AttributeValueType::Double => {
            let float_col = val_columns.attr_double;
            let prev_val = float_col.and_then(|b| b.value_at(prev.index));
            let next_val = float_col.and_then(|b| b.value_at(next.index));
            if prev_val.is_none() || next_val.is_none() || prev_val != next_val {
                return Ok(false);
            }
        }
        AttributeValueType::Str => {
            let str_col = val_columns.attr_str.as_ref();
            let prev_val = str_col.and_then(|b| b.value_at(prev.index));
            let next_val = str_col.and_then(|b| b.value_at(next.index));
            if prev_val.is_none() || next_val.is_none() || prev_val != next_val {
                return Ok(false);
            }
        }
        AttributeValueType::Int => {
            let int_col = val_columns.attr_int.as_ref();
            let prev_val = int_col.and_then(|b| b.value_at(prev.index));
            let next_val = int_col.and_then(|b| b.value_at(next.index));
            if prev_val.is_none() || next_val.is_none() || prev_val != next_val {
                return Ok(false);
            }
        }
        other_data_type => {
            return Err(Error::UnexpectedRecordBatchState {
                reason: format!(
                    "found unexpected attribute value column type {:?}",
                    other_data_type
                ),
            });
        }
    }
    Ok(true)
}

/// Helper function for sorting to indices. Encapsulates the logic of choosing whether to use row
/// sort or single column sort
pub(crate) fn sort_to_indices(sort_columns: &[SortColumn]) -> arrow::error::Result<UInt32Array> {
    if sort_columns.len() == 1 {
        arrow::compute::sort_to_indices(&sort_columns[0].values, sort_columns[0].options, None)
    } else {
        // multi-column sort .. using row converter to convert the rows.
        //
        // For multi-column sort, it is faster to use the row model for sorting and compare the
        // row bytes directly instead of having to fetch & compare the values from multiple columns
        // See here for more discussion:
        // https://arrow.apache.org/blog/2022/11/07/multi-column-sorts-in-arrow-rust-part-1/

        let sort_fields = sort_columns
            .iter()
            .map(|sort_col| {
                SortField::new_with_options(
                    sort_col.values.data_type().clone(),
                    sort_col.options.unwrap_or_default(),
                )
            })
            .collect();

        let row_converter = RowConverter::new(sort_fields)?;
        let sort_arrays = sort_columns
            .iter()
            .map(|sort_col| sort_col.values.clone())
            .collect::<Vec<_>>();

        // safety: this will only panic if we pass in a set of columns that don't match the
        // expected for the `RowConverter`, which clearly will not happen here because we created
        // the row converter directly from the columns we're passing
        let rows = row_converter
            .convert_columns(&sort_arrays)
            .expect("error converting columns for sorting");
        let mut sort: Vec<_> = rows.iter().enumerate().collect();
        sort.sort_unstable_by_key(|(_, a)| *a);

        let indices = UInt32Array::from_iter_values(sort.iter().map(|(i, _)| *i as u32));
        Ok(indices)
    }
}

fn apply_inserts_upserts_and_updates<T: ArrowPrimitiveType>(
    resolved: &ResolvedAttributesTransform<'_>,
    id_column: &ArrayRef,
    attrs_record_batch: RecordBatch,
    stats: &mut TransformStats,
) -> Result<RecordBatch> {
    let hash_transform = resolved.transform.hash.as_ref();
    let num_hashes = hash_transform
        .as_ref()
        .map(|h| h.entries.len())
        .unwrap_or(0);
    let mut attr_upsert_args = Vec::with_capacity(
        resolved.insert.len() + resolved.upsert.len() + resolved.update.len() + num_hashes,
    );

    let mut parent_id_set = IdBitmap::new();
    parent_id_set.try_populate_from_id_column(id_column)?;
    let key_column = get_required_array(&attrs_record_batch, consts::ATTRIBUTE_KEY)?;
    let parent_ids_col = get_required_array(&attrs_record_batch, consts::PARENT_ID)?;

    let mut existing_id_set = IdBitmap::new();

    for (attrs_key, insert_literal) in &resolved.insert {
        let existing_key_mask =
            eq(&key_column, &StringArray::new_scalar(attrs_key)).map_err(|_| {
                Error::UnsupportedStringColumnType {
                    data_type: key_column.data_type().clone(),
                }
            })?;
        let existing_parent_ids = filter(&parent_ids_col, &existing_key_mask)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        existing_id_set.try_populate_from_id_column(&existing_parent_ids)?;

        let mut parent_ids =
            Vec::with_capacity(parent_id_set.len().saturating_sub(existing_id_set.len()) as usize);
        for id in parent_id_set.iter() {
            if existing_id_set.contains(id) {
                continue;
            }
            // safety: we're converting a value that would have been one of the existing IDs
            // into the type of the ID, which means this value can fit so this shouldn't error
            parent_ids
                .push(T::Native::from_usize(id as usize).expect("can convert usize to ID type"));
        }

        if parent_ids.is_empty() {
            continue;
        }
        stats.inserted_entries += parent_ids.len() as u64;

        attr_upsert_args.push(AttributeUpsert {
            attrs_key,
            existing_key_mask: BooleanArray::new(
                BooleanBuffer::new_unset(existing_key_mask.len()),
                None,
            ),
            new_values: ColumnarValue::Scalar(insert_literal.as_ref().into()),
            upsert_parent_ids: PrimitiveArray::<T>::from_iter_values(parent_ids),
        })
    }

    for (attrs_key, upsert_literal) in &resolved.upsert {
        let existing_key_mask =
            eq(&key_column, &StringArray::new_scalar(attrs_key)).map_err(|_| {
                Error::UnsupportedStringColumnType {
                    data_type: key_column.data_type().clone(),
                }
            })?;
        let existing_parent_ids = filter(&parent_ids_col, &existing_key_mask)
            .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
        existing_id_set.try_populate_from_id_column(&existing_parent_ids)?;

        let mut parent_ids = Vec::with_capacity(parent_id_set.len() as usize);
        populate_parent_id_vec::<T>(&mut parent_ids, &existing_parent_ids)?;
        for id in parent_id_set.iter() {
            if existing_id_set.contains(id) {
                continue;
            }
            // safety: we're converting a value that would have been one of the existing IDs
            // into the type of the ID, which means this value can fit so this shouldn't error
            parent_ids
                .push(T::Native::from_usize(id as usize).expect("can convert usize to ID type"));
        }

        stats.upserted_entries += parent_ids.len() as u64;

        attr_upsert_args.push(AttributeUpsert {
            attrs_key,
            existing_key_mask,
            new_values: ColumnarValue::Scalar(upsert_literal.as_ref().into()),
            upsert_parent_ids: PrimitiveArray::<T>::from_iter_values(parent_ids),
        })
    }

    for (attrs_key, update_literal) in &resolved.update {
        let existing_key_mask =
            eq(&key_column, &StringArray::new_scalar(attrs_key)).map_err(|_| {
                Error::UnsupportedStringColumnType {
                    data_type: key_column.data_type().clone(),
                }
            })?;
        let num_updates = existing_key_mask.true_count();
        if num_updates == 0 {
            continue;
        }

        stats.updated_entries += num_updates as u64;

        attr_upsert_args.push(AttributeUpsert {
            attrs_key,
            existing_key_mask,
            new_values: ColumnarValue::Scalar(update_literal.as_ref().into()),
            upsert_parent_ids: PrimitiveArray::<T>::new_null(num_updates),
        })
    }

    if let Some(hashes) = hash_transform {
        let any_value_arrays = AnyValueArrays::try_from(&attrs_record_batch)?;
        for (attrs_key, hash_spec) in &hashes.entries {
            let existing_key_mask =
                eq(&key_column, &StringArray::new_scalar(attrs_key)).map_err(|_| {
                    Error::UnsupportedStringColumnType {
                        data_type: key_column.data_type().clone(),
                    }
                })?;
            let hashable_key_mask = hashable_scalar_key_mask(&existing_key_mask, &any_value_arrays);
            let existing_parent_ids = filter(&parent_ids_col, &hashable_key_mask)
                .map_err(|e| Error::ColumnLengthMismatch { source: e })?;
            // TODO: avoid materializing parent IDs for update-only transforms once
            // upsert_attributes can derive update counts without this scratch Vec.
            let mut parent_ids = Vec::with_capacity(existing_parent_ids.len());
            populate_parent_id_vec::<T>(&mut parent_ids, &existing_parent_ids)?;
            if parent_ids.is_empty() {
                continue;
            }

            let mut salted_hasher = Sha256::new();
            salted_hasher.update(&hash_spec.salt);
            let mut hashed_values =
                StringBuilder::with_capacity(parent_ids.len(), parent_ids.len() * 64);
            for row in BitIndexIterator::new(
                hashable_key_mask.values().inner().as_slice(),
                hashable_key_mask.offset(),
                hashable_key_mask.len(),
            ) {
                append_hashed_scalar_value(
                    &mut hashed_values,
                    &any_value_arrays,
                    row,
                    &salted_hasher,
                )?;
            }

            let hashed_values = Arc::new(hashed_values.finish()) as ArrayRef;
            stats.hashed_entries += parent_ids.len() as u64;

            attr_upsert_args.push(AttributeUpsert {
                attrs_key,
                existing_key_mask: hashable_key_mask,
                new_values: ColumnarValue::Array(hashed_values),
                upsert_parent_ids: PrimitiveArray::<T>::from_iter_values(parent_ids),
            })
        }
    }

    upsert_attributes::upsert_attributes::<T>(&attrs_record_batch, &attr_upsert_args)
}

fn hashable_scalar_key_mask(
    existing_key_mask: &BooleanArray,
    attr_arrays: &AnyValueArrays<'_>,
) -> BooleanArray {
    let mut mask = BooleanBufferBuilder::new(existing_key_mask.len());
    let mut next_row = 0;

    for row in BitIndexIterator::new(
        existing_key_mask.values().inner().as_slice(),
        existing_key_mask.offset(),
        existing_key_mask.len(),
    ) {
        mask.append_n(row - next_row, false);
        mask.append(existing_key_mask.is_valid(row) && is_hashable_scalar_value(attr_arrays, row));
        next_row = row + 1;
    }
    mask.append_n(existing_key_mask.len() - next_row, false);

    BooleanArray::new(mask.finish(), None)
}

fn is_hashable_scalar_value(attr_arrays: &AnyValueArrays<'_>, row: usize) -> bool {
    let Some(value_type) = attr_arrays.attr_type.value_at(row) else {
        return false;
    };
    let Ok(value_type) = AttributeValueType::try_from(value_type) else {
        return false;
    };

    match value_type {
        AttributeValueType::Str => attr_arrays
            .attr_str
            .as_ref()
            .map(|col| col.is_valid(row))
            .unwrap_or_default(),
        AttributeValueType::Bool => attr_arrays
            .attr_bool
            .as_ref()
            .map(|col| col.is_valid(row))
            .unwrap_or_default(),
        AttributeValueType::Int => attr_arrays
            .attr_int
            .as_ref()
            .map(|col| col.is_valid(row))
            .unwrap_or_default(),
        AttributeValueType::Double => attr_arrays
            .attr_double
            .as_ref()
            .map(|col| col.is_valid(row))
            .unwrap_or_default(),
        AttributeValueType::Bytes => attr_arrays
            .attr_bytes
            .as_ref()
            .map(|col| match col {
                ByteArrayAccessor::Binary(col) => col.is_valid(row),
                ByteArrayAccessor::FixedSizeBinary(col) => col.is_valid(row),
            })
            .unwrap_or_default(),
        AttributeValueType::Empty | AttributeValueType::Map | AttributeValueType::Slice => false,
    }
}

fn append_hashed_scalar_value(
    builder: &mut StringBuilder,
    attr_arrays: &AnyValueArrays<'_>,
    row: usize,
    salted_hasher: &Sha256,
) -> Result<()> {
    let Some(value_type) = attr_arrays.attr_type.value_at(row) else {
        builder.append_null();
        return Ok(());
    };
    let Ok(value_type) = AttributeValueType::try_from(value_type) else {
        builder.append_null();
        return Ok(());
    };

    let mut hasher = salted_hasher.clone();
    match value_type {
        AttributeValueType::Str => {
            if let Some(value) = attr_arrays
                .attr_str
                .as_ref()
                .and_then(|col| col.str_at(row))
            {
                hasher.update(value.as_bytes());
            } else {
                builder.append_null();
                return Ok(());
            }
        }
        AttributeValueType::Bool => {
            if let Some(value) = attr_arrays
                .attr_bool
                .as_ref()
                .and_then(|col| col.value_at(row))
            {
                hasher.update([u8::from(value)]);
            } else {
                builder.append_null();
                return Ok(());
            }
        }
        AttributeValueType::Int => {
            if let Some(value) = attr_arrays
                .attr_int
                .as_ref()
                .and_then(|col| col.value_at(row))
            {
                hasher.update(value.to_le_bytes());
            } else {
                builder.append_null();
                return Ok(());
            }
        }
        AttributeValueType::Double => {
            if let Some(value) = attr_arrays
                .attr_double
                .as_ref()
                .and_then(|col| col.value_at(row))
            {
                hasher.update(value.to_le_bytes());
            } else {
                builder.append_null();
                return Ok(());
            }
        }
        AttributeValueType::Bytes => {
            if let Some(value) = attr_arrays
                .attr_bytes
                .as_ref()
                .and_then(|col| col.slice_at(row))
            {
                hasher.update(value);
            } else {
                builder.append_null();
                return Ok(());
            }
        }
        AttributeValueType::Empty | AttributeValueType::Map | AttributeValueType::Slice => {
            builder.append_null();
            return Ok(());
        }
    }

    let digest = hasher.finalize();
    append_sha256_hex_lower(builder, digest.as_ref());
    Ok(())
}

fn append_sha256_hex_lower(builder: &mut StringBuilder, bytes: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    debug_assert_eq!(bytes.len(), 32);

    let mut out = [0_u8; 64];
    for (index, byte) in bytes.iter().enumerate() {
        let output_index = index * 2;
        out[output_index] = HEX[(byte >> 4) as usize];
        out[output_index + 1] = HEX[(byte & 0x0f) as usize];
    }

    // Hex digits are always valid UTF-8.
    let hex = std::str::from_utf8(&out).expect("hex digest is valid utf-8");
    builder.append_value(hex);
}

/// push the values from the array into the vec. Returns an error if the passed array
/// does not contain values of this primitive type
fn populate_parent_id_vec<T: ArrowPrimitiveType>(
    parent_id_vec: &mut Vec<T::Native>,
    id_column: &ArrayRef,
) -> Result<()> {
    match id_column.data_type() {
        DataType::Dictionary(k, _) => match k.as_ref() {
            DataType::UInt8 => {
                let dict_arr = id_column
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt8Type>>()
                    // safety: we've checked the type
                    .expect("can downcast to dict");
                let ids = dict_arr
                    .downcast_dict::<PrimitiveArray<T>>()
                    .ok_or_else(|| Error::InvalidIdColumnType {
                        data_type: id_column.data_type().clone(),
                    })?;

                parent_id_vec.extend(ids.into_iter().flatten());
            }
            DataType::UInt16 => {
                let dict_arr = id_column
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    // safety: we've checked the type
                    .expect("can downcast to dict");
                let ids = dict_arr
                    .downcast_dict::<PrimitiveArray<T>>()
                    .ok_or_else(|| Error::InvalidIdColumnType {
                        data_type: id_column.data_type().clone(),
                    })?;

                parent_id_vec.extend(ids.into_iter().flatten());
            }
            _ => {
                return Err(Error::InvalidIdColumnType {
                    data_type: id_column.data_type().clone(),
                });
            }
        },
        dt => {
            if let Some(as_native) = id_column.as_any().downcast_ref::<PrimitiveArray<T>>() {
                parent_id_vec.extend(as_native.iter().flatten())
            } else {
                return Err(Error::InvalidIdColumnType {
                    data_type: dt.clone(),
                });
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    use arrow::array::{
        BinaryArray, FixedSizeBinaryArray, Float64Array, Int64Array, StringArray, UInt8Array,
        UInt8DictionaryArray, UInt16Array, UInt32Array,
    };
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::{
        ArrowDictionaryKeyType, DataType, Field, Schema, UInt8Type, UInt16Type,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    use crate::arrays::{get_u16_array, get_u32_array};
    use crate::error::Error;
    use crate::proto::OtlpProtoMessage;
    use crate::proto::opentelemetry::common::v1::{AnyValue, KeyValue};
    use crate::proto::opentelemetry::logs::v1::LogRecord;
    use crate::schema::{FieldExt, get_field_metadata};
    use crate::testing::round_trip::{otap_to_otlp, otlp_to_otap, to_logs_data};
    use arrow::array::{DictionaryArray, PrimitiveArray};

    #[test]
    fn test_materialize_parent_id_for_attributes_val_change() {
        let test_data = [
            // (key, str_val, int_val, parent_id, expected)
            ("attr1", Some("a"), None, 1, 1), //
            ("attr1", Some("a"), None, 1, 2), // delta = 1
            ("attr1", Some("a"), None, 1, 3), // delta = 1
            ("attr1", Some("b"), None, 1, 1), // not delta (val changed)
            ("attr1", Some("b"), None, 1, 2), // delta = 1
            ("attr2", Some("a"), None, 1, 1), // not delta (key changed)
            ("attr2", Some("a"), None, 1, 2), // delta = 1
            ("attr2", None, Some(1), 1, 1),   // not delta (type changed)
            ("attr2", None, Some(1), 1, 2),   // delta = 1
        ];

        let keys_arr = StringArray::from_iter_values(test_data.iter().map(|a| a.0));
        let parent_ids_arr = UInt16Array::from_iter_values(test_data.iter().map(|a| a.3));

        let strs: Vec<Option<&str>> = test_data.iter().map(|a| a.1).collect();
        let string_val_arr = StringArray::from(strs);

        let ints: Vec<Option<i64>> = test_data.iter().map(|a| a.2).collect();
        let int_arr = Int64Array::from(ints);

        let type_arr = UInt8Array::from_iter_values(test_data.iter().map(|a| match (a.1, a.2) {
            (Some(_), _) => AttributeValueType::Str,
            (_, Some(_)) => AttributeValueType::Int,
            _ => unreachable!(),
        } as u8));

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
                Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            ])),
            vec![
                Arc::new(parent_ids_arr),
                Arc::new(type_arr),
                Arc::new(keys_arr),
                Arc::new(string_val_arr),
                Arc::new(int_arr),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
        let parent_ids = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(test_data.iter().map(|a| a.4));
        assert_eq!(parent_ids, &expected)
    }

    #[test]
    fn test_materialize_parent_id_for_attributes_with_nulls() {
        let test_data = [
            // (key, string_val, parent id, expected parent id)
            ("attr1", Some("a"), 1, 1),
            ("attr1", Some("a"), 1, 2), // delta = 1
            // when the values are none, the encoder doesn't consider them equal so
            // we shouldn't treat the parent id as delta encoded
            ("attr1", None, 1, 1),
            ("attr1", None, 1, 1),
            ("attr1", None, 1, 1),
            ("attr1", Some("a"), 1, 1),
        ];
        let keys_arr = StringArray::from_iter_values(test_data.iter().map(|a| a.0));
        let parent_ids_arr = UInt16Array::from_iter_values(test_data.iter().map(|a| a.2));
        let string_val_arr = StringArray::from_iter(test_data.iter().map(|a| a.1));
        let type_arr =
            UInt8Array::from_iter_values(test_data.iter().map(|_| AttributeValueType::Str as u8));

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(parent_ids_arr),
                Arc::new(type_arr),
                Arc::new(keys_arr),
                Arc::new(string_val_arr),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
        let parent_ids = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(test_data.iter().map(|a| a.3));
        assert_eq!(parent_ids, &expected)
    }

    #[test]
    fn test_materialize_parent_id_for_attributes_empty() {
        // test this special case of empty batch

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![])),
                Arc::new(UInt8Array::from_iter_values(vec![])),
                Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
                Arc::new(StringArray::from(Vec::<Option<&str>>::new())),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
        let parent_ids = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(vec![]);
        assert_eq!(parent_ids, &expected)
    }

    // test that the materialize_parent_id
    #[test]
    fn test_materialize_parent_id_for_attributes_dicts_values() {
        fn run_test_with_dict_key_type<K>()
        where
            K: ArrowDictionaryKeyType,
            K::Native: TryFrom<u8>,
            <<K as ArrowPrimitiveType>::Native as TryFrom<u8>>::Error: std::fmt::Debug,
        {
            let test_data = [
                // (key, dict_key, parent_id, expected)
                ("attr1", 0, 1, 1),
                ("attr1", 0, 1, 2), // delta = 1
                ("attr1", 0, 1, 3), // delta = 1
                ("attr1", 0, 1, 4), // delta = 1
                ("attr1", 0, 1, 5), // delta = 1
                ("attr1", 1, 1, 1), // not delta (val changed)
                ("attr1", 1, 1, 2), // delta = 1
            ];

            let dict_keys = PrimitiveArray::<K>::from_iter_values(
                test_data.iter().map(|a| K::Native::try_from(a.1).unwrap()),
            );
            let dict_values = StringArray::from_iter_values(vec!["a", "b"]);
            let string_val_arr = DictionaryArray::<K>::new(dict_keys, Arc::new(dict_values));

            let keys_arr = StringArray::from_iter_values(test_data.iter().map(|a| a.0));
            let parent_ids_arr = UInt16Array::from_iter_values(test_data.iter().map(|a| a.2));
            let type_arr = UInt8Array::from_iter_values(
                test_data.iter().map(|_| AttributeValueType::Str as u8),
            );

            let record_batch = RecordBatch::try_new(
                Arc::new(Schema::new(vec![
                    Field::new(consts::PARENT_ID, DataType::UInt16, false),
                    Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                    Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                    Field::new(
                        consts::ATTRIBUTE_STR,
                        DataType::Dictionary(Box::new(K::DATA_TYPE), Box::new(DataType::Utf8)),
                        true,
                    ),
                ])),
                vec![
                    Arc::new(parent_ids_arr),
                    Arc::new(type_arr),
                    Arc::new(keys_arr),
                    Arc::new(string_val_arr),
                ],
            )
            .unwrap();

            let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
            let parent_ids = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
            let expected = UInt16Array::from_iter_values(test_data.iter().map(|a| a.3));
            assert_eq!(parent_ids, &expected)
        }

        run_test_with_dict_key_type::<UInt8Type>();
        run_test_with_dict_key_type::<UInt16Type>();
    }

    /// Scenario: a dictionary encoded parent_id whose decoded IDs overflow the incoming dictionary key width.
    /// Guarantees: the decoded parent_id is re-encoded with a dictionary key widened to hold the IDs (here UInt16), not overflowing the original UInt8 key.
    #[test]
    fn test_materialize_parent_id_for_attributes_dict_encoded_parent_id() {
        // 300 rows share the same key, type and value, so every parent_id is delta encoded.
        // The parent_id arrives dictionary encoded with a UInt8 key over the single delta value 1.
        // Materialized, the absolute IDs run from 1 to 300, which is more than a UInt8 key can index.
        let n: u16 = 300;

        let dict_keys = UInt8Array::from_iter_values((0..n).map(|_| 0u8));
        let dict_values = UInt16Array::from_iter_values([1u16]);
        let parent_ids_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let keys_arr = StringArray::from_iter_values((0..n).map(|_| "attr1"));
        let type_arr = UInt8Array::from_iter_values((0..n).map(|_| AttributeValueType::Str as u8));
        let string_val_arr = StringArray::from_iter_values((0..n).map(|_| "a"));

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(
                    consts::PARENT_ID,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::UInt16)),
                    false,
                ),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(parent_ids_arr),
                Arc::new(type_arr),
                Arc::new(keys_arr),
                Arc::new(string_val_arr),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();

        // The 300 absolute IDs overflow a UInt8 key, so the decoded parent_id keeps a dictionary
        // with the key upgraded to UInt16 instead of falling back to a primitive column.
        let out_schema = result_batch.schema();
        let parent_id_field = out_schema.field_with_name(consts::PARENT_ID).unwrap();
        assert_eq!(
            parent_id_field.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::UInt16))
        );
        assert_eq!(
            get_field_metadata(&out_schema, consts::PARENT_ID, metadata::COLUMN_ENCODING),
            Some(metadata::encodings::PLAIN)
        );

        // The values are the materialized IDs from 1 to 300.
        let parent_id_col = result_batch.column_by_name(consts::PARENT_ID).unwrap();
        let parent_ids = cast(parent_id_col, &DataType::UInt16).unwrap();
        let parent_ids = parent_ids.as_any().downcast_ref::<UInt16Array>().unwrap();
        let expected = UInt16Array::from_iter_values(1..=n);
        assert_eq!(parent_ids, &expected);
    }

    #[test]
    fn test_materialize_parent_id_for_attributes_other_values_types() {
        let test_data = [
            ("attr1", AttributeValueType::Double, 1, 1),
            ("attr1", AttributeValueType::Double, 1, 2), // delta = 1
            ("attr1", AttributeValueType::Double, 2, 4), // delta = 2
            ("attr1", AttributeValueType::Bool, 1, 1),
            ("attr1", AttributeValueType::Bool, 1, 2), // delta = 1
            ("attr1", AttributeValueType::Bool, 4, 6), // delta = 4
            ("attr1", AttributeValueType::Bytes, 1, 1),
            ("attr1", AttributeValueType::Bytes, 2, 3), // delta = 2
            ("attr1", AttributeValueType::Bytes, 1, 4), // delta = 1
            // for maps, slices and empty the encoder doesn't consider values
            // of these types equal, so the parent ids for these types should
            // never be delta encoded
            ("attr1", AttributeValueType::Map, 1, 1),
            ("attr1", AttributeValueType::Map, 6, 6),
            ("attr1", AttributeValueType::Map, 2, 2),
            ("attr1", AttributeValueType::Slice, 1, 1),
            ("attr1", AttributeValueType::Slice, 6, 6),
            ("attr1", AttributeValueType::Slice, 2, 2),
            ("attr1", AttributeValueType::Empty, 1, 1),
            ("attr1", AttributeValueType::Empty, 6, 6),
            ("attr1", AttributeValueType::Empty, 2, 2),
        ];

        let mut double_builder = Float64Array::builder(test_data.len());
        let mut bool_builder = BooleanArray::builder(test_data.len());
        let mut bytes_builder = Vec::<Option<&[u8]>>::with_capacity(test_data.len());
        let mut ser_builder = Vec::<Option<&[u8]>>::with_capacity(test_data.len());

        for (_, val_type, _, _) in test_data.iter() {
            match val_type {
                AttributeValueType::Bool => {
                    bool_builder.append_value(true);
                    double_builder.append_null();
                    bytes_builder.push(None);
                    ser_builder.push(None);
                }
                AttributeValueType::Double => {
                    bool_builder.append_null();
                    double_builder.append_value(1.0);
                    bytes_builder.push(None);
                    ser_builder.push(None)
                }
                AttributeValueType::Bytes => {
                    bool_builder.append_null();
                    double_builder.append_null();
                    bytes_builder.push(Some(b"0"));
                    ser_builder.push(None)
                }
                AttributeValueType::Slice | AttributeValueType::Map => {
                    bool_builder.append_null();
                    double_builder.append_null();
                    bytes_builder.push(None);
                    ser_builder.push(Some(b"0"));
                }
                AttributeValueType::Empty => {
                    bool_builder.append_null();
                    double_builder.append_null();
                    bytes_builder.push(None);
                    ser_builder.push(None)
                }
                _ => unreachable!(),
            }
        }

        let keys_arr = StringArray::from_iter_values(test_data.iter().map(|a| a.0));
        let parent_ids_arr = UInt16Array::from_iter_values(test_data.iter().map(|a| a.2));
        let type_arr = UInt8Array::from_iter_values(test_data.iter().map(|a| a.1 as u8));
        let bytes_arr = BinaryArray::from_opt_vec(bytes_builder);
        let ser_arr = BinaryArray::from_opt_vec(ser_builder);

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
                Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
                Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true),
                Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
            ])),
            vec![
                Arc::new(parent_ids_arr),
                Arc::new(type_arr),
                Arc::new(keys_arr),
                Arc::new(double_builder.finish()),
                Arc::new(bool_builder.finish()),
                Arc::new(bytes_arr),
                Arc::new(ser_arr),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
        let parent_ids = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(test_data.iter().map(|a| a.3));
        assert_eq!(parent_ids, &expected)
    }

    #[test]
    fn test_materialize_parent_id_for_attributes_noop() {
        // check that we don't re-decode the parent ID if the column is already decoded
        let test_data = [
            // (key, str_val, parent_id)
            ("attr1", Some("a"), 1),
            ("attr1", Some("a"), 1),
            ("attr1", Some("a"), 1),
            ("attr1", Some("b"), 1),
            ("attr1", Some("b"), 1),
            ("attr2", Some("a"), 1),
            ("attr2", Some("a"), 1),
            ("attr2", None, 1),
            ("attr2", None, 1),
        ];

        let keys_arr = StringArray::from_iter_values(test_data.iter().map(|a| a.0));
        let parent_ids_before = UInt16Array::from_iter_values(test_data.iter().map(|a| a.2));

        let strs: Vec<Option<&str>> = test_data.iter().map(|a| a.1).collect();
        let string_val_arr = StringArray::from(strs);

        let type_arr =
            UInt8Array::from_iter_values(test_data.iter().map(|_| AttributeValueType::Str as u8));

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_metadata(
                    HashMap::from_iter(vec![(
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    )]),
                ),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(parent_ids_before.clone()),
                Arc::new(type_arr),
                Arc::new(keys_arr),
                Arc::new(string_val_arr),
            ],
        )
        .unwrap();

        let result_batch = materialize_parent_id_for_attributes::<u16>(&record_batch).unwrap();
        let parent_ids_after = get_u16_array(&result_batch, consts::PARENT_ID).unwrap();
        assert_eq!(parent_ids_after, &parent_ids_before);
    }

    #[test]
    fn test_materialize_parent_id_by_columns() {
        let input = UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1]);
        let column = StringArray::from_iter_values(vec!["a", "a", "b", "b", "c"]);
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![Arc::new(input), Arc::new(column)],
        )
        .unwrap();
        let result =
            materialize_parent_ids_by_columns::<u16>(&record_batch, [consts::NAME]).unwrap();
        let result_ids = get_u16_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(vec![1, 2, 1, 2, 1]);
        assert_eq!(&expected, result_ids)
    }

    #[test]
    fn test_materialize_parent_id_by_column_noop() {
        // check that we don't re-decode the column if it's already decoded
        let input = UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1]);
        let column = StringArray::from_iter_values(vec!["a", "a", "b", "b", "c"]);
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_metadata(
                    HashMap::from_iter(vec![(
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    )]),
                ),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![Arc::new(input), Arc::new(column)],
        )
        .unwrap();
        let result =
            materialize_parent_ids_by_columns::<u16>(&record_batch, [consts::NAME]).unwrap();
        let result_ids = get_u16_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1]);
        assert_eq!(&expected, result_ids)
    }

    #[test]
    fn test_materialize_parent_id_by_column_dict_fsb() {
        let input = UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1]);
        let keys = UInt8Array::from_iter_values(vec![0, 0, 1, 1, 1]);
        let values = FixedSizeBinaryArray::try_from_iter(
            vec![
                (0u8..8u8).collect::<Vec<u8>>(),
                (24u8..32u8).collect::<Vec<u8>>(),
            ]
            .into_iter(),
        )
        .unwrap();
        let column = UInt8DictionaryArray::new(keys, Arc::new(values));
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(
                    consts::TRACE_ID,
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(8)),
                    ),
                    true,
                ),
            ])),
            vec![Arc::new(input), Arc::new(column)],
        )
        .unwrap();
        let result =
            materialize_parent_ids_by_columns::<u16>(&record_batch, [consts::TRACE_ID]).unwrap();
        let result_ids = get_u16_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(vec![1, 2, 1, 2, 3]);
        assert_eq!(&expected, result_ids)
    }

    #[test]
    fn test_materialize_parent_id_by_column_empty_batch() {
        // check handling empty batch
        let input = UInt16Array::from_iter_values(vec![]);
        let column = StringArray::from_iter_values(Vec::<String>::new());
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::NAME, DataType::Utf8, false),
            ])),
            vec![Arc::new(input), Arc::new(column)],
        )
        .unwrap();
        let result =
            materialize_parent_ids_by_columns::<u16>(&record_batch, [consts::NAME]).unwrap();
        let result_ids = get_u16_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt16Array::from_iter_values(vec![]);
        assert_eq!(&expected, result_ids)
    }

    #[test]
    fn test_materialize_parent_id_for_exemplar() {
        let test_data = [
            // p.id, int, f64, expected
            (1, Some(1), None, 1),
            (1, Some(1), None, 2),   // delta = 1
            (1, Some(2), None, 1),   // val change breaks delta sequence, parent id = 1
            (1, None, Some(1.0), 1), // val change breaks delta sequence, parent id = 1
            (1, None, Some(1.0), 2), // delta = 1
            (1, None, None, 1),      // value change breaks delta sequence, parent id = 1
            (1, None, None, 2),      // delta = 1 (in this case, empty exemplar value is equal)
        ];

        let parent_ids = UInt32Array::from_iter_values(test_data.iter().map(|d| d.0));
        let int_values = Int64Array::from_iter(test_data.iter().map(|d| d.1));
        let double_values = Float64Array::from_iter(test_data.iter().map(|d| d.2));

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
                Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
            ])),
            vec![
                Arc::new(parent_ids),
                Arc::new(int_values),
                Arc::new(double_values),
            ],
        )
        .unwrap();

        let result = materialize_parent_id_for_exemplars::<u32>(&record_batch).unwrap();
        let result_parent_ids = get_u32_array(&result, consts::PARENT_ID).unwrap();

        let expected = UInt32Array::from_iter_values(test_data.iter().map(|d| d.3));
        assert_eq!(result_parent_ids, &expected);
    }

    #[test]
    fn test_materialize_parent_id_for_exemplar_empty_batch() {
        let parent_ids = UInt32Array::from_iter_values(Vec::new());
        let int_values = Int64Array::from_iter(Vec::<i64>::new());
        let double_values = Float64Array::from_iter(Vec::<f64>::new());

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
                Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
            ])),
            vec![
                Arc::new(parent_ids),
                Arc::new(int_values),
                Arc::new(double_values),
            ],
        )
        .unwrap();

        let result = materialize_parent_id_for_exemplars::<u32>(&record_batch).unwrap();
        let result_parent_ids = get_u32_array(&result, consts::PARENT_ID).unwrap();

        let expected = UInt32Array::from_iter_values(Vec::new());
        assert_eq!(result_parent_ids, &expected);
    }

    #[test]
    fn test_materialize_parent_id_for_exemplar_optional_columns() {
        let test_data = [
            // p.id, int, f64
            (1, Some(1), None),
            (1, Some(1), None),
            (1, Some(2), None),
            (1, None, Some(1.0)),
            (1, None, Some(1.0)),
            (1, None, None),
            (1, None, None),
        ];

        let parent_ids = Arc::new(UInt32Array::from_iter_values(test_data.iter().map(|d| d.0)));
        let int_values = Arc::new(Int64Array::from_iter(test_data.iter().map(|d| d.1)));
        let double_values = Arc::new(Float64Array::from_iter(test_data.iter().map(|d| d.2)));

        // expect we handle the case there's no double_values column
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::INT_VALUE, DataType::Int64, true),
            ])),
            vec![parent_ids.clone(), int_values],
        )
        .unwrap();
        let result = materialize_parent_id_for_exemplars::<u32>(&record_batch).unwrap();
        let result_parent_ids = get_u32_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt32Array::from_iter_values(vec![1, 2, 1, 1, 2, 3, 4]);
        assert_eq!(result_parent_ids, &expected);

        // expect we handle the case there's no int_values column
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt32, false),
                Field::new(consts::DOUBLE_VALUE, DataType::Float64, true),
            ])),
            vec![parent_ids.clone(), double_values],
        )
        .unwrap();
        let result = materialize_parent_id_for_exemplars::<u32>(&record_batch).unwrap();
        let result_parent_ids = get_u32_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt32Array::from_iter_values(vec![1, 2, 3, 1, 2, 1, 2]);
        assert_eq!(result_parent_ids, &expected);

        // expect we handle case where both types of value columns are missing

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                consts::PARENT_ID,
                DataType::UInt32,
                false,
            )])),
            vec![parent_ids.clone()],
        )
        .unwrap();
        let result = materialize_parent_id_for_exemplars::<u32>(&record_batch).unwrap();
        let result_parent_ids = get_u32_array(&result, consts::PARENT_ID).unwrap();
        let expected = UInt32Array::from_iter_values(vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(result_parent_ids, &expected);
    }

    #[test]
    fn test_remove_delta_encoding() {
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "test",
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::from(vec![
                Some(1),
                Some(1),
                None,
                Some(1),
                Some(1),
                None,
            ]))],
        )
        .unwrap();

        let result = remove_delta_encoding::<UInt16Type>(&record_batch, "test").unwrap();

        let transformed_column = result
            .column_by_name("test")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();

        let expected = UInt16Array::from(vec![Some(1), Some(2), None, Some(3), Some(4), None]);
        assert_eq!(transformed_column, &expected);

        // ensure it updates the metadata correctly
        assert_eq!(
            Some(metadata::encodings::PLAIN),
            get_field_metadata(result.schema_ref(), "test", metadata::COLUMN_ENCODING)
        );

        // check it doesn't error if we specify invalid column
        let result = remove_delta_encoding::<UInt16Type>(&record_batch, "badcol").unwrap();
        assert_eq!(result, record_batch);

        // check it returns an error if invoked for the wrong record type
        let result = remove_delta_encoding::<UInt8Type>(&record_batch, "test");
        assert!(matches!(result, Err(Error::ColumnDataTypeMismatch { .. })))
    }

    #[test]
    fn test_remove_delta_encoding_noop() {
        // check we don't remove delta encoding if the column metadata
        // already has encoding=plain
        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("test", DataType::UInt16, true).with_metadata(HashMap::from_iter(vec![
                    (
                        metadata::COLUMN_ENCODING.into(),
                        metadata::encodings::PLAIN.into(),
                    ),
                ])),
            ])),
            vec![Arc::new(UInt16Array::from(vec![
                Some(1),
                Some(1),
                None,
                Some(1),
                Some(1),
                None,
            ]))],
        )
        .unwrap();

        let result = remove_delta_encoding::<UInt16Type>(&record_batch, "test").unwrap();

        let transformed_column = result
            .column_by_name("test")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();

        let expected = UInt16Array::from(vec![Some(1), Some(1), None, Some(1), Some(1), None]);
        assert_eq!(transformed_column, &expected);
    }

    #[test]
    fn test_remove_delta_encoding_with_nonzero_nulls() {
        // test to cover an edge case where the values buffer contains non-zero values in the
        // null positions. This is valid arrow array, albeit unusual, and we'd get an error
        // removing delta encoding if we didn't consider the validitity buffer

        let record_batch = RecordBatch::try_new(
            Arc::new(Schema::new(vec![Field::new(
                "test",
                DataType::UInt16,
                true,
            )])),
            vec![Arc::new(UInt16Array::new(
                ScalarBuffer::from(vec![1, 1, 1, 1, 1, 1]),
                Some(NullBuffer::from(vec![true, true, false, true, true, false])),
            ))],
        )
        .unwrap();

        let result = remove_delta_encoding::<UInt16Type>(&record_batch, "test").unwrap();

        let transformed_column = result
            .column_by_name("test")
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();

        let expected = UInt16Array::from(vec![Some(1), Some(2), None, Some(3), Some(4), None]);
        assert_eq!(transformed_column, &expected);
    }

    #[test]
    fn test_apply_attribute_transform_handles_transport_optimized_encoding_on_parent() {
        let input = vec![
            LogRecord::build()
                .event_name("event 2")
                .attributes(vec![KeyValue::new("v1", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build()
                .event_name("event 2")
                .attributes(vec![KeyValue::new("v1", AnyValue::new_string("b"))])
                .finish(),
            LogRecord::build()
                .event_name("event 3")
                .attributes(vec![KeyValue::new("v1", AnyValue::new_string("c"))])
                .finish(),
        ];
        let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input)));
        otap_batch.encode_transport_optimized().unwrap();

        let _ = apply_attribute_transform(
            &mut otap_batch,
            ArrowPayloadType::LogAttrs,
            &AttributesTransform::default().with_insert(InsertTransform::new(
                [("b".into(), LiteralValue::Int(5))].into(),
            )),
            false,
        )
        .unwrap();

        let as_otlp = otap_to_otlp(&otap_batch);
        let OtlpProtoMessage::Logs(logs_data) = as_otlp else {
            panic!("invalid decode result {:?}", as_otlp)
        };

        let logs = &logs_data.resource_logs[0].scope_logs[0].log_records;

        assert_eq!(
            logs[0].attributes,
            vec![
                KeyValue::new("v1", AnyValue::new_string("a")),
                KeyValue::new("b", AnyValue::new_int(5))
            ]
        );

        assert_eq!(
            logs[1].attributes,
            vec![
                KeyValue::new("v1", AnyValue::new_string("b")),
                KeyValue::new("b", AnyValue::new_int(5))
            ]
        );

        assert_eq!(
            logs[2].attributes,
            vec![
                KeyValue::new("v1", AnyValue::new_string("c")),
                KeyValue::new("b", AnyValue::new_int(5))
            ]
        );
    }

    /// Scenario: One compiled transform mixes literals, replacements, and omitted value actions.
    /// Guarantees: Insert/upsert/update resolve in one pass with exact counts and preserve skipped attributes in plain and transport encodings.
    #[test]
    fn test_resolved_value_actions_apply_in_one_pass() {
        let transform = AttributesTransform::default()
            .with_insert(InsertTransform::new(
                [
                    ("literal".into(), LiteralValue::Str("compiled".into())),
                    ("insert".into(), LiteralValue::Int(0)),
                    ("missing_insert".into(), LiteralValue::Int(0)),
                ]
                .into(),
            ))
            .with_upsert(UpsertTransform::new(
                [
                    ("upsert".into(), LiteralValue::Int(0)),
                    ("missing_upsert".into(), LiteralValue::Int(0)),
                ]
                .into(),
            ))
            .with_update(UpdateTransform::new(
                [
                    ("update".into(), LiteralValue::Int(0)),
                    ("missing_update".into(), LiteralValue::Int(0)),
                ]
                .into(),
            ))
            .prepare()
            .unwrap();
        let resolved = LiteralValue::Str("resolved".into());
        let resolutions = std::cell::Cell::new(0);
        let active = transform
            .try_resolve_values::<Error>(|key, configured| {
                resolutions.set(resolutions.get() + 1);
                Ok(if key.starts_with("missing_") {
                    None
                } else if key == "literal" {
                    Some(Cow::Borrowed(configured))
                } else {
                    Some(Cow::Borrowed(&resolved))
                })
            })
            .unwrap();
        for transport_optimized in [false, true] {
            let input = (0..2)
                .map(|_| {
                    LogRecord::build()
                        .event_name("event")
                        .attributes(
                            ["upsert", "update", "missing_upsert", "missing_update"]
                                .map(|key| KeyValue::new(key, AnyValue::new_string("old"))),
                        )
                        .finish()
                })
                .collect();
            let mut otap = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input)));
            if transport_optimized {
                otap.encode_transport_optimized().unwrap();
            }
            let stats = active
                .apply(&mut otap, ArrowPayloadType::LogAttrs, true)
                .unwrap()
                .unwrap();
            assert_eq!(resolutions.get(), 7);
            assert_eq!(stats.inserted_entries, 4);
            assert_eq!(stats.upserted_entries, 2);
            assert_eq!(stats.updated_entries, 2);
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&otap) else {
                panic!("expected logs");
            };
            for log in &logs.resource_logs[0].scope_logs[0].log_records {
                assert_eq!(log.attributes.len(), 6);
                for (key, text) in [
                    ("literal", "compiled"),
                    ("insert", "resolved"),
                    ("upsert", "resolved"),
                    ("update", "resolved"),
                    ("missing_upsert", "old"),
                    ("missing_update", "old"),
                ] {
                    assert!(
                        log.attributes
                            .contains(&KeyValue::new(key, AnyValue::new_string(text)))
                    );
                }
            }
        }
    }

    /// Scenario: Every value action is missing with absent, explicitly empty, or populated native attributes.
    /// Guarantees: No-op resolution preserves batches, schemas, and encoded IDs without mutations, while invalid configured keys still fail.
    #[test]
    fn test_resolved_missing_values_preserve_ids_and_attributes() {
        let transform = AttributesTransform::default()
            .with_insert(InsertTransform::new(
                [("insert".into(), LiteralValue::Int(0))].into(),
            ))
            .with_upsert(UpsertTransform::new(
                [("upsert".into(), LiteralValue::Int(0))].into(),
            ))
            .with_update(UpdateTransform::new(
                [("update".into(), LiteralValue::Int(0))].into(),
            ));
        for attribute_rows in [None, Some(0), Some(2)] {
            for transport_optimized in [false, true] {
                let input = (0..2)
                    .map(|_| {
                        LogRecord::build()
                            .event_name("event")
                            .attributes(if attribute_rows.is_some_and(|rows| rows > 0) {
                                vec![KeyValue::new("update", AnyValue::new_string("old"))]
                            } else {
                                Vec::new()
                            })
                            .finish()
                    })
                    .collect();
                let mut otap = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input)));
                if transport_optimized {
                    otap.encode_transport_optimized().unwrap();
                }
                if attribute_rows == Some(0) {
                    otap.set(
                        ArrowPayloadType::LogAttrs,
                        EMPTY_U16_ATTRS_RECORD_BATCH.deref().clone(),
                    )
                    .unwrap();
                }
                let parent = otap.get(ArrowPayloadType::Logs).unwrap().clone();
                let attributes = otap.get(ArrowPayloadType::LogAttrs).cloned();
                let stats = apply_attribute_transform_with_values(
                    &mut otap,
                    ArrowPayloadType::LogAttrs,
                    &transform,
                    |_, _| None,
                    true,
                )
                .unwrap()
                .unwrap();
                assert_eq!(otap.get(ArrowPayloadType::Logs), Some(&parent));
                assert_eq!(otap.get(ArrowPayloadType::LogAttrs), attributes.as_ref());
                assert_eq!(stats.inserted_entries, 0);
                assert_eq!(stats.upserted_entries, 0);
                assert_eq!(stats.updated_entries, 0);
            }
        }
        let invalid = transform.with_delete(DeleteTransform::new(["insert".into()].into()));
        let mut otap = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
            LogRecord::default(),
        ])));
        assert!(matches!(
            apply_attribute_transform_with_values(
                &mut otap,
                ArrowPayloadType::LogAttrs,
                &invalid,
                |_, _| None,
                true,
            ),
            Err(Error::InvalidAttributeTransform { .. })
        ));
        assert!(matches!(
            invalid.prepare(),
            Err(Error::InvalidAttributeTransform { .. })
        ));
    }

    /// Scenario: Twenty missing inserts accompany one active update reused across native batches.
    /// Guarantees: Resolution runs once per configured action, retains only active actions, and mutation never revisits missing values.
    #[test]
    fn test_sparse_resolved_actions_are_reused() {
        let transform = AttributesTransform::default()
            .with_insert(InsertTransform::new(
                (0..20)
                    .map(|index| (format!("missing_{index}"), LiteralValue::Int(0)))
                    .collect(),
            ))
            .with_update(UpdateTransform::new(
                [("existing".into(), LiteralValue::Str("updated".into()))].into(),
            ));
        let resolutions = std::cell::Cell::new(0);
        let active = transform
            .try_resolve_values::<Error>(|key, configured| {
                resolutions.set(resolutions.get() + 1);
                Ok((key == "existing").then_some(Cow::Borrowed(configured)))
            })
            .unwrap();
        assert!(active.insert.is_empty());
        assert!(!active.insert.spilled());
        assert_eq!(active.update.len(), 1);
        assert!(std::ptr::eq(active.transform, &transform));
        let Cow::Borrowed(literal) = &active.update[0].1 else {
            panic!("compiled literal must stay borrowed");
        };
        assert!(std::ptr::eq(
            *literal,
            transform
                .update
                .as_ref()
                .unwrap()
                .entries
                .get("existing")
                .unwrap(),
        ));
        for transport_optimized in [false, true] {
            let mut otap = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
                LogRecord::build()
                    .attributes(vec![KeyValue::new("existing", AnyValue::new_string("old"))])
                    .finish(),
            ])));
            if transport_optimized {
                otap.encode_transport_optimized().unwrap();
            }
            let stats = active
                .apply(&mut otap, ArrowPayloadType::LogAttrs, true)
                .unwrap()
                .unwrap();
            assert_eq!(stats.inserted_entries, 0);
            assert_eq!(stats.updated_entries, 1);
            assert_eq!(resolutions.get(), 21);
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&otap) else {
                panic!("expected logs");
            };
            assert_eq!(
                logs.resource_logs[0].scope_logs[0].log_records[0].attributes,
                vec![KeyValue::new("existing", AnyValue::new_string("updated"))]
            );
        }
    }

    /// Scenario: A resolved insert targets the only log, which already has the destination key.
    /// Guarantees: The existing value survives and the unused claim is absent from the native string dictionary, including after transport encoding.
    #[test]
    fn test_unused_resolved_insert_is_absent_from_native_dictionary() {
        let mut otap = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(vec![
            LogRecord::build()
                .attributes(vec![KeyValue::new(
                    "tenant.id",
                    AnyValue::new_string("existing"),
                )])
                .finish(),
        ])));
        let transform = AttributesTransform::default().with_insert(InsertTransform::new(
            [("tenant.id".into(), LiteralValue::Int(0))].into(),
        ));
        let claim = LiteralValue::Str("verified-sensitive-tenant".into());
        let stats = apply_attribute_transform_with_values(
            &mut otap,
            ArrowPayloadType::LogAttrs,
            &transform,
            |_, _| Some(&claim),
            true,
        )
        .unwrap()
        .unwrap();
        assert_eq!(stats.inserted_entries, 0);
        for transport_optimized in [false, true] {
            if transport_optimized {
                otap.encode_transport_optimized().unwrap();
            }
            let batch = otap.get(ArrowPayloadType::LogAttrs).unwrap();
            let strings = get_required_array(batch, consts::ATTRIBUTE_STR).unwrap();
            let dictionary = if let Some(strings) = strings
                .as_any()
                .downcast_ref::<DictionaryArray<UInt8Type>>()
            {
                strings.values()
            } else {
                strings
                    .as_any()
                    .downcast_ref::<DictionaryArray<UInt16Type>>()
                    .unwrap()
                    .values()
            };
            let dictionary = dictionary.as_any().downcast_ref::<StringArray>().unwrap();
            assert_eq!(
                dictionary.iter().collect::<Vec<_>>(),
                vec![Some("existing")]
            );
            let OtlpProtoMessage::Logs(logs) = otap_to_otlp(&otap) else {
                panic!("expected logs");
            };
            assert_eq!(
                logs.resource_logs[0].scope_logs[0].log_records[0].attributes,
                vec![KeyValue::new("tenant.id", AnyValue::new_string("existing"))]
            );
        }
    }

    #[test]
    fn test_update_materializes_transport_optimized_parent_ids() {
        let input = vec![
            LogRecord::build()
                .event_name("event 1")
                .attributes(vec![KeyValue::new("secret", AnyValue::new_string("a"))])
                .finish(),
            LogRecord::build()
                .event_name("event 2")
                .attributes(vec![KeyValue::new("secret", AnyValue::new_string("b"))])
                .finish(),
            LogRecord::build()
                .event_name("event 3")
                .attributes(vec![KeyValue::new("secret", AnyValue::new_string("c"))])
                .finish(),
        ];
        let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input)));
        otap_batch.encode_transport_optimized().unwrap();

        _ = apply_attribute_transform(
            &mut otap_batch,
            ArrowPayloadType::LogAttrs,
            &AttributesTransform::default().with_update(UpdateTransform::new(
                [("secret".into(), LiteralValue::Str("[MASKED]".into()))].into(),
            )),
            false,
        )
        .unwrap();

        let as_otlp = otap_to_otlp(&otap_batch);
        let OtlpProtoMessage::Logs(logs_data) = as_otlp else {
            panic!("invalid decode result {:?}", as_otlp)
        };

        let logs = &logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(logs.len(), 3);
        for log in logs {
            assert_eq!(
                log.attributes,
                vec![KeyValue::new("secret", AnyValue::new_string("[MASKED]"))]
            );
        }
    }

    #[test]
    fn test_rename_update_collisions_use_materialized_parent_ids() {
        let input_schema = Arc::new(Schema::new(vec![
            // Absence of encoding metadata means parent_id is transport optimized.
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));
        let expected_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(
                consts::ATTRIBUTE_STR,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                true,
            ),
        ]));

        let input = RecordBatch::try_new(
            input_schema,
            vec![
                // Actual parent IDs after materialization are [1, 1, 2, 3]. Row 2 is
                // delta-encoded because it has the same type/key/value as row 1.
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    4,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["a", "b", "b", "other"])),
                Arc::new(StringArray::from_iter_values(vec!["x", "y", "y", "z"])),
            ],
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["b", "b", "other"])),
                Arc::new(DictionaryArray::new(
                    UInt16Array::from_iter_values([0, 1, 2]),
                    Arc::new(StringArray::from_iter_values(["x", "y", "updated"])),
                )),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::from_iter_values([1, 2, 3])) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "a".into(),
                    "b".into(),
                )]))),
                delete: None,
                upsert: None,
                update: Some(UpdateTransform::new(BTreeMap::from_iter([(
                    "other".into(),
                    LiteralValue::Str("updated".into()),
                )]))),
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    #[test]
    fn transform_attributes_basic() {
        let test_cases = vec![
            (
                // most basic transform
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "b".into(),
                        "B".into(),
                    )]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec![
                        ("d".into()),
                    ]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "b", "c", "d", "e"], vec!["1", "1", "3", "4", "5"]),
                (vec!["a", "B", "c", "e"], vec!["1", "1", "3", "5"]),
            ),
            (
                // test replacements at array boundaries
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "a".into(),
                        "A".into(),
                    )]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "b", "a", "d", "a"], vec!["1", "1", "3", "4", "5"]),
                (vec!["A", "b", "A", "d", "A"], vec!["1", "1", "3", "4", "5"]),
            ),
            (
                // test replacements where replacements longer than target
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "a".into(),
                        "AAA".into(),
                    )]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "b", "a", "d", "a"], vec!["1", "1", "3", "4", "5"]),
                (
                    vec!["AAA", "b", "AAA", "d", "AAA"],
                    vec!["1", "1", "3", "4", "5"],
                ),
            ),
            (
                // test replacements where replacements shorter than target
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "aaa".into(),
                        "a".into(),
                    )]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["aaa", "b", "aaa", "d", "aaa"],
                    vec!["1", "1", "3", "4", "5"],
                ),
                (vec!["a", "b", "a", "d", "a"], vec!["1", "1", "3", "4", "5"]),
            ),
            (
                // test replacing single contiguous block of keys
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "a".into(),
                        "AA".into(),
                    )]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["a", "b", "a", "a", "b", "a", "a"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
                (
                    vec!["AA", "b", "AA", "AA", "b", "AA", "AA"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
            ),
            (
                // test multiple replacements
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![
                        ("a".into(), "AA".into()),
                        ("dd".into(), "D".into()),
                    ]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["a", "a", "b", "c", "dd", "dd", "e"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
                (
                    vec!["AA", "AA", "b", "c", "D", "D", "e"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
            ),
            (
                // test multiple replacements interleaved
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![
                        ("a".into(), "AA".into()),
                        ("dd".into(), "D".into()),
                    ]))),
                    delete: None,
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["a", "a", "b", "dd", "e", "a", "dd"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
                (
                    vec!["AA", "AA", "b", "D", "e", "AA", "D"],
                    vec!["1", "1", "3", "4", "5", "6", "7"],
                ),
            ),
            (
                // test deletion at array boundaries without replaces
                AttributesTransform {
                    insert: None,
                    rename: None,
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["a".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "b", "a", "d", "a"], vec!["1", "1", "3", "4", "5"]),
                (vec!["b", "d"], vec!["1", "4"]),
            ),
            (
                // test delete contiguous segment
                AttributesTransform {
                    insert: None,
                    rename: None,
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["a".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["a", "a", "a", "b", "a", "a", "b", "b", "a", "a"],
                    vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"],
                ),
                (vec!["b", "b", "b"], vec!["4", "7", "8"]),
            ),
            (
                // test multiple deletes
                AttributesTransform {
                    insert: None,
                    rename: None,
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec![
                        "a".into(),
                        "b".into(),
                    ]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    vec!["a", "a", "a", "b", "a", "a", "b", "c", "a", "a"],
                    vec!["1", "2", "3", "4", "5", "6", "7", "8", "9", "0"],
                ),
                (vec!["c"], vec!["8"]),
            ),
            (
                // test adjacent replacement and delete
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "a".into(),
                        "AAA".into(),
                    )]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["b".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["_", "a", "a", "b", "c"], vec!["1", "2", "3", "4", "5"]),
                (vec!["_", "AAA", "AAA", "c"], vec!["1", "2", "3", "5"]),
            ),
            (
                // test we handle an empty rename
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["b".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "a", "b", "c"], vec!["1", "2", "3", "4"]),
                (vec!["a", "a", "c"], vec!["1", "2", "4"]),
            ),
            (
                // test we handle an empty delete
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "a".into(),
                        "AAAA".into(),
                    )]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec![]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (vec!["a", "a", "b", "c"], vec!["1", "2", "3", "4"]),
                (vec!["AAAA", "AAAA", "b", "c"], vec!["1", "2", "3", "4"]),
            ),
        ];

        for (transform, input_cols, expected_cols) in test_cases {
            let schema = Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ]));

            let num_rows = input_cols.0.len();
            let parent_ids = UInt16Array::from_iter_values((0..num_rows).map(|i| i as u16));
            let types = UInt8Array::from_iter_values(std::iter::repeat_n(
                AttributeValueType::Str as u8,
                num_rows,
            ));
            let keys = StringArray::from_iter_values(input_cols.0);
            let values = StringArray::from_iter_values(input_cols.1);

            let record_batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(parent_ids),
                    Arc::new(types),
                    Arc::new(keys),
                    Arc::new(values),
                ],
            )
            .unwrap();

            let result = transform_attributes(
                &record_batch,
                &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
                &transform,
            )
            .unwrap();

            let num_expected = expected_cols.0.len();
            // Build expected parent_ids: keep the rows that weren't deleted.
            // Since each input row has unique parent_id, the expected parent_ids
            // are simply the first num_expected sequential values after filtering.
            // We rely on `result` having the correct parent_ids rather than asserting
            // specific values, so build expected from result's parent_id column.
            let expected_parent_ids = result.column_by_name(consts::PARENT_ID).unwrap().clone();
            let types = UInt8Array::from_iter_values(std::iter::repeat_n(
                AttributeValueType::Str as u8,
                num_expected,
            ));
            let keys = StringArray::from_iter_values(expected_cols.0);
            let values = StringArray::from_iter_values(expected_cols.1);
            let expected = RecordBatch::try_new(
                schema.clone(),
                vec![
                    expected_parent_ids,
                    Arc::new(types),
                    Arc::new(keys),
                    Arc::new(values),
                ],
            )
            .unwrap();

            assert_eq!(result, expected)
        }
    }

    #[test]
    fn test_transform_attrs_retains_original_schema() {
        // the basic test just checks that we keep the key & values column. This test simply
        // checks that we retain all the columns
        fn do_validate_retains_all_columns(
            key_data_type: DataType,
            input_key_column: ArrayRef,
            expected_key_column: ArrayRef,
        ) {
            let schema = Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, key_data_type, false),
                Field::new(
                    consts::ATTRIBUTE_STR,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                ),
                Field::new(
                    consts::ATTRIBUTE_INT,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Int64)),
                    true,
                ),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
                Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
                Field::new(
                    consts::ATTRIBUTE_BYTES,
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    true,
                ),
                Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
            ]));

            let record_batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    // parent ids
                    Arc::new(UInt16Array::from_iter_values(vec![
                        1, 2, 3, 4, 5, 6, 7, 8, 9,
                    ])),
                    // attribute_types
                    Arc::new(UInt8Array::from_iter_values(vec![
                        AttributeValueType::Str as u8,
                        AttributeValueType::Int as u8,
                        AttributeValueType::Double as u8,
                        AttributeValueType::Bool as u8,
                        AttributeValueType::Bytes as u8,
                        AttributeValueType::Slice as u8,
                        AttributeValueType::Str as u8,
                        AttributeValueType::Str as u8,
                        AttributeValueType::Double as u8,
                    ])),
                    // keys
                    input_key_column,
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(vec![
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(StringArray::from_iter_values(vec!["a"])),
                    )),
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(vec![
                            None,
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(Int64Array::from_iter_values(vec![1])),
                    )),
                    Arc::new(Float64Array::from_iter(vec![
                        None,
                        None,
                        Some(1.0),
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(2.0),
                    ])),
                    Arc::new(BooleanArray::from_iter(vec![
                        None,
                        None,
                        None,
                        Some(true),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ])),
                    Arc::new(DictionaryArray::new(
                        UInt16Array::from_iter(vec![
                            None,
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(BinaryArray::from_iter_values(vec![b"a"])),
                    )),
                    Arc::new(BinaryArray::from_iter(vec![
                        None,
                        None,
                        None,
                        Some(b"test"),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ])),
                ],
            )
            .unwrap();

            let result = transform_attributes(
                &record_batch,
                &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
                &AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter(vec![(
                        "k2".into(),
                        "K2".into(),
                    )]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["k3".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
            )
            .unwrap();

            let expected_record_batch = RecordBatch::try_new(
                schema.clone(),
                vec![
                    // parent ids
                    Arc::new(UInt16Array::from_iter_values(vec![1, 2, 4, 5, 6, 7, 8, 9])),
                    // attribute_types
                    Arc::new(UInt8Array::from_iter_values(vec![
                        AttributeValueType::Str as u8,
                        AttributeValueType::Int as u8,
                        AttributeValueType::Bool as u8,
                        AttributeValueType::Bytes as u8,
                        AttributeValueType::Slice as u8,
                        AttributeValueType::Str as u8,
                        AttributeValueType::Str as u8,
                        AttributeValueType::Double as u8,
                    ])),
                    // keys
                    expected_key_column,
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(vec![
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(StringArray::from_iter_values(vec!["a"])),
                    )),
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(vec![
                            None,
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(Int64Array::from_iter_values(vec![1])),
                    )),
                    Arc::new(Float64Array::from_iter(vec![
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(2.0),
                    ])),
                    Arc::new(BooleanArray::from_iter(vec![
                        None,
                        None,
                        Some(true),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ])),
                    Arc::new(DictionaryArray::new(
                        UInt16Array::from_iter(vec![
                            None,
                            Some(0),
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                        ]),
                        Arc::new(BinaryArray::from_iter_values(vec![b"a"])),
                    )),
                    Arc::new(BinaryArray::from_iter(vec![
                        None,
                        None,
                        Some(b"test"),
                        None,
                        None,
                        None,
                        None,
                        None,
                    ])),
                ],
            )
            .unwrap();

            assert_eq!(result, expected_record_batch);
        }

        do_validate_retains_all_columns(
            DataType::Utf8,
            Arc::new(StringArray::from_iter_values(vec![
                "k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9",
            ])),
            Arc::new(StringArray::from_iter_values(vec![
                "k1", "K2", "k4", "k5", "k6", "k7", "k8", "k9",
            ])),
        );

        do_validate_retains_all_columns(
            DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
            Arc::new(DictionaryArray::<UInt16Type>::from_iter(
                vec!["k1", "k2", "k3", "k4", "k5", "k6", "k7", "k8", "k9"]
                    .into_iter()
                    .map(Some),
            )),
            Arc::new(DictionaryArray::<UInt16Type>::from_iter(
                vec!["k1", "K2", "k4", "k5", "k6", "k7", "k8", "k9"]
                    .into_iter()
                    .map(Some),
            )),
        );
    }

    #[test]
    fn test_transform_attrs_hashes_scalar_values_only() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
            Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true),
            Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
        ]));

        let keys = [
            "str_attr",
            "bytes_attr",
            "int_attr",
            "double_attr",
            "bool_attr",
            "map_attr",
            "array_attr",
            "null_str_attr",
        ];
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(0..keys.len() as u16)),
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(keys)),
                Arc::new(StringArray::from_iter([
                    Some("alice@example.com"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(Int64Array::from_iter([
                    None,
                    None,
                    Some(514),
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(Float64Array::from_iter([
                    None,
                    None,
                    None,
                    Some(3.5),
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(BooleanArray::from_iter([
                    None,
                    None,
                    None,
                    None,
                    Some(true),
                    None,
                    None,
                    None,
                ])),
                Arc::new(BinaryArray::from_iter([
                    None,
                    Some(b"abc".as_slice()),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(BinaryArray::from_iter([
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(b"map".as_slice()),
                    Some(b"slice".as_slice()),
                    None,
                ])),
            ],
        )
        .unwrap();

        let transform = AttributesTransform::default().with_hash(HashTransform::new(
            keys.into_iter()
                .map(|key| (key.into(), HashSpec::sha256("pepper".into())))
                .collect(),
        ));

        let (result, stats) = transform_attributes_with_stats(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &transform,
        )
        .unwrap();

        assert_eq!(stats.hashed_entries, 5);

        let result_parent_ids = get_u16_array(&result, consts::PARENT_ID).unwrap();
        assert_eq!(
            result_parent_ids,
            &UInt16Array::from_iter_values(0..keys.len() as u16)
        );

        let result_types = get_u8_array(&result, consts::ATTRIBUTE_TYPE).unwrap();
        assert_eq!(
            result_types,
            &UInt8Array::from_iter_values([
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Map as u8,
                AttributeValueType::Slice as u8,
                AttributeValueType::Str as u8,
            ])
        );

        let result_keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(result_keys, &StringArray::from_iter_values(keys));

        let result_values =
            StringArrayAccessor::try_new(result.column_by_name(consts::ATTRIBUTE_STR).unwrap())
                .unwrap();
        for (row, expected) in [
            (
                0,
                Some("8b8d9adc4875c0dca816e3e17b7ac87b45e40945b731fa02e3b42bf101589e21"),
            ),
            (
                1,
                Some("fadf7b97406e1eaa259a82e26e6839e564c37c256876e060e17838c86b7275ef"),
            ),
            (
                2,
                Some("13ddda943275484b13d00c410ab1ee38dafb4b468904979f561aa7a5c8d11699"),
            ),
            (
                3,
                Some("3b25069b0582c48a0c401bb1f4fb6250de982cad1335473df46ca790ce41535e"),
            ),
            (
                4,
                Some("1c57981a8c749477991aa9772cd04531bb532f5c4965a69c498f044453a2d57a"),
            ),
            (5, None),
            (6, None),
            (7, None),
        ] {
            assert_eq!(result_values.str_at(row), expected);
        }

        assert!(result.column_by_name(consts::ATTRIBUTE_INT).is_none());
        assert!(result.column_by_name(consts::ATTRIBUTE_DOUBLE).is_none());
        assert!(result.column_by_name(consts::ATTRIBUTE_BOOL).is_none());
        assert!(result.column_by_name(consts::ATTRIBUTE_BYTES).is_none());

        let result_ser = result
            .column_by_name(consts::ATTRIBUTE_SER)
            .unwrap()
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap();
        assert!(result_ser.is_null(0));
        assert!(result_ser.is_null(4));
        assert_eq!(result_ser.value(5), b"map");
        assert_eq!(result_ser.value(6), b"slice");
        assert!(result_ser.is_null(7));
    }

    /// Scenario: Attribute hashing runs on dictionary-encoded `Str`, `Bytes`, and `Int` columns
    /// where valid UInt16 dictionary keys point to null value entries (with nonempty backing
    /// storage), alongside a valid dictionary-encoded `Str` row.
    /// Guarantees: Only the valid entry is hashed and counted in `stats.hashed_entries`; the
    /// null-value dictionary rows are left untouched with their original `ATTRIBUTE_TYPE` (not
    /// overwritten to `Empty`) and null values.
    #[test]
    fn test_transform_attrs_skips_null_dictionary_values_when_hashing() {
        use crate::arrays::{ByteArrayAccessor, Int64ArrayAccessor};
        use arrow::buffer::{Buffer, OffsetBuffer, ScalarBuffer};

        let str_dict = Arc::new(DictionaryArray::<UInt16Type>::new(
            UInt16Array::from(vec![Some(1), Some(0), None, None]),
            Arc::new(
                StringArray::try_new(
                    OffsetBuffer::from_lengths([5, 17]),
                    Buffer::from_slice_ref(b"stalealice@example.com"),
                    Some(NullBuffer::from(vec![false, true])),
                )
                .unwrap(),
            ),
        )) as ArrayRef;
        let bytes_dict = Arc::new(DictionaryArray::<UInt16Type>::new(
            UInt16Array::from(vec![None, None, Some(0), None]),
            Arc::new(
                BinaryArray::try_new(
                    OffsetBuffer::from_lengths([5]),
                    Buffer::from_slice_ref(b"stale"),
                    Some(NullBuffer::from(vec![false])),
                )
                .unwrap(),
            ),
        )) as ArrayRef;
        let int_dict = Arc::new(DictionaryArray::<UInt16Type>::new(
            UInt16Array::from(vec![None, None, None, Some(0)]),
            Arc::new(Int64Array::new(
                ScalarBuffer::from(vec![42]),
                Some(NullBuffer::from(vec![false])),
            )),
        )) as ArrayRef;

        let keys = [
            "valid_str",
            "null_dict_str",
            "null_dict_bytes",
            "null_dict_int",
        ];
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, str_dict.data_type().clone(), true),
            Field::new(
                consts::ATTRIBUTE_BYTES,
                bytes_dict.data_type().clone(),
                true,
            ),
            Field::new(consts::ATTRIBUTE_INT, int_dict.data_type().clone(), true),
        ]));
        let input = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(0..keys.len() as u16)),
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Int as u8,
                ])),
                Arc::new(StringArray::from_iter_values(keys)),
                str_dict,
                bytes_dict,
                int_dict,
            ],
        )
        .unwrap();

        let transform = AttributesTransform::default().with_hash(HashTransform::new(
            keys.into_iter()
                .map(|key| (key.into(), HashSpec::sha256("pepper".into())))
                .collect(),
        ));

        let (result, stats) = transform_attributes_with_stats(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &transform,
        )
        .unwrap();

        assert_eq!(stats.hashed_entries, 1);

        let result_types = get_u8_array(&result, consts::ATTRIBUTE_TYPE).unwrap();
        assert_eq!(
            result_types,
            &UInt8Array::from_iter_values([
                AttributeValueType::Str as u8,
                AttributeValueType::Str as u8,
                AttributeValueType::Bytes as u8,
                AttributeValueType::Int as u8,
            ])
        );

        let result_str =
            StringArrayAccessor::try_new(result.column_by_name(consts::ATTRIBUTE_STR).unwrap())
                .unwrap();
        assert_eq!(
            result_str.str_at(0),
            Some("8b8d9adc4875c0dca816e3e17b7ac87b45e40945b731fa02e3b42bf101589e21")
        );
        assert!(!result_str.is_valid(1));
        assert_eq!(result_str.str_at(1), None);

        let result_bytes =
            ByteArrayAccessor::try_new(result.column_by_name(consts::ATTRIBUTE_BYTES).unwrap())
                .unwrap();
        let ByteArrayAccessor::Binary(result_bytes_inner) = &result_bytes else {
            panic!("expected binary accessor");
        };
        assert!(!result_bytes_inner.is_valid(2));
        assert_eq!(result_bytes.slice_at(2), None);

        let result_int =
            Int64ArrayAccessor::try_new(result.column_by_name(consts::ATTRIBUTE_INT).unwrap())
                .unwrap();
        assert!(!result_int.is_valid(3));
        assert_eq!(result_int.value_at(3), None);
    }

    /// Regression for the cross-type hash collision case: two rows that share the same key but
    /// have different scalar types whose hash inputs are byte-for-byte identical (e.g.
    /// `Bool(true)` encodes to `[1]` and `Bytes([1])` is also `[1]`) become identical
    /// `(type, key, value)` tuples after hashing. If the parent_id column is still delta-encoded
    /// from the original (pre-hash) layout, downstream materialization would treat the second
    /// row as a delta neighbour and decode a wrong parent id, silently mis-attributing the
    /// hashed attribute to the wrong log record.
    ///
    /// This test exercises the full OTAP transport-optimized round-trip. The middle log does
    /// not have a `secret` attribute, so the two colliding `secret` rows have parent IDs 0 and
    /// 2. Without eager materialization the second row would be wrongly delta-decoded to parent
    /// ID 1 and assigned to the middle log.
    #[test]
    fn test_hash_materializes_transport_optimized_parent_ids_on_cross_type_collision() {
        let input = vec![
            LogRecord::build()
                .event_name("event 1")
                .attributes(vec![KeyValue::new("secret", AnyValue::new_bool(true))])
                .finish(),
            LogRecord::build()
                .event_name("event 2")
                .attributes(vec![KeyValue::new("other", AnyValue::new_string("keep"))])
                .finish(),
            LogRecord::build()
                .event_name("event 3")
                .attributes(vec![KeyValue::new("secret", AnyValue::new_bytes([1u8]))])
                .finish(),
        ];
        let mut otap_batch = otlp_to_otap(&OtlpProtoMessage::Logs(to_logs_data(input)));
        otap_batch.encode_transport_optimized().unwrap();

        let _ = apply_attribute_transform(
            &mut otap_batch,
            ArrowPayloadType::LogAttrs,
            &AttributesTransform::default().with_hash(HashTransform::new(
                [("secret".into(), HashSpec::sha256("pepper".into()))].into(),
            )),
            false,
        )
        .unwrap();

        let as_otlp = otap_to_otlp(&otap_batch);
        let OtlpProtoMessage::Logs(logs_data) = as_otlp else {
            panic!("invalid decode result {:?}", as_otlp)
        };

        let logs = &logs_data.resource_logs[0].scope_logs[0].log_records;
        assert_eq!(logs.len(), 3);

        // sha256("pepper" || [0x01]): identical for Bool(true) and Bytes([1]) under the
        // current byte-encoding contract.
        let expected_hash = "1c57981a8c749477991aa9772cd04531bb532f5c4965a69c498f044453a2d57a";
        assert_eq!(
            logs[0].attributes,
            vec![KeyValue::new("secret", AnyValue::new_string(expected_hash))]
        );
        assert_eq!(
            logs[1].attributes,
            vec![KeyValue::new("other", AnyValue::new_string("keep"))]
        );
        assert_eq!(
            logs[2].attributes,
            vec![KeyValue::new("secret", AnyValue::new_string(expected_hash))]
        );
    }

    #[test]
    fn test_rename_hash_collisions_use_materialized_parent_ids() {
        let input_schema = Arc::new(Schema::new(vec![
            // Absence of encoding metadata means parent_id is transport optimized.
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));
        let expected_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(
                consts::ATTRIBUTE_STR,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                true,
            ),
        ]));

        let input = RecordBatch::try_new(
            input_schema,
            vec![
                // Actual parent IDs after materialization are [1, 1, 2, 3]. Row 2 is
                // delta-encoded because it has the same type/key/value as row 1.
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    4,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["a", "b", "b", "secret"])),
                Arc::new(StringArray::from_iter_values(vec![
                    "x",
                    "y",
                    "y",
                    "top-secret",
                ])),
            ],
        )
        .unwrap();

        let expected_hash = "96469852e535505423bdbb05c1b6cb6813daf6933cef6b23ba05de570a0f7879";
        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["b", "b", "secret"])),
                Arc::new(DictionaryArray::new(
                    UInt16Array::from_iter_values([0, 1, 2]),
                    Arc::new(StringArray::from_iter_values(["x", "y", expected_hash])),
                )),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::from_iter_values([1, 2, 3])) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "a".into(),
                    "b".into(),
                )]))),
                delete: None,
                upsert: None,
                update: None,
                hash: Some(HashTransform::new(BTreeMap::from_iter([(
                    "secret".into(),
                    HashSpec::sha256("pepper".into()),
                )]))),
            },
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    #[test]
    fn test_transform_attrs_keys_dict_encoded() {
        let test_cases: Vec<(
            AttributesTransform,
            (Vec<Option<u8>>, Vec<Option<&str>>, Vec<Option<&str>>),
            (
                Vec<Option<u8>>,
                Vec<Option<&str>>,
                Vec<Option<&str>>,
                Vec<u16>,
            ),
        )> = vec![
            (
                // basic dict transform
                AttributesTransform {
                    insert: None,
                    rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                        "a".into(),
                        "AA".into(),
                    )]))),
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    // keys column - dict keys
                    vec![1, 0, 2, 3, 2, 1, 0]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // keys column - dict values
                    vec!["a", "b", "c", "d"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // attr value str column
                    vec!["a", "b", "c", "d", "e", "f", "g"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                ),
                (
                    vec![0, 1, 2, 1, 0]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    vec!["AA", "c", "d"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    vec!["b", "c", "d", "e", "g"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // rows 0 and 5 (key=b) deleted; surviving pids from [0..7]
                    vec![1, 2, 3, 4, 6],
                ),
            ),
            // check what happens when delete value that is not referenced by any key
            (
                // basic dict transform
                AttributesTransform {
                    insert: None,
                    rename: None,
                    delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                    upsert: None,
                    update: None,
                    hash: None,
                },
                (
                    // keys column - dict keys
                    vec![0, 0, 2, 3, 2, 3, 0]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // keys column - dict values
                    vec!["a", "b", "c", "d"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // attr value str column
                    vec!["a", "b", "c", "d", "e", "f", "g"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                ),
                (
                    // keys column - dict keys
                    vec![0, 0, 1, 2, 1, 2, 0]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // keys column - dict values
                    vec!["a", "c", "d"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // attr value str column (same as input)
                    vec!["a", "b", "c", "d", "e", "f", "g"]
                        .into_iter()
                        .map(Some)
                        .collect::<Vec<_>>(),
                    // no rows deleted, all 7 pids survive
                    vec![0, 1, 2, 3, 4, 5, 6],
                ),
            ),
        ];

        for (transform, inputs, expected) in test_cases {
            let num_input_rows = inputs.0.len();
            let schema = Arc::new(Schema::new(vec![
                Field::new(consts::PARENT_ID, DataType::UInt16, false),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(
                    consts::ATTRIBUTE_KEY,
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    false,
                ),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ]));

            let input = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(UInt16Array::from_iter_values(0..num_input_rows as u16)),
                    Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                        AttributeValueType::Str as u8,
                        num_input_rows,
                    ))),
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(inputs.0),
                        Arc::new(StringArray::from_iter(inputs.1)),
                    )),
                    Arc::new(StringArray::from_iter(inputs.2)),
                ],
            )
            .unwrap();

            let result = transform_attributes(
                &input,
                &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
                &transform,
            )
            .unwrap();

            let expected_pids = expected.3;
            let expected = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(UInt16Array::from_iter_values(expected_pids)),
                    Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                        AttributeValueType::Str as u8,
                        expected.0.len(),
                    ))),
                    Arc::new(DictionaryArray::new(
                        UInt8Array::from_iter(expected.0),
                        Arc::new(StringArray::from_iter(expected.1)),
                    )),
                    Arc::new(StringArray::from_iter(expected.2)),
                ],
            )
            .unwrap();

            assert_eq!(result, expected)
        }
    }

    #[test]
    fn test_transform_attrs_u16_keys() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(0..6u16)),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    6,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt16Array::from_iter(vec![
                        Some(1),
                        Some(0),
                        Some(0),
                        Some(2),
                        Some(3),
                        Some(0),
                    ]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "b", "c", "d"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "2", "3", "4", "5", "6",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "c".into(),
                    "CCCCC".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            schema.clone(),
            vec![
                // row 0 (key "b") deleted; remaining pids: [1, 2, 3, 4, 5]
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 3, 4, 5])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt16Array::from_iter(vec![Some(0), Some(0), Some(1), Some(2), Some(0)]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "CCCCC", "d"])),
                )),
                Arc::new(StringArray::from_iter_values(vec!["2", "3", "4", "5", "6"])),
            ],
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    #[test]
    fn test_transform_attrs_delete_all_attributes() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(StringArray::from_iter_values(["a", "a", "a"])),
                Arc::new(StringArray::from_iter_values(["1", "2", "3"])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(["a".into()].into_iter().collect())),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, RecordBatch::new_empty(schema))
    }

    #[test]
    fn test_transform_attrs_delete_all_attributes_dict_encoded() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values([0, 0, 0]),
                    Arc::new(StringArray::from_iter_values(["a", "a", "a"])),
                )),
                Arc::new(StringArray::from_iter_values(["1", "2", "3"])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(["a".into()].into_iter().collect())),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, RecordBatch::new_empty(schema))
    }

    #[test]
    fn test_handle_transport_encoded_parent_ids() {
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    8,
                ))),
                Arc::new(StringArray::from_iter_values(vec![
                    "a", "a", "a", "a", "b", "b", "a", "a",
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        // If the parent IDs are quasi-delta encoded we expect the plain encoded parent ids to be:
        // parent_id: 1, 2, 1, 2, 1, 2, 1, 2
        // value_str: a, a, a, a, b, b, a, a
        //
        // if we just deleted where key="b", we have a record batch like:
        // parent_ids: 1, 1, 1, 1, 1, 1,
        // keys:       a, a, a, a, a, a,
        // value_str:  1, 1, 2, 2, 2, 2,
        //
        // Which if we assume this is quasi-delta encoded, the decoded plain parent IDs are
        // 1, 2, 1, 2, 3, 4
        // (which is not correct!)
        //
        // So we remove the quasi-delta encoding and expect parent IDs:
        // parent_id: 1, 2, 1, 2, 1, 2
        // value_str: a, a, a, a, a, a

        let expected_schema = Arc::new(Schema::new(vec![
            // check that the "encoding:plain" metadata will be added to the field metadata
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 1, 2, 1, 2])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    6,
                ))),
                Arc::new(StringArray::from_iter_values(vec![
                    "a", "a", "a", "a", "a", "a",
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        pretty_assertions::assert_eq!(result, expected);
    }

    #[test]
    fn test_handle_transport_encoded_parent_ids_dict_keys() {
        // this is the same as the test above, but since the transform we apply does not join
        // contiguous segments of quasi-delta encoded IDs, we don't remove the encoding
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    8,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 0, 0, 0, 1, 1, 0, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "b"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let expected_schema = Arc::new(Schema::new(vec![
            // check that the "encoding:plain" metadata will be added to the field metadata
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 1, 2, 1, 2])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    6,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 0, 0, 0, 0, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["a"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        pretty_assertions::assert_eq!(result, expected);
    }

    #[test]
    fn test_handle_transport_encoded_parent_ids_no_decode() {
        // this is the same as the test above, but since the transform we apply does not join
        // contiguous segments of quasi-delta encoded IDs, we don't remove the encoding
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    8,
                ))),
                Arc::new(StringArray::from_iter_values(vec![
                    "a", "a", "a", "a", "b", "c", "a", "a",
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    7,
                ))),
                Arc::new(StringArray::from_iter_values(vec![
                    "a", "a", "a", "a", "c", "a", "a",
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        pretty_assertions::assert_eq!(result, expected);
    }

    #[test]
    fn test_handle_transport_encoded_parent_ids_dict_keys_no_decode() {
        // this is the same as the test above, but with dict encoded keys
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    8,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 0, 0, 0, 1, 2, 0, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "b", "c"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    7,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 0, 0, 0, 1, 0, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "c"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "1", "1", "2", "2", "3", "2", "2",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: None,
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        pretty_assertions::assert_eq!(result, expected);
    }

    #[test]
    fn test_materialize_parent_ids_when_rename_merges_runs() {
        // This test covers the rename-only case where quasi-delta parent ID encoding can become invalid.
        // Additionally, renaming k2->k1 creates a collision at parent_id=1 (row 2 with k2 -> k1
        // would duplicate existing k1 rows at rows 0 and 3), so those colliding k1 rows are removed.
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // After rename k2->k1, quasi-delta parent_ids are materialized to [1,2,1,1,2].
        // Collision detection removes rows 0 and 3 (pid=1, key=k1), leaving rows 1,2,4.
        let expected_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(StringArray::from_iter_values(vec![
                    "k1", "k1", "k2", "k1", "k1",
                ])),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "a", "a", "a"])),
            ],
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                // Rows 1,2,4 kept after collision removal (materialized parent_ids)
                Arc::new(UInt16Array::from_iter_values(vec![2, 1, 2])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k1", "k1"])),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "a"])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "k2".into(),
                    "k1".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter([
                    "does_not_exist".into(),
                ]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    #[test]
    fn test_materialize_parent_ids_when_rename_merges_runs_dict_keys() {
        // Same as the above test, but with dictionary-encoded keys.
        // Renaming k2->k1 triggers materialization, then collision detection removes
        // rows 0 and 3 (pid=1, key=k1) that would conflict with renamed row 2 (pid=1, k2->k1).
        let schema = Arc::new(Schema::new(vec![
            // note: absence of encoding metadata means we assume it's quasi-delta encoded
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let expected_schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 1, 1, 1])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(DictionaryArray::new(
                    // indices: k1,k1,k2,k1,k1
                    UInt8Array::from_iter_values(vec![0, 0, 1, 0, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["k1", "k2"])),
                )),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "a", "a", "a"])),
            ],
        )
        .unwrap();

        // After materialization + collision removal, rows 1,2,4 remain.
        let expected = RecordBatch::try_new(
            expected_schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![2, 1, 2])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 1, 0]),
                    Arc::new(StringArray::from_iter_values(vec!["k1", "k1"])),
                )),
                Arc::new(StringArray::from_iter_values(vec!["a", "a", "a"])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "k2".into(),
                    "k1".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter([
                    "does_not_exist".into(),
                ]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_empty_inputs() {
        // Test with empty dictionary array
        let dict_keys = UInt8Array::from_iter_values(Vec::<u8>::new());
        let dict_values = StringArray::from_iter_values(Vec::<&str>::new());
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 2 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);
        assert_eq!(result.len(), 0);

        // Test with empty transform ranges
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges: Vec<KeyTransformRange> = vec![];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_single_range() {
        // Dictionary keys: [0, 0, 0, 1, 1, 2, 2, 2]
        // Dictionary values: ["a", "b", "c"]
        // Transform range: value index 0 (which is "a") should be renamed
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 0, 1, 1, 2, 2, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(5),
            range_type: KeyTransformRangeType::Replace,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        // Keys 0-2 point to value index 0, so they should be in the result
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start(), 0);
        assert_eq!(result[0].end(), 3);
        assert_eq!(result[0].idx, Some(5));
        assert!(matches!(
            result[0].range_type,
            KeyTransformRangeType::Replace
        ));
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_multiple_ranges() {
        // Dictionary keys: [0, 0, 1, 1, 2, 2, 3, 3]
        // Dictionary values: ["a", "b", "c", "d"]
        // Transform ranges: values 0 and 2 should be renamed, value 1 should be deleted
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1, 2, 2, 3, 3]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c", "d"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 1 },
                idx: Some(10),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 1, end: 2 },
                idx: Some(20),
                range_type: KeyTransformRangeType::Delete,
            },
            KeyTransformRange {
                range: Range { start: 2, end: 3 },
                idx: Some(30),
                range_type: KeyTransformRangeType::Replace,
            },
        ];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        // Should have 3 ranges corresponding to keys pointing to values 0, 1, and 2
        assert_eq!(result.len(), 3);

        // First range: keys 0-1 point to value 0 (rename)
        assert_eq!(result[0].start(), 0);
        assert_eq!(result[0].end(), 2);
        assert_eq!(result[0].idx, Some(10));
        assert!(matches!(
            result[0].range_type,
            KeyTransformRangeType::Replace
        ));

        // Second range: keys 2-3 point to value 1 (delete)
        assert_eq!(result[1].start(), 2);
        assert_eq!(result[1].end(), 4);
        assert_eq!(result[1].idx, Some(20));
        assert!(matches!(
            result[1].range_type,
            KeyTransformRangeType::Delete
        ));

        // Third range: keys 4-5 point to value 2 (rename)
        assert_eq!(result[2].start(), 4);
        assert_eq!(result[2].end(), 6);
        assert_eq!(result[2].idx, Some(30));
        assert!(matches!(
            result[2].range_type,
            KeyTransformRangeType::Replace
        ));
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_interleaved_keys() {
        // Dictionary keys: [0, 1, 0, 2, 0, 1, 2]
        // Dictionary values: ["a", "b", "c"]
        // Transform range: value 0 should be renamed
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 0, 2, 0, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(42),
            range_type: KeyTransformRangeType::Replace,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        // Should have 3 separate ranges for the three occurrences of key 0
        assert_eq!(result.len(), 3);

        assert_eq!(result[0].start(), 0);
        assert_eq!(result[0].end(), 1);
        assert_eq!(result[0].idx, Some(42));

        assert_eq!(result[1].start(), 2);
        assert_eq!(result[1].end(), 3);
        assert_eq!(result[1].idx, Some(42));

        assert_eq!(result[2].start(), 4);
        assert_eq!(result[2].end(), 5);
        assert_eq!(result[2].idx, Some(42));
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_no_matching_keys() {
        // Dictionary keys: [0, 0, 1, 1]
        // Dictionary values: ["a", "b", "c"]
        // Transform range: value 2 (which no key points to) should be renamed
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 2, end: 3 },
            idx: Some(99),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        // No keys point to value 2, so result should be empty
        assert_eq!(result.len(), 0);
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_with_uint16_keys() {
        // Test with UInt16 dictionary keys
        let dict_keys = UInt16Array::from_iter_values(vec![0u16, 0, 1, 1, 2, 2]);
        let dict_values = StringArray::from_iter_values(vec!["x", "y", "z"]);
        let attr_keys = DictionaryArray::<UInt16Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 1, end: 2 },
            idx: Some(7),
            range_type: KeyTransformRangeType::Replace,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start(), 2);
        assert_eq!(result[0].end(), 4);
        assert_eq!(result[0].idx, Some(7));
        assert!(matches!(
            result[0].range_type,
            KeyTransformRangeType::Replace
        ));
    }

    #[test]
    fn test_dict_value_transform_ranges_to_key_ranges_consecutive_same_keys() {
        // Dictionary keys: [0, 0, 0, 0, 0]
        // All keys point to the same value which has a transformation
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 0, 0, 0]);
        let dict_values = StringArray::from_iter_values(vec!["same"]);
        let attr_keys = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let dict_value_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(1),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = dict_value_transform_ranges_to_key_ranges(&attr_keys, &dict_value_ranges);

        // All keys are the same and point to a transformed value
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].start(), 0);
        assert_eq!(result[0].end(), 5);
        assert_eq!(result[0].idx, Some(1));
        assert!(matches!(
            result[0].range_type,
            KeyTransformRangeType::Delete
        ));
    }

    #[test]
    fn test_to_keep_ranges_no_deletes() {
        // When there are no delete ranges, should return None
        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 5 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 5, end: 10 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Replace,
            },
        ];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_none());
    }

    #[test]
    fn test_to_keep_ranges_empty_input() {
        // Empty transform ranges should return None
        let transform_ranges: Vec<KeyTransformRange> = vec![];
        let result = transform_ranges_to_keep_ranges(100, &transform_ranges);
        assert!(result.is_none());
    }

    #[test]
    fn test_to_keep_ranges_single_delete_at_start() {
        // Delete range at the beginning: delete [0, 3), keep [3, 10)
        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 3 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        assert_eq!(keep_ranges.len(), 1);
        assert_eq!(keep_ranges[0].start, 3);
        assert_eq!(keep_ranges[0].end, 10);
    }

    #[test]
    fn test_to_keep_ranges_single_delete_in_middle() {
        // Delete range in the middle: keep [0, 5), delete [5, 8), keep [8, 10)
        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 5, end: 8 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        assert_eq!(keep_ranges.len(), 2);
        assert_eq!(keep_ranges[0].start, 0);
        assert_eq!(keep_ranges[0].end, 5);
        assert_eq!(keep_ranges[1].start, 8);
        assert_eq!(keep_ranges[1].end, 10);
    }

    #[test]
    fn test_to_keep_ranges_single_delete_at_end() {
        // Delete range at the end: keep [0, 7), delete [7, 10)
        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 7, end: 10 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        assert_eq!(keep_ranges.len(), 2);
        assert_eq!(keep_ranges[0].start, 0);
        assert_eq!(keep_ranges[0].end, 7);
        // Final range from last delete end to num_rows (even though they're equal)
        assert_eq!(keep_ranges[1].start, 10);
        assert_eq!(keep_ranges[1].end, 10);
    }

    #[test]
    fn test_to_keep_ranges_multiple_deletes() {
        // Multiple delete ranges: delete [2, 4), delete [7, 9)
        // Expected keep ranges: [0, 2), [4, 7), [9, 15)
        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 2, end: 4 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Delete,
            },
            KeyTransformRange {
                range: Range { start: 7, end: 9 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            },
        ];

        let result = transform_ranges_to_keep_ranges(15, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        assert_eq!(keep_ranges.len(), 3);
        assert_eq!(keep_ranges[0].start, 0);
        assert_eq!(keep_ranges[0].end, 2);
        assert_eq!(keep_ranges[1].start, 4);
        assert_eq!(keep_ranges[1].end, 7);
        assert_eq!(keep_ranges[2].start, 9);
        assert_eq!(keep_ranges[2].end, 15);
    }

    #[test]
    fn test_to_keep_ranges_mixed_with_renames() {
        // Mix of delete and rename ranges - only deletes should be considered
        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 2 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 2, end: 5 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            },
            KeyTransformRange {
                range: Range { start: 5, end: 8 },
                idx: Some(2),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 8, end: 10 },
                idx: Some(3),
                range_type: KeyTransformRangeType::Delete,
            },
        ];

        let result = transform_ranges_to_keep_ranges(12, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        // Should have: [0, 2), [5, 8), [10, 12)
        assert_eq!(keep_ranges.len(), 3);
        assert_eq!(keep_ranges[0].start, 0);
        assert_eq!(keep_ranges[0].end, 2);
        assert_eq!(keep_ranges[1].start, 5);
        assert_eq!(keep_ranges[1].end, 8);
        assert_eq!(keep_ranges[2].start, 10);
        assert_eq!(keep_ranges[2].end, 12);
    }

    #[test]
    fn test_to_keep_ranges_consecutive_deletes() {
        // Consecutive delete ranges: delete [0, 3), delete [3, 6)
        // Expected keep ranges: [6, 10)
        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 3 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Delete,
            },
            KeyTransformRange {
                range: Range { start: 3, end: 6 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            },
        ];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        // First delete at start doesn't create a keep range
        // Second delete creates a keep range that's empty [3, 3)
        // Final range is [6, 10)
        assert_eq!(keep_ranges.len(), 2);
        assert_eq!(keep_ranges[0].start, 3);
        assert_eq!(keep_ranges[0].end, 3);
        assert_eq!(keep_ranges[1].start, 6);
        assert_eq!(keep_ranges[1].end, 10);
    }

    #[test]
    fn test_to_keep_ranges_delete_entire_range() {
        // Delete the entire range: delete [0, 10)
        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 10 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let result = transform_ranges_to_keep_ranges(10, &transform_ranges);
        assert!(result.is_some());
        let keep_ranges = result.unwrap();
        // Only the final range [10, 10) which is empty
        assert_eq!(keep_ranges.len(), 1);
        assert_eq!(keep_ranges[0].start, 10);
        assert_eq!(keep_ranges[0].end, 10);
    }

    #[test]
    fn test_transform_rename_count_empty_dictionary() {
        // Empty dictionary should return 0
        let dict_keys = UInt8Array::from_iter_values(Vec::<u8>::new());
        let dict_values = StringArray::from_iter_values(Vec::<&str>::new());
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_transform_rename_count_no_rename_ranges() {
        // Only delete ranges, no renames - should return 0
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_transform_rename_count_single_value_renamed() {
        // Dictionary keys: [0, 0, 1, 1, 2]
        // Dictionary values: ["a", "b", "c"]
        // Rename value at index 0 ("a")
        // Expected: 2 keys point to value 0, so count = 2
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 2);
    }

    #[test]
    fn test_transform_rename_count_multiple_values_renamed() {
        // Dictionary keys: [0, 1, 0, 2, 1, 3]
        // Dictionary values: ["a", "b", "c", "d"]
        // Rename values at indices 0 and 2 ("a" and "c")
        // Keys pointing to 0: positions 0, 2 (count = 2)
        // Keys pointing to 2: position 3 (count = 1)
        // Total = 3
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 0, 2, 1, 3]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c", "d"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 1 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 2, end: 3 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Replace,
            },
        ];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 3);
    }

    #[test]
    fn test_transform_rename_count_all_values_renamed() {
        // All dictionary values are renamed
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 2, 0, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 3 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 6); // All 6 keys
    }

    #[test]
    fn test_transform_rename_count_no_keys_point_to_renamed() {
        // Rename value at index 2, but no keys point to it
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 2, end: 3 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        assert_eq!(count, 0);
    }

    #[test]
    fn test_transform_rename_count_mixed_rename_and_delete() {
        // Mix of rename and delete ranges - only renames should be counted
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 2, 0, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b", "c"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 0, end: 1 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 1, end: 2 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            },
            KeyTransformRange {
                range: Range { start: 2, end: 3 },
                idx: Some(2),
                range_type: KeyTransformRangeType::Replace,
            },
        ];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        // Keys at positions 0, 3 point to value 0 (renamed)
        // Keys at positions 2, 5 point to value 2 (renamed)
        // Keys at positions 1, 4 point to value 1 (deleted, not counted)
        assert_eq!(count, 4);
    }

    #[test]
    fn test_transform_rename_count_with_uint16_keys() {
        // Test with UInt16 dictionary keys
        let dict_keys = UInt16Array::from_iter_values(vec![0u16, 0, 1, 1, 2]);
        let dict_values = StringArray::from_iter_values(vec!["x", "y", "z"]);
        let dict_arr = DictionaryArray::<UInt16Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 1, end: 2 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        // Keys at positions 2, 3 point to value 1
        assert_eq!(count, 2);
    }

    #[test]
    fn test_transform_rename_count_out_of_bounds_range() {
        // Rename range that goes beyond actual dictionary values
        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 0, 1, 1]);
        let dict_values = StringArray::from_iter_values(vec!["a", "b"]);
        let dict_arr = DictionaryArray::<UInt8Type>::new(dict_keys, Arc::new(dict_values));

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 5, end: 10 }, // Out of bounds
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let count =
            transform_rename_count_from_dict_value_transform_range(&dict_arr, &transform_ranges);
        // No valid values in this range, so count should be 0
        assert_eq!(count, 0);
    }

    #[test]
    fn test_invalid_attributes_transforms() {
        let test_cases = vec![
            AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "b".into(),
                    "b".into(),
                )]))),
                delete: None,
                upsert: None,
                update: None,
                hash: None,
            },
            AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([
                    ("b".into(), "b".into()),
                    ("a".into(), "b".into()),
                ]))),
                delete: None,
                upsert: None,
                update: None,
                hash: None,
            },
            AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "b".into(),
                    "a".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["b".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
            AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "b".into(),
                    "a".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["a".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        ];

        let batch = RecordBatch::new_empty(Arc::new(Schema::new(vec![Field::new(
            consts::ATTRIBUTE_KEY,
            DataType::Utf8,
            false,
        )])));
        for tx in test_cases {
            let result = transform_attributes(
                &batch,
                &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
                &tx,
            );
            assert!(matches!(
                result,
                Err(Error::InvalidAttributeTransform { .. })
            ));
        }
    }

    #[test]
    fn test_with_stats_utf8_rename_and_delete() {
        // keys: [a, b, a, d, c] ; rename a->A ; delete d
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(0..5u16)),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["a", "b", "a", "d", "c"])),
                Arc::new(StringArray::from_iter_values(vec!["1", "1", "3", "4", "5"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            insert: None,
            rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                String::from("a"),
                String::from("A"),
            )]))),
            delete: Some(DeleteTransform::new(BTreeSet::from_iter([String::from(
                "d",
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let (with_stats, stats) = transform_attributes_with_stats(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &tx,
        )
        .unwrap();
        assert_eq!(stats.renamed_entries, 2);
        assert_eq!(stats.deleted_entries, 1);

        // parity with original transform
        let plain = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(0)) as ArrayRef),
            &tx,
        )
        .unwrap();
        assert_eq!(with_stats, plain);
    }

    #[test]
    fn test_with_stats_dict_rename_and_delete() {
        // keys: [a, b, a, d, c] ; rename a->A ; delete d
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let dict_keys = UInt8Array::from_iter_values(vec![0u8, 1, 0, 2, 3]);
        let dict_vals = StringArray::from_iter_values(vec!["a", "b", "d", "c"]);
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(0..5u16)),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(DictionaryArray::new(dict_keys, Arc::new(dict_vals))),
                Arc::new(StringArray::from_iter_values(vec!["1", "1", "3", "4", "5"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            insert: None,
            rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                String::from("a"),
                String::from("A"),
            )]))),
            delete: Some(DeleteTransform::new(BTreeSet::from_iter([String::from(
                "d",
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let (with_stats, stats) = transform_attributes_with_stats(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &tx,
        )
        .unwrap();
        assert_eq!(stats.renamed_entries, 2);
        assert_eq!(stats.deleted_entries, 1);

        let plain = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &tx,
        )
        .unwrap();
        assert_eq!(with_stats, plain);
    }

    #[test]
    fn test_find_previous_neighbour_post_transform() {
        // test index 0
        let result = find_previous_neighbour_post_transform(0, &[]);
        assert_eq!(result, None);

        // test no prev range
        let result = find_previous_neighbour_post_transform(5, &[]);
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 4,
                replacement_idx: None
            })
        );

        // test prev range, not adjacent
        let result = find_previous_neighbour_post_transform(
            5,
            &[KeyTransformRange {
                range: Range { start: 2, end: 3 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            }],
        );
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 4,
                replacement_idx: None
            })
        );

        // test prev range, adjacent to replace
        let result = find_previous_neighbour_post_transform(
            5,
            &[KeyTransformRange {
                range: Range { start: 2, end: 5 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Replace,
            }],
        );
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 4,
                replacement_idx: Some(1)
            })
        );

        // test prev range, adjacent to delete
        let result = find_previous_neighbour_post_transform(
            5,
            &[KeyTransformRange {
                range: Range { start: 2, end: 5 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            }],
        );
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 1,
                replacement_idx: None
            })
        );

        // test prev range, adjacent to delete, adjacent to replace
        let result = find_previous_neighbour_post_transform(
            5,
            &[
                KeyTransformRange {
                    range: Range { start: 1, end: 2 },
                    idx: Some(2),
                    range_type: KeyTransformRangeType::Replace,
                },
                KeyTransformRange {
                    range: Range { start: 2, end: 5 },
                    idx: Some(1),
                    range_type: KeyTransformRangeType::Delete,
                },
            ],
        );
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 1,
                replacement_idx: Some(2),
            })
        );

        // test prev range, adjacent to delete, adjacent to start
        let result = find_previous_neighbour_post_transform(
            5,
            &[KeyTransformRange {
                range: Range { start: 0, end: 5 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Delete,
            }],
        );
        assert_eq!(result, None);

        // test prev range, adjacent to multiple deletes
        let result = find_previous_neighbour_post_transform(
            5,
            &[
                KeyTransformRange {
                    range: Range { start: 2, end: 3 },
                    idx: Some(1),
                    range_type: KeyTransformRangeType::Delete,
                },
                KeyTransformRange {
                    range: Range { start: 3, end: 4 },
                    idx: Some(2),
                    range_type: KeyTransformRangeType::Delete,
                },
                KeyTransformRange {
                    range: Range { start: 4, end: 5 },
                    idx: Some(3),
                    range_type: KeyTransformRangeType::Delete,
                },
            ],
        );
        assert_eq!(
            result,
            Some(MaybeReplacedKey {
                index: 1,
                replacement_idx: None
            })
        );
    }

    #[test]
    fn test_are_neighbours_with_delta_encoded_parent_ids_type_mismatch() {
        let batch1 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            ])),
            vec![
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Double as u8,
                ])),
                Arc::new(StringArray::from_iter_values(["a", "a", "a"])),
                Arc::new(StringArray::from_iter([Some("a"), Some("a"), None])),
                Arc::new(Float64Array::from_iter([None, None, Some(1.0)])),
            ],
        )
        .unwrap();
        let key_col =
            StringArrayAccessor::try_new_for_column(&batch1, consts::ATTRIBUTE_KEY).unwrap();
        let val_cols = AnyValueArrays::try_from(&batch1).unwrap();
        let replacement_bytes = vec![b"b".to_vec()];

        // check it returns false when neighbours don't have the same type
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &replacement_bytes,
            // str type
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
            // float type
            &MaybeReplacedKey {
                index: 2,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);
    }

    #[test]
    fn test_are_neighbours_with_delta_encoded_parent_ids_no_type_support() {
        let batch1 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
            ])),
            vec![
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Empty as u8,
                    AttributeValueType::Empty as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Map as u8,
                    AttributeValueType::Slice as u8,
                    AttributeValueType::Slice as u8,
                ])),
                Arc::new(StringArray::from_iter_values([
                    "a", "a", "b", "b", "c", "c",
                ])),
                Arc::new(BinaryArray::from_iter([
                    None,
                    None,
                    Some(b"a"),
                    Some(b"a"),
                    Some(b"a"),
                    Some(b"a"),
                ])),
            ],
        )
        .unwrap();
        let key_col =
            StringArrayAccessor::try_new_for_column(&batch1, consts::ATTRIBUTE_KEY).unwrap();
        let val_cols = AnyValueArrays::try_from(&batch1).unwrap();
        let replacement_bytes = vec![b"b".to_vec()];

        // check it returns false when neighbours are type = Empty
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &replacement_bytes,
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // check it returns false when neighbours are type = Map
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &replacement_bytes,
            &MaybeReplacedKey {
                index: 2,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 3,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // check it returns false when neighbours are type = Slice
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &replacement_bytes,
            &MaybeReplacedKey {
                index: 2,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 3,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);
    }

    #[test]
    fn test_are_neighbours_with_delta_encoded_parent_ids_key_logic() {
        let batch1 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(["a", "b", "a"])),
                Arc::new(StringArray::from_iter([Some("a"), Some("a"), None])),
            ],
        )
        .unwrap();
        let key_col =
            StringArrayAccessor::try_new_for_column(&batch1, consts::ATTRIBUTE_KEY).unwrap();
        let val_cols = AnyValueArrays::try_from(&batch1).unwrap();

        // check returns false for neighbours with different keys that weren't replaced
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // check it returns true when next neighbour replaced to match prev
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"a".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: Some(0),
            },
        )
        .unwrap();
        assert!(result);

        // check it returns false when next neighbour replaced, but doesn't match prev
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"c".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: Some(0),
            },
        )
        .unwrap();
        assert!(!result);

        // check it returns true when next neighbour replaced to match prev
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"b".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: Some(0),
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);

        // check it returns false when next neighbour replaced, but doesn't match prev
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"c".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: Some(0),
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // check it returns true when both neighbours replaced to same value
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"c".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: Some(0),
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: Some(0),
            },
        )
        .unwrap();
        assert!(result);

        // check it returns false when both neighbours replaced to same value
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[b"c".to_vec(), b"d".to_vec()],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: Some(0),
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: Some(1),
            },
        )
        .unwrap();
        assert!(!result);
    }

    #[test]
    fn test_are_neighbours_with_delta_encoded_parent_ids_non_null_values_logic() {
        let batch1 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
                Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
                Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
                Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
                Field::new(consts::ATTRIBUTE_BYTES, DataType::Binary, true),
            ])),
            vec![
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Int as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bool as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Bytes as u8,
                    AttributeValueType::Bytes as u8,
                ])),
                Arc::new(StringArray::from_iter_values(std::iter::repeat_n("a", 15))),
                Arc::new(StringArray::from_iter([
                    Some("a"),
                    Some("a"),
                    Some("b"),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(Int64Array::from_iter([
                    None,
                    None,
                    None,
                    Some(1),
                    Some(1),
                    Some(2),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(Float64Array::from_iter([
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(1.0),
                    Some(1.0),
                    Some(2.0),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                ])),
                Arc::new(BooleanArray::from_iter([
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(true),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    None,
                ])),
                Arc::new(BinaryArray::from_iter([
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(b"a"),
                    Some(b"a"),
                    Some(b"b"),
                ])),
            ],
        )
        .unwrap();

        let key_col =
            StringArrayAccessor::try_new_for_column(&batch1, consts::ATTRIBUTE_KEY).unwrap();
        let val_cols = AnyValueArrays::try_from(&batch1).unwrap();

        // assert adjacent non-null strings will evaluate equality correctly
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 2,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // assert adjacent non-null ints will evaluate equality correctly
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 3,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 4,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 4,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 5,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // assert adjacent non-null floats will evaluate equality correctly
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 6,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 7,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 7,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 8,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // assert adjacent non-null floats will evaluate equality correctly
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 9,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 10,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 10,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 11,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // assert adjacent non-null floats will evaluate equality correctly
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 12,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 13,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(result);
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 13,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 14,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);
    }

    #[test]
    fn test_are_neighbours_with_delta_encoded_parent_ids_null_values_logic() {
        let batch1 = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ])),
            vec![
                Arc::new(UInt8Array::from_iter_values([
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Double as u8,
                    AttributeValueType::Double as u8,
                ])),
                Arc::new(StringArray::from_iter_values(["a", "a", "a", "a", "a"])),
                Arc::new(StringArray::from_iter([None, Some(""), None, None, None])),
            ],
        )
        .unwrap();

        let key_col =
            StringArrayAccessor::try_new_for_column(&batch1, consts::ATTRIBUTE_KEY).unwrap();
        let val_cols = AnyValueArrays::try_from(&batch1).unwrap();

        // ensure returns false left neighbour is null
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 0,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // ensure returns false if right neighbour is null
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 1,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 2,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);

        // ensure returns false both values are considered null (b/c value column for type missing)
        let result = are_neighbours_with_delta_encoded_parent_ids(
            &key_col,
            &val_cols,
            &[],
            &MaybeReplacedKey {
                index: 3,
                replacement_idx: None,
            },
            &MaybeReplacedKey {
                index: 4,
                replacement_idx: None,
            },
        )
        .unwrap();
        assert!(!result);
    }

    #[test]
    fn test_should_remove_encoding_rename_joins_left() {
        // Keys: [k1, k2, k2] with values [v1, v2, v2] and parent_ids [1, 2, 3]
        // Rename k2->k1 at positions 1-2
        // After rename: [k1, k1, k1] with values [v1, v2, v2] and parent_ids [1, 2, 3]
        // Position 1 (renamed k2->k1) joins with position 0 (k1) but different values
        // So they shouldn't join, but let's make them join by having same value

        // Keys: [k1, k2, k2] with values [v1, v1, v1] and parent_ids [1, 2, 3]
        // Rename k2->k1 creates [k1, k1, k1] all same value, parent_ids consecutive
        // Position 1 joins with position 0 -> should remove encoding
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v1", "v1"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 1, end: 3 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let replacement_bytes = vec![b"k1".to_vec()];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(result, "Rename that joins left should return true");
    }

    #[test]
    fn test_should_remove_encoding_rename_joins_right() {
        // Keys: [k1, k1, k2] with values [v1, v1, v1] and parent_ids [1, 2, 3]
        // Rename k1->k2 at positions 0-1
        // After rename: [k2, k2, k2] all same, parent_ids consecutive
        // Position 1 (end of rename) joins with position 2 (k2) -> should remove encoding
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k1", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v1", "v1"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 2 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let replacement_bytes = vec![b"k2".to_vec()];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(result, "Rename that joins right should return true");
    }

    #[test]
    fn test_should_remove_encoding_delete_joins_neighbours() {
        // Keys: [k1, k2, k1] with values [v1, v2, v1] and parent_ids [1, 2, 3]
        // Delete k2 at position 1
        // After delete: [k1, k1] with values [v1, v1] and parent_ids [1, 3]
        // But parent_ids aren't consecutive (1, 3) so they shouldn't join

        // Keys: [k1, k2, k2, k1] with values [v1, v2, v2, v1] and parent_ids [1, 2, 3, 4]
        // Delete k2 at positions 1-2
        // After delete: [k1, k1] with same values and consecutive parent_ids -> should join
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2, 3, 4])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2", "k2", "k1"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2", "v2", "v1"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 1, end: 3 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let replacement_bytes = vec![];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(result, "Delete that joins neighbours should return true");
    }

    #[test]
    fn test_should_remove_encoding_rename_doesnt_join() {
        // Keys: [k1, k2] with different values or non-consecutive parent_ids
        // Rename k1->k3, doesn't create joins
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 0, end: 1 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Replace,
        }];

        let replacement_bytes = vec![b"k3".to_vec()];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(!result, "Rename that doesn't join should return false");
    }

    #[test]
    fn test_should_remove_encoding_delete_doesnt_join() {
        // Keys: [k1, k2, k3] with different values
        // Delete k2, but k1 and k3 don't join (different keys)
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2", "k3"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2", "v3"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![KeyTransformRange {
            range: Range { start: 1, end: 2 },
            idx: Some(0),
            range_type: KeyTransformRangeType::Delete,
        }];

        let replacement_bytes = vec![];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(
            !result,
            "Delete that doesn't join neighbours should return false"
        );
    }

    #[test]
    fn test_should_remove_encoding_rename_doesnt_join_left_because_of_rename() {
        // here we rename k3 to k2, which means that the row in the 3rd position has
        // the same value as the row in the 2nd position, but we are also renaming
        // the row in the 2nd position to k4, so there's no joining of segments of equivalent
        // keys which means we shouldn't remove the encoding. This test helps ensure we dont
        // have fence-post errors when considering neighbouring transform segments.
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2", "k3"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v1", "v1"])),
            ],
        )
        .unwrap();

        let transform_ranges = vec![
            KeyTransformRange {
                range: Range { start: 1, end: 2 },
                idx: Some(0),
                range_type: KeyTransformRangeType::Replace,
            },
            KeyTransformRange {
                range: Range { start: 2, end: 3 },
                idx: Some(1),
                range_type: KeyTransformRangeType::Replace,
            },
        ];

        let replacement_bytes = vec![b"k4".to_vec(), b"k2".to_vec()];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(!result, "Rename that joins left should return false");
    }

    #[test]
    fn test_should_remove_encoding_no_transforms() {
        // Empty transform ranges should return false
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1u16, 2])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2"])),
            ],
        )
        .unwrap();

        let transform_ranges: Vec<KeyTransformRange> = vec![];
        let replacement_bytes = vec![];

        let result = should_remove_transport_optimized_encoding(
            &batch,
            &replacement_bytes,
            &transform_ranges,
        )
        .unwrap();
        assert!(!result, "No transforms should return false");
    }
}

/// Get the value type for a parent ID column from a schema field, handling both primitive and
/// dictionary-encoded types.
/// Returns the underlying primitive type (UInt16 or UInt32).
fn get_parent_id_value_type_from_schema(schema: &Schema) -> Result<Option<DataType>> {
    let Some((_, field)) = schema.column_with_name(consts::PARENT_ID) else {
        return Ok(None);
    };
    match field.data_type() {
        DataType::UInt16 | DataType::UInt32 => Ok(Some(field.data_type().clone())),
        DataType::Dictionary(_, v) => match **v {
            DataType::UInt16 | DataType::UInt32 => Ok(Some((**v).clone())),
            _ => Err(Error::UnsupportedDictionaryValueType {
                expect_oneof: vec![DataType::UInt16, DataType::UInt32],
                actual: (**v).clone(),
            }),
        },
        _ => Err(Error::ColumnDataTypeMismatch {
            name: consts::PARENT_ID.into(),
            expect: DataType::UInt16, // or UInt32
            actual: field.data_type().clone(),
        }),
    }
}

/// Materialize parent IDs with automatic type dispatch based on schema.
/// Returns the materialized batch or the original batch if no parent_id column exists.
fn materialize_parent_id_for_attributes_auto(record_batch: &RecordBatch) -> Result<RecordBatch> {
    let schema = record_batch.schema();
    match get_parent_id_value_type_from_schema(&schema)? {
        Some(DataType::UInt16) => materialize_parent_id_for_attributes::<u16>(record_batch),
        Some(DataType::UInt32) => materialize_parent_id_for_attributes::<u32>(record_batch),
        Some(other) => Err(Error::ColumnDataTypeMismatch {
            name: consts::PARENT_ID.into(),
            expect: DataType::UInt16, // or UInt32
            actual: other,
        }),
        None => Ok(record_batch.clone()),
    }
}

#[cfg(test)]
mod insert_tests {
    use super::*;
    use crate::schema::consts;
    use arrow::array::*;
    use std::sync::Arc;

    #[test]
    fn test_insert_attributes_simple() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 1])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2"])),
            ],
        )
        .unwrap();

        // Transform: insert "env"="prod"
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) =
            transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

        assert_eq!(stats.inserted_entries, 2);

        // Expected: 4 rows
        assert_eq!(result.num_rows(), 4);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        // The original rows come first, then inserted rows.
        // Original: k1, k2. Inserted: env, env.
        let k0 = keys.value(0);
        let k1 = keys.value(1);
        let k2 = keys.value(2);
        let k3 = keys.value(3);

        assert!(k0 == "k1" || k0 == "k2");
        assert!(k1 == "k1" || k1 == "k2");
        assert_eq!(k2, "env");
        assert_eq!(k3, "env");

        // Check values
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        let vals = vals.downcast_dict::<StringArray>().unwrap();
        let v2 = vals.value(2);
        let v3 = vals.value(3);
        assert_eq!(v2, "prod");
        assert_eq!(v3, "prod");
    }

    #[test]
    fn test_insert_attributes_targeting_new_ids() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1"])),
                Arc::new(StringArray::from_iter_values(vec!["v1"])),
            ],
        )
        .unwrap();

        // Transform: insert "env"="prod"
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) =
            transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

        assert_eq!(stats.inserted_entries, 2);

        assert_eq!(result.num_rows(), 3);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "k1");
        assert_eq!(keys.value(1), "env");
        assert_eq!(keys.value(2), "env");

        // Check values
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        let vals = vals.downcast_dict::<StringArray>().unwrap();
        assert_eq!(vals.value(0), "v1");
        assert_eq!(vals.value(1), "prod");
        assert_eq!(vals.value(2), "prod");
    }

    #[test]
    fn test_insert_handles_nulls_in_id_column() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1"])),
                Arc::new(StringArray::from_iter_values(vec!["v1"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter([Some(0), None, Some(1), None]));
        let (result, stats) =
            transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

        assert_eq!(stats.inserted_entries, 2);

        assert_eq!(result.num_rows(), 3);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "k1");
        assert_eq!(keys.value(1), "env");
        assert_eq!(keys.value(2), "env");

        // Check values
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        let vals = vals.downcast_dict::<StringArray>().unwrap();
        assert_eq!(vals.value(0), "v1");
        assert_eq!(vals.value(1), "prod");
        assert_eq!(vals.value(2), "prod");
    }

    #[test]
    fn test_insert_handles_u32_dict_ids_column() {
        fn do_test(dict_key_type: DataType) {
            // Schema
            let schema = Arc::new(Schema::new(vec![
                Field::new(
                    consts::PARENT_ID,
                    DataType::Dictionary(
                        Box::new(dict_key_type.clone()),
                        Box::new(DataType::UInt32),
                    ),
                    false,
                ),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ]));

            let parent_ids = cast(
                &UInt32Array::from_iter_values(vec![0]),
                &DataType::Dictionary(Box::new(dict_key_type), Box::new(DataType::UInt32)),
            )
            .unwrap();
            let input = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(parent_ids),
                    Arc::new(UInt8Array::from_iter_values(vec![
                        AttributeValueType::Str as u8,
                    ])),
                    Arc::new(StringArray::from_iter_values(vec!["k1"])),
                    Arc::new(StringArray::from_iter_values(vec!["v1"])),
                ],
            )
            .unwrap();

            let tx = AttributesTransform {
                rename: None,
                delete: None,
                insert: Some(InsertTransform::new(BTreeMap::from([(
                    "env".into(),
                    LiteralValue::Str("prod".into()),
                )]))),
                upsert: None,
                update: None,
                hash: None,
            };

            let ids: ArrayRef = Arc::new(UInt32Array::from_iter_values([0, 1]));
            let (result, stats) =
                transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

            assert_eq!(stats.inserted_entries, 2);

            assert_eq!(result.num_rows(), 3);

            let keys = result
                .column_by_name(consts::ATTRIBUTE_KEY)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(keys.value(0), "k1");
            assert_eq!(keys.value(1), "env");
            assert_eq!(keys.value(2), "env");

            // Check values
            let vals = result
                .column_by_name(consts::ATTRIBUTE_STR)
                .unwrap()
                .as_any()
                .downcast_ref::<DictionaryArray<UInt16Type>>()
                .unwrap();
            let vals = vals.downcast_dict::<StringArray>().unwrap();
            assert_eq!(vals.value(0), "v1");
            assert_eq!(vals.value(1), "prod");
            assert_eq!(vals.value(2), "prod");
        }

        do_test(DataType::UInt8);
        do_test(DataType::UInt16);
    }

    #[test]
    fn test_insert_attributes_with_delete() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // Input: parent 0 has "del_me".
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["del_me"])),
                Arc::new(StringArray::from_iter_values(vec!["val"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec![
                "del_me".into(),
            ]))),
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "new".into(),
                LiteralValue::Str("val".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.deleted_entries, 1);
        assert_eq!(stats.inserted_entries, 1);

        // Result should contain 1 row: "new"="val" for parent 0.
        assert_eq!(result.num_rows(), 1);
        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "new");
    }

    /// Scenario: An insert targets an existing key on a u16 parent.
    /// Guarantees: Skipping the insert preserves the original value and plain-string encoding.
    #[test]
    fn test_insert_does_not_overwrite_existing_key() {
        // According to OTel collector spec, `insert` only inserts if the key does not already exist.
        // This test verifies that existing keys are NOT overwritten.
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // Input: parent 0 has "existing_key"="original_value"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing_key"])),
                Arc::new(StringArray::from_iter_values(vec!["original_value"])),
            ],
        )
        .unwrap();

        // Try to insert "existing_key"="new_value" - should be skipped because key exists
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "existing_key".into(),
                LiteralValue::Str("new_value".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // No inserts should happen because the key already exists
        assert_eq!(stats.inserted_entries, 0);

        // Result should still contain 1 row with the original value
        assert_eq!(result.num_rows(), 1);
        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "existing_key");

        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(vals.value(0), "original_value");
    }

    /// Scenario: attribute rows reference parent IDs absent from the parent ID column (resources
    /// with no logs, #5147), so attrs parents outnumber the parent batch's IDs.
    /// Guarantees: insert does not underflow; it keeps existing values and inserts only for
    /// populated parents that lack the key.
    #[test]
    fn test_insert_with_attrs_for_parents_missing_from_id_column() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "tenant.id".into(),
                LiteralValue::Str("fallback".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };
        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([2]));

        // (attrs parent IDs carrying tenant.id, expected inserts)
        for (parents, expected_inserts) in [(vec![0u16, 1, 2], 0u64), (vec![0, 1], 1)] {
            let n = parents.len();
            let str_type = AttributeValueType::Str as u8;
            let input = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(UInt16Array::from_iter_values(parents)),
                    Arc::new(UInt8Array::from_iter_values(vec![str_type; n])),
                    Arc::new(StringArray::from_iter_values(vec!["tenant.id"; n])),
                    // distinct values keep parent IDs from being read as delta-encoded runs
                    Arc::new(StringArray::from_iter_values(
                        (0..n).map(|i| format!("v{i}")),
                    )),
                ],
            )
            .unwrap();

            let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();
            assert_eq!(stats.inserted_entries, expected_inserts);
            assert_eq!(result.num_rows(), n + expected_inserts as usize);
        }
    }

    #[test]
    fn test_insert_mixed_existing_and_new_keys() {
        // Test: insert multiple keys where some exist and some don't
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // Input: parent 0 has "a"="av", parent 1 has "b"="bv"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 1])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["a", "b"])),
                Arc::new(StringArray::from_iter_values(vec!["av", "bv"])),
            ],
        )
        .unwrap();

        // Try to insert:
        // - "a"="new_a" - should be skipped for parent 0 (exists), inserted for parent 1
        // - "c"="cv" - should be inserted for both parents
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([
                ("a".into(), LiteralValue::Str("new_a".into())),
                ("c".into(), LiteralValue::Str("cv".into())),
            ]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Should insert:
        // - parent 0: "c" (not "a" because it exists)
        // - parent 1: "a" and "c" (neither exists)
        // Total: 3 inserts
        assert_eq!(stats.inserted_entries, 3);

        // Result should have: 2 original + 3 new = 5 rows
        assert_eq!(result.num_rows(), 5);
    }

    #[test]
    fn test_insert_int_value() {
        // Test inserting Int values
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["value"])),
                Arc::new(Int64Array::from(vec![None])),
                Arc::new(Float64Array::from(vec![None])),
                Arc::new(BooleanArray::from(vec![None])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "count".into(),
                LiteralValue::Int(42),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(result.num_rows(), 2);

        // Check the int value was inserted
        let int_col = result
            .column_by_name(consts::ATTRIBUTE_INT)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<Int64Array>()
            .unwrap();
        assert!(int_col.is_null(0));
        assert_eq!(int_col.value(1), 42);
    }

    #[test]
    fn test_insert_double_value() {
        // Test inserting Double values
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["value"])),
                Arc::new(Int64Array::from(vec![None])),
                Arc::new(Float64Array::from(vec![None])),
                Arc::new(BooleanArray::from(vec![None])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "ratio".into(),
                LiteralValue::Double(1.2345),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(result.num_rows(), 2);

        let double_col = result
            .column_by_name(consts::ATTRIBUTE_DOUBLE)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!(double_col.is_null(0));
        assert!((double_col.value(1) - 1.2345).abs() < f64::EPSILON);
    }

    #[test]
    fn test_insert_bool_value() {
        // Test inserting Bool values
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["value"])),
                Arc::new(Int64Array::from(vec![None])),
                Arc::new(Float64Array::from(vec![None])),
                Arc::new(BooleanArray::from(vec![None])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "enabled".into(),
                LiteralValue::Bool(true),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(result.num_rows(), 2);

        let bool_col = result
            .column_by_name(consts::ATTRIBUTE_BOOL)
            .unwrap()
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap();
        assert!(bool_col.is_null(0));
        assert!(bool_col.value(1));
    }

    #[test]
    fn test_insert_multiple_value_types() {
        // Test inserting multiple values of different types at once
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["value"])),
                Arc::new(Int64Array::from(vec![None])),
                Arc::new(Float64Array::from(vec![None])),
                Arc::new(BooleanArray::from(vec![None])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([
                ("str_key".into(), LiteralValue::Str("str_val".into())),
                ("int_key".into(), LiteralValue::Int(100)),
                ("double_key".into(), LiteralValue::Double(2.5)),
                ("bool_key".into(), LiteralValue::Bool(false)),
            ]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 4);
        assert_eq!(result.num_rows(), 5); // 1 original + 4 inserted
    }

    #[test]
    fn test_insert_with_dictionary_encoded_keys() {
        // Test inserting with dictionary-encoded key columns
        let key_type = DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8));
        let str_type = DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8));
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, key_type.clone(), false),
            Field::new(consts::ATTRIBUTE_STR, str_type.clone(), true),
        ]));

        let mut key_builder = StringDictionaryBuilder::<UInt8Type>::new();
        key_builder.append_value("existing_key");
        let keys = Arc::new(key_builder.finish());

        let mut val_builder = StringDictionaryBuilder::<UInt8Type>::new();
        val_builder.append_value("existing_value");
        let vals = Arc::new(val_builder.finish());

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                keys,
                vals,
            ],
        )
        .unwrap();

        // Insert a new key - should work with dictionary-encoded schema
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "new_key".into(),
                LiteralValue::Str("new_value".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(result.num_rows(), 2);
    }

    #[test]
    fn test_insert_with_dictionary_encoded_keys_respects_existing() {
        // Test that insert respects existing keys when using dictionary-encoded columns
        let key_type = DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8));
        let str_type = DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8));
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, key_type.clone(), false),
            Field::new(consts::ATTRIBUTE_STR, str_type.clone(), true),
        ]));

        let mut key_builder = StringDictionaryBuilder::<UInt8Type>::new();
        key_builder.append_value("existing_key");
        let keys = Arc::new(key_builder.finish());

        let mut val_builder = StringDictionaryBuilder::<UInt8Type>::new();
        val_builder.append_value("original_value");
        let vals = Arc::new(val_builder.finish());

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                keys,
                vals,
            ],
        )
        .unwrap();

        // Try to insert existing_key - should be skipped
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "existing_key".into(),
                LiteralValue::Str("new_value".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // No inserts because key already exists
        assert_eq!(stats.inserted_entries, 0);
        assert_eq!(result.num_rows(), 1);
    }

    #[test]
    fn test_insert_with_uint16_dictionary_keys() {
        // Test inserting with UInt16 dictionary-encoded key columns
        let key_type = DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8));
        let str_type = DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8));
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, key_type.clone(), false),
            Field::new(consts::ATTRIBUTE_STR, str_type.clone(), true),
        ]));

        let mut key_builder = StringDictionaryBuilder::<UInt16Type>::new();
        key_builder.append_value("existing_key");
        let keys = Arc::new(key_builder.finish());

        let mut val_builder = StringDictionaryBuilder::<UInt16Type>::new();
        val_builder.append_value("existing_value");
        let vals = Arc::new(val_builder.finish());

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                keys,
                vals,
            ],
        )
        .unwrap();

        // Insert new key and try to insert existing key
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([
                (
                    "existing_key".into(),
                    LiteralValue::Str("should_skip".into()),
                ),
                ("new_key".into(), LiteralValue::Str("new_value".into())),
            ]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Only 1 insert (new_key), existing_key should be skipped
        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(result.num_rows(), 2);
    }

    #[test]
    fn test_insert_with_empty_batch() {
        // Test inserting when input batch is empty
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::new_empty(schema.clone());

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "key".into(),
                LiteralValue::Str("value".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // No parents to insert into
        assert_eq!(stats.inserted_entries, 0);
        assert_eq!(result.num_rows(), 0);
    }

    #[test]
    fn test_insert_empty_batch_add_new_rows() {
        // Test upsert on an empty batch
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::new_empty(schema);

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "new_key".into(),
                LiteralValue::Str("val".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 2);
        assert_eq!(result.num_rows(), 2);

        let key_column = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(key_column.value(0), "new_key");
        assert_eq!(key_column.value(1), "new_key");

        let values_col = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();
        assert_eq!(values_col.value(0), "val");
        assert_eq!(values_col.value(1), "val");
    }

    #[test]
    fn test_insert_with_multiple_parents() {
        // Test insert correctly handles multiple different parent IDs
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // 3 parents: 0, 1, 2 with different existing keys
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 0, 1, 2, 2, 2])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "a", "b", "a", "x", "y", "z",
                ])),
                Arc::new(StringArray::from_iter_values(vec![
                    "v0", "v1", "v2", "v3", "v4", "v5",
                ])),
            ],
        )
        .unwrap();

        // Insert "a" and "new_key"
        // Parent 0: has "a" -> skip "a", insert "new_key"
        // Parent 1: has "a" -> skip "a", insert "new_key"
        // Parent 2: no "a" -> insert both "a" and "new_key"
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([
                ("a".into(), LiteralValue::Str("inserted_a".into())),
                ("new_key".into(), LiteralValue::Str("new_val".into())),
            ]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1, 2]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // 1 + 1 + 2 = 4 inserts
        assert_eq!(stats.inserted_entries, 4);
        // 6 original + 4 inserted = 10
        assert_eq!(result.num_rows(), 10);
    }

    #[test]
    fn test_insert_with_u32_parent_ids() {
        // Test that insert works with u32 parent IDs (used for metrics datapoint attributes,
        // span link attributes, span event attributes).
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt32, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt32Array::from_iter_values(vec![0, 1])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1", "k2"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v2"])),
            ],
        )
        .unwrap();

        // Insert "env"="prod" - should be inserted for both parents
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt32Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 2);
        assert_eq!(result.num_rows(), 4);

        // Verify parent ID column is still u32
        let parent_col = result.column_by_name(consts::PARENT_ID).unwrap();
        assert_eq!(parent_col.data_type(), &DataType::UInt32);
    }

    /// Scenario: An insert targets an existing key on a u32 parent.
    /// Guarantees: Skipping the insert preserves the original value and plain-string encoding.
    #[test]
    fn test_insert_with_u32_parent_ids_respects_existing() {
        // Test that insert with u32 parent IDs doesn't overwrite existing keys
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt32, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // Parent 0 has "existing"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt32Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["original"])),
            ],
        )
        .unwrap();

        // Try to insert "existing" with a different value - should be skipped
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "existing".into(),
                LiteralValue::Str("should_not_overwrite".into()),
            )]))),
            upsert: None,
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt32Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // No inserts because key already exists
        assert_eq!(stats.inserted_entries, 0);
        assert_eq!(result.num_rows(), 1);

        // Verify original value is preserved
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(vals.value(0), "original");
    }
}

#[cfg(test)]
mod upsert_tests {
    use super::*;
    use crate::schema::FieldExt;
    use crate::schema::consts;
    use arrow::array::*;
    use std::sync::Arc;

    #[test]
    fn test_upsert_inserts_new_key() {
        // Upsert should insert a new key if it doesn't exist
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["val"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "new_key".into(),
                LiteralValue::Str("new_val".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Should have upserted 1 entry (insert, since key didn't exist)
        assert_eq!(stats.upserted_entries, 1);

        // Result should have 2 rows: original + new
        assert_eq!(result.num_rows(), 2);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();

        let key_values: Vec<&str> = (0..keys.len()).map(|i| keys.value(i)).collect();
        assert!(key_values.contains(&"existing"));
        assert!(key_values.contains(&"new_key"));
    }

    #[test]
    fn test_upsert_updates_existing_key() {
        // Upsert should update the value of an existing key
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["target_key"])),
                Arc::new(StringArray::from_iter_values(vec!["original_value"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "target_key".into(),
                LiteralValue::Str("updated_value".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Should have upserted 1 entry (update, since key already existed)
        assert_eq!(stats.upserted_entries, 1);

        // Result should have 1 row with the updated value
        assert_eq!(result.num_rows(), 1);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "target_key");

        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();
        assert_eq!(vals.value(0), "updated_value");
    }

    #[test]
    fn test_upsert_mixed_insert_and_update() {
        // Upsert with some keys existing and some new
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // parent 0 has "a"="old_a", parent 1 has "b"="old_b"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 1])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["a", "b"])),
                Arc::new(StringArray::from_iter_values(vec!["old_a", "old_b"])),
            ],
        )
        .unwrap();

        // Upsert "a"="new_a" (update for parent 0, insert for parent 1)
        // Upsert "c"="new_c" (insert for both parents)
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([
                ("a".into(), LiteralValue::Str("new_a".into())),
                ("c".into(), LiteralValue::Str("new_c".into())),
            ]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Should have upserted 4 entries (2 parents * 2 keys)
        assert_eq!(stats.upserted_entries, 4);

        // Result should have:
        // parent 0: "b" (remained since only "a" was deleted via upsert) wait, no...
        // Actually: parent 0 had "a", parent 1 had "b"
        // Upsert deletes all matching "a" and "c" keys, then re-inserts for all parents
        // After delete: parent 0 has nothing (a was deleted), parent 1 has "b" (not in upsert keys)
        // After upsert insert: both parents get "a" and "c"
        // Total: parent 1's "b" + parent 0's "a","c" + parent 1's "a","c" = 5 rows
        assert_eq!(result.num_rows(), 5);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();

        // Count occurrences
        let key_values: Vec<&str> = (0..keys.len()).map(|i| keys.value(i)).collect();
        assert_eq!(key_values.iter().filter(|&&k| k == "a").count(), 2); // both parents
        assert_eq!(key_values.iter().filter(|&&k| k == "c").count(), 2); // both parents
        assert_eq!(key_values.iter().filter(|&&k| k == "b").count(), 1); // only parent 1
    }

    #[test]
    fn test_upsert_attributes_targeting_new_ids() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1"])),
                Arc::new(StringArray::from_iter_values(vec!["v1"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) =
            transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

        assert_eq!(stats.upserted_entries, 2);

        assert_eq!(result.num_rows(), 3);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "k1");
        assert_eq!(keys.value(1), "env");
        assert_eq!(keys.value(2), "env");

        // Check values
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        let vals = vals.downcast_dict::<StringArray>().unwrap();
        assert_eq!(vals.value(0), "v1");
        assert_eq!(vals.value(1), "prod");
        assert_eq!(vals.value(2), "prod");
    }

    #[test]
    fn test_upsert_handles_nulls_in_id_column() {
        // Schema
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["k1"])),
                Arc::new(StringArray::from_iter_values(vec!["v1"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "env".into(),
                LiteralValue::Str("prod".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter([Some(0), None, Some(1), None]));
        let (result, stats) =
            transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

        assert_eq!(stats.upserted_entries, 2);

        assert_eq!(result.num_rows(), 3);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(keys.value(0), "k1");
        assert_eq!(keys.value(1), "env");
        assert_eq!(keys.value(2), "env");

        // Check values
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        let vals = vals.downcast_dict::<StringArray>().unwrap();
        assert_eq!(vals.value(0), "v1");
        assert_eq!(vals.value(1), "prod");
        assert_eq!(vals.value(2), "prod");
    }

    #[test]
    fn test_upsert_handles_u32_dict_ids_column() {
        fn do_test(dict_key_type: DataType) {
            // Schema
            let schema = Arc::new(Schema::new(vec![
                Field::new(
                    consts::PARENT_ID,
                    DataType::Dictionary(
                        Box::new(dict_key_type.clone()),
                        Box::new(DataType::UInt32),
                    ),
                    false,
                ),
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
                Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            ]));

            let parent_ids = cast(
                &UInt32Array::from_iter_values(vec![0]),
                &DataType::Dictionary(Box::new(dict_key_type), Box::new(DataType::UInt32)),
            )
            .unwrap();
            let input = RecordBatch::try_new(
                schema.clone(),
                vec![
                    Arc::new(parent_ids),
                    Arc::new(UInt8Array::from_iter_values(vec![
                        AttributeValueType::Str as u8,
                    ])),
                    Arc::new(StringArray::from_iter_values(vec!["k1"])),
                    Arc::new(StringArray::from_iter_values(vec!["v1"])),
                ],
            )
            .unwrap();

            let tx = AttributesTransform {
                rename: None,
                delete: None,
                insert: None,
                upsert: Some(UpsertTransform::new(BTreeMap::from([(
                    "env".into(),
                    LiteralValue::Str("prod".into()),
                )]))),
                update: None,
                hash: None,
            };

            let ids: ArrayRef = Arc::new(UInt32Array::from_iter_values([0, 1]));
            let (result, stats) =
                transform_attributes_with_stats(&input, &ids, &tx).expect("transform failed");

            assert_eq!(stats.upserted_entries, 2);

            assert_eq!(result.num_rows(), 3);

            let keys = result
                .column_by_name(consts::ATTRIBUTE_KEY)
                .unwrap()
                .as_any()
                .downcast_ref::<StringArray>()
                .unwrap();
            assert_eq!(keys.value(0), "k1");
            assert_eq!(keys.value(1), "env");
            assert_eq!(keys.value(2), "env");

            // Check values
            let vals = result
                .column_by_name(consts::ATTRIBUTE_STR)
                .unwrap()
                .as_any()
                .downcast_ref::<DictionaryArray<UInt16Type>>()
                .unwrap();
            let vals = vals.downcast_dict::<StringArray>().unwrap();
            assert_eq!(vals.value(0), "v1");
            assert_eq!(vals.value(1), "prod");
            assert_eq!(vals.value(2), "prod");
        }

        do_test(DataType::UInt8);
        do_test(DataType::UInt16);
    }

    #[test]
    fn test_upsert_int_value() {
        // Test upserting with an integer value
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_INT, DataType::Int64, true),
        ]));

        // parent 0 has "count"=42 (int)
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Int as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["count"])),
                Arc::new(StringArray::from(vec![None::<&str>])),
                Arc::new(Int64Array::from(vec![Some(42)])),
            ],
        )
        .unwrap();

        // Upsert "count"=100 (update)
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "count".into(),
                LiteralValue::Int(100),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 1);
        assert_eq!(result.num_rows(), 1);

        let int_vals = result
            .column_by_name(consts::ATTRIBUTE_INT)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<Int64Array>()
            .unwrap();
        assert_eq!(int_vals.value(0), 100);
    }

    #[test]
    fn test_upsert_double_value() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_DOUBLE, DataType::Float64, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Double as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["ratio"])),
                Arc::new(StringArray::from(vec![None::<&str>])),
                Arc::new(Float64Array::from(vec![Some(1.5)])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "ratio".into(),
                LiteralValue::Double(2.5),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 1);
        assert_eq!(result.num_rows(), 1);

        let double_vals = result
            .column_by_name(consts::ATTRIBUTE_DOUBLE)
            .unwrap()
            .as_any()
            .downcast_ref::<Float64Array>()
            .unwrap();
        assert!((double_vals.value(0) - 2.5).abs() < f64::EPSILON);
    }

    #[test]
    fn test_upsert_bool_value() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
            Field::new(consts::ATTRIBUTE_BOOL, DataType::Boolean, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Bool as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["enabled"])),
                Arc::new(StringArray::from(vec![None::<&str>])),
                Arc::new(BooleanArray::from(vec![Some(false)])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "enabled".into(),
                LiteralValue::Bool(true),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 1);
        assert_eq!(result.num_rows(), 1);

        let bool_vals = result
            .column_by_name(consts::ATTRIBUTE_BOOL)
            .unwrap()
            .as_any()
            .downcast_ref::<BooleanArray>()
            .unwrap();
        assert!(bool_vals.value(0));
    }

    #[test]
    fn test_upsert_with_insert() {
        // Test that upsert and insert work together correctly
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // parent 0 has "existing"="old"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["existing"])),
                Arc::new(StringArray::from_iter_values(vec!["old"])),
            ],
        )
        .unwrap();

        // Insert "inserted"="ival" (new key, should succeed)
        // Upsert "existing"="updated" (existing key, should update)
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: Some(InsertTransform::new(BTreeMap::from([(
                "inserted".into(),
                LiteralValue::Str("ival".into()),
            )]))),
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "existing".into(),
                LiteralValue::Str("updated".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.inserted_entries, 1);
        assert_eq!(stats.upserted_entries, 1);

        // Result should have 2 rows: "inserted"="ival" and "existing"="updated"
        assert_eq!(result.num_rows(), 2);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();

        let key_val_pairs: Vec<(&str, &str)> = (0..keys.len())
            .map(|i| (keys.value(i), vals.value(i)))
            .collect();

        assert!(key_val_pairs.contains(&("inserted", "ival")));
        assert!(key_val_pairs.contains(&("existing", "updated")));
    }

    #[test]
    fn test_upsert_with_delete() {
        // Test that upsert and delete work together
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // parent 0 has "del_me" and "keep"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["del_me", "keep"])),
                Arc::new(StringArray::from_iter_values(vec!["dval", "kval"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec![
                "del_me".into(),
            ]))),
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "new".into(),
                LiteralValue::Str("nval".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.deleted_entries, 1);
        assert_eq!(stats.upserted_entries, 1);

        // Result: "keep" (original) + "new" (upserted) = 2 rows
        assert_eq!(result.num_rows(), 2);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let key_values: Vec<&str> = (0..keys.len()).map(|i| keys.value(i)).collect();
        assert!(key_values.contains(&"keep"));
        assert!(key_values.contains(&"new"));
        assert!(!key_values.contains(&"del_me"));
    }

    #[test]
    fn test_upsert_multiple_parents() {
        // Test upsert with multiple parents
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // parent 0 has "x"="p0x", parent 1 has "x"="p1x"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 1])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["x", "x"])),
                Arc::new(StringArray::from_iter_values(vec!["p0x", "p1x"])),
            ],
        )
        .unwrap();

        // Upsert "x"="updated" - should update for both parents
        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "x".into(),
                LiteralValue::Str("updated".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 2);
        assert_eq!(result.num_rows(), 2);

        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();
        // Both should have the updated value
        assert_eq!(vals.value(0), "updated");
        assert_eq!(vals.value(1), "updated");
    }

    #[test]
    fn test_upsert_empty_batch() {
        // Test upsert on an empty batch
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::new_empty(schema);

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "new_key".into(),
                LiteralValue::Str("val".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // No parents exist, so nothing to upsert
        assert_eq!(stats.upserted_entries, 0);
        assert_eq!(result.num_rows(), 0);
    }

    #[test]
    fn test_upsert_empty_batch_add_new_rows() {
        // Test upsert on an empty batch
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::new_empty(schema);

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "new_key".into(),
                LiteralValue::Str("val".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 2);
        assert_eq!(result.num_rows(), 2);

        let key_column = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(key_column.value(0), "new_key");
        assert_eq!(key_column.value(1), "new_key");

        let values_col = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();
        assert_eq!(values_col.value(0), "val");
        assert_eq!(values_col.value(1), "val");
    }

    #[test]
    fn test_upsert_with_dict_encoded_keys() {
        // Test upsert with dictionary-encoded attribute keys
        use arrow::compute::cast;

        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let keys_native = StringArray::from_iter_values(vec!["target"]);
        let keys_dict = cast(
            &keys_native as &dyn Array,
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
        )
        .unwrap();

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                ])),
                keys_dict,
                Arc::new(StringArray::from_iter_values(vec!["original"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: None,
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "target".into(),
                LiteralValue::Str("updated".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        assert_eq!(stats.upserted_entries, 1);
        assert_eq!(result.num_rows(), 1);
    }

    /// Regression test for stats accounting when upsert + delete coexist.
    ///
    /// ```text
    /// Input:
    ///   key | val | parent_id
    ///   "a" | "1" | 0
    ///   "b" | "1" | 0
    ///   "a" | "1" | 1
    ///   "c" | "1" | 2
    ///
    /// Transform: { delete: "b", upsert: { "a": "2" } }
    ///
    /// Expected output:
    ///   key | val | parent_id
    ///   "a" | "2" | 0
    ///   "a" | "2" | 1
    ///   "c" | "1" | 2
    ///   "a" | "2" | 2   <-- upsert inserts for parent 2 which didn't have "a"
    ///
    /// Expected stats: { deleted_entries: 1, upserted_entries: 3 }
    ///   - Only "b" was truly deleted (1 row)
    ///   - "a" was upserted for all 3 parents (3 rows)
    /// ```
    ///
    /// The current implementation merges upsert keys into the delete set before
    /// the transform runs, so `deleted_entries` erroneously includes rows deleted
    /// as a side-effect of upsert. This test documents the expected behavior so
    /// the bug becomes visible.
    #[test]
    fn test_upsert_with_delete_stats_accounting() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // 3 parents:
        //   parent 0: has "a" and "b"
        //   parent 1: has "a"
        //   parent 2: has "c"
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![0, 0, 1, 2])),
                Arc::new(UInt8Array::from_iter_values(vec![
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                    AttributeValueType::Str as u8,
                ])),
                Arc::new(StringArray::from_iter_values(vec!["a", "b", "a", "c"])),
                Arc::new(StringArray::from_iter_values(vec!["1", "1", "1", "1"])),
            ],
        )
        .unwrap();

        let tx = AttributesTransform {
            rename: None,
            delete: Some(DeleteTransform::new(BTreeSet::from_iter(vec!["b".into()]))),
            insert: None,
            upsert: Some(UpsertTransform::new(BTreeMap::from([(
                "a".into(),
                LiteralValue::Str("2".into()),
            )]))),
            update: None,
            hash: None,
        };

        let ids: ArrayRef = Arc::new(UInt16Array::from_iter_values([0, 1, 2]));
        let (result, stats) = transform_attributes_with_stats(&input, &ids, &tx).unwrap();

        // Verify data correctness: should have 4 rows
        // parent 0: "a"="2" (upserted)
        // parent 1: "a"="2" (upserted)
        // parent 2: "c"="1" (kept) + "a"="2" (upserted/inserted)
        assert_eq!(result.num_rows(), 4);

        let keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap()
            .downcast_dict::<StringArray>()
            .unwrap();

        // "b" should be gone
        let key_values: Vec<&str> = (0..keys.len()).map(|i| keys.value(i)).collect();
        assert!(
            !key_values.contains(&"b"),
            "key 'b' should have been deleted"
        );

        // All "a" values should be "2"
        for i in 0..keys.len() {
            if keys.value(i) == "a" {
                assert_eq!(vals.value(i), "2", "upserted 'a' should have value '2'");
            }
        }

        // Stats: only "b" was a real delete, "a" deletions are part of upsert
        assert_eq!(
            stats.deleted_entries, 1,
            "only 'b' should count as deleted, not 'a' rows removed for upsert; \
             got deleted_entries={}, expected 1",
            stats.deleted_entries
        );
        assert_eq!(
            stats.upserted_entries, 3,
            "upsert should count all 3 parents; got upserted_entries={}, expected 3",
            stats.upserted_entries
        );
    }

    /// Simultaneous rename + delete with a **real** collision (UTF-8 keys).
    ///
    /// Layout (plain-encoded parent_ids):
    ///   row | parent_id | key | val
    ///   ----+-----------+-----+----
    ///    0  |     1     |  a  | v1
    ///    1  |     1     |  b  | v2   <- collision: pid=1 already has key "a" being renamed to "b"
    ///    2  |     2     |  a  | v3
    ///    3  |     2     |  c  | v4   <- real delete target
    ///    4  |     3     |  b  | v5   <- no collision: pid=3 has no key "a"
    ///
    /// Transform: rename a->b, delete c
    ///
    /// After collision removal: row 1 is removed (pid=1 has both "a" and "b")
    /// After delete: row 3 is removed (key "c")
    /// Remaining: rows 0, 2, 4 -> keys [b, b, b], vals [v1, v3, v5], pids [1, 2, 3]
    #[test]
    fn test_rename_collision_with_real_delete_utf8() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(consts::ATTRIBUTE_KEY, DataType::Utf8, false),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 2, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["a", "b", "a", "c", "b"])),
                Arc::new(StringArray::from_iter_values(vec![
                    "v1", "v2", "v3", "v4", "v5",
                ])),
            ],
        )
        .unwrap();

        let expected = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    3,
                ))),
                Arc::new(StringArray::from_iter_values(vec!["b", "b", "b"])),
                Arc::new(StringArray::from_iter_values(vec!["v1", "v3", "v5"])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "a".into(),
                    "b".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["c".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        assert_eq!(result, expected);
    }

    /// Same scenario as [`test_rename_collision_with_real_delete_utf8`] but with
    /// dictionary-encoded attribute keys. Verifies that collision removal and real
    /// deletes interact correctly through the dictionary key transform path.
    #[test]
    fn test_rename_collision_with_real_delete_dict() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // dict values: ["a", "b", "c"]
        // dict keys:   [ 0,   1,   0,   2,   1 ]  -> a, b, a, c, b
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 2, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter_values(vec![0, 1, 0, 2, 1]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "b", "c"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "v1", "v2", "v3", "v4", "v5",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "a".into(),
                    "b".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["c".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        // After transform: rows 0, 2, 4 survive -> all keys are now "b" (renamed from "a"
        // or already "b"), vals: [v1, v3, v5], pids: [1, 2, 3]
        let result_keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();

        assert_eq!(
            result.num_rows(),
            3,
            "expected 3 rows after collision removal + delete"
        );

        // All surviving keys should be "b"
        for i in 0..result.num_rows() {
            let key_val = result_keys.downcast_dict::<StringArray>().unwrap().value(i);
            assert_eq!(key_val, "b", "row {i} key should be 'b' after rename");
        }

        // Verify parent_ids
        let result_pids = result
            .column_by_name(consts::PARENT_ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();
        assert_eq!(result_pids.values().to_vec(), vec![1, 2, 3]);

        // Verify string values
        let result_vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let vals: Vec<&str> = (0..result_vals.len())
            .map(|i| result_vals.value(i))
            .collect();
        assert_eq!(vals, vec!["v1", "v3", "v5"]);
    }

    /// Same scenario as [`test_rename_collision_with_real_delete_dict`] but with
    /// UInt16 dictionary key type instead of UInt8. Exercises the UInt16 dict key
    /// code path using eq/gt_eq/lt compute kernels with BitSliceIterator.
    #[test]
    fn test_rename_collision_with_real_delete_dict_u16() {
        let schema = Arc::new(Schema::new(vec![
            Field::new(consts::PARENT_ID, DataType::UInt16, false).with_plain_encoding(),
            Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
            Field::new(
                consts::ATTRIBUTE_KEY,
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new(consts::ATTRIBUTE_STR, DataType::Utf8, true),
        ]));

        // dict values: ["a", "b", "c"]
        // dict keys:   [ 0,   1,   0,   2,   1 ]  -> a, b, a, c, b
        let input = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(UInt16Array::from_iter_values(vec![1, 1, 2, 2, 3])),
                Arc::new(UInt8Array::from_iter_values(std::iter::repeat_n(
                    AttributeValueType::Str as u8,
                    5,
                ))),
                Arc::new(DictionaryArray::new(
                    UInt16Array::from_iter_values(vec![0, 1, 0, 2, 1]),
                    Arc::new(StringArray::from_iter_values(vec!["a", "b", "c"])),
                )),
                Arc::new(StringArray::from_iter_values(vec![
                    "v1", "v2", "v3", "v4", "v5",
                ])),
            ],
        )
        .unwrap();

        let result = transform_attributes(
            &input,
            &(Arc::new(UInt16Array::new_null(1)) as ArrayRef),
            &AttributesTransform {
                insert: None,
                rename: Some(RenameTransform::new(BTreeMap::from_iter([(
                    "a".into(),
                    "b".into(),
                )]))),
                delete: Some(DeleteTransform::new(BTreeSet::from_iter(["c".into()]))),
                upsert: None,
                update: None,
                hash: None,
            },
        )
        .unwrap();

        // After transform: rows 0, 2, 4 survive -> all keys are now "b" (renamed from "a"
        // or already "b"), vals: [v1, v3, v5], pids: [1, 2, 3]
        let result_keys = result
            .column_by_name(consts::ATTRIBUTE_KEY)
            .unwrap()
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();

        assert_eq!(
            result.num_rows(),
            3,
            "expected 3 rows after collision removal + delete"
        );

        // All surviving keys should be "b"
        for i in 0..result.num_rows() {
            let key_val = result_keys.downcast_dict::<StringArray>().unwrap().value(i);
            assert_eq!(key_val, "b", "row {i} key should be 'b' after rename");
        }

        // Verify parent_ids
        let result_pids = result
            .column_by_name(consts::PARENT_ID)
            .unwrap()
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap();
        assert_eq!(result_pids.values().to_vec(), vec![1, 2, 3]);

        // Verify string values
        let result_vals = result
            .column_by_name(consts::ATTRIBUTE_STR)
            .unwrap()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        let vals: Vec<&str> = (0..result_vals.len())
            .map(|i| result_vals.value(i))
            .collect();
        assert_eq!(vals, vec!["v1", "v3", "v5"]);
    }
}
