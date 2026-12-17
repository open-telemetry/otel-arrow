// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Lossless MySQL 8.4 prepared/binary-protocol values, not text-protocol coercions.
//!
//! Validate result metadata with [`normalize_columns`] before fetching rows.
//! The session must use UTC and UTF-8 results (normally `utf8mb4`). Binary
//! collation 63 means bytes; a text column's `BINARY_FLAG` does not mean bytes.
//! Unsupported encodings/types, invalid values and nullable cursor keys fail
//! closed. Never log driver values/columns: their own Debug implementations
//! expose data, unlike the shared [`CellValue`] and errors returned here.
//!
//! Integers retain metadata signedness, including TINYINT(1)/BOOLEAN aliases:
//! these are integers, never inferred booleans. BIT(1..64) is a big-endian
//! unsigned integer with checked padding. YEAR is an integer (0 or 1901..2155).
//! DECIMAL retains its exact spelling/scale, including expression results beyond
//! the precision/scale limits for table definitions. JSON retains validated
//! original text, including numeric lexemes. ENUM/SET retain labels, not ordinals.
//! UTF-8 CHAR/VARCHAR/TEXT become strings; BINARY/VARBINARY/BLOB remain bytes.
//! DATE is `YYYY-MM-DD`; TIME is an interval `[-]HH[H]:MM:SS[.fraction]`,
//! including negative and multi-day durations, bounded by 838:59:59.
//! DATETIME becomes a timezone-less timestamp, TIMESTAMP a UTC timestamp with
//! `Z`. Fractional digits exactly match metadata (0..6), including trailing zeros.
//! DATE/DATETIME require years 1000..9999; TIMESTAMP requires UTC epoch seconds
//! 1..=2147483647. Zero dates and leap seconds are rejected.
//!
//! Byte limits govern normalized retained storage, including vector capacity
//! and string/byte capacity, not just payload length. Byte buffers are moved,
//! not cloned; temporal expansion is admitted before allocation. Metadata
//! returns its storage charge; rows expose [`Row::normalized_size`].
//! These are NOT packet/read-ahead limits, peak raw-plus-normalized memory, or
//! encoded OTLP limits. The adapter must separately charge page/cursor containers,
//! cursor text copies and retained raw metadata; transport and the shared runtime
//! own packet bounds and encoded-output admission respectively.

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, Timelike, Utc};
use mysql_async::{
    Column, Value,
    consts::{ColumnFlags, ColumnType::*},
};
use otel_arrow_dfe_scraper::database::{CellValue, ColumnMetadata, Row};
use std::{fmt::Write, mem::size_of};

/// Redacted conversion failures; no driver error or source data is retained.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum MySqlValueError {
    /// The wire type is outside the supported prepared-result contract.
    #[error("unsupported MySQL result type")]
    UnsupportedType,
    /// Type precision, width or character-set metadata is invalid.
    #[error("invalid or unsupported MySQL column metadata")]
    Metadata,
    /// A value is invalid, out of range, NULL when forbidden, or mistyped.
    #[error("MySQL value is invalid or incompatible with column metadata")]
    Value,
    /// Text or a column name is not valid UTF-8.
    #[error("MySQL text is not valid for its declared UTF-8 encoding")]
    Utf8,
    /// A JSON document is not syntactically valid.
    #[error("invalid MySQL JSON text")]
    Json,
    /// Normalized storage would exceed its admission budget.
    #[error("MySQL normalized storage exceeds the byte limit")]
    Limit,
    /// Cursor metadata is nullable or has an unsupported type/signedness.
    #[error("MySQL cursor requires non-null signed integer or timestamp metadata")]
    Cursor,
}

type Result<T> = std::result::Result<T, MySqlValueError>;
use MySqlValueError as Error;

#[derive(Clone, Copy)]
enum Kind {
    Integer(u32),
    Year,
    Decimal,
    Float,
    Double,
    Null,
    Text,
    Binary,
    Json,
    Bit,
    Date,
    Time,
    DateTime,
    Timestamp,
}

fn unsigned(column: &Column) -> bool {
    column.flags().contains(ColumnFlags::UNSIGNED_FLAG)
}

fn nullable(column: &Column) -> bool {
    !column.flags().contains(ColumnFlags::NOT_NULL_FLAG)
}

fn decimal_shape(column: &Column) -> Result<(usize, usize)> {
    let scale = usize::from(column.decimals());
    let precision = column
        .column_length()
        .checked_sub(u32::from(!unsigned(column)) + u32::from(scale > 0))
        .ok_or(Error::Metadata)? as usize;
    // MySQL's additive expressions and decimal literals derive result widths
    // with my_decimal_precision_to_length_no_truncation, not the DDL 65/30 caps.
    // Bound values by the reported width/scale and admitted bytes instead.
    if precision == 0 || scale > precision {
        return Err(Error::Metadata);
    }
    Ok((precision, scale))
}

// MySQL 8.4 UTF-8 collation IDs; reserved holes are deliberately not accepted.
fn utf8_width(collation: u16) -> Result<u8> {
    match collation {
        11 | 65 => Ok(1),
        33 | 76 | 83 | 192..=215 | 223 => Ok(3),
        45 | 46 | 224..=247 | 255..=271 | 273..=275 | 277..=294 | 296..=298 | 300 | 303..=323 => {
            Ok(4)
        }
        _ => Err(Error::Metadata),
    }
}

fn describe(column: &Column) -> Result<(Kind, &'static str)> {
    let result = match column.column_type() {
        MYSQL_TYPE_TINY => (Kind::Integer(8), "TINYINT"),
        MYSQL_TYPE_SHORT => (Kind::Integer(16), "SMALLINT"),
        MYSQL_TYPE_INT24 => (Kind::Integer(24), "MEDIUMINT"),
        MYSQL_TYPE_LONG => (Kind::Integer(32), "INT"),
        MYSQL_TYPE_LONGLONG => (Kind::Integer(64), "BIGINT"),
        MYSQL_TYPE_YEAR => (Kind::Year, "YEAR"),
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => {
            _ = decimal_shape(column)?;
            (Kind::Decimal, "DECIMAL")
        }
        MYSQL_TYPE_FLOAT => (Kind::Float, "FLOAT"),
        MYSQL_TYPE_DOUBLE => (Kind::Double, "DOUBLE"),
        MYSQL_TYPE_NULL => (Kind::Null, "NULL"),
        MYSQL_TYPE_JSON => (Kind::Json, "JSON"),
        MYSQL_TYPE_BIT if (1..=64).contains(&column.column_length()) => (Kind::Bit, "BIT"),
        MYSQL_TYPE_BIT => return Err(Error::Metadata),
        MYSQL_TYPE_DATE if column.decimals() == 0 => (Kind::Date, "DATE"),
        MYSQL_TYPE_TIME | MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP if column.decimals() <= 6 => {
            match column.column_type() {
                MYSQL_TYPE_TIME => (Kind::Time, "TIME"),
                MYSQL_TYPE_DATETIME => (Kind::DateTime, "DATETIME"),
                _ => (Kind::Timestamp, "TIMESTAMP"),
            }
        }
        MYSQL_TYPE_DATE | MYSQL_TYPE_TIME | MYSQL_TYPE_DATETIME | MYSQL_TYPE_TIMESTAMP => {
            return Err(Error::Metadata);
        }
        MYSQL_TYPE_STRING
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_VARCHAR
        | MYSQL_TYPE_ENUM
        | MYSQL_TYPE_SET
        | MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB => {
            let binary = column.character_set() == 63;
            if !binary {
                _ = utf8_width(column.character_set())?;
            }
            let name = match column.column_type() {
                MYSQL_TYPE_ENUM => "ENUM",
                MYSQL_TYPE_SET => "SET",
                _ if column.flags().contains(ColumnFlags::ENUM_FLAG) => "ENUM",
                _ if column.flags().contains(ColumnFlags::SET_FLAG) => "SET",
                MYSQL_TYPE_STRING => {
                    if binary {
                        "BINARY"
                    } else {
                        "CHAR"
                    }
                }
                MYSQL_TYPE_VAR_STRING | MYSQL_TYPE_VARCHAR => {
                    if binary {
                        "VARBINARY"
                    } else {
                        "VARCHAR"
                    }
                }
                _ => {
                    if binary {
                        "BLOB"
                    } else {
                        "TEXT"
                    }
                }
            };
            (if binary { Kind::Binary } else { Kind::Text }, name)
        }
        // *_2, NEWDATE and TYPED_ARRAY are internal/replication wire types,
        // not this prepared-result contract. GEOMETRY/VECTOR are unsupported.
        _ => return Err(Error::UnsupportedType),
    };
    Ok(result)
}

fn admit(bytes: u64, limit: u64) -> Result<()> {
    if bytes > limit {
        Err(Error::Limit)
    } else {
        Ok(())
    }
}

fn vector_bytes<T>(capacity: usize) -> u64 {
    (size_of::<Vec<T>>() as u64)
        .saturating_add((capacity as u64).saturating_mul(size_of::<T>() as u64))
}

/// Validates actual result metadata and returns shared columns plus their byte charge.
///
/// The charge includes the returned vector and both strings per column. Names
/// are decoded strictly, never with the driver's lossy `name_str()` convenience.
/// Type labels preserve the shared event-time mapper's DATE/TIMESTAMP and text prefixes.
pub fn normalize_columns(columns: &[Column], max_bytes: u64) -> Result<(Vec<ColumnMetadata>, u64)> {
    let mut needed = vector_bytes::<ColumnMetadata>(columns.len());
    for column in columns {
        let (_, name) = describe(column)?;
        _ = std::str::from_utf8(column.name_ref()).map_err(|_| Error::Utf8)?;
        needed = needed.saturating_add(column.name_ref().len() as u64 + name.len() as u64);
        admit(needed, max_bytes)?;
    }
    admit(needed, max_bytes)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(columns.len())
        .map_err(|_| Error::Limit)?;
    let mut used = vector_bytes::<ColumnMetadata>(output.capacity());
    admit(used, max_bytes)?;
    for column in columns {
        let (_, source_type) = describe(column)?;
        let name = std::str::from_utf8(column.name_ref()).map_err(|_| Error::Utf8)?;
        admit(
            used.saturating_add(name.len() as u64 + source_type.len() as u64),
            max_bytes,
        )?;
        let metadata = ColumnMetadata {
            name: name.to_owned(),
            source_type: source_type.to_owned(),
            nullable: nullable(column),
        };
        used = used.saturating_add(
            metadata.name.capacity() as u64 + metadata.source_type.capacity() as u64,
        );
        admit(used, max_bytes)?;
        output.push(metadata);
    }
    Ok((output, used))
}

fn payload_bytes(kind: Kind, value: &Value) -> u64 {
    match (kind, value) {
        (_, Value::NULL) => 1,
        (Kind::Bit, _) => 8,
        (_, Value::Bytes(bytes)) => bytes.capacity() as u64,
        (Kind::Date, _) => 10,
        (Kind::DateTime | Kind::Timestamp, _) => 27,
        (Kind::Time, _) => 17,
        _ => 8,
    }
}

/// Consumes one binary-protocol value using its actual column metadata.
///
/// `max_bytes` limits [`CellValue::normalized_size`], excluding the inline enum.
/// Prepared integers must be Int/UInt, not numeric strings from text protocol.
pub fn normalize_value(column: &Column, value: Value, max_bytes: u64) -> Result<CellValue> {
    let (kind, _) = describe(column)?;
    admit(payload_bytes(kind, &value), max_bytes)?;
    if value == Value::NULL {
        return if nullable(column) {
            Ok(CellValue::Null)
        } else {
            Err(Error::Value)
        };
    }
    let output = match (kind, value) {
        (Kind::Integer(bits), value) => integer(column, value, bits)?,
        (Kind::Year, value) => {
            let year = match value {
                Value::Int(v) => v,
                _ => return Err(Error::Value),
            };
            if year != 0 && !(1901..=2155).contains(&year) {
                return Err(Error::Value);
            }
            integer(column, Value::Int(year), 16)?
        }
        (Kind::Float, Value::Float(value)) => finite(column, f64::from(value))?,
        (Kind::Double, Value::Double(value)) => finite(column, value)?,
        (Kind::Decimal, Value::Bytes(bytes)) => {
            let text = String::from_utf8(bytes).map_err(|_| Error::Utf8)?;
            let (precision, scale) = decimal_shape(column)?;
            let digits = text.strip_prefix('-').unwrap_or(&text);
            let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
            if (unsigned(column) && text.starts_with('-'))
                || whole.is_empty()
                || !whole.bytes().all(|b| b.is_ascii_digit())
                || !fraction.bytes().all(|b| b.is_ascii_digit())
                || fraction.len() != scale
                || (scale == 0 && digits.contains('.'))
                || whole.trim_start_matches('0').len() > precision - scale
                || text.len() as u64
                    > u64::from(column.column_length()) + u64::from(precision == scale)
            {
                return Err(Error::Value);
            }
            CellValue::Decimal(text)
        }
        (Kind::Text | Kind::Binary | Kind::Json, Value::Bytes(bytes)) => {
            if bytes.len() as u64 > u64::from(column.column_length()) {
                return Err(Error::Value);
            }
            if matches!(kind, Kind::Binary) {
                CellValue::Bytes(bytes)
            } else {
                let text = String::from_utf8(bytes).map_err(|_| Error::Utf8)?;
                if matches!(kind, Kind::Json) {
                    let _: &serde_json::value::RawValue =
                        serde_json::from_str(&text).map_err(|_| Error::Json)?;
                } else {
                    match utf8_width(column.character_set())? {
                        1 if !text.is_ascii() => return Err(Error::Utf8),
                        3 if text.bytes().any(|byte| byte >= 0xf0) => return Err(Error::Utf8),
                        _ => {}
                    }
                }
                CellValue::String(text)
            }
        }
        (Kind::Bit, Value::Bytes(bytes)) => {
            let bits = column.column_length();
            if bytes.len() != bits.div_ceil(8) as usize
                || (!bits.is_multiple_of(8) && bytes.first().is_none_or(|b| *b >> (bits % 8) != 0))
            {
                return Err(Error::Value);
            }
            CellValue::UInt64(
                bytes
                    .into_iter()
                    .fold(0, |n, byte| (n << 8) | u64::from(byte)),
            )
        }
        (Kind::Date | Kind::DateTime | Kind::Timestamp, value @ Value::Date(..)) => {
            let dt = native_datetime(column, &value)?;
            if matches!(kind, Kind::Date) {
                let mut text = String::with_capacity(10);
                write!(text, "{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day())
                    .map_err(|_| Error::Value)?;
                CellValue::String(text)
            } else {
                let text = timestamp_text(dt, column.decimals(), matches!(kind, Kind::Timestamp))?;
                if matches!(kind, Kind::Timestamp) {
                    CellValue::TimestampTz(text)
                } else {
                    CellValue::Timestamp(text)
                }
            }
        }
        (Kind::Time, Value::Time(negative, days, hours, minutes, seconds, micros)) => {
            let total_hours = u64::from(days) * 24 + u64::from(hours);
            if hours >= 24
                || minutes >= 60
                || seconds >= 60
                || total_hours * 3600 + u64::from(minutes) * 60 + u64::from(seconds) > 3_020_399
                || (total_hours == 838 && minutes == 59 && seconds == 59 && micros != 0)
            {
                return Err(Error::Value);
            }
            check_fraction(micros, column.decimals())?;
            let mut text = String::with_capacity(17);
            write!(
                text,
                "{}{total_hours:02}:{minutes:02}:{seconds:02}",
                if negative { "-" } else { "" }
            )
            .map_err(|_| Error::Value)?;
            append_fraction(&mut text, micros, column.decimals())?;
            CellValue::Interval(text)
        }
        _ => return Err(Error::Value),
    };
    admit(output.normalized_size(), max_bytes)?;
    Ok(output)
}

fn integer(column: &Column, value: Value, bits: u32) -> Result<CellValue> {
    if unsigned(column) {
        // mysql_common uses Int for unsigned values that fit i64, even BIGINT.
        let value = match value {
            Value::Int(value) => u64::try_from(value).map_err(|_| Error::Value)?,
            Value::UInt(value) => value,
            _ => return Err(Error::Value),
        };
        if value > u64::MAX >> (64 - bits) {
            return Err(Error::Value);
        }
        Ok(CellValue::UInt64(value))
    } else {
        let Value::Int(value) = value else {
            return Err(Error::Value);
        };
        let maximum = i64::MAX >> (64 - bits);
        if value < -maximum - 1 || value > maximum {
            return Err(Error::Value);
        }
        Ok(CellValue::Int64(value))
    }
}

fn finite(column: &Column, value: f64) -> Result<CellValue> {
    if !value.is_finite() || (unsigned(column) && value < 0.0) {
        return Err(Error::Value);
    }
    Ok(CellValue::Float64(value))
}

fn check_fraction(micros: u32, precision: u8) -> Result<()> {
    if precision > 6
        || micros >= 1_000_000
        || !micros.is_multiple_of(10u32.pow(6 - u32::from(precision)))
    {
        return Err(Error::Value);
    }
    Ok(())
}

fn validate_datetime(column: &Column, dt: NaiveDateTime) -> Result<()> {
    if !(1000..=9999).contains(&dt.year())
        || dt.nanosecond() >= 1_000_000_000
        || !dt.nanosecond().is_multiple_of(1000)
    {
        return Err(Error::Value);
    }
    check_fraction(dt.nanosecond() / 1000, column.decimals())?;
    match column.column_type() {
        MYSQL_TYPE_DATE if dt.time() != chrono::NaiveTime::MIN => Err(Error::Value),
        MYSQL_TYPE_TIMESTAMP if !(1..=2_147_483_647).contains(&dt.and_utc().timestamp()) => {
            Err(Error::Value)
        }
        _ => Ok(()),
    }
}

fn native_datetime(column: &Column, value: &Value) -> Result<NaiveDateTime> {
    let Value::Date(year, month, day, hour, minute, second, micros) = *value else {
        return Err(Error::Value);
    };
    check_fraction(micros, column.decimals())?;
    let dt = NaiveDate::from_ymd_opt(i32::from(year), u32::from(month), u32::from(day))
        .and_then(|date| {
            date.and_hms_micro_opt(
                u32::from(hour),
                u32::from(minute),
                u32::from(second),
                micros,
            )
        })
        .ok_or(Error::Value)?;
    validate_datetime(column, dt)?;
    Ok(dt)
}

fn append_fraction(text: &mut String, micros: u32, precision: u8) -> Result<()> {
    if precision != 0 {
        write!(
            text,
            ".{:0width$}",
            micros / 10u32.pow(6 - u32::from(precision)),
            width = usize::from(precision)
        )
        .map_err(|_| Error::Value)?;
    }
    Ok(())
}

fn timestamp_text(dt: NaiveDateTime, precision: u8, utc: bool) -> Result<String> {
    let mut text = String::with_capacity(27);
    write!(
        text,
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
    .map_err(|_| Error::Value)?;
    append_fraction(&mut text, dt.nanosecond() / 1000, precision)?;
    if utc {
        text.push('Z');
    }
    Ok(text)
}

/// Moves an intact driver's `row.unwrap_raw()` values into one bounded shared row.
///
/// Pass the same row's `row.columns()` metadata, obtained before consuming it.
/// Missing/taken cells and length mismatches are errors. The entire row's
/// storage is preflighted before allocating its output vector or temporal text.
pub fn normalize_row(
    columns: &[Column],
    values: Vec<Option<Value>>,
    max_bytes: u64,
) -> Result<Row> {
    if columns.len() != values.len() {
        return Err(Error::Metadata);
    }
    let mut needed = vector_bytes::<CellValue>(values.len());
    for (column, value) in columns.iter().zip(&values) {
        let (kind, _) = describe(column)?;
        needed = needed.saturating_add(payload_bytes(kind, value.as_ref().ok_or(Error::Value)?));
        admit(needed, max_bytes)?;
    }
    admit(needed, max_bytes)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(values.len())
        .map_err(|_| Error::Limit)?;
    let mut used = vector_bytes::<CellValue>(output.capacity());
    admit(used, max_bytes)?;
    for (column, value) in columns.iter().zip(values) {
        let value = normalize_value(column, value.ok_or(Error::Value)?, max_bytes - used)?;
        used += value.normalized_size();
        output.push(value);
    }
    Ok(Row { values: output })
}

/// Validates a signed scalar/tie-breaker cursor and creates an exact native bind.
pub fn integer_parameter(column: &Column, value: i64) -> Result<Value> {
    let (kind, _) = describe(column)?;
    if !matches!(kind, Kind::Integer(_)) || unsigned(column) || nullable(column) {
        return Err(Error::Cursor);
    }
    _ = normalize_value(column, Value::Int(value), 8)?;
    Ok(Value::Int(value))
}

fn cursor_datetime(column: &Column, text: &str) -> Result<NaiveDateTime> {
    let (kind, _) = describe(column)?;
    if !matches!(kind, Kind::DateTime | Kind::Timestamp) || nullable(column) {
        return Err(Error::Cursor);
    }
    if text.len() > 40
        || !text.is_ascii()
        || text
            .split_once('.')
            .is_some_and(|(_, suffix)| suffix.bytes().take_while(u8::is_ascii_digit).count() > 6)
    {
        return Err(Error::Value);
    }
    let dt = DateTime::parse_from_rfc3339(text)
        .map(|dt| dt.with_timezone(&Utc).naive_utc())
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
        .map_err(|_| Error::Value)?;
    validate_datetime(column, dt)?;
    Ok(dt)
}

/// Parses an initial/restored timestamp with fixed UTC semantics into a native bind.
///
/// RFC3339 offsets are normalized; timezone-less datetime text means UTC.
/// Fractions beyond six digits, leap seconds, incompatible live-column precision
/// and native date ranges are rejected, never rounded. Requires non-null metadata.
pub fn timestamp_parameter(column: &Column, text: &str) -> Result<Value> {
    let dt = cursor_datetime(column, text)?;
    // The validated MySQL domain fits each native field without narrowing loss.
    Ok(Value::Date(
        dt.year() as u16,
        dt.month() as u8,
        dt.day() as u8,
        dt.hour() as u8,
        dt.minute() as u8,
        dt.second() as u8,
        dt.nanosecond() / 1000,
    ))
}

/// Returns the same checked cursor as UTC text with the live column's precision.
///
/// Use for durable composite positions (also for DATETIME). Charge the returned
/// string's capacity separately from row storage when retaining a cursor copy.
pub fn normalize_timestamp_cursor(column: &Column, text: &str) -> Result<String> {
    timestamp_text(cursor_datetime(column, text)?, column.decimals(), true)
}

#[cfg(test)]
#[path = "value_tests.rs"]
mod tests;
