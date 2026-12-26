// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module provides adaptive array builders for Arrow arrays.
//!
//! Often for OTel-Arrow, we have columns that are optional on the schema. For example, the Int
//! column may not be present in a record batch representing a list of attributes only be present
//! if there are some int type values in the list.
//!
//! There are also cases where we want to dynamically use dictionary encoding with the smallest index
//! the cardinality of the allows.
//!
//! This module contains adaptive array builders that can dynamically create either no array (for
//! an all-null or all default-value columns) , an array that may be a dictionary, of an array or
//! native types. It will handle converting between different builders dynamically  based on the
//! data which is appended.

use std::sync::Arc;

use arrow::array::{
    Array, ArrayRef, ArrowPrimitiveType, BinaryArray, BinaryBuilder, BinaryDictionaryBuilder,
    DictionaryArray, FixedSizeBinaryBuilder, FixedSizeBinaryDictionaryBuilder, PrimitiveBuilder,
    PrimitiveDictionaryBuilder, StringArray, StringBuilder, StringDictionaryBuilder,
};
use arrow::datatypes::{
    ArrowDictionaryKeyType, DataType, DurationNanosecondType, Float32Type, Float64Type, Int8Type,
    Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type, UInt32Type, UInt64Type,
};
use arrow::error::ArrowError;
use paste::paste;

use crate::arrays::NullableArrayAccessor;
use crate::encode::record::array::dictionary::{
    CheckedDictionaryAppendSlice, DictionaryArrayAppendSlice, DictionaryArrayAppendStr,
    DictionaryBuilder,
};
use crate::encode::record::array::prefix::ArrayPrefixBuilder;
use crate::encode::record::array::primitive::{
    TimestampNanosecondBuilder, TimestampNanosecondDictionaryBuilder,
};

use dictionary::{
    AdaptiveDictionaryBuilder, CheckedDictionaryArrayAppend, ConvertToNativeHelper,
    DictionaryArrayAppend, DictionaryBuilderError, DictionaryOptions, UpdateDictionaryIndexInto,
    checked,
};

pub mod binary;
pub mod boolean;
pub mod dictionary;
pub mod fixed_size_binary;
pub mod prefix;
pub mod primitive;
pub mod string;

/// This is the base trait that array builders should implement to build the array.
///
/// Generally this will be used for arrow array builders that implement this method
/// by wrapping the result of the finish method in an Arc to produce an array ref.
pub trait ArrayBuilder {
    fn finish(&mut self) -> ArrayRef;
}

/// This is a helper trait that allows the adaptive builders to construct new
/// instances of the builder dynamically
pub trait ArrayBuilderConstructor {
    type Args;

    fn new(args: Self::Args) -> Self;

    /// Create a builder expecting about `entries` distinct dictionary values.
    ///
    /// This only affects initial allocation. Builders that do not support it
    /// ignore the hint.
    fn with_entries_hint(args: Self::Args, _entries: usize) -> Self
    where
        Self: Sized,
    {
        Self::new(args)
    }
}

/// this trait implementation called by adaptive array builders on the base array builders to
/// append values to the underlying builder.
///
/// If the underlying builder can return an error from append (e.g. if some values for the
/// Native are not valid), then `CheckedArrayAppend` should be implemented instead.
pub trait ArrayAppend: ArrayAppendNulls {
    type Native;

    fn append_value(&mut self, value: &Self::Native);

    /// Append the value to the array builder `n` times
    fn append_value_n(&mut self, value: &Self::Native, n: usize);
}

/// this trait implementation called by adaptive array builders on the base array builders to
/// append values to the underlying builder in cases where the underlying append call can fail.
///
/// Some underlying builders may have `append_` methods that return results. For example,
/// FixedSizeBinary's builders can return an error if a byte array of the wrong length is passed.
///
/// In this case, underlying builders should implement this trait and callers can use it when
/// there's uncertainty that the value they've passed is valid.
pub trait CheckedArrayAppend: ArrayAppendNulls {
    type Native;

    fn append_value(&mut self, value: &Self::Native) -> Result<(), ArrowError>;
}

pub trait ArrayAppendNulls {
    /// Append a null value to the builder
    fn append_null(&mut self);

    /// Append `n` nulls to the builder
    fn append_nulls(&mut self, n: usize);
}

/// Returns the number of elements in the builder.
pub trait ArrayLen {
    fn len(&self) -> usize;
}

/// this trait can be implemented by types that can receive a value to append as a type of str.
///
/// This is mainly useful to avoid copies when calling types that implement ArrayAppend with a
/// Native type of String, if the caller already has a str.
pub trait ArrayAppendStr {
    /// Append a value of type str to the builder
    fn append_str(&mut self, value: &str);

    /// Append a value of type str to the builder `n` times
    // TODO delete this down the line if it turns out to never be useful
    #[allow(dead_code)]
    fn append_str_n(&mut self, value: &str, n: usize);
}

/// this trait can be implemented by types that can receive a value to append as a type of `&[T]`.
///
/// This is mainly useful to avoid copies when calling types that implement ArrayAppend with a
/// Native type of Vec<u8>, if the caller already has a byte slice of &[u8]
pub trait ArrayAppendSlice {
    type Native;

    /// append a slice of T to the builder. Note that this does not append an individual
    /// element for each value in the slice, it appends the slice as a single row
    fn append_slice(&mut self, val: &[Self::Native]);

    /// append the slice to the builder `n` times
    #[allow(dead_code)]
    fn append_slice_n(&mut self, val: &[Self::Native], n: usize);
}

/// Checked variant of ArrayAppendSlice for values that can return an error
pub trait CheckedArrayAppendSlice {
    type Native;

    /// append a slice of T to the builder. Note that this does not append an individual
    /// element for each value in the slice, it appends the slice as a single row
    fn append_slice(&mut self, val: &[Self::Native]) -> Result<(), ArrowError>;

    /// append the slice to the builder `n` times
    fn append_slice_n(&mut self, val: &[Self::Native], n: usize) -> Result<(), ArrowError>;
}

/// Used by the builder to identify the default value of the array that is being built. By default
/// the adaptive array builder will not produce an array if all the values are either null or
/// default value.
///
/// Having a trait that can return the default value makes it os the parent array builder can
/// produce an instance of the value lazily, only when needed.
pub trait DefaultValueProvider<T: Clone + PartialEq, TArgs> {
    /// Produce a copy of the default value. This takes the arguments which can be used to compute
    /// the value if necessary.
    fn default_value(args: TArgs) -> T;
}

/// This enum is a container that abstracts array builder which is either
/// dictionary or native. It converts from the dictionary builder to the
/// native builder when the dictionary builder overflows.
enum InnerBuilder<NativeBuilder, DictBuilderU8, DictBuilderU16> {
    Uninitialized(ArrayPrefixBuilder),
    Native(NativeBuilder),
    Dictionary(AdaptiveDictionaryBuilder<DictBuilderU8, DictBuilderU16>),
}

pub struct ArrayOptions {
    pub dictionary_options: Option<DictionaryOptions>,

    /// Whether this is an "optional" array. For an optional array, if all the values are null or
    /// the default value, we will not build the array
    pub optional: bool,

    /// Whether or not default values are optional. If this is true, the array won't be produced
    /// if all the value are either null or default.
    pub default_values_optional: bool,
}

impl Default for ArrayOptions {
    fn default() -> Self {
        Self {
            dictionary_options: None,
            optional: true,
            default_values_optional: true,
        }
    }
}

pub struct AdaptiveArrayBuilder<T: Clone + PartialEq, TArgs, TN, TD8, TD16> {
    dictionary_options: Option<DictionaryOptions>,
    // expected distinct values, consumed when the u16 dictionary builder is created. The u16
    // type bounds the reservation to the key space; zero means no expectation.
    entries_hint: u16,
    inner: InnerBuilder<TN, TD8, TD16>,

    // these are the args that will be used to create the underlying builder. In most cases this
    // will be NoArgs, but there are some cases where Array builder's constructors require args,
    // for example `FixedSizeBinary` requires the byte_width
    inner_args: TArgs,

    // the default value for the type being built. If this is set to Some(T), when appending a
    // value to the uninitialized state, we'll check if the value is equal to the default value
    // and if so, avoid initializing the builder. This behaviour can be controlled by the
    // constructor option `default_values_optional`
    default_value: Option<T>,
}

impl<T, TN, TD8, TD16> AdaptiveArrayBuilder<T, NoArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq + Default,
    TN: ArrayBuilderConstructor<Args = NoArgs> + ArrayAppendNulls + DefaultValueProvider<T, NoArgs>,
    TD8: ArrayBuilderConstructor<Args = NoArgs> + ArrayAppendNulls,
    TD16: ArrayBuilderConstructor<Args = NoArgs> + ArrayAppendNulls,
{
    /// Creates a new instance of the adaptive array builder.
    pub fn new(options: ArrayOptions) -> Self {
        Self::new_with_args(options, ())
    }
}

impl<T, TArgs, TN, TD8, TD16> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls + DefaultValueProvider<T, TArgs>,
    TD8: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls,
    TD16: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls,
{
    pub fn new_with_args(options: ArrayOptions, args: TArgs) -> Self {
        let inner = if options.optional {
            InnerBuilder::Uninitialized(ArrayPrefixBuilder::new())
        } else {
            Self::initialized_inner(args.clone(), &options.dictionary_options, 0)
        };

        let default_value = options
            .default_values_optional
            .then(|| TN::default_value(args.clone()));

        Self {
            dictionary_options: options.dictionary_options,
            entries_hint: 0,
            inner,
            inner_args: args,
            default_value,
        }
    }
}

impl<T, TArgs, TN, TD8, TD16> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls,
    TD8: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls,
    TD16: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls,
{
    /// Set the expected number of distinct values for a dictionary that has not been created yet.
    /// Nothing is allocated until the first value that needs a dictionary is appended.
    pub(crate) fn set_entries_hint(&mut self, entries: u16) {
        self.entries_hint = entries;
    }

    /// check if the value is equal to the default value. returns false if default_value is `None``
    fn is_default_value<T2>(default_value: &Option<T>, value: &T2) -> bool
    where
        T: PartialEq<T2>,
    {
        if let Some(default_val) = default_value
            && default_val == value
        {
            return true;
        }

        false
    }

    /// Creates the initial the builder, which may either be a builder for the dict, if dictionary
    /// options is `Some`, otherwise it will construct the native builder variant
    fn initialized_inner(
        args: TArgs,
        dictionary_options: &Option<DictionaryOptions>,
        entries_hint: u16,
    ) -> InnerBuilder<TN, TD8, TD16> {
        match dictionary_options.as_ref() {
            Some(dictionary_options) => {
                InnerBuilder::Dictionary(AdaptiveDictionaryBuilder::with_entries_hint(
                    dictionary_options,
                    args,
                    entries_hint.into(),
                ))
            }
            None => InnerBuilder::Native(TN::new(args)),
        }
    }

    /// initialize self.inner if it's not already initialized returning the prefix builder
    #[must_use]
    fn initialize_inner(&mut self) -> Option<ArrayPrefixBuilder> {
        if matches!(self.inner, InnerBuilder::Uninitialized(_)) {
            let prefix = match std::mem::replace(
                &mut self.inner,
                Self::initialized_inner(
                    self.inner_args.clone(),
                    &self.dictionary_options,
                    self.entries_hint,
                ),
            ) {
                InnerBuilder::Uninitialized(prefix) => prefix,
                _ => {
                    // safety: shouldn't happen because we have a check above
                    panic!("unexpected state initializing the inner builder")
                }
            };

            Some(prefix)
        } else {
            None
        }
    }
}

impl<T, TArgs, TN, TD8, TD16> ArrayAppendNulls for AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TN: ArrayAppendNulls,
    TD8: ArrayAppendNulls,
    TD16: ArrayAppendNulls,
{
    #[inline(always)]
    fn append_null(&mut self) {
        match &mut self.inner {
            InnerBuilder::Dictionary(builder) => builder.append_null(),
            InnerBuilder::Native(builder) => builder.append_null(),
            InnerBuilder::Uninitialized(prefix) => prefix.append_null(),
        }
    }

    fn append_nulls(&mut self, n: usize) {
        match &mut self.inner {
            InnerBuilder::Native(builder) => builder.append_nulls(n),
            InnerBuilder::Dictionary(builder) => builder.append_nulls(n),
            InnerBuilder::Uninitialized(prefix) => prefix.append_nulls(n),
        }
    }
}

// general macro  to handle doing an append and upgrading the array. There are some types
// that have an optimized append mechanism, for example to avoid cloning str and slice so
// we try to use the optimized append functions here while having one generic function that
// contains logic for how/when to upgrade the inner builder
macro_rules! handle_append {
(
        $self:ident,
        $method:ident ( $($arg:expr),* ),
        default_check = $default_check:expr,
        prefix_count = $prefix_count:expr,
        retry = $retry:block
    ) => {
        match &mut $self.inner {
            InnerBuilder::Native(native_builder) => {
                native_builder.$method($($arg),*);
            }
            InnerBuilder::Dictionary(dictionary_builder) => {
                match dictionary_builder.$method($($arg),*) {
                    Ok(_) => {}
                    Err(DictionaryBuilderError::DictOverflow {}) => {
                        let mut native = TN::new($self.inner_args.clone());
                        dictionary_builder.to_native(&mut native);
                        $self.inner = InnerBuilder::Native(native);
                        $retry
                    }
                }
            }
            InnerBuilder::Uninitialized(prefix) => {
                if $default_check {
                    prefix.append_values($prefix_count);
                } else {
                    let mut prefix = $self.initialize_inner().expect("can get prefix");
                    prefix.init_builder($self, $self.default_value.clone());
                    $retry
                }
            }
        }
    };
}

macro_rules! handle_append_checked {
    (
        $self:ident,
        $method:ident ( $($arg:expr),* ),
        default_check = $default_check:expr,
        prefix_count = $prefix_count:expr,
        retry = $retry:block
    ) => {
        paste! {
            match &mut $self.inner {
                InnerBuilder::Native(native_builder) => {
                    native_builder.$method($($arg),*)
                }
                InnerBuilder::Dictionary(dictionary_builder) => {
                    match dictionary_builder.[<$method _checked>]($($arg),*) {
                        Ok(_) => {
                            // append succeeded
                            Ok(())
                        }

                        Err(checked::DictionaryBuilderError::DictOverflow {}) => {
                            let mut native = TN::new($self.inner_args.clone());
                            dictionary_builder.to_native_checked(&mut native)?;
                            $self.inner = InnerBuilder::Native(native);
                            $retry
                        }
                        Err(checked::DictionaryBuilderError::CheckedBuilderError {
                            source: arrow_error,
                        }) => Err(arrow_error),
                    }
                }
                InnerBuilder::Uninitialized(prefix) => {
                    if $default_check {
                        prefix.append_values($prefix_count);
                        Ok(())
                    } else {
                        // safety: initialize_inner will return the prefix if the inner variant is
                        // `Uninitialized` which we've checked in the match here
                        let mut prefix = $self.initialize_inner().expect("can get prefix");
                        prefix.init_builder_checked($self, $self.default_value.clone())?;
                        $retry
                    }
                }
            }
        }
    };
}

impl<T, TArgs, TN, TD8, TD16> ArrayAppend for AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: ArrayAppend<Native = T> + ArrayAppendNulls + ArrayBuilderConstructor<Args = TArgs>,
    TD8: DictionaryArrayAppend<Native = T>
        + DictionaryBuilder<UInt8Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper
        + UpdateDictionaryIndexInto<TD16>,
    <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
    TD16: DictionaryArrayAppend<Native = T>
        + ArrayAppendNulls
        + DictionaryBuilder<UInt16Type>
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper,
    <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
{
    type Native = T;

    /// Append a value to the underlying builder
    fn append_value(&mut self, value: &T) {
        handle_append!(
            self,
            append_value(value),
            default_check = Self::is_default_value(&self.default_value, value),
            prefix_count = 1,
            retry = { self.append_value(value) }
        );
    }

    fn append_value_n(&mut self, value: &Self::Native, n: usize) {
        if n == 0 {
            return;
        }
        handle_append!(
            self,
            append_value_n(value, n),
            default_check = Self::is_default_value(&self.default_value, value),
            prefix_count = n,
            retry = { self.append_value_n(value, n) }
        );
    }
}

impl<TArgs, TN, TD8, TD16> ArrayAppendStr for AdaptiveArrayBuilder<String, TArgs, TN, TD8, TD16>
where
    TArgs: Clone,
    TN: ArrayAppendStr
        + ArrayAppend<Native = String>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>,
    TD8: DictionaryArrayAppendStr
        + DictionaryArrayAppend<Native = String>
        + DictionaryBuilder<UInt8Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper
        + UpdateDictionaryIndexInto<TD16>,
    <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = String> + 'static,
    TD16: DictionaryArrayAppendStr
        + DictionaryArrayAppend<Native = String>
        + ArrayAppendNulls
        + DictionaryBuilder<UInt16Type>
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper,
    <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = String> + 'static,
{
    fn append_str(&mut self, value: &str) {
        handle_append!(
            self,
            append_str(value),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = 1,
            retry = { self.append_str(value) }
        );
    }

    fn append_str_n(&mut self, value: &str, n: usize) {
        if n == 0 {
            return;
        }
        handle_append!(
            self,
            append_str_n(value, n),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = n,
            retry = { self.append_str_n(value, n) }
        );
    }
}

impl<T, TArgs, TN, TD8, TD16> ArrayAppendSlice
    for AdaptiveArrayBuilder<Vec<T>, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: ArrayAppendSlice<Native = T>
        + ArrayAppend<Native = Vec<T>>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>,
    TD8: DictionaryArrayAppendSlice<Native = T>
        + DictionaryArrayAppend<Native = Vec<T>>
        + DictionaryBuilder<UInt8Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper
        + UpdateDictionaryIndexInto<TD16>,
    <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = Vec<T>> + 'static,
    TD16: DictionaryArrayAppendSlice<Native = T>
        + DictionaryArrayAppend<Native = Vec<T>>
        + ArrayAppendNulls
        + DictionaryBuilder<UInt16Type>
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper,
    <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = Vec<T>> + 'static,
{
    type Native = T;

    fn append_slice(&mut self, value: &[Self::Native]) {
        handle_append!(
            self,
            append_slice(value),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = 1,
            retry = { self.append_slice(value) }
        )
    }

    fn append_slice_n(&mut self, value: &[Self::Native], n: usize) {
        if n == 0 {
            return;
        }
        handle_append!(
            self,
            append_slice_n(value, n),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = n,
            retry = { self.append_slice_n(value, n) }
        )
    }
}

impl<T, TArgs, TN, TD8, TD16> CheckedArrayAppend for AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: CheckedArrayAppend<Native = T> + ArrayAppendNulls + ArrayBuilderConstructor<Args = TArgs>,
    TD8: CheckedDictionaryArrayAppend<Native = T>
        + DictionaryBuilder<UInt8Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper
        + UpdateDictionaryIndexInto<TD16>,
    <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
    TD16: CheckedDictionaryArrayAppend<Native = T>
        + DictionaryBuilder<UInt16Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper,
    <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
{
    type Native = T;

    /// Try to append a value to the underlying builder. This method may return an error if
    /// the value is not valid.
    fn append_value(&mut self, value: &T) -> Result<(), ArrowError> {
        handle_append_checked!(
            self,
            append_value(value),
            default_check = Self::is_default_value(&self.default_value, value),
            prefix_count = 1,
            retry = { self.append_value(value) }
        )
    }
}

impl<T, TArgs, TN, TD8, TD16> CheckedArrayAppendSlice
    for AdaptiveArrayBuilder<Vec<T>, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TArgs: Clone,
    TN: CheckedArrayAppendSlice<Native = T>
        + CheckedArrayAppend<Native = Vec<T>>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>,
    TD8: CheckedDictionaryAppendSlice<Native = T>
        + CheckedDictionaryArrayAppend<Native = Vec<T>>
        + DictionaryBuilder<UInt8Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper
        + UpdateDictionaryIndexInto<TD16>,
    <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = Vec<T>> + 'static,
    TD16: CheckedDictionaryAppendSlice<Native = T>
        + CheckedDictionaryArrayAppend<Native = Vec<T>>
        + DictionaryBuilder<UInt16Type>
        + ArrayAppendNulls
        + ArrayBuilderConstructor<Args = TArgs>
        + ConvertToNativeHelper,
    <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = Vec<T>> + 'static,
{
    type Native = T;

    /// Try to append a value to the underlying builder. This method may return an error if
    /// the value is not valid
    fn append_slice(&mut self, value: &[Self::Native]) -> Result<(), ArrowError> {
        handle_append_checked!(
            self,
            append_slice(value),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = 1,
            retry = { self.append_slice(value) }
        )
    }

    fn append_slice_n(&mut self, value: &[Self::Native], n: usize) -> Result<(), ArrowError> {
        if n == 0 {
            return Ok(());
        }
        handle_append_checked!(
            self,
            append_slice_n(value, n),
            default_check = Self::is_default_value(&self.default_value, &value),
            prefix_count = n,
            retry = { self.append_slice_n(value, n) }
        )
    }
}

impl<T, TArgs, TN, TD8, TD16> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TN: ArrayLen,
    TD8: ArrayLen,
    TD16: ArrayLen,
{
    /// Returns the number of elements appended to the builder.
    pub fn len(&self) -> usize {
        match &self.inner {
            InnerBuilder::Uninitialized(prefix) => prefix.len(),
            InnerBuilder::Native(builder) => builder.len(),
            InnerBuilder::Dictionary(builder) => builder.len(),
        }
    }
}

impl<T, TArgs, TN, TD8, TD16> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>
where
    T: Clone + PartialEq,
    TN: ArrayBuilder,
    TD8: DictionaryBuilder<UInt8Type>,
    TD16: DictionaryBuilder<UInt16Type>,
{
    pub fn finish(&mut self) -> Option<ArrayRef> {
        match &mut self.inner {
            InnerBuilder::Native(builder) => Some(builder.finish()),
            InnerBuilder::Dictionary(builder) => Some(builder.finish()),
            InnerBuilder::Uninitialized(_) => None,
        }
    }
}

// Arg type for an array constructor that takes no arguments.
pub(crate) type NoArgs = ();

pub type StringArrayBuilder = AdaptiveArrayBuilder<
    String,
    NoArgs,
    StringBuilder,
    StringDictionaryBuilder<UInt8Type>,
    StringDictionaryBuilder<UInt16Type>,
>;

pub type BinaryArrayBuilder = AdaptiveArrayBuilder<
    Vec<u8>,
    NoArgs,
    BinaryBuilder,
    BinaryDictionaryBuilder<UInt8Type>,
    BinaryDictionaryBuilder<UInt16Type>,
>;

pub type FixedSizeBinaryArrayBuilder = AdaptiveArrayBuilder<
    Vec<u8>,
    i32,
    FixedSizeBinaryBuilder,
    FixedSizeBinaryDictionaryBuilder<UInt8Type>,
    FixedSizeBinaryDictionaryBuilder<UInt16Type>,
>;

pub type PrimitiveArrayBuilder<T> = AdaptiveArrayBuilder<
    <T as ArrowPrimitiveType>::Native,
    NoArgs,
    PrimitiveBuilder<T>,
    PrimitiveDictionaryBuilder<UInt8Type, T>,
    PrimitiveDictionaryBuilder<UInt16Type, T>,
>;

// aliases for adaptive primitive array builders
#[allow(dead_code)]
pub type Float32ArrayBuilder = PrimitiveArrayBuilder<Float32Type>;
pub type Float64ArrayBuilder = PrimitiveArrayBuilder<Float64Type>;
pub type UInt8ArrayBuilder = PrimitiveArrayBuilder<UInt8Type>;
pub type UInt16ArrayBuilder = PrimitiveArrayBuilder<UInt16Type>;
pub type UInt32ArrayBuilder = PrimitiveArrayBuilder<UInt32Type>;
pub type UInt64ArrayBuilder = PrimitiveArrayBuilder<UInt64Type>;
#[allow(dead_code)]
pub type Int8ArrayBuilder = PrimitiveArrayBuilder<Int8Type>;
#[allow(dead_code)]
pub type Int16ArrayBuilder = PrimitiveArrayBuilder<Int16Type>;
pub type Int32ArrayBuilder = PrimitiveArrayBuilder<Int32Type>;
pub type Int64ArrayBuilder = PrimitiveArrayBuilder<Int64Type>;
/// Adaptive builder for OTAP timestamp columns.
///
/// The native variant is [`TimestampNanosecondBuilder`] rather than a plain
/// `PrimitiveBuilder<TimestampNanosecondType>` so that finished arrays carry
/// the UTC time zone required by section 5.5.2 of the OTAP spec.
pub type TimestampNanosecondArrayBuilder = AdaptiveArrayBuilder<
    i64,
    NoArgs,
    TimestampNanosecondBuilder,
    TimestampNanosecondDictionaryBuilder<UInt8Type>,
    TimestampNanosecondDictionaryBuilder<UInt16Type>,
>;
pub type DurationNanosecondArrayBuilder = PrimitiveArrayBuilder<DurationNanosecondType>;

/// Convert an array containing binary data to one which contains UTF-8 Data. This will handle
/// converting either a native array (e.g. [`BinaryArray`] to [`StringArray`]) or
/// [`DictionaryArray`]s where the values are [`DataType::Binary`].
///
/// If any value contains invalid UTF-8, the invalid byte sequences are replaced with the
/// Unicode replacement character (U+FFFD `?`) using lossy conversion, ensuring that a single
/// malformed value never causes the entire batch to fail.
///
/// Returns an error if the passed source array does not contain binary data.
pub fn binary_to_utf8_array(src: &ArrayRef) -> Result<ArrayRef, ArrowError> {
    let src_data_type = src.data_type();

    if *src_data_type == DataType::Binary {
        // safety: we've just checked the data type, so expecting on this cast is safe
        let binary_arr = src
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("is binary array");
        return Ok(binary_to_utf8_lossy(binary_arr));
    }

    if let DataType::Dictionary(k, v) = src_data_type {
        match (k.as_ref(), v.as_ref()) {
            (DataType::UInt8, DataType::Binary) => {
                return binary_dict_to_utf8_dict_array::<UInt8Type>(src);
            }
            (DataType::UInt16, DataType::Binary) => {
                return binary_dict_to_utf8_dict_array::<UInt16Type>(src);
            }
            _ => {
                // fall through to error case
            }
        }
    }

    Err(ArrowError::InvalidArgumentError(format!(
        "expected array of type Binary, or dictionary with binary keys. Found {:?}",
        src.data_type()
    )))
}

/// Convert a [`BinaryArray`] to a [`StringArray`], replacing any invalid UTF-8 byte sequences
/// with the Unicode replacement character (U+FFFD `?`).
///
/// Uses a fast path that attempts a zero-copy conversion first. If the entire values buffer is
/// valid UTF-8, no additional allocation is needed. Only when invalid UTF-8 is encountered does
/// it fall back to a per-value lossy conversion.
fn binary_to_utf8_lossy(binary_arr: &BinaryArray) -> ArrayRef {
    // Fast path: try zero-copy batch conversion (validates entire buffer in one pass).
    if let Ok(arr) = StringArray::try_from_binary(binary_arr.clone()) {
        return Arc::new(arr) as ArrayRef;
    }

    // Slow path: at least one value has invalid UTF-8. Rebuild per-value with lossy conversion.
    let mut builder = StringBuilder::with_capacity(binary_arr.len(), binary_arr.value_data().len());
    for i in 0..binary_arr.len() {
        if binary_arr.is_null(i) {
            builder.append_null();
        } else {
            builder.append_value(String::from_utf8_lossy(binary_arr.value(i)));
        }
    }
    Arc::new(builder.finish()) as ArrayRef
}

fn binary_dict_to_utf8_dict_array<K: ArrowDictionaryKeyType>(
    src: &ArrayRef,
) -> Result<ArrayRef, ArrowError> {
    let dict_arr = src
        .as_any()
        .downcast_ref::<DictionaryArray<K>>()
        .ok_or_else(|| {
            ArrowError::InvalidArgumentError(format!(
                "expected dict array found {:?}",
                src.data_type()
            ))
        })?;
    let values = dict_arr
        .values()
        .as_any()
        .downcast_ref::<BinaryArray>()
        .ok_or_else(|| {
            ArrowError::InvalidArgumentError(format!(
                "expected dict with binary values, found {:?}",
                dict_arr.value_type()
            ))
        })?;
    let new_values = binary_to_utf8_lossy(values);

    Ok(Arc::new(DictionaryArray::new(
        dict_arr.keys().clone(),
        new_values,
    )))
}

#[cfg(test)]
pub mod test {
    use super::*;

    use arrow::array::{
        Array, DictionaryArray, FixedSizeBinaryArray, UInt8Array, UInt16Array, UInt32Array,
    };
    use arrow::datatypes::{DataType, TimeUnit};

    fn test_array_builder_generic<T, TArgs, TN, TD8, TD16>(
        array_builder_factory: &impl Fn(ArrayOptions) -> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>,
        expected_data_type: DataType,
    ) where
        T: Clone + PartialEq + std::fmt::Debug,
        TN: ArrayBuilderConstructor<Args = TArgs> + ArrayAppendNulls + ArrayBuilder,
        TD8: DictionaryBuilder<UInt8Type>
            + ArrayAppendNulls
            + ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper
            + UpdateDictionaryIndexInto<TD16>,
        <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T>,
        TD16: DictionaryBuilder<UInt16Type>
            + ArrayAppendNulls
            + ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper,
        <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T>,
    {
        // tests some common behaviours of checked & unchecked array builders:

        // expect that for empty array, we get a None value because the builder is nullable
        let mut builder = array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });
        let result = builder.finish();
        assert!(result.is_none());

        // expect that if it is non-nullable, we always get an empty array instead of 'None'
        let mut builder = array_builder_factory(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });
        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(expected_data_type.clone())
            )
        );
        assert_eq!(result.len(), 0);

        // expect that for an all null array, we get None if the array is marked as nullable
        let mut builder = array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });
        builder.append_null();
        builder.append_nulls(2);
        let result = builder.finish();
        assert!(result.is_none());
    }

    fn test_array_append_generic<T, TN, TD8, TD16>(
        array_builder_factory: impl Fn(ArrayOptions) -> AdaptiveArrayBuilder<T, NoArgs, TN, TD8, TD16>,
        values: Vec<T>,
        expected_data_type: DataType,
    ) where
        T: Clone + PartialEq + std::fmt::Debug + Default,
        TN: ArrayAppend<Native = T>
            + ArrayAppendNulls
            + ArrayBuilderConstructor<Args = NoArgs>
            + ArrayBuilder,
        TD8: DictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt8Type>
            + ArrayAppendNulls
            + ArrayBuilderConstructor<Args = NoArgs>
            + ConvertToNativeHelper
            + UpdateDictionaryIndexInto<TD16>,
        <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
        TD16: DictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt16Type>
            + ArrayAppendNulls
            + ArrayBuilderConstructor<Args = NoArgs>
            + ConvertToNativeHelper,
        <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
    {
        test_array_builder_generic(&array_builder_factory, expected_data_type.clone());

        let mut builder = array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        // expect that for empty array, we get a None value because the builder is nullable
        let result = builder.finish();
        assert!(result.is_none());

        // expect that if we append a bunch of null/default values that we get none array because
        // the builder is building an optional array
        builder.append_value(&T::default());
        builder.append_value(&T::default());
        builder.append_null();
        let result = builder.finish();
        assert!(result.is_none());

        let mut builder = array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        // expect that when we add values, we get a dictionary
        builder.append_value(&values[0]);
        builder.append_value(&values[0]);
        builder.append_value(&values[1]);
        builder.append_null();
        builder.append_value(&values[0]);
        builder.append_nulls(2);
        builder.append_value_n(&values[1], 2);

        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(expected_data_type.clone())
            )
        );
        assert_eq!(result.len(), 9);

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![
                Some(0),
                Some(0),
                Some(1),
                None,
                Some(0),
                None,
                None,
                Some(1),
                Some(1),
            ])
        );
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(dict_values.value_at(0).unwrap(), values[0]);
        assert_eq!(dict_values.value_at(1).unwrap(), values[1]);

        // expect that if dictionary options is 'None', we just get the native array
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: None,
            optional: false,
            ..Default::default()
        });
        builder.append_value(&values[0]);
        builder.append_value(&values[1]);
        builder.append_null();
        builder.append_value(&values[1]);
        builder.append_nulls(2);
        builder.append_value_n(&values[1], 2);
        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 8);
        let array = result
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(array.value_at(0).unwrap(), values[0]);
        assert_eq!(array.value_at(1).unwrap(), values[1]);
        assert!(array.value_at(2).is_none());
        assert_eq!(array.value_at(3).unwrap(), values[1]);
        assert!(array.value_at(4).is_none());
        assert!(array.value_at(5).is_none());
        assert_eq!(array.value_at(6).unwrap(), values[1]);
        assert_eq!(array.value_at(7).unwrap(), values[1]);

        // expect that when dictionary overflow happens, we get the native builder
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            optional: false,
            ..Default::default()
        });
        builder.append_value(&values[0]);
        builder.append_null();
        builder.append_nulls(2);
        builder.append_value(&values[1]);
        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 5);
        let array = result
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(array.value_at(0).unwrap(), values[0]);
        assert!(array.value_at(1).is_none());
        assert!(array.value_at(2).is_none());
        assert!(array.value_at(3).is_none());
        assert_eq!(array.value_at(4).unwrap(), values[1]);

        // check that for nullable arrays we properly prepend nulls
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 5,
                min_cardinality: 5,
            }),
            optional: true,
            ..Default::default()
        });
        builder.append_null();
        builder.append_nulls(2);
        builder.append_value(&T::default());
        builder.append_value(&values[0]);
        let result = builder.finish().unwrap();
        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![None, None, None, Some(0), Some(1)])
        );
    }

    #[test]
    fn test_array_builder() {
        test_array_append_generic(UInt8ArrayBuilder::new, vec![2, 1], DataType::UInt8);
        test_array_append_generic(UInt16ArrayBuilder::new, vec![2, 1], DataType::UInt16);
        test_array_append_generic(UInt32ArrayBuilder::new, vec![2, 1], DataType::UInt32);
        test_array_append_generic(UInt64ArrayBuilder::new, vec![2, 1], DataType::UInt64);
        test_array_append_generic(Int8ArrayBuilder::new, vec![2, 1], DataType::Int8);
        test_array_append_generic(Int16ArrayBuilder::new, vec![2, 1], DataType::Int16);
        test_array_append_generic(Int32ArrayBuilder::new, vec![2, 1], DataType::Int32);
        test_array_append_generic(Int64ArrayBuilder::new, vec![2, 1], DataType::Int64);
        test_array_append_generic(Float32ArrayBuilder::new, vec![2.0, 1.0], DataType::Float32);
        test_array_append_generic(Float64ArrayBuilder::new, vec![2.0, 1.1], DataType::Float64);
        test_array_append_generic(
            StringArrayBuilder::new,
            vec!["a".to_string(), "b".to_string()],
            DataType::Utf8,
        );
        test_array_append_generic(
            BinaryArrayBuilder::new,
            vec![b"a".to_vec(), b"b".to_vec()],
            DataType::Binary,
        );
        test_array_append_generic(
            TimestampNanosecondArrayBuilder::new,
            vec![2, 1],
            DataType::Timestamp(
                TimeUnit::Nanosecond,
                Some(crate::schema::UTC_TIME_ZONE.into()),
            ),
        );
        test_array_append_generic(
            DurationNanosecondArrayBuilder::new,
            vec![2, 1],
            DataType::Duration(TimeUnit::Nanosecond),
        );
    }

    /// Scenario: Adaptive builders receive multiple default values before a non-default value.
    /// Guarantees: Every bulk API preserves the full default prefix when initializing its array.
    #[test]
    fn test_bulk_default_prefix_preserves_count() {
        let options = || ArrayOptions {
            optional: true,
            dictionary_options: None,
            ..Default::default()
        };

        let mut primitive = UInt32ArrayBuilder::new(options());
        primitive.append_value_n(&0, 2);
        primitive.append_value(&7);
        let primitive = primitive.finish().expect("primitive array");
        let primitive = primitive
            .as_any()
            .downcast_ref::<UInt32Array>()
            .expect("u32 array");
        assert_eq!(primitive.values(), &[0, 0, 7]);

        let mut string = StringArrayBuilder::new(options());
        string.append_str_n("", 2);
        string.append_str("value");
        let string = string.finish().expect("string array");
        let string = string
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("string array");
        assert_eq!(string.value(0), "");
        assert_eq!(string.value(1), "");
        assert_eq!(string.value(2), "value");

        let mut binary = BinaryArrayBuilder::new(options());
        binary.append_slice_n(b"", 2);
        binary.append_slice(b"value");
        let binary = binary.finish().expect("binary array");
        let binary = binary
            .as_any()
            .downcast_ref::<BinaryArray>()
            .expect("binary array");
        assert_eq!(binary.value(0), b"");
        assert_eq!(binary.value(1), b"");
        assert_eq!(binary.value(2), b"value");

        let mut fixed = FixedSizeBinaryArrayBuilder::new_with_args(options(), 1);
        fixed
            .append_slice_n(b"\0", 2)
            .expect("append default fixed-size values");
        fixed.append_slice(b"a").expect("append fixed-size value");
        let fixed = fixed.finish().expect("fixed-size binary array");
        let fixed = fixed
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .expect("fixed-size binary array");
        assert_eq!(fixed.value(0), b"\0");
        assert_eq!(fixed.value(1), b"\0");
        assert_eq!(fixed.value(2), b"a");
    }

    /// Scenario: A timestamp column is built through the adaptive builder's
    /// native path and through its dictionary path, including the overflow
    /// upgrade from u8 to u16 keys.
    /// Guarantees: Every finished timestamp array is tagged with the UTC time
    /// zone required of OTAP producers, so encoder output validates against the
    /// OTAP schema regardless of which internal builder variant was used.
    #[test]
    fn test_timestamp_builder_always_emits_utc() {
        let utc = Some(crate::schema::UTC_TIME_ZONE.into());
        let expected_native = DataType::Timestamp(TimeUnit::Nanosecond, utc.clone());

        // Native path.
        let mut native = TimestampNanosecondArrayBuilder::new(ArrayOptions {
            optional: false,
            dictionary_options: None,
            ..Default::default()
        });
        native.append_value(&1);
        native.append_null();
        let array = native.finish().expect("native array");
        assert_eq!(array.data_type(), &expected_native);

        // Dictionary path, including the u8 -> u16 key upgrade on overflow.
        let mut dict = TimestampNanosecondArrayBuilder::new(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: u16::MAX,
                min_cardinality: 2,
            }),
            ..Default::default()
        });
        for i in 0..(u8::MAX as i64 + 10) {
            dict.append_value(&i);
        }
        let array = dict.finish().expect("dictionary array");
        let DataType::Dictionary(key_type, value_type) = array.data_type() else {
            panic!("expected a dictionary array, got {}", array.data_type());
        };
        assert_eq!(key_type.as_ref(), &DataType::UInt16);
        assert_eq!(value_type.as_ref(), &expected_native);
    }

    /// Scenario: Adaptive builders receive a bulk append request with a zero count.
    /// Guarantees: Zero-count bulk appends are no-ops and do not initialize optional arrays.
    #[test]
    fn test_zero_count_bulk_append_is_noop() {
        let options = || ArrayOptions {
            optional: true,
            dictionary_options: None,
            ..Default::default()
        };

        let mut primitive = UInt32ArrayBuilder::new(options());
        primitive.append_value_n(&7, 0);
        assert!(primitive.finish().is_none());

        let mut string = StringArrayBuilder::new(options());
        string.append_str_n("value", 0);
        assert!(string.finish().is_none());

        let mut binary = BinaryArrayBuilder::new(options());
        binary.append_slice_n(b"value", 0);
        assert!(binary.finish().is_none());

        let mut fixed = FixedSizeBinaryArrayBuilder::new_with_args(options(), 1);
        fixed
            .append_slice_n(b"a", 0)
            .expect("zero-count fixed-size append");
        assert!(fixed.finish().is_none());
    }

    #[test]
    fn test_default_values_not_optional() {
        // assert that by default, we don't create an optional builder that's only default values
        let mut builder = UInt32ArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: None,
            ..Default::default()
        });
        builder.append_value(&0);
        assert!(builder.finish().is_none());

        // assert that by passing default_value = None, we do create the array
        let mut builder = UInt32ArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: None,
            default_values_optional: false,
        });
        builder.append_value(&0);
        assert!(builder.finish().is_some());
    }

    #[test]
    fn test_string_array_builder_append_str() {
        let mut builder = StringArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        // Append using append_str
        builder.append_str("foo");
        builder.append_str("bar");
        builder.append_null();
        builder.append_str("foo");
        builder.append_str("baz");
        builder.append_str_n("bar", 2);
        builder.append_nulls(2);

        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8))
        );
        assert_eq!(result.len(), 9);

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![
                Some(0),
                Some(1),
                None,
                Some(0),
                Some(2),
                Some(1),
                Some(1),
                None,
                None
            ])
        );
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(dict_values.value(0), "foo");
        assert_eq!(dict_values.value(1), "bar");
        assert_eq!(dict_values.value(2), "baz");

        // This test checks that when dictionary overflows, we fallback to native builder
        let mut builder = StringArrayBuilder::new(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            ..Default::default()
        });

        builder.append_str("");
        builder.append_str("a");
        builder.append_null();
        builder.append_nulls(2);
        builder.append_str("b"); // triggers overflow

        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 6);

        let array = result.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(array.value(0), "");
        assert_eq!(array.value(1), "a");
        assert!(!array.is_valid(2));
        assert!(!array.is_valid(3));
        assert!(!array.is_valid(4));
        assert_eq!(array.value(5), "b");

        // ensure that we don't produce an optional array that is full of default values
        let mut builder = StringArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: None,
            ..Default::default()
        });
        builder.append_str("");
        builder.append_str("");
        builder.append_str("");
        assert!(builder.finish().is_none());
    }

    #[test]
    fn test_binary_array_builder_append_slice() {
        let mut builder = BinaryArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        // Append using append_slice
        builder.append_slice(b"foo");
        builder.append_slice(b"bar");
        builder.append_null();
        builder.append_slice(b"foo");
        builder.append_slice(b"baz");
        builder.append_slice_n(b"bar", 2);
        builder.append_nulls(2);

        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Binary))
        );
        assert_eq!(result.len(), 9);

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![
                Some(0),
                Some(1),
                None,
                Some(0),
                Some(2),
                Some(1),
                Some(1),
                None,
                None
            ])
        );
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<BinaryArray>()
            .unwrap();
        assert_eq!(dict_values.value(0), b"foo");
        assert_eq!(dict_values.value(1), b"bar");
        assert_eq!(dict_values.value(2), b"baz");

        // This test checks that when dictionary overflows, we fallback to native builder
        let mut builder = BinaryArrayBuilder::new(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            ..Default::default()
        });

        builder.append_slice(b"");
        builder.append_slice(b"a");
        builder.append_null();
        builder.append_nulls(2);
        builder.append_slice(b"b"); // triggers overflow

        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 6);

        let array = result.as_any().downcast_ref::<BinaryArray>().unwrap();
        assert_eq!(array.value(0), b"");
        assert_eq!(array.value(1), b"a");
        assert!(!array.is_valid(2));
        assert!(!array.is_valid(3));
        assert!(!array.is_valid(4));
        assert_eq!(array.value(5), b"b");

        // ensure that we don't produce an optional array that is full of default values
        let mut builder = BinaryArrayBuilder::new(ArrayOptions {
            optional: true,
            dictionary_options: None,
            ..Default::default()
        });
        builder.append_slice(b"");
        builder.append_slice(b"");
        builder.append_slice(b"");
        assert!(builder.finish().is_none());
    }

    #[test]
    fn test_checked_array_builder_append_slice() {
        fn checked_binary_array_builder_factory(opts: ArrayOptions) -> FixedSizeBinaryArrayBuilder {
            // FixedSizeBinaryArrayBuilder expects byte_width as the second arg
            FixedSizeBinaryArrayBuilder::new_with_args(opts, 1)
        }

        // Valid values: single byte slices
        let valid_values = [b"a".to_vec(), b"b".to_vec()];
        // Invalid values: slices with length != 1
        let invalid_values = [b"aa".to_vec(), b"bb".to_vec()];

        // Test with dictionary options
        let mut builder = checked_binary_array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        // Append valid slices
        assert!(builder.append_slice(&valid_values[0]).is_ok());
        assert!(builder.append_slice(&valid_values[1]).is_ok());
        builder.append_null();
        assert!(builder.append_slice(&valid_values[0]).is_ok());
        assert!(builder.append_slice(&valid_values[1]).is_ok());
        builder.append_nulls(2);
        assert!(builder.append_slice_n(&valid_values[1], 2).is_ok());

        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(DataType::FixedSizeBinary(1))
            )
        );
        assert_eq!(result.len(), 9);

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![
                Some(0),
                Some(1),
                None,
                Some(0),
                Some(1),
                None,
                None,
                Some(1),
                Some(1)
            ])
        );
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .unwrap();
        assert_eq!(dict_values.value(0), b"a");
        assert_eq!(dict_values.value(1), b"b");

        // Test fallback to native builder on dictionary overflow
        let mut builder = checked_binary_array_builder_factory(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            ..Default::default()
        });

        assert!(builder.append_slice(&valid_values[0]).is_ok());
        builder.append_null();
        builder.append_nulls(2);
        assert!(builder.append_slice(&valid_values[1]).is_ok()); // triggers overflow

        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 5);

        let array = result
            .as_any()
            .downcast_ref::<FixedSizeBinaryArray>()
            .unwrap();
        assert_eq!(array.value(0), b"a");
        assert!(!array.is_valid(1));
        assert!(!array.is_valid(2));
        assert!(!array.is_valid(3));
        assert_eq!(array.value(4), b"b");

        // Test invalid value is rejected
        let mut builder = checked_binary_array_builder_factory(ArrayOptions {
            optional: false,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });
        let result = builder.append_slice(&invalid_values[0]);
        assert!(matches!(result, Err(ArrowError::InvalidArgumentError(_))));
    }

    /// Scenario: A repeated new fixed-size value exceeds the configured dictionary cardinality.
    /// Guarantees: Native fallback preserves preceding values/nulls and appends the batch exactly
    /// once, matching scalar output and allowing subsequent values and nulls to be appended.
    #[test]
    fn test_fixed_size_binary_bulk_cardinality_fallback() {
        for width in [8, 16] {
            for n in [1, 3] {
                let new_builder = || {
                    FixedSizeBinaryArrayBuilder::new_with_args(
                        ArrayOptions {
                            optional: false,
                            dictionary_options: Some(DictionaryOptions {
                                max_cardinality: 2,
                                min_cardinality: 0,
                            }),
                            ..Default::default()
                        },
                        width,
                    )
                };
                let mut bulk = new_builder();
                let mut scalar = new_builder();
                let first = vec![1; width as usize];
                let second = vec![2; width as usize];
                let third = vec![3; width as usize];
                let prefix = [
                    None,
                    Some(first.as_slice()),
                    None,
                    Some(second.as_slice()),
                    Some(first.as_slice()),
                    None,
                ];
                for builder in [&mut bulk, &mut scalar] {
                    for value in prefix {
                        match value {
                            Some(value) => builder.append_slice(value).unwrap(),
                            None => builder.append_null(),
                        }
                    }
                }

                bulk.append_slice_n(&third, n).unwrap();
                for _ in 0..n {
                    scalar.append_slice(&third).unwrap();
                }
                for builder in [&mut bulk, &mut scalar] {
                    builder.append_null();
                    builder.append_slice(&first).unwrap();
                }

                let bulk = bulk.finish().unwrap();
                let scalar = scalar.finish().unwrap();
                let bulk = bulk
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .expect("cardinality overflow must switch to native storage");
                let scalar = scalar
                    .as_any()
                    .downcast_ref::<FixedSizeBinaryArray>()
                    .expect("scalar overflow must switch to native storage");
                let expected = prefix
                    .into_iter()
                    .chain(std::iter::repeat_n(Some(third.as_slice()), n))
                    .chain([None, Some(first.as_slice())])
                    .collect::<Vec<_>>();
                assert_eq!(bulk.len(), prefix.len() + n + 2);
                assert_eq!(bulk.iter().collect::<Vec<_>>(), expected);
                assert_eq!(bulk, scalar);
            }
        }
    }

    fn test_checked_array_builder_generic<T, TArgs, TN, TD8, TD16>(
        array_builder_factory: impl Fn(ArrayOptions) -> AdaptiveArrayBuilder<T, TArgs, TN, TD8, TD16>,
        values: Vec<T>,
        invalid_values: Vec<T>,
        expected_data_type: DataType,
        default_value: T,
    ) where
        T: Clone + PartialEq + std::fmt::Debug,
        TArgs: Clone,
        TN: CheckedArrayAppend<Native = T> + ArrayBuilderConstructor<Args = TArgs> + ArrayBuilder,
        TD8: CheckedDictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt8Type>
            + ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper
            + UpdateDictionaryIndexInto<TD16>,
        <TD8 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
        TD16: CheckedDictionaryArrayAppend<Native = T>
            + DictionaryBuilder<UInt16Type>
            + ArrayBuilderConstructor<Args = TArgs>
            + ConvertToNativeHelper,
        <TD16 as ConvertToNativeHelper>::Accessor: NullableArrayAccessor<Native = T> + 'static,
    {
        test_array_builder_generic(&array_builder_factory, expected_data_type.clone());

        // ensure we will wont produce a builder if the array has many prepended nulls and
        // default values
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: None,
            optional: true,
            ..Default::default()
        });
        assert!(builder.append_value(&default_value.clone()).is_ok());
        builder.append_null();
        let result = builder.finish();
        assert!(result.is_none());

        let mut builder = array_builder_factory(ArrayOptions {
            optional: true,
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 4,
                min_cardinality: 4,
            }),
            ..Default::default()
        });

        assert!(builder.append_value(&values[0]).is_ok());
        assert!(builder.append_value(&values[0]).is_ok());
        assert!(builder.append_value(&values[1]).is_ok());
        builder.append_null();
        assert!(builder.append_value(&values[0]).is_ok());
        builder.append_nulls(2);
        assert!(builder.append_value(&values[1]).is_ok());

        let result = builder.finish().unwrap();
        assert_eq!(
            result.data_type(),
            &DataType::Dictionary(
                Box::new(DataType::UInt8),
                Box::new(expected_data_type.clone())
            )
        );
        assert_eq!(result.len(), 8);

        let dict_array = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let dict_keys = dict_array.keys();
        assert_eq!(
            dict_keys,
            &UInt8Array::from_iter(vec![
                Some(0),
                Some(0),
                Some(1),
                None,
                Some(0),
                None,
                None,
                Some(1)
            ])
        );
        let dict_values = dict_array
            .values()
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(dict_values.value_at(0).unwrap(), values[0]);
        assert_eq!(dict_values.value_at(1).unwrap(), values[1]);

        // expect that if dictionary options is 'None', we just get the native array
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: None,
            optional: false,
            ..Default::default()
        });
        assert!(builder.append_value(&values[0]).is_ok());
        assert!(builder.append_value(&values[1]).is_ok());
        builder.append_null();
        assert!(builder.append_value(&values[0]).is_ok());
        builder.append_nulls(2);
        assert!(builder.append_value(&values[0]).is_ok());
        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 7);
        let array = result
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(array.value_at(0).unwrap(), values[0]);
        assert_eq!(array.value_at(1).unwrap(), values[1]);
        assert!(array.value_at(2).is_none());
        assert_eq!(array.value_at(3).unwrap(), values[0]);
        assert!(array.value_at(4).is_none());
        assert!(array.value_at(5).is_none());
        assert_eq!(array.value_at(6).unwrap(), values[0]);

        // expect that when dictionary overflow happens, we get the native builder
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            optional: false,
            ..Default::default()
        });
        assert!(builder.append_value(&values[0]).is_ok());
        builder.append_null();
        builder.append_nulls(2);
        assert!(builder.append_value(&values[1]).is_ok());
        let result = builder.finish().unwrap();
        assert_eq!(result.len(), 5);
        let array = result
            .as_any()
            .downcast_ref::<<TD8 as ConvertToNativeHelper>::Accessor>()
            .unwrap();
        assert_eq!(array.value_at(0).unwrap(), values[0]);
        assert!(array.value_at(1).is_none());
        assert!(array.value_at(2).is_none());
        assert!(array.value_at(3).is_none());
        assert_eq!(array.value_at(4).unwrap(), values[1]);

        // expect that invalid values are rejected by the dictionary builder:
        let mut builder = array_builder_factory(ArrayOptions {
            dictionary_options: Some(DictionaryOptions {
                max_cardinality: 1,
                min_cardinality: 1,
            }),
            optional: false,
            ..Default::default()
        });
        let result = builder.append_value(&invalid_values[0]);
        let err = result.unwrap_err();
        assert!(matches!(err, ArrowError::InvalidArgumentError(_)))
    }

    #[test]
    fn test_checked_array_builder() {
        test_checked_array_builder_generic(
            |opts| FixedSizeBinaryArrayBuilder::new_with_args(opts, 1),
            vec![b"a".to_vec(), b"b".to_vec()],
            vec![b"aa".to_vec(), b"bb".to_vec()],
            DataType::FixedSizeBinary(1),
            vec![0],
        );
    }

    #[test]
    fn test_binary_to_utf8_array() {
        // check native array
        let input = BinaryArray::from_iter_values([b"a", b"b", b"c"]);
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let result = result.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(result, &StringArray::from_iter_values(["a", "b", "c"]));

        // check u8 dict
        let input = DictionaryArray::new(
            UInt8Array::from_iter_values([0, 1, 2]),
            Arc::new(BinaryArray::from_iter_values([b"a", b"b", b"c"])),
        );
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let result = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        assert_eq!(
            result,
            &DictionaryArray::new(
                UInt8Array::from_iter_values([0, 1, 2]),
                Arc::new(StringArray::from_iter_values(["a", "b", "c"]))
            )
        );

        // check u16 dict
        let input = DictionaryArray::new(
            UInt16Array::from_iter_values([0, 1, 2]),
            Arc::new(BinaryArray::from_iter_values([b"a", b"b", b"c"])),
        );
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let result = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt16Type>>()
            .unwrap();
        assert_eq!(
            result,
            &DictionaryArray::new(
                UInt16Array::from_iter_values([0, 1, 2]),
                Arc::new(StringArray::from_iter_values(["a", "b", "c"]))
            )
        );

        // check it returns an error about invalid type
        let input = UInt8Array::from_iter_values([1, 2, 3]);
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef));
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "Invalid argument error: expected array of type Binary, or dictionary with binary keys. Found UInt8"
        );

        // check it returns error about invalid dict type
        let input = DictionaryArray::new(
            UInt16Array::from_iter_values([0, 0, 0]),
            Arc::new(StringArray::from_iter_values(["terry"])),
        );
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef));
        let err = result.unwrap_err().to_string();
        assert_eq!(
            err,
            "Invalid argument error: expected array of type Binary, or dictionary with binary keys. Found Dictionary(UInt16, Utf8)"
        );

        // check that invalid UTF-8 is replaced with the replacement character (lossy conversion)
        let input = BinaryArray::from_iter_values([b"ab", &[0xc3u8, 0x28u8]]);
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let result = result.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(result.value(0), "ab");
        assert_eq!(result.value(1), "\u{FFFD}("); // invalid byte replaced with ?

        // check that invalid UTF-8 in dictionary values is also handled with lossy conversion
        let input = DictionaryArray::new(
            UInt8Array::from_iter_values([0, 1]),
            Arc::new(BinaryArray::from_iter_values([
                b"valid" as &[u8],
                &[0xffu8, 0xfe],
            ])),
        );
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let dict = result
            .as_any()
            .downcast_ref::<DictionaryArray<UInt8Type>>()
            .unwrap();
        let values = dict
            .values()
            .as_any()
            .downcast_ref::<StringArray>()
            .unwrap();
        assert_eq!(values.value(0), "valid");
        assert_eq!(values.value(1), "\u{FFFD}\u{FFFD}"); // both invalid bytes replaced

        // check that nulls are preserved during lossy conversion
        let input = BinaryArray::from_iter([Some(b"ok" as &[u8]), None, Some(&[0x80u8])]);
        let result = binary_to_utf8_array(&(Arc::new(input) as ArrayRef)).unwrap();
        let result = result.as_any().downcast_ref::<StringArray>().unwrap();
        assert_eq!(result.value(0), "ok");
        assert!(result.is_null(1));
        assert_eq!(result.value(2), "\u{FFFD}"); // lone continuation byte replaced
    }
}
