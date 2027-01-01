// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pure prepared-result validation and bounded page assembly.
//!
//! Keep these borrowed native columns, parameters and builders on the worker.
//! Only normalized columns/pages may leave it. The page ceiling includes retained
//! capacities, not driver packets, raw metadata/read-ahead or peak conversion
//! overlap. Cursor probes use fixed-size native values, never clone byte payloads.
//! The shared encoder independently enforces the serialized OTLP byte ceiling.

use super::{
    MySqlParameter, MySqlQueryPlan,
    value::{
        MySqlValueError, integer_parameter, normalize_columns, normalize_row,
        normalize_timestamp_cursor, normalize_value, timestamp_parameter,
    },
};
use mysql_async::{Column, Value, consts::ColumnFlags};
use otel_arrow_dfe_scraper::database::{
    CellValue, ColumnMetadata, CompiledWatermark, Cursor, CursorRow, QueryCompletion, QueryPage,
    Row, ScalarValue, push_bounded_row_with_validation, validate_mapping,
};
use std::{cmp::Ordering, mem::size_of, ops::ControlFlow};

/// Preparation/admission failures containing no native diagnostics or source data.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlResultError {
    /// Missing, ambiguous, unsupported or changed result metadata.
    #[error("invalid or incompatible MySQL result metadata")]
    Metadata,
    /// The native prepared statement disagrees with the lexical binding plan.
    #[error("MySQL native parameter count does not match the prepared plan")]
    Parameters,
    /// A cursor has the wrong mode or scalar type.
    #[error("incompatible MySQL cursor")]
    Cursor,
    /// A row or boundary probe does not strictly advance its predecessor.
    #[error("MySQL result cursor is not strictly increasing")]
    Order,
    /// A complete snapshot, first row or container exceeds its admission bound.
    #[error("MySQL result exceeds a row or normalized storage limit")]
    Limit,
    /// Reading stopped without a valid probe/EOF, or an earlier failure was ignored.
    #[error("MySQL page lacks successful EOF or boundary validation")]
    Incomplete,
    /// Exact native conversion failed; this error is also data-free.
    #[error(transparent)]
    Value(#[from] MySqlValueError),
}

type Result<T> = std::result::Result<T, MySqlResultError>;
use MySqlResultError as Error;

#[derive(Clone, Copy)]
enum Keys {
    Snapshot,
    Scalar(usize),
    ScalarTimestamp(usize),
    Composite { timestamp: usize, tie: usize },
}

fn column_index(columns: &[Column], name: &str) -> Result<usize> {
    let mut matches = columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.name_ref().eq_ignore_ascii_case(name.as_bytes()));
    let index = matches.next().ok_or(Error::Metadata)?.0;
    if matches.next().is_some() {
        return Err(Error::Metadata);
    }
    Ok(index)
}

fn compatible_column(prepared: &Column, actual: &Column) -> bool {
    use mysql_async::consts::ColumnType::*;

    // Labels and conversion metadata define the contract, not physical-origin
    // hints. Neither binary decoding nor C1/C2 consumes these informational flags.
    let informational = ColumnFlags::BINARY_FLAG | ColumnFlags::NUM_FLAG;
    let decimals_match = match prepared.column_type() {
        MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_ENUM
        | MYSQL_TYPE_SET
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB => true,
        _ => prepared.decimals() == actual.decimals(),
    };
    prepared.name_ref() == actual.name_ref()
        && prepared.column_type() == actual.column_type()
        && prepared.character_set() == actual.character_set()
        && prepared.column_length() == actual.column_length()
        && prepared.flags().difference(informational) == actual.flags().difference(informational)
        && decimals_match
}

/// Worker-local preparation retaining borrowed native metadata and bounded shared columns.
pub struct MySqlResult<'a> {
    plan: &'a MySqlQueryPlan,
    native: &'a [Column],
    keys: Keys,
    columns: Vec<ColumnMetadata>,
    metadata_bytes: u64,
}

impl<'a> MySqlResult<'a> {
    /// Checks the actual prepared parameter count, conversion metadata and initial cursor.
    ///
    /// Pass the driver's count, never a count of question marks in SQL.
    /// Capture prepared columns before execute can refresh the driver's statement cache.
    pub fn prepare(
        plan: &'a MySqlQueryPlan,
        native: &'a [Column],
        parameter_count: usize,
    ) -> Result<Self> {
        if parameter_count != plan.parameters().len() {
            return Err(Error::Parameters);
        }
        if native.is_empty() {
            return Err(Error::Metadata);
        }
        // normalize_columns already charges its Vec header; QueryPage contains it.
        let overhead = (size_of::<QueryPage>() - size_of::<Vec<ColumnMetadata>>()) as u64;
        let budget = plan
            .query()
            .max_normalized_bytes()
            .checked_sub(overhead)
            .ok_or(Error::Limit)?;
        let (columns, bytes) = normalize_columns(native, budget)?;
        plan.validate_columns(&columns)
            .map_err(|_| Error::Metadata)?;
        validate_mapping(&columns, plan.query().output()).map_err(|_| Error::Metadata)?;
        if let Some(name) = plan.query().output().timestamp_column.as_deref() {
            use mysql_async::consts::ColumnType::{MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP};
            let column = &native[column_index(native, name)?];
            if !matches!(
                column.column_type(),
                MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP
            ) {
                return Err(Error::Metadata);
            }
        }
        let keys = match plan.query().watermark() {
            CompiledWatermark::Snapshot => Keys::Snapshot,
            CompiledWatermark::Scalar(spec) => match &spec.initial {
                ScalarValue::Int64(value) => {
                    let index = column_index(native, &spec.column)?;
                    _ = integer_parameter(&native[index], *value)?;
                    Keys::Scalar(index)
                }
                ScalarValue::Timestamp(text) => {
                    let index = column_index(native, &spec.column)?;
                    _ = timestamp_parameter(&native[index], text)?;
                    Keys::ScalarTimestamp(index)
                }
                ScalarValue::UInt64(_) | ScalarValue::String(_) => {
                    return Err(Error::Cursor);
                }
            },
            CompiledWatermark::Composite(spec) => {
                let timestamp = column_index(native, &spec.timestamp_column)?;
                let tie = column_index(native, &spec.tie_breaker_column)?;
                _ = timestamp_parameter(&native[timestamp], &spec.initial.timestamp)?;
                _ = integer_parameter(&native[tie], spec.initial.tie_breaker)?;
                Keys::Composite { timestamp, tie }
            }
        };
        Ok(Self {
            plan,
            native,
            keys,
            columns,
            metadata_bytes: add(bytes, overhead)?,
        })
    }

    fn validate_cursor(&self, cursor: &Cursor) -> Result<()> {
        match cursor {
            Cursor::Snapshot => match self.keys {
                Keys::Snapshot => {}
                Keys::Scalar(_) | Keys::ScalarTimestamp(_) | Keys::Composite { .. } => {
                    return Err(Error::Cursor);
                }
            },
            Cursor::Scalar(value) => match (self.keys, value) {
                (Keys::Scalar(index), ScalarValue::Int64(value)) => {
                    _ = integer_parameter(&self.native[index], *value)?;
                }
                (Keys::ScalarTimestamp(index), ScalarValue::Timestamp(text)) => {
                    _ = timestamp_parameter(&self.native[index], text)?;
                }
                (
                    _,
                    ScalarValue::Int64(_)
                    | ScalarValue::UInt64(_)
                    | ScalarValue::String(_)
                    | ScalarValue::Timestamp(_),
                ) => {
                    return Err(Error::Cursor);
                }
            },
            Cursor::Composite(value) => {
                let Keys::Composite { timestamp, tie } = self.keys else {
                    return Err(Error::Cursor);
                };
                _ = timestamp_parameter(&self.native[timestamp], &value.timestamp)?;
                _ = integer_parameter(&self.native[tie], value.tie_breaker)?;
            }
        }
        Ok(())
    }

    /// Builds bounded native values in actual lexical role order, including repeats.
    ///
    /// This separately bounded vector contains only inline integers/dates. Execute
    /// the plan's driver_sql unchanged. Only incremental plans bind a probe LIMIT;
    /// snapshots retain authored SQL and require bounded successful EOF.
    pub fn parameters(&self, cursor: &Cursor) -> Result<Vec<Value>> {
        self.validate_cursor(cursor)?;
        let limit = self.plan.query().max_normalized_bytes();
        let mut values = Vec::new();
        let count = self.plan.parameters().len();
        admit(
            add(size_of::<Vec<Value>>() as u64, array_bytes::<Value>(count)?)?,
            limit,
        )?;
        values.try_reserve_exact(count).map_err(|_| Error::Limit)?;
        admit(
            add(
                size_of::<Vec<Value>>() as u64,
                array_bytes::<Value>(values.capacity())?,
            )?,
            limit,
        )?;
        for role in self.plan.parameters() {
            values.push(match (role, self.keys, cursor) {
                (MySqlParameter::PageLimit, _, _) => {
                    Value::UInt(u64::try_from(self.plan.page_limit()).map_err(|_| Error::Limit)?)
                }
                (
                    MySqlParameter::ScalarInt64,
                    Keys::Scalar(index),
                    Cursor::Scalar(ScalarValue::Int64(value)),
                ) => integer_parameter(&self.native[index], *value)?,
                (
                    MySqlParameter::Timestamp,
                    Keys::ScalarTimestamp(index),
                    Cursor::Scalar(ScalarValue::Timestamp(text)),
                ) => timestamp_parameter(&self.native[index], text)?,
                (
                    MySqlParameter::Timestamp,
                    Keys::Composite { timestamp, .. },
                    Cursor::Composite(value),
                ) => timestamp_parameter(&self.native[timestamp], &value.timestamp)?,
                (
                    MySqlParameter::TieBreaker,
                    Keys::Composite { tie, .. },
                    Cursor::Composite(value),
                ) => integer_parameter(&self.native[tie], value.tie_breaker)?,
                _ => return Err(Error::Cursor),
            });
        }
        Ok(values)
    }

    /// Moves bounded normalized metadata to the caller without exporting native objects.
    #[must_use]
    pub fn into_columns(self) -> Vec<ColumnMetadata> {
        self.columns
    }

    /// Checks execution metadata, including empty results, and starts one page.
    ///
    /// Output labels, types, charset, widths, non-string precision and flags
    /// other than BINARY_FLAG/NUM_FLAG must match. Physical-origin hints are not
    /// used by conversion or logical cursor resolution, and are ignored. Unused
    /// string/ENUM/SET/BLOB decimals may differ. Comparison only borrows metadata;
    /// it does not copy or canonicalize native names/provenance. Pass actual
    /// execution columns, never a substituted prepared/cache-refreshed snapshot.
    pub fn page(self, actual: &[Column], cursor: &'a Cursor) -> Result<MySqlPageBuilder<'a>> {
        if self.native.len() != actual.len()
            || !self
                .native
                .iter()
                .zip(actual)
                .all(|(prepared, actual)| compatible_column(prepared, actual))
        {
            return Err(Error::Metadata);
        }
        self.validate_cursor(cursor)?;
        Ok(MySqlPageBuilder {
            plan: self.plan,
            native: self.native,
            keys: self.keys,
            initial: cursor,
            page: QueryPage {
                completion: QueryCompletion::Incomplete,
                columns: self.columns,
                rows: Vec::new(),
            },
            payload: self.metadata_bytes,
            state: State::Reading,
        })
    }
}

/// Why the first native result stopped supplying rows.
#[derive(Clone, Copy)]
pub enum MySqlResultEnd {
    /// The driver actually reported EOF, not a deadline, row quota or cancellation.
    Eof,
    /// The caller stopped fetching; a validated discarded probe is required.
    Stopped,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Reading,
    Probed,
    Failed,
}

/// Incremental, failure-latching assembly of one bounded normalized result.
pub struct MySqlPageBuilder<'a> {
    plan: &'a MySqlQueryPlan,
    native: &'a [Column],
    keys: Keys,
    initial: &'a Cursor,
    page: QueryPage,
    // Includes page/metadata headers and row heap storage, but not CursorRow slots.
    payload: u64,
    state: State,
}

impl MySqlPageBuilder<'_> {
    /// Consumes an intact binary row's unwrap_raw values, in native order.
    ///
    /// Continue means admitted; Break means a strictly later probe was discarded.
    /// After Break, drain the native results without feeding more rows here.
    /// Any error poisons the entire page, even if a caller ignores that error.
    pub fn push(&mut self, values: Vec<Option<Value>>) -> Result<ControlFlow<()>> {
        let result = self.push_inner(values);
        if result.is_err() {
            self.state = State::Failed;
        }
        result
    }

    fn push_inner(&mut self, values: Vec<Option<Value>>) -> Result<ControlFlow<()>> {
        if self.state != State::Reading {
            return Err(Error::Incomplete);
        }
        if values.len() != self.native.len() || values.iter().any(Option::is_none) {
            return Err(Error::Metadata);
        }
        let cursor = row_cursor(self.keys, self.native, &values)?;
        if !matches!(self.keys, Keys::Snapshot) {
            let previous = self
                .page
                .rows
                .last()
                .map_or(self.initial, |row| &row.cursor);
            if cursor.compare(previous).map_err(|_| Error::Cursor)? != Ordering::Greater {
                return Err(Error::Order);
            }
        }
        if self.page.rows.len() == self.plan.query().max_rows() {
            return self.boundary();
        }
        let limit = self.plan.query().max_normalized_bytes();
        let slots =
            array_bytes::<CursorRow>(self.page.rows.len().checked_add(1).ok_or(Error::Limit)?)?;
        let minimum = add(add(self.payload, slots)?, cursor_bytes(&cursor))?;
        let Some(remaining) = limit.checked_sub(minimum) else {
            return self.boundary();
        };
        // Row's header is already in a CursorRow slot. Conversion is bounded by
        // the minimal final capacity; spare slots are reclaimed below if needed.
        let row = match normalize_row(
            self.native,
            values,
            add(remaining, size_of::<Row>() as u64)?,
        ) {
            Ok(row) => row,
            Err(MySqlValueError::Limit) => return self.boundary(),
            Err(error) => return Err(error.into()),
        };
        // Cursor validation precedes bounded conversion so even an oversized
        // native successor cannot hide a duplicate/backward cursor.
        if push_bounded_row_with_validation(
            &mut self.page.rows,
            &mut self.payload,
            CursorRow { row, cursor },
            self.plan.query().max_rows(),
            limit,
            |_, _| Ok(()),
        )
        .map_err(|_| Error::Limit)?
        {
            Ok(ControlFlow::Continue(()))
        } else {
            self.boundary()
        }
    }

    fn boundary(&mut self) -> Result<ControlFlow<()>> {
        if matches!(self.keys, Keys::Snapshot) || self.page.rows.is_empty() {
            return Err(Error::Limit);
        }
        self.state = State::Probed;
        Ok(ControlFlow::Break(()))
    }

    /// Releases a page only after actual EOF or a successfully validated boundary.
    ///
    /// This is NOT native cleanup evidence. Before publishing success, finish
    /// draining the bounded first set and reject any extra sets. On error the
    /// caller must retire and confirm cleanup before replacing the session.
    pub fn finish(mut self, end: MySqlResultEnd) -> Result<QueryPage> {
        if self.state == State::Failed
            || (matches!(end, MySqlResultEnd::Stopped) && self.state != State::Probed)
        {
            return Err(Error::Incomplete);
        }
        self.page.completion = match self.state {
            State::Reading => QueryCompletion::Complete,
            State::Probed => QueryCompletion::Incomplete,
            State::Failed => return Err(Error::Incomplete),
        };
        Ok(self.page)
    }
}

fn cursor_cell(column: &Column, value: &Option<Value>) -> Result<CellValue> {
    // Never clone an unexpected Bytes value just to discover it is not a cursor.
    let Some(value @ (Value::Int(_) | Value::Date(..))) = value else {
        return Err(Error::Cursor);
    };
    Ok(normalize_value(column, value.clone(), 27)?)
}

fn row_cursor(keys: Keys, columns: &[Column], values: &[Option<Value>]) -> Result<Cursor> {
    let integer = |index| match cursor_cell(&columns[index], &values[index])? {
        CellValue::Int64(value) => Ok(value),
        _ => Err(Error::Cursor),
    };
    let timestamp_at = |index| match cursor_cell(&columns[index], &values[index])? {
        CellValue::Timestamp(text) | CellValue::TimestampTz(text) => {
            Ok(normalize_timestamp_cursor(&columns[index], &text)?)
        }
        _ => Err(Error::Cursor),
    };
    match keys {
        Keys::Snapshot => Ok(Cursor::Snapshot),
        Keys::Scalar(index) => Ok(Cursor::Scalar(ScalarValue::Int64(integer(index)?))),
        Keys::ScalarTimestamp(index) => {
            Ok(Cursor::Scalar(ScalarValue::Timestamp(timestamp_at(index)?)))
        }
        Keys::Composite { timestamp, tie } => {
            Ok(Cursor::composite(timestamp_at(timestamp)?, integer(tie)?))
        }
    }
}

fn cursor_bytes(cursor: &Cursor) -> u64 {
    match cursor {
        Cursor::Snapshot | Cursor::Scalar(ScalarValue::Int64(_) | ScalarValue::UInt64(_)) => 0,
        Cursor::Composite(value) => value.timestamp.capacity() as u64,
        Cursor::Scalar(ScalarValue::String(value) | ScalarValue::Timestamp(value)) => {
            value.capacity() as u64
        }
    }
}

fn array_bytes<T>(capacity: usize) -> Result<u64> {
    capacity
        .checked_mul(size_of::<T>())
        .filter(|bytes| *bytes <= isize::MAX as usize)
        .and_then(|bytes| u64::try_from(bytes).ok())
        .ok_or(Error::Limit)
}

fn add(left: u64, right: u64) -> Result<u64> {
    left.checked_add(right).ok_or(Error::Limit)
}

fn admit(bytes: u64, limit: u64) -> Result<()> {
    if bytes > limit {
        Err(Error::Limit)
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "result_tests.rs"]
pub(super) mod tests;
