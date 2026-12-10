// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Utilities and adapters for working with arrow arrays containing OTAP data

use crate::error::{Error, Result};
use arrow::array::{
    Array, ArrayAccessor, ArrayRef, ArrowPrimitiveType, BinaryArray, BooleanArray, DictionaryArray,
    DurationNanosecondArray, FixedSizeBinaryArray, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, PrimitiveArray, RecordBatch, StringArray, StructArray,
    TimestampNanosecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, ArrowNativeType, DataType, Fields, TimeUnit, UInt8Type, UInt16Type,
};
use paste::paste;

pub mod sanitize;

/// A trait for accessing elements in arrays that may contain null values.
///
/// This is implemented for many arrow types to provide convenience in accessing possibly null
/// array elements as well as to adapt the arrays into more complex array accessor types
pub trait NullableArrayAccessor {
    /// the native type of the array implementing this trait
    type Native;

    /// get the value at the index. returns None if the array is null at this index
    fn value_at(&self, idx: usize) -> Option<Self::Native>;

    /// get the value at the index, or the default value for the native type if the array is null
    /// at the passed index.
    fn value_at_or_default(&self, idx: usize) -> Self::Native
    where
        Self::Native: Default,
    {
        self.value_at(idx).unwrap_or_default()
    }
}

impl<T> NullableArrayAccessor for &T
where
    T: NullableArrayAccessor,
{
    type Native = T::Native;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        (*self).value_at(idx)
    }
}

impl<T> NullableArrayAccessor for Option<T>
where
    T: NullableArrayAccessor,
{
    type Native = T::Native;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        self.as_ref().and_then(|r| r.value_at(idx))
    }
}

impl<T> NullableArrayAccessor for PrimitiveArray<T>
where
    T: ArrowPrimitiveType,
{
    type Native = T::Native;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        if self.is_valid(idx) {
            Some(self.value(idx))
        } else {
            None
        }
    }
}

impl NullableArrayAccessor for BooleanArray {
    type Native = bool;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        if self.is_valid(idx) {
            Some(self.value(idx))
        } else {
            None
        }
    }
}

impl NullableArrayAccessor for BinaryArray {
    type Native = Vec<u8>;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        if self.is_valid(idx) {
            Some(self.value(idx).to_vec())
        } else {
            None
        }
    }
}

impl NullableArrayAccessor for FixedSizeBinaryArray {
    type Native = Vec<u8>;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        if self.is_valid(idx) {
            Some(self.value(idx).to_vec())
        } else {
            None
        }
    }
}

impl NullableArrayAccessor for StringArray {
    type Native = String;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        if self.is_valid(idx) {
            Some(self.value(idx).to_string())
        } else {
            None
        }
    }
}

macro_rules! impl_downcast {
    ($suffix:ident, $data_type:expr, $array_type:ident) => {
        paste!{
            #[allow(dead_code)]
            pub(crate) fn [<get_ $suffix _array_opt> ]<'a>(rb: &'a RecordBatch, name: &str) -> Result<Option<&'a $array_type>> {
                use arrow::datatypes::DataType::*;
                rb.column_by_name(name)
                    .map(|arr|{
                        arr.as_any()
                            .downcast_ref::<$array_type>()
                            .ok_or_else(|| Error::ColumnDataTypeMismatch {
                                name: name.into(),
                                expect: $data_type,
                                actual: arr.data_type().clone(),
                            })
                }).transpose()
            }

            #[allow(dead_code)]
            pub(crate) fn [<get_ $suffix _array> ]<'a>(rb: &'a RecordBatch, name: &str) -> Result<&'a $array_type> {
                use arrow::datatypes::DataType::*;
                let arr = get_required_array(rb, name)?;

                 arr.as_any()
                            .downcast_ref::<$array_type>()
                            .ok_or_else(|| Error::ColumnDataTypeMismatch {
                                name: name.into(),
                                expect: $data_type,
                                actual: arr.data_type().clone(),
                            })
            }
        }
    };
}

impl_downcast!(u8, UInt8, UInt8Array);
impl_downcast!(u16, UInt16, UInt16Array);
impl_downcast!(u32, UInt32, UInt32Array);
impl_downcast!(u64, UInt64, UInt64Array);
impl_downcast!(i8, Int8, Int8Array);
impl_downcast!(i16, Int16, Int16Array);
impl_downcast!(i32, Int32, Int32Array);
impl_downcast!(i64, Int64, Int64Array);
impl_downcast!(bool, Boolean, BooleanArray);

impl_downcast!(f32, Float32, Float32Array);
impl_downcast!(f64, Float64, Float64Array);

impl_downcast!(string, Utf8, StringArray);
impl_downcast!(binary, Binary, BinaryArray);

impl_downcast!(
    timestamp_nanosecond,
    Timestamp(
        TimeUnit::Nanosecond,
        Some(crate::schema::UTC_TIME_ZONE.into())
    ),
    TimestampNanosecondArray
);

/// Get reference to array that the caller requires to be in the record batch.
/// If the column is not in the record batch, returns `ColumnNotFound` error
pub fn get_required_array<'a>(
    record_batch: &'a RecordBatch,
    column_name: &str,
) -> Result<&'a ArrayRef> {
    record_batch
        .column_by_name(column_name)
        .ok_or_else(|| Error::ColumnNotFound {
            name: column_name.into(),
        })
}

/// Get reference to a struct array that the caller requires to be in the record batch.
/// If the column is not in the record batch, returns `ColumnNotFound` error
/// if the column is not a struct array, returns `ColumnDataTypeMismatch` error
pub fn get_required_struct_array<'a>(
    record_batch: &'a RecordBatch,
    column_name: &str,
) -> Result<&'a StructArray> {
    let struct_arr =
        record_batch
            .column_by_name(column_name)
            .ok_or_else(|| Error::ColumnNotFound {
                name: column_name.into(),
            })?;
    struct_arr
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| Error::ColumnDataTypeMismatch {
            name: column_name.into(),
            actual: struct_arr.data_type().clone(),
            expect: DataType::Struct(Fields::empty()),
        })
}

/// Get reference to array that the caller requires to be in the struct array
/// If the column is not in the struct array, returns `ColumnNotFound` error
pub fn get_required_array_from_struct_array<'a>(
    struct_arr: &'a StructArray,
    column_name: &str,
) -> Result<&'a ArrayRef> {
    struct_arr
        .column_by_name(column_name)
        .ok_or_else(|| Error::ColumnNotFound {
            name: column_name.into(),
        })
}

/// Get reference to array that the caller requires to be in a struct array
/// in a record batch.
/// If the column is not in the struct array/record batch, returns None
pub fn get_optional_array_from_struct_array_from_record_batch<'a>(
    record_batch: &'a RecordBatch,
    record_batch_column_name: &str,
    struct_array_column_name: &str,
) -> Result<Option<&'a ArrayRef>> {
    let struct_arr = record_batch
        .column_by_name(record_batch_column_name)
        .ok_or_else(|| Error::ColumnNotFound {
            name: record_batch_column_name.into(),
        })?;

    let struct_arr = struct_arr
        .as_any()
        .downcast_ref::<StructArray>()
        .ok_or_else(|| Error::ColumnDataTypeMismatch {
            name: record_batch_column_name.into(),
            actual: struct_arr.data_type().clone(),
            expect: DataType::Struct(Fields::empty()),
        })?;

    Ok(struct_arr.column_by_name(struct_array_column_name))
}

/// Get reference to array that the caller requires to be in a struct array
/// in a record batch.
/// If the column is not in the struct array/record batch, returns `ColumnNotFound` error
pub fn get_required_array_from_struct_array_from_record_batch<'a>(
    record_batch: &'a RecordBatch,
    record_batch_column_name: &str,
    struct_array_column_name: &str,
) -> Result<&'a ArrayRef> {
    get_optional_array_from_struct_array_from_record_batch(
        record_batch,
        record_batch_column_name,
        struct_array_column_name,
    )?
    .ok_or_else(|| Error::ColumnNotFound {
        name: struct_array_column_name.into(),
    })
}

#[allow(dead_code)]
trait NullableInt64ArrayAccessor {
    fn i64_at(&self, idx: usize) -> Result<Option<i64>>;
}

impl NullableInt64ArrayAccessor for &Int64Array {
    fn i64_at(&self, idx: usize) -> Result<Option<i64>> {
        Ok(self.value_at(idx))
    }
}

impl<T> NullableInt64ArrayAccessor for &DictionaryArray<T>
where
    T: ArrowDictionaryKeyType,
{
    fn i64_at(&self, idx: usize) -> Result<Option<i64>> {
        let Some(idx) = self.keys().value_at(idx) else {
            return Ok(None);
        };
        let x = self
            .values()
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("Int64 array");
        let value_idx = idx.to_usize().expect("log");
        Ok(x.value_at(value_idx))
    }
}

#[allow(dead_code)]
trait NullableF64ArrayAccessor {
    fn f64_at(&self, idx: usize) -> Result<Option<f64>>;
}

impl NullableF64ArrayAccessor for &Float64Array {
    fn f64_at(&self, idx: usize) -> Result<Option<f64>> {
        Ok(self.value_at(idx))
    }
}

impl<T> NullableF64ArrayAccessor for &DictionaryArray<T>
where
    T: ArrowDictionaryKeyType,
{
    fn f64_at(&self, idx: usize) -> Result<Option<f64>> {
        let Some(idx) = self.keys().value_at(idx) else {
            return Ok(None);
        };

        let value_idx = idx.to_usize().expect("Invalid value index type");
        let x = self
            .values()
            .as_any()
            .downcast_ref::<Float64Array>()
            .expect("Float64 array");
        Ok(x.value_at(value_idx))
    }
}

/// Wrapper around various arrays that may return a byte slice. Note that
/// this delegates to the underlying NullableArrayAccessor implementation
/// for the Arrow array which copies the bytes when value_at is called
pub enum ByteArrayAccessor<'a> {
    /// Binary or dictionary-encoded binary array accessor.
    Binary(MaybeDictArrayAccessor<'a, BinaryArray>),
    /// Fixed-size binary or dictionary-encoded fixed-size binary array accessor.
    FixedSizeBinary(MaybeDictArrayAccessor<'a, FixedSizeBinaryArray>),
}

impl<'a> ByteArrayAccessor<'a> {
    #[allow(dead_code)]
    /// Create a byte array accessor for a named record batch column.
    pub fn try_new_for_column(record_batch: &'a RecordBatch, column_name: &str) -> Result<Self> {
        Self::try_new(get_required_array(record_batch, column_name)?)
    }

    /// Create a byte array accessor for a binary-like array.
    pub fn try_new(arr: &'a ArrayRef) -> Result<Self> {
        match arr.data_type() {
            DataType::Binary => {
                MaybeDictArrayAccessor::<BinaryArray>::try_new(arr).map(Self::Binary)
            }
            DataType::FixedSizeBinary(dims) => {
                MaybeDictArrayAccessor::<FixedSizeBinaryArray>::try_new(arr, *dims)
                    .map(Self::FixedSizeBinary)
            }
            DataType::Dictionary(_, val) => match **val {
                DataType::Binary => {
                    MaybeDictArrayAccessor::<BinaryArray>::try_new(arr).map(Self::Binary)
                }
                DataType::FixedSizeBinary(dims) => {
                    MaybeDictArrayAccessor::<FixedSizeBinaryArray>::try_new(arr, dims)
                        .map(Self::FixedSizeBinary)
                }
                _ => Err(Error::UnsupportedDictionaryValueType {
                    expect_oneof: vec![DataType::Binary, DataType::FixedSizeBinary(-1)],
                    actual: (**val).clone(),
                }),
            },
            _ => Err(Error::InvalidListArray {
                expect_oneof: vec![
                    DataType::Binary,
                    DataType::FixedSizeBinary(-1),
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Binary)),
                    DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Binary)),
                    DataType::Dictionary(
                        Box::new(DataType::UInt8),
                        Box::new(DataType::FixedSizeBinary(-1)),
                    ),
                    DataType::Dictionary(
                        Box::new(DataType::UInt16),
                        Box::new(DataType::FixedSizeBinary(-1)),
                    ),
                ],
                actual: arr.data_type().clone(),
            }),
        }
    }
}

impl NullableArrayAccessor for ByteArrayAccessor<'_> {
    type Native = Vec<u8>;

    fn value_at(&self, idx: usize) -> Option<Self::Native> {
        match self {
            Self::Binary(b) => b.value_at(idx),
            Self::FixedSizeBinary(b) => b.value_at(idx),
        }
    }
}

impl<'a> ByteArrayAccessor<'a> {
    /// Return the byte slice at `idx`, or `None` when that row is null.
    #[must_use]
    pub fn slice_at(&self, idx: usize) -> Option<&'a [u8]> {
        match self {
            Self::Binary(b) => b.slice_at(idx),
            Self::FixedSizeBinary(b) => b.slice_at(idx),
        }
    }
}

/// Wrapper around an array that might be a dictionary or it might just be an unencoded
/// array of the base type
pub enum MaybeDictArrayAccessor<'a, V> {
    /// the underlying array is the native (non dictionary encoded type)
    Native(&'a V),
    /// the underlying type is a dict with u8 keys
    Dictionary8(DictionaryArrayAccessor<'a, UInt8Type, V>),
    /// the underlying type is a dict with u16 keys
    Dictionary16(DictionaryArrayAccessor<'a, UInt16Type, V>),
}

impl<'a, V> MaybeDictArrayAccessor<'a, V> {
    /// returns an iterator over the values in the array
    #[must_use]
    pub const fn iter(&'a self) -> MaybeDictArrayIter<'a, V> {
        MaybeDictArrayIter::new(self)
    }
}

impl<'a, T> NullableArrayAccessor for MaybeDictArrayAccessor<'a, T>
where
    T: Array + NullableArrayAccessor + 'static,
{
    type Native = T::Native;

    fn value_at(
        &self,
        idx: usize,
    ) -> Option<<MaybeDictArrayAccessor<'a, T> as NullableArrayAccessor>::Native> {
        match self {
            Self::Native(s) => s.value_at(idx),
            Self::Dictionary8(d) => d.value_at(idx),
            Self::Dictionary16(d) => d.value_at(idx),
        }
    }
}

impl<'a, T> MaybeDictArrayAccessor<'a, T>
where
    T: Array + NullableArrayAccessor + 'static,
{
    /// Inspects the given array to determine whether it can be treated as an array
    /// of the specified data type. The array must either:
    /// - Directly have the expected data type, or
    /// - Be a dictionary array whose value type matches the expected data type.
    ///
    /// Returns a wrapped native array if the type matches.
    /// Returns an error if the array type can't be treated as this datatype
    fn try_new_with_datatype(data_type: DataType, arr: &'a ArrayRef) -> Result<Self> {
        // if the type isn't a dictionary, we treat it as an unencoded array
        if *arr.data_type() == data_type {
            return Ok(Self::Native(
                arr.as_any()
                    .downcast_ref::<T>()
                    .expect("array can be downcast to it's native datatype"),
            ));
        }

        // determine if the type is a dictionary where the value is the desired datatype
        if let DataType::Dictionary(key, v) = arr.data_type() {
            if **v != data_type {
                return Err(Error::UnsupportedDictionaryValueType {
                    expect_oneof: vec![data_type],
                    actual: (**v).clone(),
                });
            }

            let result = match **key {
                DataType::UInt8 => Self::Dictionary8(DictionaryArrayAccessor::new(
                    arr.as_any()
                        .downcast_ref::<DictionaryArray<UInt8Type>>()
                        .expect("array can be downcast to DictionaryArray<UInt8Type"),
                )?),
                DataType::UInt16 => Self::Dictionary16(DictionaryArrayAccessor::new(
                    arr.as_any()
                        .downcast_ref::<DictionaryArray<UInt16Type>>()
                        .expect("array can be downcast to DictionaryArray<UInt16Type>"),
                )?),
                _ => {
                    return Err(Error::UnsupportedDictionaryKeyType {
                        expect_oneof: vec![DataType::UInt8, DataType::UInt16],
                        actual: (**key).clone(),
                    });
                }
            };

            return Ok(result);
        }

        Err(Error::InvalidListArray {
            expect_oneof: vec![
                data_type.clone(),
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(data_type.clone())),
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(data_type.clone())),
            ],
            actual: arr.data_type().clone(),
        })
    }

    /// returns wether the array is valid (not null) at the given index
    #[must_use]
    pub fn is_valid(&self, index: usize) -> bool {
        match self {
            Self::Dictionary16(d) => d.is_valid(index),
            Self::Dictionary8(d) => d.is_valid(index),
            Self::Native(d) => d.is_valid(index),
        }
    }

    /// returns the length of the array
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Native(d) => d.len(),
            Self::Dictionary8(d) => d.len(),
            Self::Dictionary16(d) => d.len(),
        }
    }

    /// returns whether the contained array is empty
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Native(d) => d.is_empty(),
            Self::Dictionary8(d) => d.is_empty(),
            Self::Dictionary16(d) => d.is_empty(),
        }
    }
}

impl<'a, V> MaybeDictArrayAccessor<'a, PrimitiveArray<V>>
where
    V: ArrowPrimitiveType,
{
    /// try to create a new instance from a primitive array
    ///
    /// returns an error if the column is an invalid type
    pub fn try_new(arr: &'a ArrayRef) -> Result<Self> {
        Self::try_new_with_datatype(V::DATA_TYPE, arr)
    }

    /// try to create a new instance from the column in the record batch.
    ///
    /// returns an error if the column does not exist or if the column is an invalid type
    pub fn try_new_for_column(record_batch: &'a RecordBatch, column_name: &str) -> Result<Self> {
        Self::try_new(get_required_array(record_batch, column_name)?)
    }

    /// returns the number of nulls in the contained array
    #[must_use]
    pub fn null_count(&self) -> usize {
        match self {
            Self::Dictionary16(d) => d.null_count(),
            Self::Dictionary8(d) => d.null_count(),
            Self::Native(n) => n.null_count(),
        }
    }
}

impl<'a> MaybeDictArrayAccessor<'a, BinaryArray> {
    pub(crate) fn try_new(arr: &'a ArrayRef) -> Result<Self> {
        Self::try_new_with_datatype(BinaryArray::DATA_TYPE, arr)
    }

    pub(crate) fn slice_at(&self, idx: usize) -> Option<&'a [u8]> {
        match self {
            Self::Dictionary16(dict) => dict.slice_at(idx),
            Self::Dictionary8(dict) => dict.slice_at(idx),
            Self::Native(bin_arr) => {
                if bin_arr.is_valid(idx) {
                    Some(bin_arr.value(idx))
                } else {
                    None
                }
            }
        }
    }
}

impl<'a> MaybeDictArrayAccessor<'a, FixedSizeBinaryArray> {
    pub(crate) fn try_new(arr: &'a ArrayRef, dims: i32) -> Result<Self> {
        Self::try_new_with_datatype(DataType::FixedSizeBinary(dims), arr)
    }

    pub(crate) fn slice_at(&self, idx: usize) -> Option<&'a [u8]> {
        match self {
            Self::Dictionary16(dict) => dict.slice_at(idx),
            Self::Dictionary8(dict) => dict.slice_at(idx),
            Self::Native(fsb_arr) => {
                if fsb_arr.is_valid(idx) {
                    Some(fsb_arr.value(idx))
                } else {
                    None
                }
            }
        }
    }
}

impl<'a> MaybeDictArrayAccessor<'a, StringArray> {
    /// Borrow a native or dictionary-encoded string array without materializing its values.
    pub fn try_new(arr: &'a ArrayRef) -> Result<Self> {
        Self::try_new_with_datatype(StringArray::DATA_TYPE, arr)
    }

    #[allow(dead_code)]
    pub(crate) fn try_new_for_column(
        record_batch: &'a RecordBatch,
        column_name: &str,
    ) -> Result<Self> {
        Self::try_new(get_required_array(record_batch, column_name)?)
    }

    /// Borrow the string at a row along with its dictionary key (`None` for native arrays),
    /// returning `None` for a null key or null dictionary value.
    #[must_use]
    pub fn key_and_str_at(&self, idx: usize) -> Option<(Option<usize>, &'a str)> {
        match self {
            Self::Dictionary16(dict) => dict
                .key_and_str_at(idx)
                .map(|(key, value)| (Some(key), value)),
            Self::Dictionary8(dict) => dict
                .key_and_str_at(idx)
                .map(|(key, value)| (Some(key), value)),
            Self::Native(str_arr) => str_arr.is_valid(idx).then(|| (None, str_arr.value(idx))),
        }
    }

    /// Borrow the string at a row, returning `None` for a null key or null dictionary value.
    #[must_use]
    pub fn str_at(&self, idx: usize) -> Option<&'a str> {
        self.key_and_str_at(idx).map(|(_, value)| value)
    }
}

#[allow(dead_code)]
pub(crate) type UInt32ArrayAccessor<'a> = MaybeDictArrayAccessor<'a, UInt32Array>;
pub(crate) type Int32ArrayAccessor<'a> = MaybeDictArrayAccessor<'a, Int32Array>;
/// Accessor for a native or dictionary-encoded 64-bit signed integer array.
pub type Int64ArrayAccessor<'a> = MaybeDictArrayAccessor<'a, Int64Array>;
/// Accessor for a native or dictionary-encoded UTF-8 string array.
pub type StringArrayAccessor<'a> = MaybeDictArrayAccessor<'a, StringArray>;
pub(crate) type FixedSizeBinaryArrayAccessor<'a> = MaybeDictArrayAccessor<'a, FixedSizeBinaryArray>;
pub(crate) type DurationNanosArrayAccessor<'a> =
    MaybeDictArrayAccessor<'a, DurationNanosecondArray>;

/// Iterator over an array that may be dictionary encoded
pub struct MaybeDictArrayIter<'a, V> {
    index: usize,
    inner: &'a MaybeDictArrayAccessor<'a, V>,
}

impl<'a, V> MaybeDictArrayIter<'a, V> {
    const fn new(inner: &'a MaybeDictArrayAccessor<'a, V>) -> Self {
        Self { index: 0, inner }
    }
}

impl<'a, V> Iterator for MaybeDictArrayIter<'a, V>
where
    V: Array + NullableArrayAccessor + 'static,
{
    type Item = Option<<V as NullableArrayAccessor>::Native>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.index >= self.inner.len() {
            return None;
        }

        let val = Some(self.inner.value_at(self.index));
        self.index += 1;

        val
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.inner.len() - self.index;
        (remaining, Some(remaining))
    }
}

impl<'a, V> ExactSizeIterator for MaybeDictArrayIter<'a, V>
where
    V: Array + NullableArrayAccessor + 'static,
{
    #[inline]
    fn len(&self) -> usize {
        self.inner.len() - self.index
    }
}

/// generic adapter for accessing values of DictionaryArray
pub struct DictionaryArrayAccessor<'a, K, V>
where
    K: ArrowDictionaryKeyType,
{
    inner: &'a DictionaryArray<K>,
    value: &'a V,
}

impl<'a, K, V> DictionaryArrayAccessor<'a, K, V>
where
    K: ArrowDictionaryKeyType,
{
    /// Borrows the underlying Arrow [`DictionaryArray`].
    #[must_use]
    pub const fn inner(&self) -> &'a DictionaryArray<K> {
        self.inner
    }

    /// Borrows the downcast dictionary values array.
    #[must_use]
    pub const fn values(&self) -> &'a V {
        self.value
    }
}

impl<'a, K, V> DictionaryArrayAccessor<'a, K, V>
where
    K: ArrowDictionaryKeyType,
    V: Array + NullableArrayAccessor + 'static,
{
    pub(crate) fn new(dict: &'a DictionaryArray<K>) -> Result<Self> {
        let value =
            dict.values()
                .as_any()
                .downcast_ref::<V>()
                .ok_or_else(|| Error::InvalidListArray {
                    expect_oneof: Vec::new(),
                    actual: dict.values().data_type().clone(),
                })?;
        Ok(Self { inner: dict, value })
    }

    pub(crate) fn value_at(&self, idx: usize) -> Option<V::Native> {
        if self.inner.is_valid(idx) {
            let offset = self
                .inner
                .key(idx)
                .expect("dictionary should be valid at index");
            self.value.value_at(offset)
        } else {
            None
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    pub(crate) fn null_count(&self) -> usize {
        self.inner.null_count()
    }

    pub(crate) fn is_valid(&self, index: usize) -> bool {
        self.inner.is_valid(index)
    }
}

impl<'a, K> DictionaryArrayAccessor<'a, K, BinaryArray>
where
    K: ArrowDictionaryKeyType,
{
    pub(crate) fn slice_at(&self, idx: usize) -> Option<&'a [u8]> {
        if self.inner.is_valid(idx) {
            let offset = self
                .inner
                .key(idx)
                .expect("dictionary should be valid at index");
            Some(self.value.value(offset))
        } else {
            None
        }
    }
}

impl<'a, K> DictionaryArrayAccessor<'a, K, FixedSizeBinaryArray>
where
    K: ArrowDictionaryKeyType,
{
    pub(crate) fn slice_at(&self, idx: usize) -> Option<&'a [u8]> {
        if self.inner.is_valid(idx) {
            let offset = self
                .inner
                .key(idx)
                .expect("dictionary should be valid at index");
            Some(self.value.value(offset))
        } else {
            None
        }
    }
}

impl<'a, K> DictionaryArrayAccessor<'a, K, StringArray>
where
    K: ArrowDictionaryKeyType,
{
    pub(crate) fn key_and_str_at(&self, idx: usize) -> Option<(usize, &'a str)> {
        let key = self.inner.key(idx)?;
        self.value
            .is_valid(key)
            .then(|| (key, self.value.value(key)))
    }
}

/// Helper for accessing columns of a struct array
///
/// Methods return various errors into this crate's Error type if
/// if callers requirements for the struct columns are not met (for
/// example `ColumnDataTypeMismatch`)
pub struct StructColumnAccessor<'a> {
    inner: &'a StructArray,
}

impl<'a> StructColumnAccessor<'a> {
    pub(crate) const fn new(arr: &'a StructArray) -> Self {
        Self { inner: arr }
    }

    pub(crate) fn primitive_column<T: ArrowPrimitiveType + 'static>(
        &self,
        column_name: &str,
    ) -> Result<&'a PrimitiveArray<T>> {
        self.primitive_column_op(column_name)?
            .ok_or_else(|| Error::ColumnNotFound {
                name: column_name.to_string(),
            })
    }

    pub(crate) fn primitive_column_op<T: ArrowPrimitiveType + 'static>(
        &self,
        column_name: &str,
    ) -> Result<Option<&'a PrimitiveArray<T>>> {
        self.inner
            .column_by_name(column_name)
            .map(|arr| {
                arr.as_any()
                    .downcast_ref::<PrimitiveArray<T>>()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: column_name.to_string(),
                        expect: T::DATA_TYPE,
                        actual: arr.data_type().clone(),
                    })
            })
            .transpose()
    }

    pub(crate) fn bool_column_op(&self, column_name: &str) -> Result<Option<&'a BooleanArray>> {
        self.inner
            .column_by_name(column_name)
            .map(|arr| {
                arr.as_any()
                    .downcast_ref()
                    .ok_or_else(|| Error::ColumnDataTypeMismatch {
                        name: column_name.to_string(),
                        expect: DataType::Boolean,
                        actual: arr.data_type().clone(),
                    })
            })
            .transpose()
    }

    pub(crate) fn string_column_op(
        &self,
        column_name: &str,
    ) -> Result<Option<StringArrayAccessor<'a>>> {
        self.inner
            .column_by_name(column_name)
            .map(StringArrayAccessor::try_new)
            .transpose()
    }

    pub(crate) fn byte_array_column_op(
        &self,
        column_name: &str,
    ) -> Result<Option<ByteArrayAccessor<'a>>> {
        self.inner
            .column_by_name(column_name)
            .map(ByteArrayAccessor::try_new)
            .transpose()
    }

    pub(crate) fn int32_column_op(
        &self,
        column_name: &str,
    ) -> Result<Option<Int32ArrayAccessor<'a>>> {
        self.inner
            .column_by_name(column_name)
            .map(Int32ArrayAccessor::try_new)
            .transpose()
    }

    pub(crate) fn int64_column_op(
        &self,
        column_name: &str,
    ) -> Result<Option<Int64ArrayAccessor<'a>>> {
        self.inner
            .column_by_name(column_name)
            .map(Int64ArrayAccessor::try_new)
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use crate::arrays::{NullableArrayAccessor, StringArrayAccessor};
    use arrow::array::{ArrayRef, DictionaryArray};
    use arrow::datatypes::UInt16Type;
    use std::sync::Arc;

    #[test]
    fn test_dictionary_accessor() {
        let expected: DictionaryArray<UInt16Type> = vec!["a", "a", "b", "c"].into_iter().collect();
        let dict = Arc::new(expected) as ArrayRef;
        let accessor = StringArrayAccessor::try_new(&dict).unwrap();
        assert_eq!("a", accessor.value_at(0).unwrap());
        assert_eq!("a", accessor.value_at(1).unwrap());
        assert_eq!("b", accessor.value_at(2).unwrap());
        assert_eq!("c", accessor.value_at(3).unwrap());
    }

    /// Scenario: Native and sliced u8/u16 dictionary string arrays contain valid strings, empty
    /// strings, null keys, and keys referencing null dictionary values.
    /// Guarantees: `key_and_str_at` and `str_at` share identical null handling and return dictionary
    /// keys only for dictionary-encoded arrays.
    #[test]
    fn test_string_accessor_key_and_str_at() {
        use arrow::array::{StringArray, UInt8Array, UInt16Array};
        use arrow::datatypes::UInt8Type;

        let native: ArrayRef = Arc::new(StringArray::from(vec![
            Some("skip"),
            Some("a"),
            None,
            Some(""),
            None,
        ]));
        let native_slice = native.slice(1, 4);
        let native_accessor = StringArrayAccessor::try_new(&native_slice).unwrap();
        assert_eq!(native_accessor.key_and_str_at(0), Some((None, "a")));
        assert_eq!(native_accessor.str_at(0), Some("a"));
        assert_eq!(native_accessor.key_and_str_at(1), None);
        assert_eq!(native_accessor.str_at(1), None);
        assert_eq!(native_accessor.key_and_str_at(2), Some((None, "")));
        assert_eq!(native_accessor.str_at(2), Some(""));
        assert_eq!(native_accessor.key_and_str_at(3), None);
        assert_eq!(native_accessor.str_at(3), None);

        let values = Arc::new(StringArray::from(vec![
            Some("skip"),
            Some("a"),
            None,
            Some(""),
        ]));
        let dict8: ArrayRef = Arc::new(
            DictionaryArray::<UInt8Type>::try_new(
                UInt8Array::from(vec![Some(0), Some(1), None, Some(3), Some(2)]),
                values.clone(),
            )
            .unwrap(),
        );
        let dict16: ArrayRef = Arc::new(
            DictionaryArray::<UInt16Type>::try_new(
                UInt16Array::from(vec![Some(0), Some(1), None, Some(3), Some(2)]),
                values,
            )
            .unwrap(),
        );
        for dict in [dict8.slice(1, 4), dict16.slice(1, 4)] {
            let accessor = StringArrayAccessor::try_new(&dict).unwrap();
            assert_eq!(accessor.key_and_str_at(0), Some((Some(1), "a")));
            assert_eq!(accessor.str_at(0), Some("a"));
            assert_eq!(accessor.key_and_str_at(1), None);
            assert_eq!(accessor.str_at(1), None);
            assert_eq!(accessor.key_and_str_at(2), Some((Some(3), "")));
            assert_eq!(accessor.str_at(2), Some(""));
            assert_eq!(accessor.key_and_str_at(3), None);
            assert_eq!(accessor.str_at(3), None);
        }
    }
}
