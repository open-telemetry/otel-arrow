// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use std::fmt::{Debug, Display};

use arrow::array::*;
use otel_arrow_contrib_data_engine_expressions::Expression;
use roaring::RoaringBitmap;

use crate::{engine_diagnostic::ColumnarEngineDiagnosticLevel, *};

pub trait ColumnarRecordsFactory<const BATCH_SIZE: usize> {
    /// Records are cloned (including pending writes) when a copying branch snapshots them.
    type Records<'pipeline, 'record>: ColumnarRecords<'pipeline>
        + Into<Self::State<'pipeline>>
        + Clone;
    type State<'pipeline>;

    /// Creates records from `batches`, or resumes from `state` after a filter.
    /// Resumed state must keep any pending writes that `apply` has not yet flushed.
    fn create<'pipeline, 'record>(
        &self,
        state: Option<Self::State<'pipeline>>,
        batches: &'record [Option<RecordBatch>; BATCH_SIZE],
    ) -> Self::Records<'pipeline, 'record>;

    /// Retains rows with a non-null `true` entry in `filter`, in their original order.
    /// Both `batches` and `state` must be filtered: pending writes are not applied
    /// before a discard and must stay aligned with the surviving rows.
    fn filter<'pipeline>(
        &self,
        state: &mut Self::State<'pipeline>,
        batches: &mut [Option<RecordBatch>; BATCH_SIZE],
        filter: &BooleanArray,
    );

    /// Writes pending changes from `state` into `batches`. Called once per pushed batch,
    /// after every expression has run.
    fn apply<'pipeline, T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &self,
        diagnostic_receiver: &T,
        expression: &'pipeline dyn Expression,
        state: &mut Self::State<'pipeline>,
        batches: &mut [Option<RecordBatch>; BATCH_SIZE],
    );
}

#[derive(Debug, PartialEq, Copy, Clone)]
pub enum ColumnarRecordsWriteResult {
    Success,
    PartialSuccess,
    NotFound,
}

#[derive(Debug)]
pub enum ColumnarEngineSelectionPath<'a> {
    Key {
        expression: &'a dyn Expression,
        value: StringValueOrRef<'a>,
    },
    Index {
        expression: &'a dyn Expression,
        value: i64,
    },
    Dictionary {
        expression: &'a dyn Expression,
        value: Dictionary<'a>,
    },
}

pub trait ColumnarRecords<'pipeline>: RecordTable<'pipeline> {
    fn get_diagnostic_level(&self) -> Option<ColumnarEngineDiagnosticLevel>;

    fn get_key_data_type(&self) -> DictionaryKeyType;

    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn get_attached_records(&self, name: &str) -> Option<&dyn RecordTable<'pipeline>>;

    fn set_values<T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &mut self,
        diagnostic_receiver: &T,
        expression: &'pipeline dyn Expression,
        root: &ColumnarEngineSelectionPath<'pipeline>,
        path: &[ColumnarEngineSelectionPath<'pipeline>],
        key_filter: Option<&RoaringBitmap>,
        values: Dictionary<'pipeline>,
    ) -> ColumnarRecordsWriteResult;
}

#[derive(Debug)]
pub(crate) struct EmptyRecords {}

impl<'pipeline> ColumnarRecords<'pipeline> for EmptyRecords {
    fn get_diagnostic_level(&self) -> Option<ColumnarEngineDiagnosticLevel> {
        None
    }

    fn get_key_data_type(&self) -> DictionaryKeyType {
        // Note: This shouldn't ever be called for empty records.
        unreachable!()
    }

    fn len(&self) -> usize {
        0
    }

    fn get_attached_records(&self, _name: &str) -> Option<&dyn RecordTable<'pipeline>> {
        None
    }

    fn set_values<T: ColumnarEngineDiagnosticReceiver<'pipeline>>(
        &mut self,
        _diagnostic_receiver: &T,
        _expression: &'pipeline dyn Expression,
        _root: &ColumnarEngineSelectionPath<'pipeline>,
        _path: &[ColumnarEngineSelectionPath<'pipeline>],
        _key_filter: Option<&roaring::RoaringBitmap>,
        _values: Dictionary<'pipeline>,
    ) -> ColumnarRecordsWriteResult {
        ColumnarRecordsWriteResult::NotFound
    }
}

impl<'pipeline> RecordTable<'pipeline> for EmptyRecords {
    fn get_values(&self, _key: &str) -> Option<RecordTableValue<'pipeline, '_>> {
        None
    }
}

impl Display for EmptyRecords {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

pub trait RecordTable<'pipeline>: Display + Debug {
    fn get_values(&self, key: &str) -> Option<RecordTableValue<'pipeline, '_>>;
}

#[expect(
    clippy::large_enum_variant,
    reason = "values are transient; boxing Dictionary would add an allocation to each lookup"
)]
#[derive(Debug, Clone)]
pub enum RecordTableValue<'pipeline, 'a> {
    Dictionary(Dictionary<'pipeline>),
    Table(&'a dyn RecordTable<'pipeline>),
}
