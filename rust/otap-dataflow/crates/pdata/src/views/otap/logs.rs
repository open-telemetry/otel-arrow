// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Zero-copy view implementation for OTAP Arrow RecordBatches (Logs)
//!
//! This module provides a direct view over OTAP Arrow columnar data without any conversion
//! to OTLP bytes or Prost messages, enabling true zero-copy iteration.

use std::collections::BTreeMap;

use arrow::array::{Array, RecordBatch, UInt16Array};

#[cfg(test)]
use arrow::array::{TimestampNanosecondArray, UInt32Array};

use crate::DecodedOtapArrowRecords;
use crate::arrays::NullableArrayAccessor;
use crate::error::Error;
#[cfg(test)]
use crate::otap::OtapArrowRecords;
use crate::otlp::attributes::{Attribute16Arrays, AttributeValueType};
use crate::otlp::common::{ResourceArrays, ScopeArrays};
use crate::otlp::logs::{LogBodyArrays, LogsArrays};
use crate::proto::opentelemetry::arrow::v1::ArrowPayloadType;
use crate::schema::{SpanId, TraceId};
use crate::views::otap::common::{
    OtapAnyValueView, OtapAttributeIter, OtapAttributeView, RowGroup, RowGroupIter,
    build_attribute_index, group_by_resource_id, group_by_scope_id,
};
use otel_arrow_dfe_pdata_views::views::common::{InstrumentationScopeView, Str};
use otel_arrow_dfe_pdata_views::views::logs::{
    LogRecordView, LogsDataView, ResourceLogsView, ScopeLogsView,
};
use otel_arrow_dfe_pdata_views::views::resource::ResourceView;

/// Zero-copy view over OTAP logs Arrow RecordBatches
pub struct OtapLogsView<'a> {
    // Cached root (Logs) columns. `None` when the root Logs payload is missing.
    // Per the OTAP spec, a missing root payload is semantically equivalent to one
    // with 0 rows, so when this is `None` the view simply emits 0 rows (the
    // hierarchy maps below are empty).
    columns: Option<LogsArrays<'a>>, // ~220 bytes when present
    resource_columns: Option<ResourceArrays<'a>>,
    scope_columns: Option<ScopeArrays<'a>>,

    resource_attrs: Option<Attribute16Arrays<'a>>, // ~168 bytes when present
    scope_attrs: Option<Attribute16Arrays<'a>>,    // ~168 bytes when present
    log_attrs: Option<Attribute16Arrays<'a>>,      // ~168 bytes when present

    // Pre-computed indices for hierarchy reconstruction. Empty when the root
    // payload is missing (0 rows).
    //
    // These are built once at construction to avoid O(N*M) scans during iteration.
    // Without these, we'd need to scan the entire logs batch for each resource/scope
    // to find matching rows.
    //
    // Resource ID -> List of rows (RowGroup)
    resource_groups: Vec<(u16, RowGroup)>,
    // Resource ID -> List of (Scope ID, RowGroup)
    scope_groups_map: BTreeMap<u16, Vec<(u16, RowGroup)>>,

    // Pre-computed attribute matching indices.
    //
    // Memory allocation: Stores IDs and row indices only, not actual data.
    // Example: 1000 logs with 4 log attributes each allocates ~50 KB for these
    // index structures (resource/scope attributes add negligibly since there are
    // typically only 1-10 resources/scopes). The actual attribute strings (~200 KB)
    // remain in the Arrow RecordBatch (zero-copy).
    //
    // TODO: Consider HashMap instead of BTreeMap for log_attrs_map when log count
    // is large (>1000).
    //
    // Current choice (BTreeMap): Optimizes for memory efficiency over lookup speed.
    // HashMap requires extra capacity beyond the actual entry count to maintain low
    // collision rates, which adds overhead when multiplied across many batches in a
    // high-performance pipeline. BTreeMap stores data more compactly. For resource/
    // scope maps (1-10 entries), this is clearly better. For log_attrs_map, we trade
    // O(log n) lookups for lower memory, where O(log n) on u16 keys is still fast.
    //
    // Future consideration: If profiling shows (1) batches consistently have 1000+
    // logs, AND (2) attribute lookup is a bottleneck, then HashMap's O(1) might
    // justify the memory cost. Requires measuring typical log count and attributes-
    // per-log in production workloads.
    //
    // Parent ID -> List of attribute row indices (for O(log n) attribute lookup)
    resource_attrs_map: BTreeMap<u16, Vec<usize>>,
    scope_attrs_map: BTreeMap<u16, Vec<usize>>,
    log_attrs_map: BTreeMap<u16, Vec<usize>>,
}

impl<'a> OtapLogsView<'a> {
    /// Create a new OTAP logs view from Arrow RecordBatches
    #[inline]
    fn new(
        logs_batch: Option<&'a RecordBatch>,
        resource_attrs: Option<&'a RecordBatch>,
        scope_attrs: Option<&'a RecordBatch>,
        log_attrs: Option<&'a RecordBatch>,
    ) -> Result<Self, Error> {
        // 1. Cache root columns for O(1) access.
        let columns = logs_batch.map(LogsArrays::try_from).transpose()?;
        let resource_columns = logs_batch.map(ResourceArrays::try_from).transpose()?;
        let scope_columns = logs_batch.map(ScopeArrays::try_from).transpose()?;

        // 2. Pre-compute resource/scope grouping. When the root batch is missing
        //    these stay empty, so iteration yields 0 rows.
        let mut resource_groups = Vec::new();
        let mut scope_groups_map = BTreeMap::new();
        if let Some(logs_batch) = logs_batch {
            resource_groups = group_by_resource_id(logs_batch);
            for (resource_id, row_indices) in &resource_groups {
                let scope_groups = group_by_scope_id(logs_batch, row_indices);
                let _ = scope_groups_map.insert(*resource_id, scope_groups);
            }
        }

        // 4. Pre-compute attribute mappings
        let resource_attrs_map = if let Some(batch) = resource_attrs {
            build_attribute_index(batch)
        } else {
            BTreeMap::new()
        };

        let scope_attrs_map = if let Some(batch) = scope_attrs {
            build_attribute_index(batch)
        } else {
            BTreeMap::new()
        };

        let log_attrs_map = if let Some(batch) = log_attrs {
            build_attribute_index(batch)
        } else {
            BTreeMap::new()
        };

        Ok(Self {
            columns,
            resource_columns,
            scope_columns,
            resource_attrs: resource_attrs
                .map(Attribute16Arrays::try_from)
                .transpose()?,
            scope_attrs: scope_attrs.map(Attribute16Arrays::try_from).transpose()?,
            log_attrs: log_attrs.map(Attribute16Arrays::try_from).transpose()?,
            resource_groups,
            scope_groups_map,
            resource_attrs_map,
            scope_attrs_map,
            log_attrs_map,
        })
    }
}

impl<'a> TryFrom<&'a DecodedOtapArrowRecords<'_>> for OtapLogsView<'a> {
    type Error = Error;

    fn try_from(records: &'a DecodedOtapArrowRecords<'_>) -> Result<Self, Self::Error> {
        let records = records.as_ref();
        let logs_batch = records.get(ArrowPayloadType::Logs);

        let resource_attrs = records.get(ArrowPayloadType::ResourceAttrs);
        let scope_attrs = records.get(ArrowPayloadType::ScopeAttrs);
        let log_attrs = records.get(ArrowPayloadType::LogAttrs);

        Self::new(logs_batch, resource_attrs, scope_attrs, log_attrs)
    }
}

impl<'a> LogsDataView for OtapLogsView<'a> {
    type ResourceLogs<'res>
        = OtapResourceLogsView<'res>
    where
        Self: 'res;

    type ResourcesIter<'res>
        = OtapResourceLogsIter<'res>
    where
        Self: 'res;

    #[inline]
    fn resources(&self) -> Self::ResourcesIter<'_> {
        OtapResourceLogsIter::new(self)
    }
}

/// Iterator over distinct resource groups in OTAP logs
pub struct OtapResourceLogsIter<'a> {
    view: &'a OtapLogsView<'a>,
    resource_groups: std::slice::Iter<'a, (u16, RowGroup)>,
}

impl<'a> OtapResourceLogsIter<'a> {
    #[inline]
    fn new(view: &'a OtapLogsView<'a>) -> Self {
        // Iterate over pre-computed resource groups stored in the view. When the
        // root batch is missing there are no groups, so the iterator is empty.
        Self {
            view,
            resource_groups: view.resource_groups.iter(),
        }
    }
}

impl<'a> Iterator for OtapResourceLogsIter<'a> {
    type Item = OtapResourceLogsView<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let (resource_id, row_indices) = self.resource_groups.next()?;

        Some(OtapResourceLogsView {
            view: self.view,
            resource_id: *resource_id,
            row_indices,
        })
    }
}

/// View of a single ResourceLogs in OTAP format
pub struct OtapResourceLogsView<'a> {
    view: &'a OtapLogsView<'a>,
    resource_id: u16,
    // row index of the first log
    row_indices: &'a RowGroup,
}

impl<'a> ResourceLogsView for OtapResourceLogsView<'a> {
    type Resource<'res>
        = OtapResourceView<'res>
    where
        Self: 'res;

    type ScopeLogs<'scp>
        = OtapScopeLogsView<'scp>
    where
        Self: 'scp;

    type ScopesIter<'scp>
        = OtapScopeLogsIter<'scp>
    where
        Self: 'scp;

    #[inline]
    fn resource(&self) -> Option<Self::Resource<'_>> {
        let first_row_index = self.row_indices.iter().next()?;
        Some(OtapResourceView {
            view: self.view,
            resource_id: self.resource_id,
            first_row_index,
        })
    }

    #[inline]
    fn scopes(&self) -> Self::ScopesIter<'_> {
        OtapScopeLogsIter::new(self)
    }

    #[inline]
    fn schema_url(&self) -> Option<Str<'_>> {
        let first_row = self.row_indices.iter().next()?;
        self.view
            .resource_columns
            .as_ref()?
            .schema_url
            .as_ref()
            .and_then(|c| c.str_at(first_row))
            .map(|s| s.as_bytes())
    }
}

/// Iterator over scope logs within a resource
pub struct OtapScopeLogsIter<'a> {
    view: &'a OtapLogsView<'a>,
    scope_groups: std::slice::Iter<'a, (u16, RowGroup)>,
}

impl<'a> OtapScopeLogsIter<'a> {
    #[inline]
    fn new(resource_view: &'a OtapResourceLogsView<'a>) -> Self {
        // Use pre-computed scope groups for this resource. If the root batch is
        // missing there are no groups (empty iterator).
        let scope_groups = resource_view
            .view
            .scope_groups_map
            .get(&resource_view.resource_id)
            .map(|v| v.iter())
            .unwrap_or_default();

        Self {
            view: resource_view.view,
            scope_groups,
        }
    }
}

impl<'a> Iterator for OtapScopeLogsIter<'a> {
    type Item = OtapScopeLogsView<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let (scope_id, row_indices) = self.scope_groups.next()?;

        Some(OtapScopeLogsView {
            view: self.view,
            scope_id: *scope_id,
            row_indices,
        })
    }
}

/// View of a single ScopeLogs in OTAP format
pub struct OtapScopeLogsView<'a> {
    view: &'a OtapLogsView<'a>,
    scope_id: u16,
    row_indices: &'a RowGroup, // Rows belonging to this scope
}

impl<'a> ScopeLogsView for OtapScopeLogsView<'a> {
    type Scope<'scp>
        = OtapInstrumentationScopeView<'scp>
    where
        Self: 'scp;

    type LogRecord<'rec>
        = OtapLogRecordView<'rec>
    where
        Self: 'rec;

    type LogRecordsIter<'rec>
        = OtapLogRecordsIter<'rec>
    where
        Self: 'rec;

    #[inline]
    fn scope(&self) -> Option<Self::Scope<'_>> {
        let first_row_index = self.row_indices.iter().next()?;
        Some(OtapInstrumentationScopeView {
            view: self.view,
            scope_id: self.scope_id,
            first_row_index,
        })
    }

    #[inline]
    fn log_records(&self) -> Self::LogRecordsIter<'_> {
        OtapLogRecordsIter::new(self.view, self.row_indices)
    }

    #[inline]
    fn schema_url(&self) -> Option<Str<'_>> {
        let first_row = self.row_indices.iter().next()?;
        self.view
            .columns
            .as_ref()?
            .schema_url
            .as_ref()
            .and_then(|col| col.str_at(first_row).map(|s| s.as_bytes()))
    }
}

/// Iterator over log records within a scope
pub struct OtapLogRecordsIter<'a> {
    view: &'a OtapLogsView<'a>,
    row_indices: RowGroupIter<'a>,
}

impl<'a> OtapLogRecordsIter<'a> {
    #[inline]
    fn new(view: &'a OtapLogsView<'a>, row_indices: &'a RowGroup) -> Self {
        Self {
            view,
            row_indices: row_indices.iter(),
        }
    }
}

impl<'a> Iterator for OtapLogRecordsIter<'a> {
    type Item = OtapLogRecordView<'a>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let row_idx = self.row_indices.next()?;

        Some(OtapLogRecordView {
            view: self.view,
            row_idx,
        })
    }
}

/// View of a single LogRecord in OTAP format
pub struct OtapLogRecordView<'a> {
    view: &'a OtapLogsView<'a>,
    row_idx: usize,
}

impl<'a> LogRecordView for OtapLogRecordView<'a> {
    type Attribute<'att>
        = OtapAttributeView<'att>
    where
        Self: 'att;

    type AttributeIter<'att>
        = OtapAttributeIter<'att>
    where
        Self: 'att;

    type Body<'bod>
        = OtapAnyValueView<'bod>
    where
        Self: 'bod;

    #[inline]
    fn time_unix_nano(&self) -> Option<u64> {
        self.columns()?.time_unix_nano.as_ref().and_then(|col| {
            if col.is_valid(self.row_idx) {
                Some(col.value(self.row_idx) as u64)
            } else {
                None
            }
        })
    }

    #[inline]
    fn observed_time_unix_nano(&self) -> Option<u64> {
        self.columns()?
            .observed_time_unix_nano
            .as_ref()
            .and_then(|col| {
                if col.is_valid(self.row_idx) {
                    Some(col.value(self.row_idx) as u64)
                } else {
                    None
                }
            })
    }

    #[inline]
    fn severity_number(&self) -> Option<i32> {
        self.columns()?
            .severity_number
            .as_ref()
            .and_then(|col| col.value_at(self.row_idx))
    }

    #[inline]
    fn severity_text(&self) -> Option<Str<'_>> {
        self.columns()?
            .severity_text
            .as_ref()
            .and_then(|col| col.str_at(self.row_idx).map(|s| s.as_bytes()))
    }

    #[inline]
    fn body(&self) -> Option<Self::Body<'_>> {
        // Extract body value from the cached body columns
        self.columns()?
            .body
            .as_ref()
            .and_then(|cols| get_body_from_struct(cols, self.row_idx))
    }

    #[inline]
    fn attributes(&self) -> Self::AttributeIter<'_> {
        let log_id = self
            .columns()
            .and_then(|columns| get_log_id(columns.id, self.row_idx));
        let matching_rows = log_id
            .and_then(|id| self.view.log_attrs_map.get(&id))
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        OtapAttributeIter {
            attrs: self.view.log_attrs.as_ref(),
            matching_rows,
            current_idx: 0,
        }
    }

    #[inline]
    fn dropped_attributes_count(&self) -> u32 {
        self.columns()
            .and_then(|columns| columns.dropped_attributes_count.as_ref())
            .map(|col| {
                if col.is_valid(self.row_idx) {
                    col.value(self.row_idx)
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }

    #[inline]
    fn flags(&self) -> Option<u32> {
        self.columns()?.flags.as_ref().and_then(|col| {
            if col.is_valid(self.row_idx) {
                Some(col.value(self.row_idx))
            } else {
                None
            }
        })
    }

    #[inline]
    fn trace_id(&self) -> Option<&TraceId> {
        self.columns()?.trace_id.as_ref().and_then(|col| {
            col.slice_at(self.row_idx)
                .and_then(|bytes| bytes.try_into().ok())
        })
    }

    #[inline]
    fn span_id(&self) -> Option<&SpanId> {
        self.columns()?.span_id.as_ref().and_then(|col| {
            col.slice_at(self.row_idx)
                .and_then(|bytes| bytes.try_into().ok())
        })
    }

    #[inline]
    fn event_name(&self) -> Option<Str<'_>> {
        self.columns()?
            .event_name
            .as_ref()
            .and_then(|col| col.str_at(self.row_idx).map(|s| s.as_bytes()))
    }
}

impl<'a> OtapLogRecordView<'a> {
    /// Cached root columns for the view, if the root batch is present.
    #[inline]
    fn columns(&self) -> Option<&'a LogsArrays<'a>> {
        self.view.columns.as_ref()
    }
}

// ===== Resource and Scope Views =====

/// View of a Resource in OTAP format
pub struct OtapResourceView<'a> {
    view: &'a OtapLogsView<'a>,
    resource_id: u16,
    first_row_index: usize,
}

impl<'a> ResourceView for OtapResourceView<'a> {
    type Attribute<'att>
        = OtapAttributeView<'att>
    where
        Self: 'att;

    type AttributesIter<'att>
        = OtapAttributeIter<'att>
    where
        Self: 'att;

    #[inline]
    fn attributes(&self) -> Self::AttributesIter<'_> {
        let matching_rows = self
            .view
            .resource_attrs_map
            .get(&self.resource_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        OtapAttributeIter {
            attrs: self.view.resource_attrs.as_ref(),
            matching_rows,
            current_idx: 0,
        }
    }

    #[inline]
    fn dropped_attributes_count(&self) -> u32 {
        self.view
            .resource_columns
            .as_ref()
            .and_then(|cols| cols.dropped_attributes_count.as_ref())
            .map(|col| {
                if col.is_valid(self.first_row_index) {
                    col.value(self.first_row_index)
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }
}

/// View of an InstrumentationScope in OTAP format
pub struct OtapInstrumentationScopeView<'a> {
    view: &'a OtapLogsView<'a>,
    scope_id: u16,
    first_row_index: usize,
}

impl<'a> InstrumentationScopeView for OtapInstrumentationScopeView<'a> {
    type Attribute<'att>
        = OtapAttributeView<'att>
    where
        Self: 'att;

    type AttributeIter<'att>
        = OtapAttributeIter<'att>
    where
        Self: 'att;

    #[inline]
    fn name(&self) -> Option<Str<'_>> {
        self.view
            .scope_columns
            .as_ref()?
            .name
            .as_ref()
            .and_then(|col| col.str_at(self.first_row_index).map(|s| s.as_bytes()))
    }

    #[inline]
    fn version(&self) -> Option<Str<'_>> {
        self.view
            .scope_columns
            .as_ref()?
            .version
            .as_ref()
            .and_then(|col| col.str_at(self.first_row_index).map(|s| s.as_bytes()))
    }

    #[inline]
    fn attributes(&self) -> Self::AttributeIter<'_> {
        let matching_rows = self
            .view
            .scope_attrs_map
            .get(&self.scope_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[]);

        OtapAttributeIter {
            attrs: self.view.scope_attrs.as_ref(),
            matching_rows,
            current_idx: 0,
        }
    }

    #[inline]
    fn dropped_attributes_count(&self) -> u32 {
        self.view
            .scope_columns
            .as_ref()
            .and_then(|cols| cols.dropped_attributes_count.as_ref())
            .map(|col| {
                if col.is_valid(self.first_row_index) {
                    col.value(self.first_row_index)
                } else {
                    0
                }
            })
            .unwrap_or(0)
    }
}

fn get_body_from_struct<'a>(
    cols: &'a LogBodyArrays<'a>,
    row_idx: usize,
) -> Option<OtapAnyValueView<'a>> {
    if !cols.is_valid(row_idx) {
        return None;
    }

    let anyval = &cols.anyval_arrays;
    let type_array = &anyval.attr_type;

    if !type_array.is_valid(row_idx) {
        return Some(OtapAnyValueView::Empty);
    }

    let value_type = AttributeValueType::try_from(type_array.value(row_idx)).ok()?;

    // Extract the appropriate value field based on type
    match value_type {
        AttributeValueType::Str => Some(
            anyval
                .attr_str
                .as_ref()
                .and_then(|accessor| accessor.str_at(row_idx))
                .map(|s| OtapAnyValueView::Str(s.as_bytes()))
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        AttributeValueType::Int => Some(
            anyval
                .attr_int
                .as_ref()
                .and_then(|accessor| accessor.value_at(row_idx))
                .map(OtapAnyValueView::Int)
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        AttributeValueType::Double => Some(
            anyval
                .attr_double
                .and_then(|arr| {
                    if arr.is_valid(row_idx) {
                        Some(OtapAnyValueView::Double(arr.value(row_idx)))
                    } else {
                        None
                    }
                })
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        AttributeValueType::Bool => Some(
            anyval
                .attr_bool
                .and_then(|arr| {
                    if arr.is_valid(row_idx) {
                        Some(OtapAnyValueView::Bool(arr.value(row_idx)))
                    } else {
                        None
                    }
                })
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        AttributeValueType::Bytes => Some(
            anyval
                .attr_bytes
                .as_ref()
                .and_then(|accessor| accessor.slice_at(row_idx))
                .map(OtapAnyValueView::Bytes)
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        AttributeValueType::Map | AttributeValueType::Slice => Some(
            anyval
                .attr_ser
                .as_ref()
                .and_then(|accessor| accessor.slice_at(row_idx))
                .map(OtapAnyValueView::Serialized)
                .unwrap_or(OtapAnyValueView::Empty),
        ),
        _ => Some(OtapAnyValueView::Empty),
    }
}

/// Helper to get log ID from logs batch for attribute matching
fn get_log_id(id_array: Option<&UInt16Array>, row_idx: usize) -> Option<u16> {
    let array = id_array?;
    if array.is_valid(row_idx) {
        Some(array.value(row_idx))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otap::{Logs, from_record_messages};
    use crate::proto::opentelemetry::arrow::v1::BatchArrowRecords;
    use crate::proto::opentelemetry::common::v1::AnyValue;
    use crate::proto::opentelemetry::common::v1::ArrayValue;
    use crate::proto::opentelemetry::common::v1::KeyValue;
    use crate::proto::opentelemetry::common::v1::KeyValueList;
    use crate::proto::opentelemetry::common::v1::any_value;
    use crate::proto::opentelemetry::logs::v1::LogRecord;
    use crate::schema::UTC_TIME_ZONE;
    use crate::schema::consts;
    use crate::testing::round_trip::to_otap_logs;
    use crate::{Consumer, Producer};
    use arrow::array::{
        ArrayRef, BinaryArray, DictionaryArray, Int32Array, Int64Array, StringArray, StructArray,
        UInt8Array, UInt16Array,
    };
    use arrow::buffer::NullBuffer;
    use arrow::datatypes::{DataType, Field, Fields, Schema, TimeUnit};
    use otel_arrow_dfe_pdata_views::views::common::{AnyValueView, AttributeView, ValueType};
    use prost::Message;
    use std::sync::Arc;

    /// Helper to create a logs batch with optional ID column
    fn create_test_logs_batch_impl(include_id: bool) -> RecordBatch {
        // Define schema matching OTAP logs structure
        let resource_field = Field::new(
            "resource",
            DataType::Struct(
                vec![
                    Field::new("id", DataType::UInt16, false),
                    Field::new("dropped_attributes_count", DataType::UInt32, true),
                ]
                .into(),
            ),
            false,
        );

        let scope_field = Field::new(
            "scope",
            DataType::Struct(
                vec![
                    Field::new("id", DataType::UInt16, false),
                    Field::new(
                        "name",
                        DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                        true,
                    ),
                ]
                .into(),
            ),
            false,
        );

        // Build schema conditionally
        let mut fields = Vec::new();
        if include_id {
            fields.push(Field::new("id", DataType::UInt16, false));
        }
        fields.extend([
            resource_field,
            scope_field,
            Field::new(
                "time_unix_nano",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                true,
            ),
            Field::new(
                "observed_time_unix_nano",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                true,
            ),
            Field::new("severity_number", DataType::Int32, true),
            Field::new("severity_text", DataType::Utf8, true),
            Field::new(
                "body",
                DataType::Struct(
                    vec![
                        Field::new("type", DataType::UInt8, false),
                        Field::new("str", DataType::Utf8, true),
                    ]
                    .into(),
                ),
                true,
            ),
            Field::new("flags", DataType::UInt32, true),
            Field::new("event_name", DataType::Utf8, true),
        ]);

        let schema = Arc::new(Schema::new(fields));

        // Create test data (3 log records)
        let id_array = UInt16Array::from(vec![1, 2, 3]);

        // Resource structs (all from resource_id=1)
        let resource_id_array = UInt16Array::from(vec![1, 1, 1]);
        let resource_struct = StructArray::from(vec![
            (
                Arc::new(Field::new("id", DataType::UInt16, false)),
                Arc::new(resource_id_array) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    "dropped_attributes_count",
                    DataType::UInt32,
                    true,
                )),
                Arc::new(UInt32Array::from_iter([Some(1), Some(0), None])) as ArrayRef,
            ),
        ]);

        // Scope structs (logs 1-2 from scope_id=10, log 3 from scope_id=11)
        let scope_id_array = UInt16Array::from(vec![10, 10, 11]);
        let scope_struct = StructArray::from(vec![
            (
                Arc::new(Field::new("id", DataType::UInt16, false)),
                Arc::new(scope_id_array) as ArrayRef,
            ),
            (
                Arc::new(Field::new(
                    "name",
                    DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                    true,
                )),
                Arc::new(DictionaryArray::new(
                    UInt8Array::from_iter([Some(0), None, None]),
                    Arc::new(StringArray::from_iter_values(["foo"])),
                )) as ArrayRef,
            ),
        ]);

        let time_array = TimestampNanosecondArray::from(vec![
            Some(1000000000),
            Some(2000000000),
            Some(3000000000),
        ])
        .with_timezone(UTC_TIME_ZONE);

        let observed_time_array = TimestampNanosecondArray::from(vec![
            Some(1000000100),
            Some(2000000100),
            Some(3000000100),
        ])
        .with_timezone(UTC_TIME_ZONE);

        let severity_array = Int32Array::from(vec![Some(9), Some(17), Some(13)]); // INFO, ERROR, WARN
        let severity_text_array =
            StringArray::from(vec![Some("INFO"), Some("ERROR"), Some("WARN")]);

        // Body struct (mimicking AnyValue)
        let body_type_array = UInt8Array::from(vec![1, 1, 1]); // 1 = Str
        let body_str_array = StringArray::from(vec![
            Some("Log message 1"),
            Some("Error occurred"),
            Some("Warning message"),
        ]);

        let body_struct = StructArray::from(vec![
            (
                Arc::new(Field::new("type", DataType::UInt8, false)),
                Arc::new(body_type_array) as ArrayRef,
            ),
            (
                Arc::new(Field::new("str", DataType::Utf8, true)),
                Arc::new(body_str_array) as ArrayRef,
            ),
        ]);

        let flags_array = UInt32Array::from(vec![Some(1), Some(1), Some(0)]);
        let event_name_array =
            StringArray::from(vec![Some("event1"), Some("event2"), Some("event3")]);

        // Build columns conditionally
        let mut columns: Vec<ArrayRef> = Vec::new();
        if include_id {
            columns.push(Arc::new(id_array) as ArrayRef);
        }
        columns.extend([
            Arc::new(resource_struct) as ArrayRef,
            Arc::new(scope_struct) as ArrayRef,
            Arc::new(time_array) as ArrayRef,
            Arc::new(observed_time_array) as ArrayRef,
            Arc::new(severity_array) as ArrayRef,
            Arc::new(severity_text_array) as ArrayRef,
            Arc::new(body_struct) as ArrayRef,
            Arc::new(flags_array) as ArrayRef,
            Arc::new(event_name_array) as ArrayRef,
        ]);

        RecordBatch::try_new(schema, columns).unwrap()
    }

    fn create_test_logs_batch() -> RecordBatch {
        create_test_logs_batch_impl(true)
    }

    /// Helper to create resource attributes batch
    fn create_test_resource_attrs() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("parent_id", DataType::UInt16, false),
            Field::new("key", DataType::Utf8, false),
            Field::new("type", DataType::UInt8, false),
            Field::new("str", DataType::Utf8, true),
        ]));

        // 2 attributes for resource_id=1
        let parent_id = UInt16Array::from(vec![1, 1]);
        let keys = StringArray::from(vec!["service.name", "host.name"]);
        let types = UInt8Array::from(vec![1, 1]); // Str type
        let str_values = StringArray::from(vec![Some("test-service"), Some("test-host")]);

        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(parent_id),
                Arc::new(keys),
                Arc::new(types),
                Arc::new(str_values),
            ],
        )
        .unwrap()
    }

    /// Helper to create log attributes batch
    fn create_test_log_attrs() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("parent_id", DataType::UInt16, false),
            Field::new("key", DataType::Utf8, false),
            Field::new("type", DataType::UInt8, false),
            Field::new("str", DataType::Utf8, true),
        ]));

        // Attributes for log records
        let parent_id = UInt16Array::from(vec![1, 1, 2]); // 2 attrs for log 1, 1 for log 2
        let keys = StringArray::from(vec!["user.id", "request.id", "error.code"]);
        let types = UInt8Array::from(vec![1, 1, 1]); // All string
        let str_values = StringArray::from(vec![Some("user123"), Some("req-abc"), Some("E500")]);

        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(parent_id),
                Arc::new(keys),
                Arc::new(types),
                Arc::new(str_values),
            ],
        )
        .unwrap()
    }

    #[test]
    fn test_create_otap_logs_view() {
        // Create test data
        let logs_batch = create_test_logs_batch();
        let resource_attrs = create_test_resource_attrs();
        let log_attrs = create_test_log_attrs();

        // Create view
        let logs_view = OtapLogsView::new(
            Some(&logs_batch),
            Some(&resource_attrs),
            None, // no scope attrs
            Some(&log_attrs),
        )
        .unwrap();

        // Verify we can iterate
        let mut resource_count = 0;
        let mut scope_count = 0;
        let mut log_count = 0;

        for (rl_idx, resource_logs) in logs_view.resources().enumerate() {
            resource_count += 1;

            let resource = resource_logs.resource().unwrap();
            let attr_count = resource.attributes().count();
            assert_eq!(attr_count, 2, "Expected 2 resource attributes");
            let dropped_attr_count = resource.dropped_attributes_count();
            let expected_dropped_attrs = match rl_idx {
                0 => 1,
                1 | 2 => 0,
                _ => {
                    panic!("too many resource logs")
                }
            };
            assert_eq!(dropped_attr_count, expected_dropped_attrs);

            for (sl_idx, scope_logs) in resource_logs.scopes().enumerate() {
                scope_count += 1;

                let scope = scope_logs.scope().unwrap();
                let scope_name = scope.name();
                let expected_scope_name = match sl_idx {
                    0 => Some("foo".as_bytes()),
                    1 => None,
                    _ => {
                        panic!("too many scope logs")
                    }
                };
                assert_eq!(scope_name, expected_scope_name);
                for log_record in scope_logs.log_records() {
                    log_count += 1;

                    // Verify basic log fields are accessible
                    let _ = log_record.time_unix_nano();
                    let _ = log_record.observed_time_unix_nano();
                    let _ = log_record.severity_number();

                    // Verify body
                    if let Some(body) = log_record.body() {
                        if let Some(s) = body.as_string() {
                            let s = std::str::from_utf8(s).unwrap();
                            assert!(
                                s == "Log message 1"
                                    || s == "Error occurred"
                                    || s == "Warning message",
                                "Unexpected body: {}",
                                s
                            );
                        } else {
                            panic!("Body should be a string");
                        }
                    } else {
                        panic!("Body should be present");
                    }
                }
            }
        }

        assert_eq!(resource_count, 1, "Expected 1 resource group");
        assert_eq!(scope_count, 2, "Expected 2 scope groups");
        assert_eq!(log_count, 3, "Expected 3 log records");
    }

    #[test]
    fn test_try_from_otap_arrow_records() {
        // Create test data
        let logs_batch = create_test_logs_batch();
        let resource_attrs = create_test_resource_attrs();
        let log_attrs = create_test_log_attrs();

        // Create OtapArrowRecords
        let mut otap_records = OtapArrowRecords::Logs(Default::default());
        otap_records
            .set(ArrowPayloadType::Logs, logs_batch.clone())
            .unwrap();
        otap_records
            .set(ArrowPayloadType::ResourceAttrs, resource_attrs.clone())
            .unwrap();
        otap_records
            .set(ArrowPayloadType::LogAttrs, log_attrs.clone())
            .unwrap();

        // Test TryFrom implementation
        let view_records =
            DecodedOtapArrowRecords::try_from(&otap_records).expect("decode OTAP IDs");
        let logs_view = OtapLogsView::try_from(&view_records)
            .expect("Should build logs view from OtapArrowRecords");

        // Verify the view is usable by counting logs
        let mut log_count = 0;
        for resource_logs in logs_view.resources() {
            for scope_logs in resource_logs.scopes() {
                for _log_record in scope_logs.log_records() {
                    log_count += 1;
                }
            }
        }

        assert_eq!(log_count, 3, "Expected 3 logs through view");
    }

    /// Scenario: Each of three resources has three scopes with one distinct log each.
    /// Guarantees: Transport decoding preserves all resource boundaries and one log per scope.
    #[test]
    fn transport_encoded_logs_preserve_resource_and_scope_groups() {
        use crate::proto::opentelemetry::logs::v1::{LogsData, ResourceLogs, ScopeLogs};
        let input = LogsData {
            resource_logs: (0..3)
                .map(|r| ResourceLogs {
                    scope_logs: (0..3)
                        .map(|s| ScopeLogs {
                            log_records: vec![LogRecord {
                                event_name: format!("{r}.{s}"),
                                ..Default::default()
                            }],
                            ..Default::default()
                        })
                        .collect(),
                    ..Default::default()
                })
                .collect(),
        };
        let mut encoded = crate::encode::encode_logs_otap_batch(&input).unwrap();
        encoded.encode_transport_optimized().unwrap();
        let decoded = DecodedOtapArrowRecords::try_from(&encoded).unwrap();
        let view = OtapLogsView::try_from(&decoded).unwrap();
        let mut groups = Vec::new();
        for resource in view.resources() {
            let mut events = Vec::new();
            for scope in resource.scopes() {
                let mut logs = scope.log_records();
                events.push(
                    String::from_utf8(logs.next().unwrap().event_name().unwrap().to_vec()).unwrap(),
                );
                assert!(logs.next().is_none());
            }
            events.sort();
            groups.push(events);
        }
        groups.sort();
        assert_eq!(
            groups,
            [
                ["0.0", "0.1", "0.2"],
                ["1.0", "1.1", "1.2"],
                ["2.0", "2.1", "2.2"]
            ]
        );
    }

    /// Scenario: A logs view reads a batch whose IDs were encoded for transport.
    /// Guarantees: Each log retains its own order.id attribute.
    #[test]
    fn test_transport_encoded_logs_preserve_log_attributes() {
        let mut encoded = to_otap_logs(
            [("accepted", 10), ("declined", 11), ("retried", 12)]
                .into_iter()
                .map(|(event, order_id)| {
                    LogRecord::build()
                        .event_name(event)
                        .attributes(vec![KeyValue::new("order.id", AnyValue::new_int(order_id))])
                        .finish()
                })
                .collect(),
        );
        encoded.encode_transport_optimized().unwrap();

        let read_attributes = |records: &OtapArrowRecords| {
            let view_records = DecodedOtapArrowRecords::try_from(records).expect("decode OTAP IDs");
            let view = OtapLogsView::try_from(&view_records).expect("build logs view");
            let mut observed = Vec::new();
            for resource in view.resources() {
                for scope in resource.scopes() {
                    for log in scope.log_records() {
                        let event = log.event_name().expect("event name").to_vec();
                        let order_ids: Vec<_> = log
                            .attributes()
                            .filter(|attr| attr.key() == b"order.id")
                            .map(|attr| attr.value().unwrap().as_int64().unwrap())
                            .collect();
                        observed.push((event, order_ids));
                    }
                }
            }
            observed.sort();
            observed
        };

        let expected = vec![
            (b"accepted".to_vec(), vec![10]),
            (b"declined".to_vec(), vec![11]),
            (b"retried".to_vec(), vec![12]),
        ];
        let mut decoded = encoded.clone();
        decoded.decode_transport_optimized_ids().unwrap();
        assert_eq!(read_attributes(&decoded), expected, "decoded control");
        assert_eq!(
            read_attributes(&encoded),
            expected,
            "transport-encoded logs"
        );
    }

    /// Scenario: A log record whose body is a KeyValueList, encoded through the real OTAP path.
    /// Guarantees: the body decodes as a KeyValueList the view can iterate, not Empty.
    #[test]
    fn test_map_body_decodes_from_serialized_column() {
        let log = LogRecord {
            body: Some(AnyValue {
                value: Some(any_value::Value::KvlistValue(KeyValueList {
                    values: vec![KeyValue {
                        key: "k".to_string(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("v".to_string())),
                        }),
                    }],
                })),
            }),
            ..Default::default()
        };
        let otap = to_otap_logs(vec![log]);
        let view_records = DecodedOtapArrowRecords::try_from(&otap).expect("decode OTAP IDs");
        let view = OtapLogsView::try_from(&view_records).expect("logs view");

        let mut checked = 0;
        for resource_logs in view.resources() {
            for scope_logs in resource_logs.scopes() {
                for log_record in scope_logs.log_records() {
                    let body = log_record.body().expect("body");
                    assert_eq!(body.value_type(), ValueType::KeyValueList);
                    let entries: Vec<_> = body.as_kvlist().expect("kvlist").collect();
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].key(), b"k".as_slice());
                    let entry_value = entries[0].value().expect("entry value");
                    assert_eq!(entry_value.as_string(), Some(b"v".as_slice()));
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 1);
    }

    /// Scenario: A log record whose body is an array, encoded through the real OTAP path.
    /// Guarantees: the body decodes as an Array the view can iterate, not Empty.
    #[test]
    fn test_slice_body_decodes_from_serialized_column() {
        let log = LogRecord {
            body: Some(AnyValue {
                value: Some(any_value::Value::ArrayValue(ArrayValue {
                    values: vec![
                        AnyValue {
                            value: Some(any_value::Value::StringValue("a".to_string())),
                        },
                        AnyValue {
                            value: Some(any_value::Value::IntValue(1)),
                        },
                    ],
                })),
            }),
            ..Default::default()
        };
        let otap = to_otap_logs(vec![log]);
        let view_records = DecodedOtapArrowRecords::try_from(&otap).expect("decode OTAP IDs");
        let view = OtapLogsView::try_from(&view_records).expect("logs view");

        let mut checked = 0;
        for resource_logs in view.resources() {
            for scope_logs in resource_logs.scopes() {
                for log_record in scope_logs.log_records() {
                    let body = log_record.body().expect("body");
                    assert_eq!(body.value_type(), ValueType::Array);
                    let items: Vec<_> = body.as_array().expect("array").collect();
                    assert_eq!(items.len(), 2);
                    assert_eq!(items[0].as_string(), Some(b"a".as_slice()));
                    assert_eq!(items[1].as_int64(), Some(1));
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 1);
    }

    /// Scenario: Map and array log bodies cross the serialized OTAP wire representation.
    /// Guarantees: Producer/Consumer Arrow IPC and protobuf round-tripping preserves both bodies
    /// exactly once for native iteration through OtapLogsView, independent of log-record order.
    #[test]
    fn test_composite_bodies_survive_otap_wire_round_trip() {
        let map_body = AnyValue {
            value: Some(any_value::Value::KvlistValue(KeyValueList {
                values: vec![
                    KeyValue {
                        key: "EVENT_TIME".to_string(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(
                                "2026-09-18T20:51:05.892842000".to_string(),
                            )),
                        }),
                    },
                    KeyValue {
                        key: "EVENT_ID".to_string(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("19".to_string())),
                        }),
                    },
                    KeyValue {
                        key: "MESSAGE".to_string(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("oracle event".to_string())),
                        }),
                    },
                ],
            })),
        };
        let array_body = AnyValue {
            value: Some(any_value::Value::ArrayValue(ArrayValue {
                values: vec![
                    AnyValue {
                        value: Some(any_value::Value::StringValue("a".to_string())),
                    },
                    AnyValue {
                        value: Some(any_value::Value::IntValue(1)),
                    },
                    AnyValue {
                        value: Some(any_value::Value::BoolValue(true)),
                    },
                ],
            })),
        };

        let mut encoded = to_otap_logs(vec![
            LogRecord {
                event_name: "map-body".to_string(),
                body: Some(map_body),
                ..Default::default()
            },
            LogRecord {
                event_name: "array-body".to_string(),
                body: Some(array_body),
                ..Default::default()
            },
        ]);

        let bar = Producer::new()
            .produce_bar(&mut encoded)
            .expect("produce BatchArrowRecords");
        let mut wire_bytes = Vec::new();
        bar.encode(&mut wire_bytes)
            .expect("encode BatchArrowRecords protobuf");
        let mut decoded_bar =
            BatchArrowRecords::decode(wire_bytes.as_slice()).expect("decode wire payload");
        let record_messages = Consumer::default()
            .consume_bar(&mut decoded_bar)
            .expect("consume Arrow IPC payloads");
        let decoded = OtapArrowRecords::Logs(
            from_record_messages::<Logs>(record_messages).expect("rebuild OTAP logs"),
        );

        let view_records = DecodedOtapArrowRecords::try_from(&decoded).expect("decode OTAP IDs");
        let view = OtapLogsView::try_from(&view_records).expect("logs view");
        let mut map_count = 0;
        let mut array_count = 0;
        for resource in view.resources() {
            for scope in resource.scopes() {
                for log_record in scope.log_records() {
                    let body = log_record.body().expect("body");
                    match log_record.event_name().expect("event name") {
                        b"map-body" => {
                            map_count += 1;
                            assert_eq!(body.value_type(), ValueType::KeyValueList);
                            let entries: Vec<_> = body.as_kvlist().expect("kvlist").collect();
                            assert_eq!(entries.len(), 3);
                            for (key, expected) in [
                                ("EVENT_TIME", "2026-09-18T20:51:05.892842000"),
                                ("EVENT_ID", "19"),
                                ("MESSAGE", "oracle event"),
                            ] {
                                let entry = entries
                                    .iter()
                                    .find(|entry| entry.key() == key.as_bytes())
                                    .unwrap_or_else(|| panic!("missing map entry {key}"));
                                let value = entry.value().expect("map entry value");
                                assert_eq!(value.as_string(), Some(expected.as_bytes()));
                            }
                        }
                        b"array-body" => {
                            array_count += 1;
                            assert_eq!(body.value_type(), ValueType::Array);
                            let items: Vec<_> = body.as_array().expect("array").collect();
                            assert_eq!(items.len(), 3);
                            assert_eq!(items[0].as_string(), Some(b"a".as_slice()));
                            assert_eq!(items[1].as_int64(), Some(1));
                            assert_eq!(items[2].as_bool(), Some(true));
                        }
                        name => panic!("unexpected log event name: {name:?}"),
                    }
                }
            }
        }
        assert_eq!(map_count, 1, "map record must appear exactly once");
        assert_eq!(array_count, 1, "array record must appear exactly once");
    }

    /// Scenario: The body struct cell is null while its Map type and ser children still hold values.
    /// Guarantees: get_body_from_struct honors the parent validity and returns None, not the child bytes.
    #[test]
    fn test_map_body_under_null_parent_is_none() {
        // {"k":"v"} as indefinite CBOR, the kind of value a Map body would carry.
        let cbor: &[u8] = &[0xbf, 0x61, b'k', 0x61, b'v', 0xff];
        let body_struct = StructArray::new(
            Fields::from(vec![
                Field::new(consts::ATTRIBUTE_TYPE, DataType::UInt8, false),
                Field::new(consts::ATTRIBUTE_SER, DataType::Binary, true),
            ]),
            vec![
                Arc::new(UInt8Array::from(vec![AttributeValueType::Map as u8])) as ArrayRef,
                Arc::new(BinaryArray::from_iter_values([cbor])) as ArrayRef,
            ],
            Some(NullBuffer::from_iter(vec![false])),
        );

        let body = LogBodyArrays::try_from(&body_struct).expect("body arrays");
        assert!(get_body_from_struct(&body, 0).is_none());
    }

    #[test]
    fn test_try_from_missing_logs_batch_yields_empty_view() {
        // Per the OTAP spec, a missing root payload is semantically equivalent to
        // one with 0 rows. An OtapArrowRecords without a Logs batch should build a
        // valid view that iterates over 0 resources/scopes/records.
        let otap_records = OtapArrowRecords::Logs(Default::default());

        let view_records =
            DecodedOtapArrowRecords::try_from(&otap_records).expect("decode OTAP IDs");
        let logs_view =
            OtapLogsView::try_from(&view_records).expect("missing root should yield an empty view");

        assert!(
            logs_view.columns.is_none(),
            "columns should be None (no root)"
        );
        assert!(logs_view.resource_groups.is_empty());
        assert!(logs_view.scope_groups_map.is_empty());

        let mut resource_count = 0;
        let mut scope_count = 0;
        let mut log_count = 0;
        for resource_logs in logs_view.resources() {
            resource_count += 1;
            for scope_logs in resource_logs.scopes() {
                scope_count += 1;
                for _log in scope_logs.log_records() {
                    log_count += 1;
                }
            }
        }

        assert_eq!(resource_count, 0, "Expected 0 resources");
        assert_eq!(scope_count, 0, "Expected 0 scopes");
        assert_eq!(log_count, 0, "Expected 0 log records");
    }

    #[test]
    fn test_new_with_missing_root_batch() {
        // Constructing directly with None root batch should also yield an empty view.
        let log_attrs = create_test_log_attrs();
        let logs_view = OtapLogsView::new(None, None, None, Some(&log_attrs)).unwrap();

        assert!(logs_view.columns.is_none());

        let mut log_count = 0;
        for resource_logs in logs_view.resources() {
            for scope_logs in resource_logs.scopes() {
                for _log in scope_logs.log_records() {
                    log_count += 1;
                }
            }
        }
        assert_eq!(log_count, 0, "Expected 0 log records with missing root");
    }

    #[test]
    fn test_zero_copy_behavior() {
        // Verify that creating views doesn't copy the RecordBatch data
        let logs_batch = create_test_logs_batch();

        // Get pointer to original data
        let original_ptr = logs_batch
            .column(0)
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap()
            .values()
            .as_ptr();

        // Create view
        let logs_view = OtapLogsView::new(Some(&logs_batch), None, None, None).unwrap();

        // Iterate through view and access data
        for resource_logs in logs_view.resources() {
            for scope_logs in resource_logs.scopes() {
                for _log_record in scope_logs.log_records() {
                    // Just iterating, accessing the data
                }
            }
        }

        // Verify pointer hasn't changed (no copy occurred)
        let after_ptr = logs_batch
            .column(0)
            .as_any()
            .downcast_ref::<UInt16Array>()
            .unwrap()
            .values()
            .as_ptr();
        assert_eq!(
            original_ptr, after_ptr,
            "Data was copied! Zero-copy violated"
        );

        // The view should just hold references and indices
        // Size check removed as we now store cached columns and indices
        // assert_eq!(
        //     std::mem::size_of_val(&logs_view),
        //     std::mem::size_of::<&RecordBatch>() * 4, // 4 reference fields
        //     "View size should be just 4 pointers"
        // );
    }

    #[test]
    fn test_non_contiguous_resource_grouping() {
        // Test that scattered (non-contiguous) data is correctly detected and stored as Scattered
        // Pattern: Resource A, Resource B, Resource A creates non-contiguous grouping for Resource A
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::UInt16, false),
            Field::new(
                "resource",
                DataType::Struct(vec![Field::new("id", DataType::UInt16, false)].into()),
                false,
            ),
            Field::new(
                "scope",
                DataType::Struct(vec![Field::new("id", DataType::UInt16, false)].into()),
                false,
            ),
        ]));

        let id_array = UInt16Array::from(vec![1, 2, 3]);
        let resource_id_array = UInt16Array::from(vec![1, 2, 1]); // A, B, A pattern
        let resource_struct = StructArray::from(vec![(
            Arc::new(Field::new("id", DataType::UInt16, false)),
            Arc::new(resource_id_array) as ArrayRef,
        )]);

        let scope_id_array = UInt16Array::from(vec![10, 10, 10]);
        let scope_struct = StructArray::from(vec![(
            Arc::new(Field::new("id", DataType::UInt16, false)),
            Arc::new(scope_id_array) as ArrayRef,
        )]);

        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(id_array),
                Arc::new(resource_struct),
                Arc::new(scope_struct),
            ],
        )
        .unwrap();

        let view = OtapLogsView::new(Some(&batch), None, None, None).unwrap();

        // Verify resource grouping
        let resource_groups = &view.resource_groups;
        assert_eq!(resource_groups.len(), 2, "Should have 2 resource groups");

        // Resource 1 should be Scattered (indices [0, 2])
        let (res_id, row_group) = &resource_groups[0];
        assert_eq!(*res_id, 1);
        match row_group {
            RowGroup::Scattered(indices) => {
                assert_eq!(
                    *indices,
                    vec![0, 2],
                    "Resource 1 should have scattered indices [0, 2]"
                );
            }
            RowGroup::Contiguous(_) => {
                panic!("Resource 1 should be Scattered, not Contiguous");
            }
        }

        // Resource 2 should be Contiguous (index [1])
        let (res_id, row_group) = &resource_groups[1];
        assert_eq!(*res_id, 2);
        match row_group {
            RowGroup::Contiguous(range) => {
                assert_eq!(range, &(1..2), "Resource 2 should be contiguous range 1..2");
            }
            RowGroup::Scattered(_) => {
                panic!("Resource 2 should be Contiguous, not Scattered");
            }
        }

        // Verify iteration works correctly
        let mut resource_count = 0;
        let mut total_logs = 0;
        for resource_logs in view.resources() {
            resource_count += 1;
            for scope_logs in resource_logs.scopes() {
                for _log in scope_logs.log_records() {
                    total_logs += 1;
                }
            }
        }

        assert_eq!(resource_count, 2, "Should iterate over 2 resources");
        assert_eq!(total_logs, 3, "Should iterate over all 3 log records");
    }
    #[test]
    fn test_contiguous_optimization() {
        // Test that contiguous data is correctly detected as Contiguous
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::UInt16, false),
            Field::new(
                "resource",
                DataType::Struct(vec![Field::new("id", DataType::UInt16, false)].into()),
                false,
            ),
        ]));

        // 100 rows, all resource 1
        let id_array = UInt16Array::from_iter_values(0..100);
        let resource_id_array = UInt16Array::from_iter_values(std::iter::repeat_n(1, 100));
        let resource_struct = StructArray::from(vec![(
            Arc::new(Field::new("id", DataType::UInt16, false)),
            Arc::new(resource_id_array) as ArrayRef,
        )]);

        let batch =
            RecordBatch::try_new(schema, vec![Arc::new(id_array), Arc::new(resource_struct)])
                .unwrap();

        let logs_view = OtapLogsView::new(Some(&batch), None, None, None).unwrap();

        // Should have 1 group, Contiguous(0..100)
        assert_eq!(logs_view.resource_groups.len(), 1);
        let (id, group) = &logs_view.resource_groups[0];
        assert_eq!(*id, 1);

        let debug_str = format!("{:?}", group);
        assert!(debug_str.contains("Contiguous"), "Should be Contiguous");
        assert!(debug_str.contains("0..100"), "Should cover full range");
    }

    /// Test that log attributes with dictionary-encoded keys and values are correctly accessible
    ///
    /// This test validates:
    /// - Attributes linked to log records with id=0 are accessible (0 is a valid ID)
    /// - Dictionary-encoded attribute keys (names) are properly decoded
    /// - Dictionary-encoded attribute values (strings and integers) are properly decoded
    #[test]
    fn test_log_attributes_with_dictionary_encoding() {
        use arrow::array::{DictionaryArray, TimestampNanosecondArray};
        use arrow::datatypes::{UInt8Type, UInt16Type};

        // Create a simple logs batch with one log record (id=0)
        let logs_schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::UInt16, true),
            Field::new(
                "resource",
                DataType::Struct(vec![Field::new("id", DataType::UInt16, false)].into()),
                false,
            ),
            Field::new(
                "scope",
                DataType::Struct(vec![Field::new("id", DataType::UInt16, false)].into()),
                false,
            ),
            Field::new(
                "time_unix_nano",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
            Field::new(
                "observed_time_unix_nano",
                DataType::Timestamp(TimeUnit::Nanosecond, Some(UTC_TIME_ZONE.into())),
                false,
            ),
        ]));

        let id_array = UInt16Array::from(vec![0]);
        let resource_id_array = UInt16Array::from(vec![0]);
        let resource_struct = StructArray::from(vec![(
            Arc::new(Field::new("id", DataType::UInt16, false)),
            Arc::new(resource_id_array) as ArrayRef,
        )]);
        let scope_id_array = UInt16Array::from(vec![0]);
        let scope_struct = StructArray::from(vec![(
            Arc::new(Field::new("id", DataType::UInt16, false)),
            Arc::new(scope_id_array) as ArrayRef,
        )]);
        let time_array =
            TimestampNanosecondArray::from(vec![1_000_000_000]).with_timezone(UTC_TIME_ZONE);
        let observed_time_array =
            TimestampNanosecondArray::from(vec![1_000_000_000]).with_timezone(UTC_TIME_ZONE);

        let logs_batch = RecordBatch::try_new(
            logs_schema,
            vec![
                Arc::new(id_array),
                Arc::new(resource_struct),
                Arc::new(scope_struct),
                Arc::new(time_array),
                Arc::new(observed_time_array),
            ],
        )
        .unwrap();

        // Create log attributes batch with dictionary-encoded keys and values
        // This mimics the OTAP syslog data structure
        let log_attrs_schema = Arc::new(Schema::new(vec![
            Field::new("parent_id", DataType::UInt16, false),
            Field::new(
                "key",
                DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)),
                false,
            ),
            Field::new("type", DataType::UInt8, false),
            Field::new(
                "str",
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Utf8)),
                true,
            ),
            Field::new(
                "int",
                DataType::Dictionary(Box::new(DataType::UInt16), Box::new(DataType::Int64)),
                true,
            ),
        ]));

        // Create dictionary-encoded keys (attribute names)
        let keys_dict = StringArray::from(vec!["attr.string", "attr.int", "attr.zero_id"]);
        let keys_indices = UInt8Array::from(vec![0, 1, 2]);
        let keys_array =
            DictionaryArray::<UInt8Type>::try_new(keys_indices, Arc::new(keys_dict)).unwrap();

        // Create dictionary-encoded string values
        let str_dict = StringArray::from(vec!["test_value"]);
        let str_indices = UInt16Array::from(vec![Some(0), None, Some(0)]);
        let str_array =
            DictionaryArray::<UInt16Type>::try_new(str_indices, Arc::new(str_dict)).unwrap();

        // Create dictionary-encoded int values
        let int_dict = Int64Array::from(vec![42, 0]);
        let int_indices = UInt16Array::from(vec![None, Some(0), Some(1)]);
        let int_array =
            DictionaryArray::<UInt16Type>::try_new(int_indices, Arc::new(int_dict)).unwrap();

        let log_attrs_batch = RecordBatch::try_new(
            log_attrs_schema,
            vec![
                Arc::new(UInt16Array::from(vec![0, 0, 0])), // parent_id = 0 for all
                Arc::new(keys_array),
                Arc::new(UInt8Array::from(vec![1, 2, 2])), // type: Str=1, Int=2
                Arc::new(str_array),
                Arc::new(int_array),
            ],
        )
        .unwrap();

        // Create view with log attributes
        let logs_view =
            OtapLogsView::new(Some(&logs_batch), None, None, Some(&log_attrs_batch)).unwrap();

        // Iterate and verify attributes
        let mut attr_count = 0;
        let mut found_string_attr = false;
        let mut found_int_attr = false;
        let mut found_zero_id_attr = false;

        for resource_logs in logs_view.resources() {
            for scope_logs in resource_logs.scopes() {
                for log_record in scope_logs.log_records() {
                    for attr in log_record.attributes() {
                        attr_count += 1;
                        let key_str = std::str::from_utf8(attr.key()).unwrap();

                        match key_str {
                            "attr.string" => {
                                found_string_attr = true;
                                assert_eq!(
                                    attr.value()
                                        .unwrap()
                                        .as_string()
                                        .map(|s| std::str::from_utf8(s).unwrap()),
                                    Some("test_value"),
                                    "String attribute value mismatch"
                                );
                            }
                            "attr.int" => {
                                found_int_attr = true;
                                assert_eq!(
                                    attr.value().unwrap().as_int64(),
                                    Some(42),
                                    "Int attribute value mismatch"
                                );
                            }
                            "attr.zero_id" => {
                                found_zero_id_attr = true;
                                // Validates that attributes with parent_id=0 are accessible (0 is valid)
                                assert_eq!(
                                    attr.value().unwrap().as_int64(),
                                    Some(0),
                                    "Zero ID attribute value mismatch"
                                );
                            }
                            _ => panic!("Unexpected attribute key: {}", key_str),
                        }
                    }
                }
            }
        }

        assert_eq!(attr_count, 3, "Expected 3 attributes");
        assert!(found_string_attr, "String attribute not found");
        assert!(found_int_attr, "Int attribute not found");
        assert!(found_zero_id_attr, "Attribute with parent_id=0 not found");
    }

    /// Helper to create a logs batch WITHOUT ID column (for when there are no attributes)
    fn create_test_logs_batch_no_id() -> RecordBatch {
        create_test_logs_batch_impl(false)
    }

    #[test]
    fn test_missing_attributes_iterator() {
        // Verify that when attribute batches are None, the iterators correctly
        // return empty without panicking
        // Use batch WITHOUT ID column since there are no attributes to link to
        let logs_batch = create_test_logs_batch_no_id();

        // Create view with no attributes
        let logs_view = OtapLogsView::new(Some(&logs_batch), None, None, None).unwrap();

        let mut log_count = 0;
        for resource_logs in logs_view.resources() {
            // Resource attributes should be empty
            if let Some(resource) = resource_logs.resource() {
                let attr_count = resource.attributes().count();
                assert_eq!(
                    attr_count, 0,
                    "Expected 0 resource attributes when batch is None"
                );
            }

            for scope_logs in resource_logs.scopes() {
                // Scope attributes should be empty
                if let Some(scope) = scope_logs.scope() {
                    let scope_attr_count = scope.attributes().count();
                    assert_eq!(
                        scope_attr_count, 0,
                        "Expected 0 scope attributes when batch is None"
                    );
                }

                for log_record in scope_logs.log_records() {
                    log_count += 1;

                    // Log attributes should be empty
                    let log_attr_count = log_record.attributes().count();
                    assert_eq!(
                        log_attr_count, 0,
                        "Expected 0 log attributes when batch is None"
                    );
                }
            }
        }

        assert_eq!(log_count, 3, "Should still iterate through all 3 logs");
    }

    /// Scenario: A log record attribute holds a nested array of an int, bytes, and a kvlist, encoded through the real OTAP path.
    /// Guarantees: OtapLogsView decodes the composite attribute value from its CBOR column, matching the source structure.
    #[test]
    fn test_nested_attribute_decodes_from_serialized_column() {
        use crate::proto::opentelemetry::common::v1::{
            AnyValue, ArrayValue, KeyValue, KeyValueList, any_value,
        };
        use crate::proto::opentelemetry::logs::v1::LogRecord;
        use crate::testing::round_trip::to_otap_logs;
        use otel_arrow_dfe_pdata_views::views::common::ValueType;

        let log = LogRecord {
            attributes: vec![KeyValue {
                key: "attr".to_string(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::ArrayValue(ArrayValue {
                        values: vec![
                            AnyValue {
                                value: Some(any_value::Value::IntValue(-7)),
                            },
                            AnyValue {
                                value: Some(any_value::Value::BytesValue(vec![0, 255])),
                            },
                            AnyValue {
                                value: Some(any_value::Value::KvlistValue(KeyValueList {
                                    values: vec![KeyValue {
                                        key: "ready".to_string(),
                                        value: Some(AnyValue {
                                            value: Some(any_value::Value::BoolValue(true)),
                                        }),
                                    }],
                                })),
                            },
                        ],
                    })),
                }),
            }],
            ..Default::default()
        };
        let otap = to_otap_logs(vec![log]);
        let view_records = DecodedOtapArrowRecords::try_from(&otap).expect("decode OTAP IDs");
        let view = OtapLogsView::try_from(&view_records).expect("logs view");

        let mut checked = 0;
        for resource_logs in view.resources() {
            for scope_logs in resource_logs.scopes() {
                for log_record in scope_logs.log_records() {
                    let attrs: Vec<_> = log_record.attributes().collect();
                    assert_eq!(attrs.len(), 1);
                    assert_eq!(attrs[0].key(), b"attr".as_slice());
                    let value = attrs[0].value().expect("attr value");
                    assert_eq!(value.value_type(), ValueType::Array);
                    let items: Vec<_> = value.as_array().expect("array").collect();
                    assert_eq!(items.len(), 3);
                    assert_eq!(items[0].as_int64(), Some(-7));
                    assert_eq!(items[1].as_bytes(), Some([0u8, 255u8].as_slice()));
                    assert_eq!(items[2].value_type(), ValueType::KeyValueList);
                    let entries: Vec<_> = items[2].as_kvlist().expect("kvlist").collect();
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].key(), b"ready".as_slice());
                    assert_eq!(
                        entries[0].value().expect("entry value").as_bool(),
                        Some(true)
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 1);
    }
}
