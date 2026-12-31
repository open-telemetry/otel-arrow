// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! this module contains base types for enabling dictionary encoding with the adaptive array
//! builder. The adaptive array builder will try to use the smallest dictionary index possible
//! when building array using dictionary encoding and will interact with the types in this module
//! to building the dictionary and upgrading the index type on overflows.

use std::sync::Arc;

use arrow::{
    array::{Array, ArrayRef, ArrowPrimitiveType, DictionaryArray},
    datatypes::{ArrowDictionaryKeyType, UInt8Type, UInt16Type},
    error::ArrowError,
};
use replace_with::replace_with_or_abort_and_return;

use crate::{
    arrays::NullableArrayAccessor,
    encode::record::array::{ArrayAppend, ArrayAppendNulls, ArrayLen, CheckedArrayAppend},
};

use super::ArrayBuilderConstructor;

#[derive(thiserror::Error, Debug)]
pub enum DictionaryBuilderError {
    #[error("dict overflow")]
    DictOverflow,
}

pub type Result<T> = std::result::Result<T, DictionaryBuilderError>;

// This is the base trait for array builder implementations that are
// used to construct dictionary arrays
pub trait DictionaryArrayAppend: ArrayAppendNulls {
    type Native;

    // Append a new value to the dictionary, and return the index of the keys array. The returned
    // index can be used by AdaptiveDictionaryBuilder to determine if the dictionary overflows.
    //
    // If the implementing builder can determine internally that the dictionary would overflow,
    // it can also return `DictOverflow` error
    //
    // If the underlying call can fail due to some invalid value of type `Native`, then the
    // underlying builder should implemented `CheckedDictionaryAppend instead`
    fn append_value(&mut self, value: &Self::Native) -> Result<usize>;

    /// Append the value to the dictionary `n` times.
    ///
    /// The return value/error handling semantics are the same as `append_value`
    fn append_values(&mut self, value: &Self::Native, n: usize) -> Result<usize>;
}

// This is the base trait for array builder implementations that are used to construct dictionary
// arrays for types where the call to append could fail.
pub trait CheckedDictionaryArrayAppend: ArrayAppendNulls {
    type Native;

    // see comments on `DictionaryArrayAppend::append_value` for info about the returned value.
    fn append_value(&mut self, value: &Self::Native) -> checked::Result<usize>;
}

/// this trait can be implemented by types that can receive a value to append as a type of str.
///
/// This is mainly useful to avoid copies when calling types that implement ArrayAppend with a
/// Native type of String, if the caller already has a str.
pub trait DictionaryArrayAppendStr {
    /// Append a value of type str to the builder
    fn append_str(&mut self, value: &str) -> Result<usize>;

    /// Append the value to the builder `n` times
    fn append_str_n(&mut self, value: &str, n: usize) -> Result<usize>;
}

/// this trait can be implemented by types that can receive a value to append as a type of `&[T]`.
///
/// This is mainly useful to avoid copies when calling types that implement ArrayAppend with a
/// Native type of Vec<u8>, if the caller already has a byte slice of &[u8]
pub trait DictionaryArrayAppendSlice {
    type Native;

    /// append a slice of T to the builder. Note that this does not append an individual
    /// element for each value in the slice, it appends the slice as a single row
    fn append_slice(&mut self, val: &[Self::Native]) -> Result<usize>;

    /// append the slice to the builder `n` times.
    fn append_slice_n(&mut self, val: &[Self::Native], n: usize) -> Result<usize>;
}

/// checked variant of DictionaryArrayAppendSlice for values that can return an error
pub trait CheckedDictionaryAppendSlice {
    type Native;

    /// append a slice of T to the builder. Note that this does not append an individual
    /// element for each value in the slice, it appends the slice as a single row
    fn append_slice(&mut self, val: &[Self::Native]) -> checked::Result<usize>;

    /// append the slice to the builder `n` times.
    fn append_slice_n(&mut self, val: &[Self::Native], n: usize) -> checked::Result<usize>;
}

// This is the error type for the result that is returned by CheckedDictionaryArrayAppend trait.
// It is the same as the error type for the regular `DictionaryArrayAppend` but with an extra
// variant containing the underlying arrow error.
pub mod checked {
    use super::*;

    // The checked form of dictionary overflow error.
    #[derive(thiserror::Error, Debug)]
    pub enum DictionaryBuilderError {
        #[error("dict overflow")]
        DictOverflow,

        #[error("checked builder error")]
        CheckedBuilderError {
            #[from]
            source: ArrowError,
        },
    }

    pub type Result<T> = std::result::Result<T, DictionaryBuilderError>;
}

pub trait DictionaryBuilder<K>
where
    K: ArrowDictionaryKeyType,
{
    fn finish(&mut self) -> DictionaryArray<K>;
}

// This trait is used to help the AdaptiveDictionaryBuilder to convert the dictionary
// array constructed by the underlying builder to the native type. It will use the
// associated `Accessor` type to downcast the values array, so by implementing this trait
// implementations of `DictionaryArrayBuilder` have a way to signal to
// `AdaptiveDictionaryBuilder` what is the underlying type of the values array.
pub trait ConvertToNativeHelper {
    type Accessor;
}

// Implementations of this trait are used to upgrade from a builder for a dictionary
// keyed by a smaller index type into a larger type. E.g. a builder for
// DictionaryArray<u8> -> DictionaryArray<u16>
pub trait UpdateDictionaryIndexInto<T> {
    fn upgrade_into(self) -> T;
}

pub struct DictionaryOptions {
    pub max_cardinality: u16,
    pub min_cardinality: u16,
    // TODO there's something called reset_threshold in the golang code
    // that maybe we need to add here?
}

impl DictionaryOptions {
    /// Create a options that configure the dictionary to start off using u8 keys, but allow
    /// upgrade to u16 keys if the dictionary overflows
    pub const fn dict8() -> Self {
        Self {
            max_cardinality: u16::MAX,
            min_cardinality: 0,
        }
    }

    /// Create options that configure the dictionary to start off using u16 keys
    pub const fn dict16() -> Self {
        Self {
            max_cardinality: u16::MAX,
            min_cardinality: u16::MAX,
        }
    }
}

enum DictIndexVariant<T8, T16> {
    UInt8(T8),
    UInt16(T16),
}

pub struct AdaptiveDictionaryBuilder<T8, T16> {
    max_cardinality: u16,
    variant: DictIndexVariant<T8, T16>,

    // This is the index of the key array in the builder at which an
    // overflow was detected. This will be set when the underlying builder
    // could not detect a-priori that inserting the value would cause an
    // an overflow e.g. b/c it didn't know about this parent builder's
    // max_cardinality.
    overflow_index: Option<usize>,
}

impl<T, T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: ArrayBuilderConstructor<Args = T>,
    T16: ArrayBuilderConstructor<Args = T>,
{
    pub fn new(options: &DictionaryOptions, constructor_args: T) -> Self {
        Self::with_entries_hint(options, constructor_args, 0)
    }

    /// Like [`Self::new`], but sizes a builder that starts with u16 keys for about
    /// `entries_hint` distinct values.
    pub fn with_entries_hint(
        options: &DictionaryOptions,
        constructor_args: T,
        entries_hint: usize,
    ) -> Self {
        let entries_hint = entries_hint.min(usize::from(options.max_cardinality));

        // choose the default dictionary index type to be the smallest that can
        // hold the min cardinality
        let variant = if options.min_cardinality <= u8::MAX.into() {
            DictIndexVariant::UInt8(T8::new(constructor_args))
        } else {
            DictIndexVariant::UInt16(T16::with_entries_hint(constructor_args, entries_hint))
        };

        Self {
            max_cardinality: options.max_cardinality,
            variant,
            overflow_index: None,
        }
    }
}

impl<T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: UpdateDictionaryIndexInto<T16>,
    T16: ArrayBuilderConstructor,
{
    fn upgrade_key(&mut self) -> Result<()> {
        // we use `replace_with..` here so we can temporarily take the inner variant and compute
        // the new variant using upgrade_into(), which takes an owned self.
        replace_with_or_abort_and_return(&mut self.variant, |curr| {
            match curr {
                DictIndexVariant::UInt8(u8_builder) => {
                    // if the max cardinality is less than what the next bigger
                    // index type can hold, we don't want to upgrade
                    if self.max_cardinality <= u8::MAX.into() {
                        return (
                            Err(DictionaryBuilderError::DictOverflow),
                            DictIndexVariant::UInt8(u8_builder),
                        );
                    }

                    let next_bigger = u8_builder.upgrade_into();
                    (Ok(()), DictIndexVariant::UInt16(next_bigger))
                }

                // in this case, the variant is not the u8 builder, so it cannot be upgraded
                curr => (Err(DictionaryBuilderError::DictOverflow), curr),
            }
        })
    }
}

impl<T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: ArrayLen,
    T16: ArrayLen,
{
    /// Returns the number of elements appended to the dictionary builder.
    pub fn len(&self) -> usize {
        match &self.variant {
            DictIndexVariant::UInt8(b) => b.len(),
            DictIndexVariant::UInt16(b) => b.len(),
        }
    }
}

impl<T, T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: DictionaryBuilder<UInt8Type> + ConvertToNativeHelper,
    <T8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
    T16: DictionaryBuilder<UInt16Type> + ConvertToNativeHelper,
    <T16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
{
    pub fn to_native<TN>(&mut self, builder: &mut TN)
    where
        TN: ArrayAppend<Native = T>,
    {
        // safety: we're OK to call expect() here because UncheckedArrayAdapter will never return Error
        // which means populate_native_builder will also not return an error
        self.to_native_checked(&mut UncheckedArrayBuilderAdapter { inner: builder })
            .expect("can convert to native");
    }

    pub fn to_native_checked<TN>(&mut self, builder: &mut TN) -> std::result::Result<(), ArrowError>
    where
        TN: CheckedArrayAppend<Native = T>,
    {
        match &mut self.variant {
            DictIndexVariant::UInt8(dict_builder) => {
                let result = dict_builder.finish();
                populate_native_builder::<_, UInt8Type, <T8 as ConvertToNativeHelper>::Accessor, _>(
                    &result,
                    builder,
                    self.overflow_index,
                )
            }

            DictIndexVariant::UInt16(dict_builder) => {
                let result = dict_builder.finish();
                populate_native_builder::<_, UInt16Type, <T16 as ConvertToNativeHelper>::Accessor, _>(
                    &result,
                    builder,
                    self.overflow_index,
                )
            }
        }
    }
}

/// Simple adapter for treating an array builder that implements `ArrayAppend` as an implementer
/// of `CheckedArrayAppend`. This is helpful so we don't need separate implementations of methods
/// in this crate that might need to call append (like `populate_native_builder`).
pub(crate) struct UncheckedArrayBuilderAdapter<'a, T>
where
    T: ArrayAppend,
{
    pub(crate) inner: &'a mut T,
}

impl<T> CheckedArrayAppend for UncheckedArrayBuilderAdapter<'_, T>
where
    T: ArrayAppend,
{
    type Native = T::Native;

    fn append_value(&mut self, value: &Self::Native) -> std::result::Result<(), ArrowError> {
        self.inner.append_value(value);
        Ok(())
    }
}

impl<T> ArrayAppendNulls for UncheckedArrayBuilderAdapter<'_, T>
where
    T: ArrayAppend,
{
    fn append_null(&mut self) {
        self.inner.append_null();
    }

    fn append_nulls(&mut self, n: usize) {
        self.inner.append_nulls(n);
    }
}

// This helper function populates the native builder from the dict values in a way
// that is generic over the type of dictionary key
fn populate_native_builder<T, K, V, TN>(
    dict_arr: &DictionaryArray<K>,
    builder: &mut TN,
    overflow_index: Option<usize>,
) -> std::result::Result<(), ArrowError>
where
    TN: CheckedArrayAppend<Native = T>,
    K: ArrowDictionaryKeyType,
    <K as ArrowPrimitiveType>::Native: Into<usize>,
    V: NullableArrayAccessor<Native = T> + 'static,
{
    let keys = dict_arr.keys();
    // safety: in the places this method is called, the type constraints are enforced
    // in a way that this cast should be safe
    let values = dict_arr
        .values()
        .as_any()
        .downcast_ref::<V>()
        .expect("expect dictionary value types match native builder type");

    for i in 0..dict_arr.len() {
        if !keys.is_valid(i) {
            builder.append_null();
        } else {
            let key = keys.value(i);
            let index = key.into();

            // break if we find the index that caused the overflow
            if overflow_index == Some(index) {
                break;
            }

            // safety: we've already checked that the key at this index is valid
            let value = values
                .value_at(index)
                .expect("expect index in dict values array to be valid");
            builder.append_value(&value)?;
        }
    }

    Ok(())
}

impl<T, T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: DictionaryArrayAppend<Native = T> + UpdateDictionaryIndexInto<T16>,
    T16: DictionaryArrayAppend<Native = T> + ArrayBuilderConstructor,
{
    pub fn append_value(&mut self, value: &T) -> Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_value(value),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_value(value),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    // retry in the next loop iteration
                }
            }
        }
    }

    pub fn append_value_n(&mut self, value: &T, n: usize) -> Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_values(value, n),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_values(value, n),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    // retry in the next loop iteration
                }
            }
        }
    }
}

impl<T8, TD16> AdaptiveDictionaryBuilder<T8, TD16>
where
    T8: DictionaryArrayAppendStr + UpdateDictionaryIndexInto<TD16>,
    TD16: DictionaryArrayAppendStr + ArrayBuilderConstructor,
{
    pub fn append_str(&mut self, value: &str) -> Result<usize> {
        loop {
            let result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_str(value),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_str(value),
            };

            match result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    continue;
                }
            }
        }
    }

    // TODO delete this method in future if it turns out to never be useful
    #[allow(dead_code)]
    pub fn append_str_n(&mut self, value: &str, n: usize) -> Result<usize> {
        loop {
            let result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_str_n(value, n),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_str_n(value, n),
            };

            match result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    continue;
                }
            }
        }
    }
}

impl<T, T8, TD16> AdaptiveDictionaryBuilder<T8, TD16>
where
    T8: DictionaryArrayAppendSlice<Native = T> + UpdateDictionaryIndexInto<TD16>,
    TD16: DictionaryArrayAppendSlice<Native = T> + ArrayBuilderConstructor,
{
    pub fn append_slice(&mut self, value: &[T]) -> Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_slice(value),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_slice(value),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        // overflow occurred after a successful insert
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    // retry after upgrading
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn append_slice_n(&mut self, value: &[T], n: usize) -> Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_slice_n(value, n),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_slice_n(value, n),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        // overflow occurred after a successful insert
                        self.overflow_index = Some(index);
                        return Err(DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key()?;
                    // retry after upgrading
                }
            }
        }
    }
}

impl<T, T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: CheckedDictionaryArrayAppend<Native = T> + UpdateDictionaryIndexInto<T16>,
    T16: CheckedDictionaryArrayAppend<Native = T> + ArrayBuilderConstructor,
{
    pub fn append_value_checked(&mut self, value: &T) -> checked::Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_value(value),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_value(value),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(checked::DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }

                Err(checked::DictionaryBuilderError::DictOverflow) => {
                    // try to upgrade and continue loop
                    self.upgrade_key().map_err(|err| match err {
                        DictionaryBuilderError::DictOverflow => {
                            checked::DictionaryBuilderError::DictOverflow {}
                        }
                    })?;
                }

                // return any other error immediately
                other => return other,
            }
        }
    }
}

impl<T, T8, TD16> AdaptiveDictionaryBuilder<T8, TD16>
where
    T8: CheckedDictionaryAppendSlice<Native = T> + UpdateDictionaryIndexInto<TD16>,
    TD16: CheckedDictionaryAppendSlice<Native = T> + ArrayBuilderConstructor,
{
    pub fn append_slice_checked(&mut self, value: &[T]) -> checked::Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_slice(value),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_slice(value),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(checked::DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(checked::DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key().map_err(|err| match err {
                        DictionaryBuilderError::DictOverflow => {
                            checked::DictionaryBuilderError::DictOverflow {}
                        }
                    })?;
                    // continue the loop and retry
                }
                other => return other,
            }
        }
    }

    pub fn append_slice_n_checked(&mut self, value: &[T], n: usize) -> checked::Result<usize> {
        loop {
            let append_result = match &mut self.variant {
                DictIndexVariant::UInt8(dict_builder) => dict_builder.append_slice_n(value, n),
                DictIndexVariant::UInt16(dict_builder) => dict_builder.append_slice_n(value, n),
            };

            match append_result {
                Ok(index) => {
                    if index + 1 > self.max_cardinality as usize {
                        self.overflow_index = Some(index);
                        return Err(checked::DictionaryBuilderError::DictOverflow {});
                    }
                    return Ok(index);
                }
                Err(checked::DictionaryBuilderError::DictOverflow) => {
                    self.upgrade_key().map_err(|err| match err {
                        DictionaryBuilderError::DictOverflow => {
                            checked::DictionaryBuilderError::DictOverflow {}
                        }
                    })?;
                    // continue the loop and retry
                }
                other => return other,
            }
        }
    }
}

impl<T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: ArrayAppendNulls,
    T16: ArrayAppendNulls,
{
    pub fn append_null(&mut self) {
        match &mut self.variant {
            DictIndexVariant::UInt8(dict_builder) => dict_builder.append_null(),
            DictIndexVariant::UInt16(dict_builder) => dict_builder.append_null(),
        }
    }

    pub fn append_nulls(&mut self, n: usize) {
        match &mut self.variant {
            DictIndexVariant::UInt8(dict_builder) => dict_builder.append_nulls(n),
            DictIndexVariant::UInt16(dict_builder) => dict_builder.append_nulls(n),
        }
    }
}

impl<T8, T16> AdaptiveDictionaryBuilder<T8, T16>
where
    T8: DictionaryBuilder<UInt8Type>,
    T16: DictionaryBuilder<UInt16Type>,
{
    pub fn finish(&mut self) -> ArrayRef {
        match &mut self.variant {
            DictIndexVariant::UInt8(u8_dict_builder) => Arc::new(u8_dict_builder.finish()),
            DictIndexVariant::UInt16(u16_dict_builder) => Arc::new(u16_dict_builder.finish()),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use std::sync::Arc;

    use arrow::array::{
        BinaryDictionaryBuilder, FixedSizeBinaryDictionaryBuilder, PrimitiveDictionaryBuilder,
        StringArray, StringBuilder, StringDictionaryBuilder, UInt8Array, UInt16Array,
        UInt16DictionaryArray,
    };
    use arrow::datatypes::{DataType, Int64Type, UInt8Type, UInt16Type};
    use prost::Message;

    type TestDictBuilder = AdaptiveDictionaryBuilder<
        StringDictionaryBuilder<UInt8Type>,
        StringDictionaryBuilder<UInt16Type>,
    >;

    fn test_dict_builder_generic<T, TArgs, TD8, TD16>(
        array_builder_factory: impl Fn(&DictionaryOptions) -> AdaptiveDictionaryBuilder<TD8, TD16>,
        values_generator: impl Fn(usize) -> T,
        expected_values_type: DataType,
    ) where
        T: PartialEq + std::fmt::Debug,
        TD8: ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper
            + DictionaryBuilder<UInt8Type>
            + DictionaryArrayAppend<Native = T>
            + UpdateDictionaryIndexInto<TD16>,
        <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
        TD16: ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper
            + DictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt16Type>,
    {
        // test basic dictionary building:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: u8::MAX.into(),
        });
        let index = dict_builder.append_value(&values_generator(0)).unwrap();
        assert_eq!(index, 0);
        let index = dict_builder.append_value(&values_generator(0)).unwrap();
        assert_eq!(index, 0);
        let index = dict_builder.append_value(&values_generator(1)).unwrap();
        assert_eq!(index, 1);

        let result = dict_builder.finish();

        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(expected_values_type.clone())
            )
        );

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(dict_keys, &UInt8Array::from_iter_values(vec![0, 0, 1]));
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(dict_values.value_at(0).unwrap(), values_generator(0));
        assert_eq!(dict_values.value_at(1).unwrap(), values_generator(1));

        // test overflow:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: u8::MAX.into(),
        });

        for i in 0..257 {
            let value = values_generator(i);
            let index = dict_builder.append_value(&value).unwrap();
            assert_eq!(index, i);
        }

        let result = dict_builder.finish();

        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(expected_values_type))
        );

        // check that the dictionary is the correct type
        let dict_array = result.as_any().downcast_ref::<UInt16DictionaryArray>();
        assert!(dict_array.is_some(), "Expected a UInt16DictionaryArray");
    }

    #[test]
    fn test_dict_builder() {
        // test string
        test_dict_builder_generic(
            |opts| {
                AdaptiveDictionaryBuilder::<
                    StringDictionaryBuilder<UInt8Type>,
                    StringDictionaryBuilder<UInt16Type>,
                >::new(opts, ())
            },
            |i| i.to_string(),
            DataType::Utf8,
        );

        // test primitive:
        test_dict_builder_generic(
            |opts| {
                AdaptiveDictionaryBuilder::<
                    PrimitiveDictionaryBuilder<UInt8Type, Int64Type>,
                    PrimitiveDictionaryBuilder<UInt16Type, Int64Type>,
                >::new(opts, ())
            },
            |i| i as i64,
            DataType::Int64,
        );

        // test binary
        test_dict_builder_generic(
            |opts| {
                AdaptiveDictionaryBuilder::<
                    BinaryDictionaryBuilder<UInt8Type>,
                    BinaryDictionaryBuilder<UInt16Type>,
                >::new(opts, ())
            },
            |i| format!("{i:?}").encode_to_vec(),
            DataType::Binary,
        );
    }

    fn test_checked_dict_builder_generic<T, TArgs, TD8, TD16>(
        array_builder_factory: impl Fn(&DictionaryOptions) -> AdaptiveDictionaryBuilder<TD8, TD16>,
        values_generator: impl Fn(usize) -> T,
        invalid_values_generator: impl Fn(usize) -> T,
        expected_values_type: DataType,
    ) where
        T: PartialEq + std::fmt::Debug,
        TD8: ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper
            + DictionaryBuilder<UInt8Type>
            + CheckedDictionaryArrayAppend<Native = T>
            + UpdateDictionaryIndexInto<TD16>,
        <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
        TD16: ArrayBuilderConstructor<Args = TArgs>
            + CheckedDictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt16Type>,
    {
        // test basic dictionary building:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: u8::MAX.into(),
        });
        let index = dict_builder
            .append_value_checked(&values_generator(0))
            .unwrap();
        assert_eq!(index, 0);
        let index = dict_builder
            .append_value_checked(&values_generator(0))
            .unwrap();
        assert_eq!(index, 0);
        let index = dict_builder
            .append_value_checked(&values_generator(1))
            .unwrap();
        assert_eq!(index, 1);

        let result = dict_builder.finish();

        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(expected_values_type.clone())
            )
        );

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(dict_keys, &UInt8Array::from_iter_values(vec![0, 0, 1]));
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(dict_values.value_at(0).unwrap(), values_generator(0));
        assert_eq!(dict_values.value_at(1).unwrap(), values_generator(1));

        // test overflow:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: 1 + u8::MAX as u16,
        });

        for i in 0..257 {
            let value = values_generator(i);
            let index = dict_builder.append_value_checked(&value).unwrap();
            assert_eq!(index, i);
        }

        let result = dict_builder.finish();

        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(expected_values_type))
        );

        // check that the dictionary is the correct type
        let dict_array = result.as_any().downcast_ref::<UInt16DictionaryArray>();
        assert!(dict_array.is_some(), "Expected a UInt16DictionaryArray");

        // check will return the expected error if we pass in a bad value:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: u8::MAX.into(),
        });
        let result = dict_builder.append_value_checked(&invalid_values_generator(0));
        let err = result.unwrap_err();
        assert!(matches!(
            err,
            checked::DictionaryBuilderError::CheckedBuilderError { source: _ }
        ));

        // check will overflow eventually when too many values added:
        let mut dict_builder = array_builder_factory(&DictionaryOptions {
            max_cardinality: u16::MAX,
            min_cardinality: 1,
        });
        for i in 0..(u16::MAX as usize) {
            let value = values_generator(i);
            let index = dict_builder.append_value_checked(&value).unwrap();
            assert_eq!(index, i);
        }
        let result = dict_builder.append_value_checked(&values_generator(1 + u16::MAX as usize));
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, checked::DictionaryBuilderError::DictOverflow));
    }

    #[test]
    fn test_checked_dict_builder() {
        // test binary
        test_checked_dict_builder_generic(
            |opts| {
                AdaptiveDictionaryBuilder::<
                    FixedSizeBinaryDictionaryBuilder<UInt8Type>,
                    FixedSizeBinaryDictionaryBuilder<UInt16Type>,
                >::new(opts, 3)
            },
            |i| vec![(i >> 16) as u8, (i >> 8) as u8, i as u8],
            |_| vec![0],
            DataType::FixedSizeBinary(3),
        );
    }

    #[test]
    fn test_dict_max_cardinality() {
        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: u8::MAX as u16 + 1,
                min_cardinality: u8::MAX as u16 + 1,
            },
            (),
        );

        for i in 0..u8::MAX {
            let _ = dict_builder.append_value(&i.to_string()).unwrap();
        }

        // this should be fine
        let _ = dict_builder.append_value(&"a".to_string()).unwrap();

        // should overflow the max cardinality
        let result = dict_builder.append_value(&"b".to_string());
        assert!(
            result.is_err(),
            "Expected an error due to exceeding max cardinality"
        );
        assert!(
            matches!(result.unwrap_err(), DictionaryBuilderError::DictOverflow),
            "Expected a DictOverflow error"
        );
    }

    /// Scenario: A u16-keyed binary dictionary limited to 2,000 values is created with a `usize::MAX` entries hint.
    /// Guarantees: The reservation is clamped to the cardinality limit, and the dictionary still accepts exactly that many distinct values.
    #[test]
    fn oversized_entries_hint_is_clamped_to_max_cardinality() {
        let max_cardinality = 2000;
        let mut dict_builder = AdaptiveDictionaryBuilder::<
            BinaryDictionaryBuilder<UInt8Type>,
            BinaryDictionaryBuilder<UInt16Type>,
        >::with_entries_hint(
            &DictionaryOptions {
                max_cardinality,
                min_cardinality: u16::MAX,
            },
            (),
            usize::MAX,
        );

        for i in 0..max_cardinality {
            let index = dict_builder.append_slice(&i.to_le_bytes()).unwrap();
            assert_eq!(index, usize::from(i));
        }
        assert!(matches!(
            dict_builder.append_slice(&max_cardinality.to_le_bytes()),
            Err(DictionaryBuilderError::DictOverflow)
        ));
    }

    #[test]
    fn test_dict_min_cardinality() {
        // test that we can force the dictionary index to be bigger type than is needed
        // by specifying the min cardinality.
        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: u16::MAX,
                min_cardinality: u16::MAX,
            },
            (),
        );

        let _ = dict_builder.append_value(&"a".to_string()).unwrap();
        let _ = dict_builder.append_value(&"a".to_string()).unwrap();
        let _ = dict_builder.append_value(&"b".to_string()).unwrap();

        let result = dict_builder.finish();

        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8))
        );

        let mut expected_dict_values = StringBuilder::new();
        expected_dict_values.append_value("a");
        expected_dict_values.append_value("b");
        let expected_dict_keys = UInt16Array::from_iter_values(vec![0, 0, 1]);
        let expected =
            UInt16DictionaryArray::new(expected_dict_keys, Arc::new(expected_dict_values.finish()));

        assert_eq!(
            result
                .as_any()
                .downcast_ref::<UInt16DictionaryArray>()
                .unwrap(),
            &expected
        );
    }

    #[test]
    fn test_dict_arbitrary_max_cardinality() {
        // check that we support a max-cardinality that is arbitrarily aligned
        // e.g. not necessarily alighed to u8/u16 max values
        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            },
            (),
        );

        let _ = dict_builder.append_value(&"a".to_string()).unwrap();
        let _ = dict_builder.append_value(&"b".to_string()).unwrap();
        let _ = dict_builder.append_value(&"c".to_string()).unwrap();
        let _ = dict_builder.append_value(&"d".to_string()).unwrap();

        // this should be OK, we are re-adding an existing value so it should not
        // affect the size of the dictionary
        let _ = dict_builder.append_value(&"d".to_string()).unwrap();

        // this should exceed the max cardinality:
        let result = dict_builder.append_value(&"e".to_string());

        assert!(
            matches!(result.unwrap_err(), DictionaryBuilderError::DictOverflow),
            "Expected a DictOverflow error"
        );
    }

    #[test]
    fn test_dict_upgrade_not_allowed_if_u8_and_max_card_less_than_u8() {
        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            },
            (),
        );

        assert!(matches!(dict_builder.variant, DictIndexVariant::UInt8(_)));
        let result = dict_builder.upgrade_key();
        assert!(matches!(
            result.unwrap_err(),
            DictionaryBuilderError::DictOverflow
        ))
    }

    #[test]
    fn test_dict_upgrade_not_allowed_from_u16() {
        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: u16::MAX,
                min_cardinality: u8::MAX as u16 + 10,
            },
            (),
        );

        assert!(matches!(dict_builder.variant, DictIndexVariant::UInt16(_)));
        let result = dict_builder.upgrade_key();
        // already the highest index type, so cannot upgrade
        assert!(matches!(
            result.unwrap_err(),
            DictionaryBuilderError::DictOverflow
        ))
    }

    #[test]
    fn test_convert_to_native_from_u16_variant() {
        // most of the generic tests are covering converting from u8, which is fine because
        // the logic is the same (it calls a function that is generic over key type). This test
        // gets us extra coverage on the invocation of that function for u16 type key

        let mut dict_builder = TestDictBuilder::new(
            &DictionaryOptions {
                max_cardinality: u16::MAX,
                min_cardinality: u8::MAX as u16 + 10,
            },
            (),
        );
        assert!(matches!(dict_builder.variant, DictIndexVariant::UInt16(_)));
        assert!(dict_builder.append_value(&"a".to_string()).is_ok());
        assert!(dict_builder.append_value(&"a".to_string()).is_ok());
        assert!(dict_builder.append_value(&"b".to_string()).is_ok());

        let mut native_builder = StringBuilder::new();
        dict_builder.to_native(&mut native_builder);

        let result = native_builder.finish();
        assert_eq!(result, StringArray::from_iter_values(vec!["a", "a", "b"]));
    }
}
