// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! This module contains builders for record batches for logs.

use std::sync::Arc;

use arrow::{
    array::{Array, NullBufferBuilder, RecordBatch, StructArray},
    datatypes::{Field, Fields, Schema},
    error::ArrowError,
};

use crate::{
    encode::record::{
        array::{
            ArrayAppend, ArrayAppendNulls, ArrayAppendSlice, ArrayOptions, BinaryArrayBuilder,
            CheckedArrayAppendSlice, FixedSizeBinaryArrayBuilder, Int32ArrayBuilder,
            TimestampNanosecondArrayBuilder, UInt16ArrayBuilder, UInt32ArrayBuilder,
            binary_to_utf8_array, dictionary::DictionaryOptions,
        },
        attributes::AnyValuesRecordsBuilder,
    },
    schema::{FieldExt, SpanId, TraceId, consts},
};

/// Record batch builder for logs
pub struct LogsRecordBatchBuilder {
    id: UInt16ArrayBuilder,

    /// the builder for the resource struct for this log record batch
    pub resource: ResourceBuilder,

    /// the builder for the scope struct for this log record batch
    pub scope: ScopeBuilder,

    /// the builder for the body of the log record
    pub body: LogsBodyBuilder,

    schema_url: BinaryArrayBuilder,
    time_unix_nano: TimestampNanosecondArrayBuilder,
    observed_time_unix_nano: TimestampNanosecondArrayBuilder,
    severity_number: Int32ArrayBuilder,
    severity_text: BinaryArrayBuilder,
    dropped_attributes_count: UInt32ArrayBuilder,
    flags: UInt32ArrayBuilder,
    trace_id: FixedSizeBinaryArrayBuilder,
    span_id: FixedSizeBinaryArrayBuilder,
    event_name: BinaryArrayBuilder,
}

impl LogsRecordBatchBuilder {
    /// Create a new instance of `LogRecordBatchBuilder`
    #[must_use]
    pub fn new() -> Self {
        Self {
            resource: ResourceBuilder::new(),
            scope: ScopeBuilder::new(),
            body: LogsBodyBuilder::new(),
            id: UInt16ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                default_values_optional: false,
            }),
            schema_url: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            time_unix_nano: TimestampNanosecondArrayBuilder::new(ArrayOptions {
                optional: false,
                dictionary_options: None,
                ..Default::default()
            }),
            observed_time_unix_nano: TimestampNanosecondArrayBuilder::new(ArrayOptions {
                optional: false,
                dictionary_options: None,
                ..Default::default()
            }),
            severity_number: Int32ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            severity_text: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            dropped_attributes_count: UInt32ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                ..Default::default()
            }),
            flags: UInt32ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                ..Default::default()
            }),
            trace_id: FixedSizeBinaryArrayBuilder::new_with_args(
                ArrayOptions {
                    optional: true,
                    dictionary_options: Some(DictionaryOptions::dict8()),
                    ..Default::default()
                },
                16,
            ),
            span_id: FixedSizeBinaryArrayBuilder::new_with_args(
                ArrayOptions {
                    optional: true,
                    dictionary_options: Some(DictionaryOptions::dict8()),
                    ..Default::default()
                },
                8,
            ),
            event_name: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
        }
    }

    /// Discard all state and start a new batch, sizing the text body dictionary for as many
    /// distinct values as the batch just finished.
    ///
    /// Call this after [`Self::finish`]. Only the distinct count carries over, and only to the
    /// next batch; finished arrays keep sole ownership of their buffers.
    pub fn reset_for_next_batch(&mut self) {
        let entries = self.body.any_values_builder.finished_string_entries();
        *self = Self::new();
        self.body
            .any_values_builder
            .set_string_entries_hint(entries);
    }

    /// append a value to the `id` array
    pub fn append_id(&mut self, val: Option<u16>) {
        if let Some(val) = val {
            self.id.append_value(&val);
        } else {
            self.id.append_null();
        }
    }

    /// append a value to the `time_unix_nano` array
    #[inline]
    pub fn append_time_unix_nano(&mut self, val: i64) {
        self.time_unix_nano.append_value(&val);
    }

    /// append a value to the `observed_time_unix_nano` array
    #[inline]
    pub fn append_observed_time_unix_nano(&mut self, val: i64) {
        self.observed_time_unix_nano.append_value(&val);
    }

    /// append a value to the `observed_time_unix_nano` array `n` times
    #[inline]
    pub fn append_observed_time_unix_nano_n(&mut self, val: i64, n: usize) {
        self.observed_time_unix_nano.append_value_n(&val, n);
    }

    /// append a value to the `severity_number` array
    pub fn append_severity_number(&mut self, val: Option<i32>) {
        if let Some(val) = val {
            self.severity_number.append_value(&val);
        } else {
            self.severity_number.append_null();
        }
    }

    /// append a value to the `schema_url` array
    pub fn append_schema_url(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.schema_url.append_slice(val);
        } else {
            self.schema_url.append_null();
        }
    }

    /// append a value to the `schema_url` array `n` times
    pub fn append_schema_url_n(&mut self, val: Option<&[u8]>, n: usize) {
        if let Some(val) = val {
            self.schema_url.append_slice_n(val, n);
        } else {
            self.schema_url.append_nulls(n);
        }
    }

    /// append a value to the `severity_text` array
    pub fn append_severity_text(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.severity_text.append_slice(val)
        } else {
            self.severity_text.append_null();
        }
    }

    /// append a value to the `dropped_attributes_count` array
    pub fn append_dropped_attributes_count(&mut self, val: u32) {
        self.dropped_attributes_count.append_value(&val);
    }

    /// append a value to the `dropped_attributes_count` array n times
    pub fn append_dropped_attributes_count_n(&mut self, val: u32, n: usize) {
        self.dropped_attributes_count.append_value_n(&val, n);
    }

    /// append a value to the `flags` array
    pub fn append_flags(&mut self, val: Option<u32>) {
        if let Some(val) = val {
            self.flags.append_value(&val);
        } else {
            self.flags.append_null();
        }
    }

    /// append a value to the `flags` array n times
    pub fn append_flags_n(&mut self, val: Option<u32>, n: usize) {
        if let Some(val) = val {
            self.flags.append_value_n(&val, n);
        } else {
            self.flags.append_nulls(n);
        }
    }

    /// append a value to the `trace_id` array
    pub fn append_trace_id(&mut self, val: Option<&TraceId>) -> Result<(), ArrowError> {
        if let Some(val) = val {
            self.trace_id.append_slice(val)
        } else {
            self.trace_id.append_null();
            Ok(())
        }
    }

    /// append a value to the `trace_id` array `n` times
    pub fn append_trace_id_n(&mut self, val: Option<&TraceId>, n: usize) -> Result<(), ArrowError> {
        if let Some(val) = val {
            self.trace_id.append_slice_n(val, n)
        } else {
            self.trace_id.append_nulls(n);
            Ok(())
        }
    }

    /// append a value to the `span_id` array
    pub fn append_span_id(&mut self, val: Option<&SpanId>) -> Result<(), ArrowError> {
        if let Some(val) = val {
            self.span_id.append_slice(val)
        } else {
            self.span_id.append_null();
            Ok(())
        }
    }

    /// append a value to the `span_id` array `n` times
    pub fn append_span_id_n(&mut self, val: Option<&SpanId>, n: usize) -> Result<(), ArrowError> {
        if let Some(val) = val {
            self.span_id.append_slice_n(val, n)
        } else {
            self.span_id.append_nulls(n);
            Ok(())
        }
    }

    /// append a value to the `event_name` array
    pub fn append_event_name(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.event_name.append_slice(val);
        } else {
            self.event_name.append_null();
        }
    }

    /// construct an OTAP Logs record batch from the array builders
    pub fn finish(&mut self) -> Result<RecordBatch, ArrowError> {
        let mut fields = vec![];
        let mut columns = vec![];

        if let Some(array) = self.id.finish() {
            fields.push(
                Field::new(consts::ID, array.data_type().clone(), true).with_plain_encoding(),
            );
            columns.push(array);
        }

        let resources = self.resource.finish()?;
        fields.push(Field::new(
            consts::RESOURCE,
            resources.data_type().clone(),
            true,
        ));
        columns.push(Arc::new(resources));

        let scopes = self.scope.finish()?;
        fields.push(Field::new(consts::SCOPE, scopes.data_type().clone(), true));
        columns.push(Arc::new(scopes));

        if let Some(array) = self.schema_url.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(
                consts::SCHEMA_URL,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        if let Some(array) = self.time_unix_nano.finish() {
            fields.push(Field::new(
                consts::TIME_UNIX_NANO,
                array.data_type().clone(),
                false,
            ));
            columns.push(array);
        }

        if let Some(array) = self.observed_time_unix_nano.finish() {
            fields.push(Field::new(
                consts::OBSERVED_TIME_UNIX_NANO,
                array.data_type().clone(),
                false,
            ));
            columns.push(array);
        }

        if let Some(array) = self.trace_id.finish() {
            fields.push(Field::new(
                consts::TRACE_ID,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        if let Some(array) = self.span_id.finish() {
            fields.push(Field::new(consts::SPAN_ID, array.data_type().clone(), true));
            columns.push(array);
        }

        if let Some(array) = self.severity_number.finish() {
            fields.push(Field::new(
                consts::SEVERITY_NUMBER,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        if let Some(array) = self.severity_text.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(
                consts::SEVERITY_TEXT,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        if let Some(body) = self.body.finish().transpose()? {
            fields.push(Field::new(consts::BODY, body.data_type().clone(), true));
            columns.push(Arc::new(body));
        }

        if let Some(array) = self.dropped_attributes_count.finish() {
            fields.push(Field::new(
                consts::DROPPED_ATTRIBUTES_COUNT,
                array.data_type().clone(),
                false,
            ));
            columns.push(array);
        }

        if let Some(array) = self.flags.finish() {
            fields.push(Field::new(consts::FLAGS, array.data_type().clone(), true));
            columns.push(array);
        }

        if let Some(array) = self.event_name.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(
                consts::EVENT_NAME,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns)
    }
}

/// Builder for the body of a log record.
pub struct LogsBodyBuilder {
    any_values_builder: AnyValuesRecordsBuilder,
    nulls: NullBufferBuilder,
}

impl LogsBodyBuilder {
    /// Create a new instance of `LogsBodyBuilder`
    #[must_use]
    pub fn new() -> Self {
        Self {
            any_values_builder: AnyValuesRecordsBuilder::new(),
            nulls: NullBufferBuilder::new(0),
        }
    }

    /// Append a string value to the body.
    pub fn append_str(&mut self, val: &[u8]) {
        self.any_values_builder.append_str(val);
        self.nulls.append(true);
    }

    /// Append a boolean value to the body..
    pub fn append_bool(&mut self, val: bool) {
        self.any_values_builder.append_bool(val);
        self.nulls.append(true);
    }

    /// Append an integer value to the body.
    pub fn append_int(&mut self, val: i64) {
        self.any_values_builder.append_int(val);
        self.nulls.append(true);
    }

    /// Append a double value to the body.
    pub fn append_double(&mut self, val: f64) {
        self.any_values_builder.append_double(val);
        self.nulls.append(true);
    }

    /// Append a bytes value to the body.
    pub fn append_bytes(&mut self, val: &[u8]) {
        self.any_values_builder.append_bytes(val);
        self.nulls.append(true);
    }

    /// Append a slice value to the body. The bytes should be the value serialized as CBOR
    pub fn append_slice(&mut self, val: &[u8]) {
        self.any_values_builder.append_slice(val);
        self.nulls.append(true);
    }

    /// Append a map value to the body. The bytes should be the value serialized as CBOR
    pub fn append_map(&mut self, val: &[u8]) {
        self.any_values_builder.append_map(val);
        self.nulls.append(true);
    }

    /// Append a null value to the body
    pub fn append_null(&mut self) {
        self.any_values_builder.append_empty();
        self.nulls.append_null();
    }

    /// Finish this builder and try to build the resulting `StructArray` for the log body.
    ///
    /// Returns `None` when the body is entirely null. Otherwise, returns `Some(Err(_))`
    /// if building the `StructArray` fails, or `Some(Ok(_))` with the resulting array
    /// on success.
    pub fn finish(&mut self) -> Option<Result<StructArray, ArrowError>> {
        let len = self.nulls.len();
        let nulls = self.nulls.finish();

        // if it's all null, don't bother creating the struct array
        if let Some(nulls) = &nulls
            && nulls.null_count() == len
        {
            self.any_values_builder.clear_finished_string_entries();
            return None;
        }

        let mut fields = vec![];
        let mut columns = vec![];
        if let Err(e) = self.any_values_builder.finish(&mut columns, &mut fields) {
            return Some(Err(e));
        }

        Some(StructArray::try_new(Fields::from(fields), columns, nulls))
    }
}

/// Builder for the `resource` struct column of the logs OTAP record.
pub struct ResourceBuilder {
    id: UInt16ArrayBuilder,
    schema_url: BinaryArrayBuilder,
    dropped_attributes_count: UInt32ArrayBuilder,
}

impl ResourceBuilder {
    /// Create a new instance of this resource builder
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: UInt16ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                default_values_optional: false,
            }),
            schema_url: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            dropped_attributes_count: UInt32ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                ..Default::default()
            }),
        }
    }

    /// Append a value to the `id` array
    pub fn append_id(&mut self, val: Option<u16>) {
        if let Some(val) = val {
            self.id.append_value(&val);
        } else {
            self.id.append_null();
        }
    }

    /// Append the value of `id` to the builder `n` times
    pub fn append_id_n(&mut self, val: u16, n: usize) {
        self.id.append_value_n(&val, n);
    }

    /// Append a value to the `schema_url` array
    pub fn append_schema_url(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.schema_url.append_slice(val)
        } else {
            self.schema_url.append_null();
        }
    }

    /// Append a value to the `schema_url` array `n` times
    pub fn append_schema_url_n(&mut self, val: Option<&[u8]>, n: usize) {
        if let Some(val) = val {
            self.schema_url.append_slice_n(val, n);
        } else {
            self.schema_url.append_nulls(n);
        }
    }

    /// Append a value to the `dropped_attributes_count` array
    pub fn append_dropped_attributes_count(&mut self, val: u32) {
        self.dropped_attributes_count.append_value(&val);
    }

    /// Append a value to the `dropped_attributes_count` array `n` times
    pub fn append_dropped_attributes_count_n(&mut self, val: u32, n: usize) {
        self.dropped_attributes_count.append_value_n(&val, n);
    }

    /// Finish this builder and build the resulting `StructArray` for the resource
    pub fn finish(&mut self) -> Result<StructArray, ArrowError> {
        let mut fields = vec![];
        let mut columns = vec![];

        if let Some(array) = self.id.finish() {
            fields.push(
                Field::new(consts::ID, array.data_type().clone(), true).with_plain_encoding(),
            );
            columns.push(array);
        }

        if let Some(array) = self.schema_url.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(
                consts::SCHEMA_URL,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        if let Some(array) = self.dropped_attributes_count.finish() {
            fields.push(Field::new(
                consts::DROPPED_ATTRIBUTES_COUNT,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        let len = columns.first().map(Array::len).unwrap_or_default();
        StructArray::try_new_with_length(Fields::from(fields), columns, None, len)
    }
}

/// Builder for the scope struct column of the logs OTAP batch
pub struct ScopeBuilder {
    id: UInt16ArrayBuilder,
    name: BinaryArrayBuilder,
    version: BinaryArrayBuilder,
    dropped_attributes_count: UInt32ArrayBuilder,
}

impl ScopeBuilder {
    /// Create a new instance of this scope builder
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: UInt16ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                default_values_optional: false,
            }),
            name: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            version: BinaryArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: Some(DictionaryOptions::dict8()),
                ..Default::default()
            }),
            dropped_attributes_count: UInt32ArrayBuilder::new(ArrayOptions {
                optional: true,
                dictionary_options: None,
                ..Default::default()
            }),
        }
    }

    /// Append a value to the `id` array
    pub fn append_id(&mut self, val: Option<u16>) {
        if let Some(val) = val {
            self.id.append_value(&val);
        } else {
            self.id.append_null();
        }
    }

    /// Append the value of `id` to the builder `n` times
    pub fn append_id_n(&mut self, val: u16, n: usize) {
        self.id.append_value_n(&val, n);
    }

    /// Append a value to the `name` array
    pub fn append_name(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.name.append_slice(val)
        } else {
            self.name.append_null();
        }
    }

    /// Append a value to the `name` array n times
    pub fn append_name_n(&mut self, val: Option<&[u8]>, n: usize) {
        if let Some(val) = val {
            self.name.append_slice_n(val, n);
        } else {
            self.name.append_nulls(n);
        }
    }

    /// Append a value to the `version` array
    pub fn append_version(&mut self, val: Option<&[u8]>) {
        if let Some(val) = val {
            self.version.append_slice(val);
        } else {
            self.version.append_null();
        }
    }

    /// Append a value to the `version` array n times`
    pub fn append_version_n(&mut self, val: Option<&[u8]>, n: usize) {
        if let Some(val) = val {
            self.version.append_slice_n(val, n);
        } else {
            self.version.append_nulls(n);
        }
    }

    /// Append a value to the `dropped_attributes_count` array
    pub fn append_dropped_attributes_count(&mut self, val: u32) {
        self.dropped_attributes_count.append_value(&val);
    }

    /// Append a value to the `dropped_attributes_count` array `n` times
    pub fn append_dropped_attributes_count_n(&mut self, val: u32, n: usize) {
        self.dropped_attributes_count.append_value_n(&val, n);
    }

    /// Finish this builder and build the resulting `StructArray` for the scope
    pub fn finish(&mut self) -> Result<StructArray, ArrowError> {
        let mut fields = vec![];
        let mut columns = vec![];

        if let Some(array) = self.id.finish() {
            fields.push(
                Field::new(consts::ID, array.data_type().clone(), true).with_plain_encoding(),
            );
            columns.push(array);
        }

        if let Some(array) = self.name.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(consts::NAME, array.data_type().clone(), true));
            columns.push(array);
        }

        if let Some(array) = self.version.finish() {
            let array = binary_to_utf8_array(&array)?;
            fields.push(Field::new(consts::VERSION, array.data_type().clone(), true));
            columns.push(array);
        }

        if let Some(array) = self.dropped_attributes_count.finish() {
            fields.push(Field::new(
                consts::DROPPED_ATTRIBUTES_COUNT,
                array.data_type().clone(),
                true,
            ));
            columns.push(array);
        }

        let len = columns.first().map(Array::len).unwrap_or_default();
        StructArray::try_new_with_length(Fields::from(fields), columns, None, len)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use arrow::array::{AsArray, StringArray};
    use arrow::datatypes::UInt16Type;

    enum Body {
        Null,
        Bytes,
        Text(String),
    }

    fn unique(count: usize) -> Vec<Body> {
        (0..count).map(|i| Body::Text(format!("{i:05}"))).collect()
    }

    fn repeated(count: usize) -> Vec<Body> {
        (0..count).map(|_| Body::Text("same".into())).collect()
    }

    fn append(builder: &mut LogsRecordBatchBuilder, bodies: &[Body]) {
        for body in bodies {
            builder.append_time_unix_nano(0);
            builder.append_observed_time_unix_nano(0);
            match body {
                Body::Null => builder.body.append_null(),
                Body::Bytes => builder.body.append_bytes(&[0xff, 0]),
                Body::Text(text) => builder.body.append_str(text.as_bytes()),
            }
        }
        let rows = bodies.len();
        builder.resource.append_id_n(0, rows);
        builder.scope.append_id_n(0, rows);
    }

    fn finish_and_reset(builder: &mut LogsRecordBatchBuilder, bodies: &[Body]) -> RecordBatch {
        append(builder, bodies);
        let batch = builder.finish().unwrap();
        builder.reset_for_next_batch();
        batch
    }

    fn text_column(batch: &RecordBatch) -> Option<&Arc<dyn Array>> {
        batch
            .column_by_name(consts::BODY)?
            .as_struct()
            .column_by_name(consts::ATTRIBUTE_STR)
    }

    /// Allocated capacity of the text dictionary as (keys, value offsets, value bytes).
    fn capacities(batch: &RecordBatch) -> (usize, usize, usize) {
        let dict = text_column(batch).unwrap().as_dictionary::<UInt16Type>();
        let values = dict.values().as_string::<i32>();
        (
            dict.keys().values().inner().capacity() / size_of::<u16>(),
            values.offsets().inner().inner().capacity() / size_of::<i32>(),
            values.values().capacity(),
        )
    }

    /// Scenario: One reused builder encodes batches that change cardinality and start with, mix, or omit null, empty, binary and text bodies.
    /// Guarantees: Every batch has the schema, validity, dictionary keys and values that a fresh builder produces, and stays unchanged while later batches are built.
    #[test]
    fn reset_batches_match_fresh_builders() {
        let empty = || Body::Text(String::new());
        let text = || Body::Text("text".into());
        let batches = [
            unique(3000),
            vec![text()],
            unique(3000),
            repeated(3000),
            unique(3000),
            vec![Body::Null, Body::Null],
            unique(3000),
            vec![Body::Bytes],
            unique(3000),
            vec![Body::Null, Body::Bytes, empty(), text(), Body::Null, text()],
            unique(3000),
            vec![empty(), empty()],
            unique(3000),
            vec![empty(), text(), Body::Bytes],
        ];

        let mut reused = LogsRecordBatchBuilder::new();
        let finished: Vec<_> = batches
            .iter()
            .map(|bodies| finish_and_reset(&mut reused, bodies))
            .collect();

        for (index, (actual, bodies)) in finished.iter().zip(&batches).enumerate() {
            let mut fresh = LogsRecordBatchBuilder::new();
            append(&mut fresh, bodies);
            let expected = fresh.finish().unwrap();
            assert_eq!(actual, &expected, "batch {index}");
            if let (Some(actual), Some(expected)) = (text_column(actual), text_column(&expected)) {
                let actual = actual.as_dictionary::<UInt16Type>();
                let expected = expected.as_dictionary::<UInt16Type>();
                assert_eq!(actual.keys(), expected.keys(), "batch {index}");
                assert_eq!(actual.values(), expected.values(), "batch {index}");
            }
        }
    }

    /// Scenario: A high-cardinality batch is followed by small, repetitive, text-free and null-prefixed batches.
    /// Guarantees: Only dictionary entry storage is reserved, only for the immediately following batch, and never for payload bytes or without a reset.
    #[test]
    fn entry_reservation_lasts_one_batch() {
        const LARGE: usize = 5000;
        let small = [Body::Text("small".into())];
        let assert_reserved = |batch: &RecordBatch, reserved: bool| {
            let (keys, offsets, bytes) = capacities(batch);
            assert_eq!(keys >= LARGE, reserved, "{keys} keys");
            assert_eq!(offsets > LARGE, reserved, "{offsets} offsets");
            assert!(bytes < LARGE, "{bytes} value bytes");
        };

        let mut builder = LogsRecordBatchBuilder::new();
        let _ = finish_and_reset(&mut builder, &unique(LARGE));
        assert_reserved(&finish_and_reset(&mut builder, &small), true);
        assert_reserved(&finish_and_reset(&mut builder, &small), false);

        // Many rows but one distinct value: no entries are reserved for the next batch.
        let _ = finish_and_reset(&mut builder, &repeated(LARGE));
        assert_reserved(&finish_and_reset(&mut builder, &small), false);

        for without_text in [Body::Null, Body::Bytes] {
            let _ = finish_and_reset(&mut builder, &unique(LARGE));
            let batch = finish_and_reset(&mut builder, &[without_text]);
            assert!(text_column(&batch).is_none());
            assert_reserved(&finish_and_reset(&mut builder, &small), false);
        }

        let _ = finish_and_reset(&mut builder, &unique(LARGE));
        let prefixed = [Body::Null, Body::Bytes, Body::Text("small".into())];
        assert_reserved(&finish_and_reset(&mut builder, &prefixed), true);

        let mut fresh = LogsRecordBatchBuilder::new();
        let _ = finish_and_reset(&mut fresh, &unique(LARGE));
        fresh = LogsRecordBatchBuilder::new();
        assert_reserved(&finish_and_reset(&mut fresh, &small), false);
    }

    /// Scenario: One builder finishes a high-cardinality batch and then an all-null batch before it is reset.
    /// Guarantees: The next batch is sized from the all-null batch, not from the older distinct count.
    #[test]
    fn all_null_batch_clears_earlier_reservation() {
        const LARGE: usize = 5000;
        let mut builder = LogsRecordBatchBuilder::new();
        append(&mut builder, &unique(LARGE));
        let _ = builder.finish().unwrap();
        let batch = finish_and_reset(&mut builder, &[Body::Null, Body::Null]);
        assert!(batch.column_by_name(consts::BODY).is_none());

        let (keys, offsets, _) = capacities(&finish_and_reset(&mut builder, &unique(1)));
        assert!(keys < LARGE, "{keys} keys");
        assert!(offsets < LARGE, "{offsets} offsets");
    }

    /// Scenario: A batch fills the u16 key space, and the next one exceeds it by one distinct value.
    /// Guarantees: The largest possible reservation still falls back to a native column with every value intact, and the fallback reserves nothing for the next batch.
    #[test]
    fn largest_reservation_survives_dictionary_overflow() {
        let full = usize::from(u16::MAX);
        let mut builder = LogsRecordBatchBuilder::new();
        let batch = finish_and_reset(&mut builder, &unique(full));
        let dict = text_column(&batch).unwrap().as_dictionary::<UInt16Type>();
        assert_eq!(dict.values().len(), full);

        let batch = finish_and_reset(&mut builder, &unique(full + 1));
        let expected = StringArray::from_iter_values((0..=full).map(|i| format!("{i:05}")));
        assert_eq!(text_column(&batch).unwrap().as_string::<i32>(), &expected);

        let batch = finish_and_reset(&mut builder, &unique(1));
        assert!(capacities(&batch).0 < full);
    }
}
