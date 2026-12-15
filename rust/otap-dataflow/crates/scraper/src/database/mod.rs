// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Database-neutral contracts used by query-polling receiver adapters.
//!
//! Vendor adapters own native connectivity and normalize returned values into
//! [`CellValue`]. Shared OTLP encoding preserves these normalized values.
//! Snapshot, scalar, and composite modes share the durable delivery runtime.

mod admission;
mod config;
mod driver;
mod identity;
mod otap;
mod page;
mod query;
mod row;
mod scalar;
mod sql;

pub use admission::{
    RowAdmissionError, push_bounded_row, push_bounded_row_with_validation, row_heap_bytes,
};
pub use config::{
    CatchUpConfig, CheckpointConfig, ConfigError, OnNack, OnPermanentNack, OutputConfig,
    PollingConfig, TieBreakerCursorConfig, TimestampCursorConfig, WatermarkConfig,
};
pub use driver::{DatabaseSystem, DriverAdapter, DriverCancellation};
pub use identity::{DatabaseEndpoint, LogicalSourceId, SourceContext};
pub(crate) use otap::OtlpPageEncoder;
pub use otap::{EncodedPage, OtlpMappingError, encode_page, validate_mapping};
pub use page::{CompositeCursor, Cursor, CursorRow, QueryCompletion, QueryPage};
pub use query::{
    CompiledQuery, CompiledWatermark, CompositeWatermark, MAX_QUERY_BYTES, QueryError,
    ScalarWatermark,
};
pub use row::{CellValue, ColumnMetadata, Row};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod admission_tests;

#[cfg(test)]
mod mapping_tests;

pub use scalar::{CursorError, ScalarValue};
pub use sql::{SourceQuery, SourceQueryError};

#[cfg(test)]
mod scalar_tests;

#[cfg(test)]
mod snapshot_tests;
