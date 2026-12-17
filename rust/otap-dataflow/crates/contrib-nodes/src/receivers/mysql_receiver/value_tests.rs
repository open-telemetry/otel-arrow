// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use mysql_async::consts::ColumnType;
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogsData;
use otel_arrow_dfe_scraper::database::{
    Cursor, CursorRow, DatabaseSystem, OutputConfig, QueryPage, encode_page,
};
use prost::Message;

fn column(ty: ColumnType) -> Column {
    Column::new(ty)
        .with_name(b"value")
        .with_flags(ColumnFlags::NOT_NULL_FLAG)
        .with_character_set(63)
        .with_column_length(if ty == MYSQL_TYPE_BIT { 8 } else { 1024 })
}

fn unsigned_column(ty: ColumnType) -> Column {
    column(ty).with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::UNSIGNED_FLAG)
}

fn decimal(precision: u32, scale: u8, unsigned: bool) -> Column {
    let flags = if unsigned {
        ColumnFlags::UNSIGNED_FLAG
    } else {
        ColumnFlags::empty()
    };
    column(MYSQL_TYPE_NEWDECIMAL)
        .with_decimals(scale)
        .with_column_length(precision + u32::from(scale > 0) + u32::from(!unsigned))
        .with_flags(ColumnFlags::NOT_NULL_FLAG | flags)
}

fn bytes(text: &str) -> Value {
    Value::Bytes(text.as_bytes().to_vec())
}

fn convert(column: &Column, value: Value) -> Result<CellValue> {
    normalize_value(column, value, u64::MAX)
}

#[track_caller]
fn rejects(column: &Column, value: Value) {
    assert_eq!(convert(column, value), Err(Error::Value));
}

/// Scenario: Prepared integers use each native width and both metadata signednesses.
/// Guarantees: Extrema survive exactly, including unsigned Int variants and u64::MAX.
#[test]
fn integer_ranges_and_boolean_aliases() {
    for (ty, bits) in [
        (MYSQL_TYPE_TINY, 8),
        (MYSQL_TYPE_SHORT, 16),
        (MYSQL_TYPE_INT24, 24),
        (MYSQL_TYPE_LONG, 32),
        (MYSQL_TYPE_LONGLONG, 64),
    ] {
        let signed = column(ty);
        let unsigned = unsigned_column(ty);
        let maximum = i64::MAX >> (64 - bits);
        for value in [-maximum - 1, 0, maximum] {
            assert_eq!(
                convert(&signed, Value::Int(value)),
                Ok(CellValue::Int64(value))
            );
        }
        let maximum = u64::MAX >> (64 - bits);
        assert_eq!(
            convert(&unsigned, Value::UInt(maximum)),
            Ok(CellValue::UInt64(maximum))
        );
        assert_eq!(convert(&unsigned, Value::Int(1)), Ok(CellValue::UInt64(1)));
        rejects(&unsigned, Value::Int(-1));
        rejects(&signed, Value::UInt(1));
        if bits < 64 {
            rejects(&signed, Value::Int(1i64 << (bits - 1)));
            rejects(&signed, Value::Int(-(1i64 << (bits - 1)) - 1));
            rejects(&unsigned, Value::UInt(maximum + 1));
        }
    }
    for value in [-128, 0, 1, 2, 127] {
        let alias = column(MYSQL_TYPE_TINY).with_column_length(1);
        assert_eq!(
            convert(&alias, Value::Int(value)),
            Ok(CellValue::Int64(value))
        );
    }
    for value in [0, 1901, 2155] {
        assert_eq!(
            convert(&unsigned_column(MYSQL_TYPE_YEAR), Value::Int(value)),
            Ok(CellValue::UInt64(value as u64))
        );
    }
    for value in [-1, 1, 1900, 2156] {
        rejects(&column(MYSQL_TYPE_YEAR), Value::Int(value));
    }
}

/// Scenario: DECIMAL includes maximum precision, trailing zeros, sign and leading zeros.
/// Guarantees: Original decimal bytes are retained without floating-point conversion or cloning.
#[test]
fn exact_decimal_spelling() {
    let wide = format!("{}.{}", "9".repeat(35), "8".repeat(30));
    for (metadata, text) in [
        (decimal(65, 30, false), wide.as_str()),
        (
            decimal(65, 0, true),
            "18446744073709551616000000000000000000",
        ),
        (decimal(4, 2, false), "-0.00"),
        (decimal(5, 2, false), "001.20"),
        (decimal(2, 2, false), "-0.99"),
        (decimal(2, 2, true), "0.00"),
    ] {
        let raw = text.as_bytes().to_vec();
        let pointer = raw.as_ptr();
        let CellValue::Decimal(actual) = convert(&metadata, Value::Bytes(raw)).expect("decimal")
        else {
            panic!("decimal variant")
        };
        assert_eq!(actual, text);
        assert_eq!(actual.as_ptr(), pointer);
    }
}

/// Scenario: Prepared MySQL 8.4.13 expressions report scale above 30 or precision above 65.
/// Guarantees: Actual result metadata and decimal bytes survive unchanged, without DDL-only limits.
#[test]
fn expression_decimals_preserve_reported_precision_and_scale() {
    // Captured from both COM_STMT_PREPARE and binary execution, without server
    // warnings: .<37 sevens> - 0.1, fractional literals, <65 nines> + 1,
    // and an 81-digit integer literal. All report NEWDECIMAL, charset 63,
    // NOT_NULL_FLAG | BINARY_FLAG; widths below include sign and decimal point.
    for (width, scale, expected) in [
        (41, 37, format!("0.6{}", "7".repeat(36))),
        (74, 72, format!("0.{}", "7".repeat(72))),
        (67, 0, format!("1{}", "0".repeat(65))),
        (82, 0, "9".repeat(81)),
        (33, 31, format!("0.{}", "7".repeat(31))),
    ] {
        let metadata = column(MYSQL_TYPE_NEWDECIMAL)
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG)
            .with_column_length(width)
            .with_decimals(scale);
        let (columns, _) =
            normalize_columns(std::slice::from_ref(&metadata), 1024).expect("expression metadata");
        assert_eq!(columns[0].source_type, "DECIMAL");
        let raw = expected.as_bytes().to_vec();
        let pointer = raw.as_ptr();
        let budget = raw.capacity() as u64;
        let CellValue::Decimal(actual) =
            normalize_value(&metadata, Value::Bytes(raw), budget).expect("exact expression result")
        else {
            panic!("decimal variant")
        };
        assert_eq!(actual, expected);
        assert_eq!(actual.as_ptr(), pointer);
    }
}

/// Scenario: High-scale expression values violate their result width, scale or byte budget.
/// Guarantees: Admitting expression metadata does not permit malformed values or unbounded storage.
#[test]
fn expression_decimals_still_enforce_structure_and_budget() {
    let metadata = column(MYSQL_TYPE_NEWDECIMAL)
        .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG)
        .with_column_length(41)
        .with_decimals(37);
    rejects(&metadata, bytes(&format!("0.{}", "7".repeat(36))));
    rejects(&metadata, bytes(&format!("0.{}", "7".repeat(38))));
    rejects(&metadata, bytes(&format!("100.{}", "7".repeat(37))));
    let mut raw = Vec::with_capacity(128);
    raw.extend_from_slice(format!("0.{}", "7".repeat(37)).as_bytes());
    let budget = raw.capacity() as u64;
    assert_eq!(
        normalize_value(&metadata, Value::Bytes(raw), budget - 1),
        Err(Error::Limit)
    );
    assert_eq!(
        normalize_columns(&[metadata.with_column_length(38)], 1024),
        Err(Error::Metadata)
    );
}

/// Scenario: Decimal grammar, declared scale/precision or unsigned domain is violated.
/// Guarantees: Malformed and out-of-domain decimals fail rather than round, truncate or coerce.
#[test]
fn invalid_decimals() {
    for text in [
        "", "+1.00", "1e2", "NaN", "1.0", "1.000", "100.00", ".12", "1..2", " 1.00", "00001.00",
    ] {
        rejects(&decimal(4, 2, false), bytes(text));
    }
    rejects(&decimal(4, 2, true), bytes("-1.00"));
    rejects(&decimal(4, 0, false), bytes("1."));
    for metadata in [
        decimal(0, 0, false),
        decimal(2, 3, false),
        column(MYSQL_TYPE_NEWDECIMAL)
            .with_column_length(1)
            .with_decimals(1),
        column(MYSQL_TYPE_NEWDECIMAL).with_column_length(0),
    ] {
        assert_eq!(convert(&metadata, bytes("0")), Err(Error::Metadata));
    }
    rejects(&decimal(4, 2, false), Value::Double(1.0));
}

/// Scenario: Raw NULL is paired with nullable, required, unknown and NULL-only columns.
/// Guarantees: Nullability is enforced and NULL cannot hide unsupported metadata.
#[test]
fn null_contract() {
    let nullable = column(MYSQL_TYPE_LONGLONG).with_flags(ColumnFlags::empty());
    assert_eq!(
        normalize_value(&nullable, Value::NULL, 1),
        Ok(CellValue::Null)
    );
    assert_eq!(
        normalize_value(&nullable, Value::NULL, 0),
        Err(Error::Limit)
    );
    rejects(&column(MYSQL_TYPE_LONGLONG), Value::NULL);
    let null = column(MYSQL_TYPE_NULL).with_flags(ColumnFlags::empty());
    assert_eq!(convert(&null, Value::NULL), Ok(CellValue::Null));
    rejects(&null, Value::Int(0));
    let unknown = column(MYSQL_TYPE_UNKNOWN).with_flags(ColumnFlags::empty());
    assert_eq!(convert(&unknown, Value::NULL), Err(Error::UnsupportedType));
}

/// Scenario: FLOAT/DOUBLE include finite extrema, signed zero and nonfinite payloads.
/// Guarantees: f32 widens exactly, finite f64 survives, and type/domain mismatches fail.
#[test]
fn floating_point_contract() {
    for value in [f32::MIN, f32::MAX, f32::MIN_POSITIVE, -0.0] {
        let CellValue::Float64(actual) =
            convert(&column(MYSQL_TYPE_FLOAT), Value::Float(value)).expect("float")
        else {
            panic!("float variant")
        };
        assert_eq!(actual.to_bits(), f64::from(value).to_bits());
    }
    for value in [f64::MIN, f64::MAX, f64::MIN_POSITIVE, -0.0] {
        let CellValue::Float64(actual) =
            convert(&column(MYSQL_TYPE_DOUBLE), Value::Double(value)).expect("double")
        else {
            panic!("float variant")
        };
        assert_eq!(actual.to_bits(), value.to_bits());
    }
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        rejects(&column(MYSQL_TYPE_DOUBLE), Value::Double(value));
        rejects(&column(MYSQL_TYPE_FLOAT), Value::Float(value as f32));
    }
    rejects(&column(MYSQL_TYPE_DOUBLE), Value::Float(1.0));
    rejects(&unsigned_column(MYSQL_TYPE_DOUBLE), Value::Double(-1.0));
}

/// Scenario: The same raw bytes arrive as binary, UTF-8 or binary-collated UTF-8 strings.
/// Guarantees: Charset metadata, not BINARY_FLAG or contents, selects lossless bytes versus text.
#[test]
fn text_binary_and_collation_contract() {
    for ty in [
        MYSQL_TYPE_STRING,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_VARCHAR,
        MYSQL_TYPE_TINY_BLOB,
        MYSQL_TYPE_BLOB,
        MYSQL_TYPE_MEDIUM_BLOB,
        MYSQL_TYPE_LONG_BLOB,
        MYSQL_TYPE_ENUM,
        MYSQL_TYPE_SET,
    ] {
        for charset in [45, 46, 255, 309, 323] {
            let metadata = column(ty)
                .with_character_set(charset)
                .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG);
            let text = "a\0\u{1f600} ";
            let raw = text.as_bytes().to_vec();
            let pointer = raw.as_ptr();
            let CellValue::String(actual) = convert(&metadata, Value::Bytes(raw)).expect("text")
            else {
                panic!("text variant")
            };
            assert_eq!(actual, text);
            assert_eq!(actual.as_ptr(), pointer);
            assert_eq!(
                convert(&metadata, Value::Bytes(vec![0xff])),
                Err(Error::Utf8)
            );
        }
        let raw = vec![0, 0xff, 0x80];
        let pointer = raw.as_ptr();
        let CellValue::Bytes(actual) = convert(&column(ty), Value::Bytes(raw)).expect("binary")
        else {
            panic!("bytes variant")
        };
        assert_eq!(actual, [0, 0xff, 0x80]);
        assert_eq!(actual.as_ptr(), pointer);
    }
    for charset in [0, 8, 54, 216, 250, 272, 276, 295, 299, 301, 302, 324] {
        assert_eq!(
            convert(
                &column(MYSQL_TYPE_STRING).with_character_set(charset),
                bytes("ascii")
            ),
            Err(Error::Metadata)
        );
    }
    for charset in [33, 76, 83, 192, 215, 223] {
        let metadata = column(MYSQL_TYPE_STRING).with_character_set(charset);
        assert_eq!(
            convert(&metadata, bytes("\u{e9}")),
            Ok(CellValue::String("\u{e9}".into()))
        );
        assert_eq!(convert(&metadata, bytes("\u{1f600}")), Err(Error::Utf8));
    }
    assert_eq!(
        convert(
            &column(MYSQL_TYPE_STRING).with_character_set(11),
            bytes("\u{e9}")
        ),
        Err(Error::Utf8)
    );
    rejects(&column(MYSQL_TYPE_BLOB).with_column_length(1), bytes("ab"));
}

/// Scenario: Column names contain Unicode or invalid bytes and metadata describes text columns.
/// Guarantees: Names decode strictly, event-time text labels survive, and metadata storage is bounded.
#[test]
fn metadata_decoding_and_budget() {
    let columns = [
        column(MYSQL_TYPE_VARCHAR)
            .with_character_set(45)
            .with_name("\u{e9}".as_bytes()),
        column(MYSQL_TYPE_BLOB).with_character_set(45),
    ];
    let (metadata, used) = normalize_columns(&columns, 1024).expect("metadata");
    assert_eq!(metadata[0].name, "\u{e9}");
    assert_eq!(metadata[0].source_type, "VARCHAR");
    assert_eq!(metadata[1].source_type, "TEXT");
    assert!(!metadata[0].nullable);
    assert_eq!(
        normalize_columns(&columns, used).expect("exact bound").1,
        used
    );
    assert_eq!(normalize_columns(&columns, used - 1), Err(Error::Limit));
    assert_eq!(
        normalize_columns(&[column(MYSQL_TYPE_LONG).with_name(&[0xff])], 1024),
        Err(Error::Utf8)
    );
    assert_eq!(normalize_columns(&[], 0), Err(Error::Limit));
}

/// Scenario: JSON contains large integers, long decimals, extreme exponents and original whitespace.
/// Guarantees: Validation never parses numbers through f64 or rewrites the document.
#[test]
fn exact_json_text() {
    let document = " { \"n\":1844674407370955161600000000000001, \"d\":1.23456789012345678901234567890, \"e\":1e9999 } \n";
    let raw = document.as_bytes().to_vec();
    let pointer = raw.as_ptr();
    let CellValue::String(actual) =
        convert(&column(MYSQL_TYPE_JSON), Value::Bytes(raw)).expect("json")
    else {
        panic!("JSON text")
    };
    assert_eq!(actual, document);
    assert_eq!(actual.as_ptr(), pointer);
    for invalid in ["{", "NaN", "{\"n\":01}", "true false", "\"\\x00\""] {
        assert_eq!(
            convert(&column(MYSQL_TYPE_JSON), bytes(invalid)),
            Err(Error::Json)
        );
    }
    assert_eq!(
        convert(&column(MYSQL_TYPE_JSON), Value::Bytes(vec![0xff])),
        Err(Error::Utf8)
    );
}

/// Scenario: BIT widths include one, partial bytes and the full unsigned 64-bit range.
/// Guarantees: BIT is numeric, not boolean, with exact width and zero high-padding checks.
#[test]
fn bit_width_and_padding() {
    for (bits, raw, expected) in [
        (1, vec![0], 0),
        (1, vec![1], 1),
        (9, vec![1, 0], 256),
        (64, vec![0xff; 8], u64::MAX),
    ] {
        assert_eq!(
            convert(
                &column(MYSQL_TYPE_BIT).with_column_length(bits),
                Value::Bytes(raw)
            ),
            Ok(CellValue::UInt64(expected))
        );
    }
    for (bits, raw) in [
        (1, vec![2]),
        (9, vec![2, 0]),
        (9, vec![1]),
        (64, vec![0; 9]),
    ] {
        rejects(
            &column(MYSQL_TYPE_BIT).with_column_length(bits),
            Value::Bytes(raw),
        );
    }
    for bits in [0, 65] {
        assert_eq!(
            convert(&column(MYSQL_TYPE_BIT).with_column_length(bits), bytes("")),
            Err(Error::Metadata)
        );
    }
}

/// Scenario: Unsupported protocol types and mismatched raw driver variants arrive.
/// Guarantees: No unknown type or variant falls back to a string or coercive FromValue conversion.
#[test]
fn unsupported_and_mismatched_values() {
    for ty in [
        MYSQL_TYPE_GEOMETRY,
        MYSQL_TYPE_VECTOR,
        MYSQL_TYPE_UNKNOWN,
        MYSQL_TYPE_TYPED_ARRAY,
        MYSQL_TYPE_NEWDATE,
        MYSQL_TYPE_DATETIME2,
        MYSQL_TYPE_TIMESTAMP2,
        MYSQL_TYPE_TIME2,
    ] {
        assert_eq!(
            normalize_columns(&[column(ty)], 1024),
            Err(Error::UnsupportedType)
        );
        assert_eq!(
            convert(&column(ty), bytes("secret")),
            Err(Error::UnsupportedType)
        );
        assert_eq!(
            convert(&column(ty), Value::NULL),
            Err(Error::UnsupportedType)
        );
    }
    for (ty, raw) in [
        (MYSQL_TYPE_LONG, bytes("42")),
        (MYSQL_TYPE_DOUBLE, bytes("1.0")),
        (MYSQL_TYPE_STRING, Value::Int(1)),
        (MYSQL_TYPE_LONG, Value::Date(2026, 10, 22, 0, 0, 0, 0)),
        (MYSQL_TYPE_LONG, Value::Time(false, 0, 1, 2, 3, 0)),
        (MYSQL_TYPE_BIT, Value::Int(1)),
        (MYSQL_TYPE_DATE, bytes("2026-10-22")),
        (MYSQL_TYPE_DATETIME, bytes("2026-10-22 12:34:56")),
        (MYSQL_TYPE_TIMESTAMP, Value::Int(1)),
        (MYSQL_TYPE_TIME, Value::Date(2026, 10, 22, 0, 0, 0, 0)),
        (MYSQL_TYPE_DATETIME, Value::Time(false, 0, 1, 2, 3, 0)),
    ] {
        rejects(&column(ty), raw);
    }
}

/// Scenario: Rows and individual cells approach budgets, including oversized retained capacities.
/// Guarantees: Accounting includes container storage, checks exact limits and does not clone payloads.
#[test]
fn normalized_storage_admission() {
    let columns = [
        column(MYSQL_TYPE_STRING).with_character_set(45),
        column(MYSQL_TYPE_LONGLONG),
    ];
    let values = || vec![Some(bytes("private-value")), Some(Value::Int(42))];
    let row = normalize_row(&columns, values(), 1024).expect("row");
    let size = row.normalized_size();
    assert_eq!(normalize_row(&columns, values(), size), Ok(row));
    assert_eq!(
        normalize_row(&columns, values(), size - 1),
        Err(Error::Limit)
    );
    assert_eq!(
        normalize_row(&columns, vec![None, Some(Value::NULL)], 1024),
        Err(Error::Value)
    );
    assert_eq!(normalize_row(&columns, vec![], 1024), Err(Error::Metadata));
    assert_eq!(normalize_row(&[], vec![], 0), Err(Error::Limit));
    let large = Vec::with_capacity(4096);
    assert_eq!(
        normalize_value(&column(MYSQL_TYPE_BLOB), Value::Bytes(large), 4095),
        Err(Error::Limit)
    );
    assert_eq!(
        normalize_value(&column(MYSQL_TYPE_LONG), Value::Int(1), 7),
        Err(Error::Limit)
    );
    assert_eq!(
        normalize_value(&column(MYSQL_TYPE_LONG), Value::Int(1), 8)
            .expect("integer")
            .normalized_size(),
        8
    );
    let raw = b"payload".to_vec();
    let pointer = raw.as_ptr();
    let row = normalize_row(
        &[column(MYSQL_TYPE_BLOB)],
        vec![Some(Value::Bytes(raw))],
        1024,
    )
    .expect("row");
    let CellValue::Bytes(value) = &row.values[0] else {
        panic!("bytes variant")
    };
    assert_eq!(value.as_ptr(), pointer);
}

/// Scenario: Invalid source bytes and cursor text contain a recognizable secret.
/// Guarantees: New error diagnostics and shared normalized-row Debug never expose source values.
#[test]
fn redacted_diagnostics() {
    let secret = "private-source-sentinel";
    let error = convert(&decimal(4, 2, false), bytes(secret)).expect_err("invalid decimal");
    assert!(!format!("{error:?} {error}").contains(secret));
    for error in [
        timestamp_parameter(&column(MYSQL_TYPE_DATETIME), secret).expect_err("invalid cursor"),
        normalize_timestamp_cursor(&column(MYSQL_TYPE_TIMESTAMP), secret)
            .expect_err("invalid cursor"),
    ] {
        assert!(!format!("{error:?} {error}").contains(secret));
    }
    let row = normalize_row(
        &[column(MYSQL_TYPE_STRING).with_character_set(45)],
        vec![Some(bytes(secret))],
        1024,
    )
    .expect("row");
    assert!(!format!("{row:?}").contains(secret));
}

/// Scenario: DATE, DATETIME and TIMESTAMP arrive with every supported fractional precision.
/// Guarantees: Calendar fields and trailing fractional zeros survive without host-timezone dependence.
#[test]
fn temporal_representations() {
    for (year, month, day, expected) in [
        (1000, 1, 1, "1000-01-01"),
        (2000, 2, 29, "2000-02-29"),
        (9999, 12, 31, "9999-12-31"),
    ] {
        assert_eq!(
            convert(
                &column(MYSQL_TYPE_DATE),
                Value::Date(year, month, day, 0, 0, 0, 0)
            ),
            Ok(CellValue::String(expected.into()))
        );
    }
    for precision in 0..=6 {
        for micros in [0, if precision == 0 { 0 } else { 100_000 }] {
            let fraction = if precision == 0 {
                String::new()
            } else {
                format!(
                    ".{:0width$}",
                    micros / 10u32.pow(6 - u32::from(precision)),
                    width = usize::from(precision)
                )
            };
            let value = Value::Date(2026, 10, 22, 12, 34, 56, micros);
            assert_eq!(
                convert(
                    &column(MYSQL_TYPE_DATETIME).with_decimals(precision),
                    value.clone()
                ),
                Ok(CellValue::Timestamp(format!(
                    "2026-10-22T12:34:56{fraction}"
                )))
            );
            assert_eq!(
                convert(
                    &column(MYSQL_TYPE_TIMESTAMP).with_decimals(precision),
                    value
                ),
                Ok(CellValue::TimestampTz(format!(
                    "2026-10-22T12:34:56{fraction}Z"
                )))
            );
            assert_eq!(
                convert(
                    &column(MYSQL_TYPE_TIME).with_decimals(precision),
                    Value::Time(true, 2, 3, 4, 5, micros)
                ),
                Ok(CellValue::Interval(format!("-51:04:05{fraction}")))
            );
        }
    }
    for value in [
        Value::Date(1000, 1, 1, 0, 0, 0, 0),
        Value::Date(9999, 12, 31, 23, 59, 59, 999_999),
    ] {
        assert!(convert(&column(MYSQL_TYPE_DATETIME).with_decimals(6), value).is_ok());
    }
    for value in [
        Value::Date(1970, 1, 1, 0, 0, 1, 0),
        Value::Date(2038, 1, 19, 3, 14, 7, 999_999),
    ] {
        assert!(convert(&column(MYSQL_TYPE_TIMESTAMP).with_decimals(6), value).is_ok());
    }
}

/// Scenario: Raw dates contain zero fields, impossible calendar dates, overflow or excess precision.
/// Guarantees: Invalid native values and TIMESTAMP range violations cannot silently normalize.
#[test]
fn temporal_rejections() {
    for value in [
        Value::Date(0, 0, 0, 0, 0, 0, 0),
        Value::Date(2026, 0, 1, 0, 0, 0, 0),
        Value::Date(2026, 1, 0, 0, 0, 0, 0),
        Value::Date(2025, 2, 29, 0, 0, 0, 0),
        Value::Date(1900, 2, 29, 0, 0, 0, 0),
        Value::Date(999, 12, 31, 0, 0, 0, 0),
        Value::Date(10000, 1, 1, 0, 0, 0, 0),
        Value::Date(u16::MAX, 1, 1, 0, 0, 0, 0),
        Value::Date(2026, 13, 1, 0, 0, 0, 0),
        Value::Date(2026, 1, 32, 0, 0, 0, 0),
        Value::Date(2026, 1, 1, 24, 0, 0, 0),
        Value::Date(2026, 1, 1, 0, 60, 0, 0),
        Value::Date(2026, 1, 1, 0, 0, 60, 0),
        Value::Date(2026, 1, 1, 0, 0, 59, 1_000_000),
    ] {
        rejects(&column(MYSQL_TYPE_DATETIME).with_decimals(6), value.clone());
        rejects(&column(MYSQL_TYPE_DATE), value);
    }
    rejects(
        &column(MYSQL_TYPE_DATE),
        Value::Date(2026, 1, 1, 0, 0, 1, 0),
    );
    for precision in 0..6 {
        for ty in [MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
            rejects(
                &column(ty).with_decimals(precision),
                Value::Date(2026, 1, 1, 0, 0, 0, 1),
            );
        }
        rejects(
            &column(MYSQL_TYPE_TIME).with_decimals(precision),
            Value::Time(false, 0, 1, 2, 3, 1),
        );
    }
    for value in [
        Value::Date(1970, 1, 1, 0, 0, 0, 999_999),
        Value::Date(2038, 1, 19, 3, 14, 8, 0),
    ] {
        rejects(&column(MYSQL_TYPE_TIMESTAMP).with_decimals(6), value);
    }
}

/// Scenario: TIME contains negative durations, multiple days, fractional zeros and domain endpoints.
/// Guarantees: Durations are not mistaken for wall-clock times, wrapped, rounded or clipped.
#[test]
fn time_intervals() {
    let metadata = column(MYSQL_TYPE_TIME).with_decimals(6);
    for (raw, expected) in [
        (Value::Time(true, 2, 3, 4, 5, 123_456), "-51:04:05.123456"),
        (
            Value::Time(false, 34, 22, 59, 58, 999_999),
            "838:59:58.999999",
        ),
        (Value::Time(false, 34, 22, 59, 59, 0), "838:59:59.000000"),
        (Value::Time(true, 34, 22, 59, 59, 0), "-838:59:59.000000"),
        (Value::Time(false, 0, 0, 0, 0, 0), "00:00:00.000000"),
        (Value::Time(true, 0, 0, 0, 0, 1), "-00:00:00.000001"),
    ] {
        assert_eq!(
            convert(&metadata, raw),
            Ok(CellValue::Interval(expected.into()))
        );
    }
    for negative in [false, true] {
        for raw in [
            Value::Time(negative, 34, 22, 59, 59, 1),
            Value::Time(negative, 34, 23, 0, 0, 0),
            Value::Time(negative, u32::MAX, 0, 0, 0, 0),
            Value::Time(negative, 0, 24, 0, 0, 0),
            Value::Time(negative, 0, 0, 60, 0, 0),
            Value::Time(negative, 0, 0, 0, 60, 0),
            Value::Time(negative, 0, 0, 0, 0, 1_000_000),
        ] {
            rejects(&metadata, raw);
        }
    }
    assert_eq!(
        convert(&column(MYSQL_TYPE_TIME), Value::Time(false, 0, 1, 2, 3, 0)),
        Ok(CellValue::Interval("01:02:03".into()))
    );
}

/// Scenario: Temporal result metadata varies in type, precision and nullability.
/// Guarantees: Stable type labels support shared mapping, and NULL cannot hide invalid precision.
#[test]
fn temporal_metadata_and_nullability() {
    for (ty, name) in [
        (MYSQL_TYPE_DATE, "DATE"),
        (MYSQL_TYPE_TIME, "TIME"),
        (MYSQL_TYPE_DATETIME, "DATETIME"),
        (MYSQL_TYPE_TIMESTAMP, "TIMESTAMP"),
    ] {
        let required = column(ty);
        let optional = required.clone().with_flags(ColumnFlags::empty());
        let columns = [required.clone(), optional.clone()];
        let (metadata, used) = normalize_columns(&columns, 1024).expect("temporal metadata");
        assert_eq!(metadata[0].source_type, name);
        assert!(!metadata[0].nullable);
        assert!(metadata[1].nullable);
        assert_eq!(
            normalize_columns(&columns, used).expect("exact bound").1,
            used
        );
        assert_eq!(normalize_columns(&columns, used - 1), Err(Error::Limit));
        rejects(&required, Value::NULL);
        assert_eq!(
            normalize_value(&optional, Value::NULL, 1),
            Ok(CellValue::Null)
        );
        assert_eq!(
            normalize_value(&optional, Value::NULL, 0),
            Err(Error::Limit)
        );
        for precision in [7, 31, u8::MAX] {
            let invalid = optional.clone().with_decimals(precision);
            assert_eq!(
                normalize_columns(std::slice::from_ref(&invalid), 1024),
                Err(Error::Metadata)
            );
            assert_eq!(convert(&invalid, Value::NULL), Err(Error::Metadata));
        }
    }
    assert_eq!(
        normalize_columns(&[column(MYSQL_TYPE_DATE).with_decimals(1)], 1024),
        Err(Error::Metadata)
    );
}

/// Scenario: Initial/restored composite timestamps use UTC, offsets or timezone-less spellings.
/// Guarantees: Cursor text and native binds agree exactly at live precision, never rounded.
#[test]
fn exact_cursor_timestamps() {
    for ty in [MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
        let metadata = column(ty).with_decimals(3);
        for text in [
            "2026-10-22T13:34:56.123+01:00",
            "2026-10-22T05:34:56.123-07:00",
            "2026-10-22 12:34:56.123000",
            "2026-10-22T12:34:56.123Z",
        ] {
            assert_eq!(
                timestamp_parameter(&metadata, text),
                Ok(Value::Date(2026, 10, 22, 12, 34, 56, 123_000))
            );
            assert_eq!(
                normalize_timestamp_cursor(&metadata, text),
                Ok("2026-10-22T12:34:56.123Z".into())
            );
        }
        for text in [
            "2026-10-22T12:34:56.123001Z",
            "2026-10-22T12:34:56.1230000Z",
            "2026-10-22 12:34:56.1230000",
            "2026-10-22T12:34:60Z",
            "2016-12-31T23:59:60.500000Z",
            "0000-00-00T00:00:00Z",
            "2026-02-30 00:00:00",
            "2026-10-22T12:34:56+24:00",
            "2026-10-22T12:34:56\u{e9}",
            "2026-10-22T12:34:56.123456789012345678901234567890Z",
            "not-a-date",
        ] {
            assert_eq!(timestamp_parameter(&metadata, text), Err(Error::Value));
            assert_eq!(
                normalize_timestamp_cursor(&metadata, text),
                Err(Error::Value)
            );
        }
    }
}

/// Scenario: A cursor uses fewer or more fractional digits than the live column precision.
/// Guarantees: Zero padding is exact, excess nonzero precision fails, and seven digits never truncate.
#[test]
fn cursor_fraction_precision() {
    for ty in [MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
        for precision in 0..=6 {
            let metadata = column(ty).with_decimals(precision);
            let fraction = if precision == 0 {
                String::new()
            } else {
                format!(".{}", "0".repeat(usize::from(precision)))
            };
            for text in ["2026-10-22T12:34:56Z", "2026-10-22T12:34:56.000000Z"] {
                assert_eq!(
                    normalize_timestamp_cursor(&metadata, text),
                    Ok(format!("2026-10-22T12:34:56{fraction}Z"))
                );
                assert_eq!(
                    timestamp_parameter(&metadata, text),
                    Ok(Value::Date(2026, 10, 22, 12, 34, 56, 0))
                );
            }
            let micros = 10u32.pow(6 - u32::from(precision));
            if precision > 0 {
                let text = format!("2026-10-22T12:34:56.{micros:06}Z");
                let canonical =
                    normalize_timestamp_cursor(&metadata, &text).expect("exact precision");
                assert_eq!(
                    canonical,
                    format!(
                        "2026-10-22T12:34:56.{:0width$}Z",
                        1,
                        width = usize::from(precision)
                    )
                );
                assert_eq!(
                    timestamp_parameter(&metadata, &canonical),
                    Ok(Value::Date(2026, 10, 22, 12, 34, 56, micros))
                );
            }
            if precision < 6 {
                let text = format!("2026-10-22T12:34:56.{:06}Z", micros / 10);
                assert_eq!(timestamp_parameter(&metadata, &text), Err(Error::Value));
            }
            assert_eq!(
                timestamp_parameter(&metadata, "2026-10-22T12:34:56.0000000Z"),
                Err(Error::Value)
            );
        }
    }
}

/// Scenario: Offset normalization crosses a day, year or native timestamp domain boundary.
/// Guarantees: UTC is validated after offset conversion, including the final TIMESTAMP microsecond.
#[test]
fn cursor_utc_range_boundaries() {
    for (ty, text, expected, raw) in [
        (
            MYSQL_TYPE_DATETIME,
            "1000-01-01T01:00:00+01:00",
            "1000-01-01T00:00:00.000000Z",
            Value::Date(1000, 1, 1, 0, 0, 0, 0),
        ),
        (
            MYSQL_TYPE_DATETIME,
            "9999-12-31T22:59:59.999999-01:00",
            "9999-12-31T23:59:59.999999Z",
            Value::Date(9999, 12, 31, 23, 59, 59, 999_999),
        ),
        (
            MYSQL_TYPE_TIMESTAMP,
            "1970-01-01T01:00:01+01:00",
            "1970-01-01T00:00:01.000000Z",
            Value::Date(1970, 1, 1, 0, 0, 1, 0),
        ),
        (
            MYSQL_TYPE_TIMESTAMP,
            "2038-01-19T02:14:07.999999-01:00",
            "2038-01-19T03:14:07.999999Z",
            Value::Date(2038, 1, 19, 3, 14, 7, 999_999),
        ),
        (
            MYSQL_TYPE_TIMESTAMP,
            "2027-01-01T00:30:00+01:00",
            "2026-12-31T23:30:00.000000Z",
            Value::Date(2026, 12, 31, 23, 30, 0, 0),
        ),
    ] {
        let metadata = column(ty).with_decimals(6);
        assert_eq!(timestamp_parameter(&metadata, text), Ok(raw));
        assert_eq!(
            normalize_timestamp_cursor(&metadata, text),
            Ok(expected.into())
        );
    }
    for (ty, text) in [
        (MYSQL_TYPE_DATETIME, "1000-01-01T00:00:00+00:01"),
        (MYSQL_TYPE_DATETIME, "9999-12-31T23:59:59.999999-00:01"),
        (MYSQL_TYPE_TIMESTAMP, "1970-01-01T00:00:00.999999Z"),
        (MYSQL_TYPE_TIMESTAMP, "2038-01-19T03:14:08Z"),
        (MYSQL_TYPE_TIMESTAMP, "2038-01-19T03:14:07.999999-00:01"),
    ] {
        let metadata = column(ty).with_decimals(6);
        assert_eq!(timestamp_parameter(&metadata, text), Err(Error::Value));
        assert_eq!(
            normalize_timestamp_cursor(&metadata, text),
            Err(Error::Value)
        );
    }
}

/// Scenario: Cursor metadata is nullable, unsigned, a non-key type or narrower than its initial value.
/// Guarantees: Only exactly representable non-null signed integer and timestamp keys are bindable.
#[test]
fn cursor_metadata_and_integer_ranges() {
    for (ty, bits) in [
        (MYSQL_TYPE_TINY, 8),
        (MYSQL_TYPE_SHORT, 16),
        (MYSQL_TYPE_INT24, 24),
        (MYSQL_TYPE_LONG, 32),
        (MYSQL_TYPE_LONGLONG, 64),
    ] {
        let metadata = column(ty);
        let maximum = i64::MAX >> (64 - bits);
        for value in [-maximum - 1, 0, maximum] {
            assert_eq!(integer_parameter(&metadata, value), Ok(Value::Int(value)));
        }
        if bits < 64 {
            assert_eq!(integer_parameter(&metadata, maximum + 1), Err(Error::Value));
            assert_eq!(
                integer_parameter(&metadata, -maximum - 2),
                Err(Error::Value)
            );
        }
        assert_eq!(
            integer_parameter(&unsigned_column(ty), 1),
            Err(Error::Cursor)
        );
        assert_eq!(
            integer_parameter(&metadata.with_flags(ColumnFlags::empty()), 1),
            Err(Error::Cursor)
        );
    }
    for ty in [
        MYSQL_TYPE_YEAR,
        MYSQL_TYPE_STRING,
        MYSQL_TYPE_BIT,
        MYSQL_TYPE_DATE,
        MYSQL_TYPE_DATETIME,
    ] {
        assert_eq!(integer_parameter(&column(ty), 1), Err(Error::Cursor));
    }
    for metadata in [
        column(MYSQL_TYPE_DATE),
        column(MYSQL_TYPE_TIME),
        column(MYSQL_TYPE_STRING),
        column(MYSQL_TYPE_DATETIME).with_flags(ColumnFlags::empty()),
        column(MYSQL_TYPE_TIMESTAMP).with_flags(ColumnFlags::empty()),
    ] {
        assert_eq!(
            timestamp_parameter(&metadata, "2026-10-22T00:00:00Z"),
            Err(Error::Cursor)
        );
        assert_eq!(
            normalize_timestamp_cursor(&metadata, "2026-10-22T00:00:00Z"),
            Err(Error::Cursor)
        );
    }
}

/// Scenario: Temporal expansions and their row containers reach exact byte admission boundaries.
/// Guarantees: Budgets charge retained string capacity, not source wire size or formatted length.
#[test]
fn temporal_storage_admission() {
    for precision in 0..=6 {
        for (ty, raw, capacity) in [
            (MYSQL_TYPE_DATE, Value::Date(2026, 10, 22, 0, 0, 0, 0), 10),
            (
                MYSQL_TYPE_DATETIME,
                Value::Date(2026, 10, 22, 0, 0, 0, 0),
                27,
            ),
            (
                MYSQL_TYPE_TIMESTAMP,
                Value::Date(2026, 10, 22, 0, 0, 0, 0),
                27,
            ),
            (MYSQL_TYPE_TIME, Value::Time(true, 34, 22, 59, 59, 0), 17),
        ] {
            let metadata =
                column(ty).with_decimals(if ty == MYSQL_TYPE_DATE { 0 } else { precision });
            assert_eq!(
                normalize_value(&metadata, raw.clone(), capacity - 1),
                Err(Error::Limit)
            );
            assert_eq!(
                normalize_value(&metadata, raw.clone(), capacity)
                    .expect("exact cell bound")
                    .normalized_size(),
                capacity
            );
            let values = || vec![Some(raw.clone()), Some(bytes("payload"))];
            let columns = [metadata, column(MYSQL_TYPE_BLOB)];
            let row = normalize_row(&columns, values(), 1024).expect("temporal row");
            let size = row.normalized_size();
            assert_eq!(
                normalize_row(&columns, values(), size - 1),
                Err(Error::Limit)
            );
            assert_eq!(normalize_row(&columns, values(), size), Ok(row));
        }
        let cursor = normalize_timestamp_cursor(
            &column(MYSQL_TYPE_DATETIME).with_decimals(precision),
            "2026-10-22T00:00:00Z",
        )
        .expect("cursor copy");
        assert_eq!(cursor.capacity(), 27);
    }
}

/// Scenario: Converted temporal cells and cursor strings reach the shared OTLP/event-time parser.
/// Guarantees: Canonical strings retain UTC instants and native ranges, with existing OTLP fallback.
#[test]
fn shared_temporal_parsers() {
    for ty in [MYSQL_TYPE_DATE, MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
        for precision in 0..=6 {
            let metadata =
                column(ty).with_decimals(if ty == MYSQL_TYPE_DATE { 0 } else { precision });
            let micros = if precision == 0 || ty == MYSQL_TYPE_DATE {
                0
            } else {
                100_000
            };
            let (raw, nanos) = if ty == MYSQL_TYPE_DATE {
                (Value::Date(1970, 1, 2, 0, 0, 0, 0), 86_400_000_000_000)
            } else {
                (
                    Value::Date(1970, 1, 2, 3, 4, 5, micros),
                    97_445_000_000_000 + u64::from(micros) * 1000,
                )
            };
            assert_shared_temporal(&metadata, raw, nanos, false);
        }
    }
    for year in [1000, 9999] {
        assert_shared_temporal(
            &column(MYSQL_TYPE_DATETIME),
            Value::Date(year, 1, 1, 0, 0, 0, 0),
            123,
            true,
        );
    }
}

fn assert_shared_temporal(metadata: &Column, raw: Value, nanos: u64, fallback: bool) {
    let row = normalize_row(
        std::slice::from_ref(metadata),
        vec![Some(raw.clone())],
        1024,
    )
    .expect("row");
    let text = match &row.values[0] {
        CellValue::String(text) | CellValue::Timestamp(text) | CellValue::TimestampTz(text) => text,
        _ => panic!("temporal variant"),
    };
    let cursor = if metadata.column_type() == MYSQL_TYPE_DATE {
        Cursor::Snapshot
    } else {
        let canonical = normalize_timestamp_cursor(metadata, text).expect("canonical cursor");
        assert_eq!(timestamp_parameter(metadata, &canonical), Ok(raw));
        let cursor = Cursor::composite(canonical, 7);
        assert_eq!(cursor.validate(), Ok(()));
        assert_eq!(
            cursor.compare(&Cursor::composite(text.clone(), 7)),
            Ok(std::cmp::Ordering::Equal)
        );
        cursor
    };
    let columns = normalize_columns(std::slice::from_ref(metadata), 1024)
        .expect("metadata")
        .0;
    let encoded = encode_page(
        QueryPage {
            completion: otel_arrow_dfe_scraper::database::QueryCompletion::Complete,
            columns,
            rows: vec![CursorRow {
                row,
                cursor: cursor.clone(),
            }],
        },
        DatabaseSystem::MySql,
        "mysql-temporal",
        &OutputConfig {
            timestamp_column: Some("value".into()),
            ..OutputConfig::default()
        },
        123,
        4096,
    )
    .expect("shared encoding")
    .expect("nonempty page");
    assert_eq!(encoded.candidate, cursor);
    assert_eq!(encoded.event_time_fallbacks, usize::from(fallback));
    let payload = encoded
        .pdata
        .payload_ref()
        .encoded_bytes()
        .expect("OTLP bytes");
    let logs = LogsData::decode(payload.as_ref()).expect("OTLP logs");
    assert_eq!(
        logs.resource_logs[0].scope_logs[0].log_records[0].time_unix_nano,
        nanos
    );
}
