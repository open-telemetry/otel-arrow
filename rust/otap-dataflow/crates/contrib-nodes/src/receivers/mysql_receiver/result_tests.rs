// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::receivers::mysql_receiver::MySqlReceiverConfig;
use mysql_async::consts::{ColumnFlags, ColumnType, ColumnType::*};
use serde_json::json;

const TIME: &str = "2026-01-01T00:00:00Z";

fn config(mode: &str, rows: usize, bytes: u64, sql: Option<&str>) -> serde_json::Value {
    let (statement, watermark) = match mode {
        "snapshot" => ("SELECT payload FROM events", json!({"mode": mode})),
        "scalar" => (
            "SELECT id, payload FROM events WHERE id > :id ORDER BY id",
            json!({"mode": mode, "column": "id", "bind": "id", "initial": {"type": "int64", "value": 0}}),
        ),
        "composite" => (
            "SELECT ts, id, payload FROM events WHERE ts > :ts OR (ts = :ts AND id > :id) ORDER BY ts, id",
            json!({"mode": mode, "timestamp": {"column": "ts", "bind": "ts", "initial": TIME, "timezone": "UTC"},
                "tie_breaker": {"column": "id", "bind": "id", "initial": 0}}),
        ),
        _ => panic!("fixture mode"),
    };
    json!({
        "source_id": "result-tests", "connection": {"host": "mysql.example.test", "database": "events"},
        "query": {"statement": sql.unwrap_or(statement), "max_rows_per_poll": rows, "max_batch_bytes": bytes},
        "watermark": watermark,
        "checkpoint": {"directory": "state", "on_nack": "rewind", "nack_backoff": "1s", "max_consecutive_failures": 5}
    })
}

fn compile(raw: serde_json::Value) -> MySqlQueryPlan {
    let config: MySqlReceiverConfig = serde_json::from_value(raw).expect("configuration");
    MySqlQueryPlan::prepare(&config).expect("query")
}

/// Scenario: A selected event timestamp is independent of the polling cursor in every mode.
/// Guarantees: Overrides preserve paging and checkpoint identity and require temporal metadata.
#[test]
fn event_time_column_is_output_only() {
    for mode in ["snapshot", "scalar", "composite"] {
        let mut raw = config(mode, 10, 65536, None);
        let sql = raw["query"]["statement"]
            .as_str()
            .unwrap()
            .replace("payload", "payload, created_at");
        raw["query"]["statement"] = json!(sql);
        let default = compile(raw.clone());
        raw["query"]["event_time_column"] = json!("created_at");
        let mapped = compile(raw);
        assert_eq!(
            mapped.query().output().timestamp_column.as_deref(),
            Some("created_at")
        );
        assert_eq!(mapped.config_fingerprint(), default.config_fingerprint());
        assert_eq!(mapped.logical_source_id, default.logical_source_id);
        assert_eq!(mapped.driver_sql(), default.driver_sql());
        assert_eq!(mapped.parameters(), default.parameters());
        let mut native = columns(mode);
        let count = mapped.parameters().len();
        assert!(matches!(
            MySqlResult::prepare(&mapped, &native, count),
            Err(Error::Metadata)
        ));
        for ty in [MYSQL_TYPE_LONGLONG, MYSQL_TYPE_DATE, MYSQL_TYPE_VAR_STRING] {
            native.push(column(b"CREATED_AT", ty));
            assert!(matches!(
                MySqlResult::prepare(&mapped, &native, count),
                Err(Error::Metadata)
            ));
            _ = native.pop();
        }
        for ty in [MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
            native.push(column(b"CREATED_AT", ty).with_flags(ColumnFlags::empty()));
            let _ = prepare(&mapped, &native);
            _ = native.pop();
        }
    }
}

fn plan(mode: &str, rows: usize, bytes: u64, sql: Option<&str>) -> MySqlQueryPlan {
    compile(config(mode, rows, bytes, sql))
}

fn column(name: &[u8], ty: ColumnType) -> Column {
    Column::new(ty)
        .with_name(name)
        .with_flags(ColumnFlags::NOT_NULL_FLAG)
        .with_character_set(63)
        .with_column_length(4096)
}

fn columns(mode: &str) -> Vec<Column> {
    let mut columns = Vec::new();
    if mode == "composite" {
        columns.push(column(b"ts", MYSQL_TYPE_DATETIME).with_decimals(6));
    }
    if mode != "snapshot" {
        columns.push(column(b"id", MYSQL_TYPE_LONGLONG));
    }
    columns.push(column(b"payload", MYSQL_TYPE_BLOB).with_flags(ColumnFlags::empty()));
    columns
}

fn row(mode: &str, id: i64, second: u8, bytes: usize) -> Vec<Option<Value>> {
    let mut values = Vec::new();
    if mode == "composite" {
        values.push(Some(Value::Date(2026, 1, 1, 0, 0, second, 0)));
    }
    if mode != "snapshot" {
        values.push(Some(Value::Int(id)));
    }
    values.push(Some(Value::Bytes(vec![b'x'; bytes])));
    values
}

fn prepare<'a>(plan: &'a MySqlQueryPlan, columns: &'a [Column]) -> MySqlResult<'a> {
    MySqlResult::prepare(plan, columns, plan.parameters().len()).expect("result shape")
}

fn builder<'a>(
    plan: &'a MySqlQueryPlan,
    columns: &'a [Column],
    cursor: &'a Cursor,
) -> MySqlPageBuilder<'a> {
    prepare(plan, columns).page(columns, cursor).expect("page")
}

pub(in super::super) fn page_bytes(page: &QueryPage) -> u64 {
    (size_of::<QueryPage>()
        + page.columns.capacity() * size_of::<ColumnMetadata>()
        + page.rows.capacity() * size_of::<CursorRow>()) as u64
        + page
            .columns
            .iter()
            .map(|c| (c.name.capacity() + c.source_type.capacity()) as u64)
            .sum::<u64>()
        + page
            .rows
            .iter()
            .map(|r| r.row.normalized_size() - size_of::<Row>() as u64 + cursor_bytes(&r.cursor))
            .sum::<u64>()
}

fn one_row_bytes(mode: &str, bytes: usize) -> u64 {
    let plan = plan(mode, 1, 65536, None);
    let columns = columns(mode);
    let initial = plan.query().watermark().initial();
    let mut page = builder(&plan, &columns, &initial);
    assert!(page.push(row(mode, 1, 0, bytes)).unwrap().is_continue());
    page_bytes(&page.finish(MySqlResultEnd::Eof).unwrap())
}

/// Scenario: A timestamp-only poll resumes at the last acknowledged microsecond.
/// Guarantees: Both native temporal types bind exactly, reject ties and preserve the cursor across event-time overrides.
#[test]
fn timestamp_only_polling() {
    let mut raw = config(
        "scalar",
        2,
        65536,
        Some("SELECT ts, created FROM events WHERE ts > :last_ts ORDER BY ts"),
    );
    raw["watermark"] = json!({"mode":"scalar", "column":"ts", "bind":"last_ts",
        "initial":{"type":"timestamp", "value":TIME}});
    let plan = compile(raw.clone());
    assert_eq!(
        plan.query().output().timestamp_column.as_deref(),
        Some("ts")
    );
    raw["query"]["event_time_column"] = json!("created");
    let mapped = compile(raw);
    assert_eq!(
        mapped.query().output().timestamp_column.as_deref(),
        Some("created")
    );
    assert_eq!(mapped.config_fingerprint(), plan.config_fingerprint());
    let initial = plan.query().watermark().initial();
    let value = Value::Date(2026, 1, 1, 0, 0, 0, 123456);
    for ty in [MYSQL_TYPE_DATETIME, MYSQL_TYPE_TIMESTAMP] {
        let cols = [
            column(b"ts", ty).with_decimals(6),
            column(b"created", MYSQL_TYPE_DATETIME),
        ];
        let mut page = builder(&mapped, &cols, &initial);
        let row = vec![
            Some(value.clone()),
            Some(Value::Date(2025, 1, 1, 0, 0, 0, 0)),
        ];
        assert!(page.push(row.clone()).unwrap().is_continue());
        let page = page.finish(MySqlResultEnd::Eof).unwrap();
        let saved = &page.rows[0].cursor;
        assert_eq!(
            saved,
            &Cursor::Scalar(ScalarValue::Timestamp("2026-01-01T00:00:00.123456Z".into()))
        );
        assert_eq!(
            prepare(&plan, &cols).parameters(saved).unwrap(),
            [value.clone(), Value::UInt(3)]
        );
        assert!(builder(&plan, &cols, saved).push(row).is_err());
        let coarse = [column(b"ts", ty).with_decimals(3), cols[1].clone()];
        assert!(prepare(&plan, &coarse).parameters(saved).is_err());
        let nullable = [
            cols[0].clone().with_flags(ColumnFlags::empty()),
            cols[1].clone(),
        ];
        assert!(MySqlResult::prepare(&mapped, &nullable, mapped.parameters().len()).is_err());
    }
}

/// Scenario: A complete snapshot contains repeated rows and SQL NULLs with no cursor columns.
/// Guarantees: Duplicate/null data is preserved and no synthetic key or progress is invented.
#[test]
fn snapshot_preserves_duplicates_and_nulls() {
    let plan = plan("snapshot", 3, 65536, None);
    let columns = columns("snapshot");
    let result = prepare(&plan, &columns);
    assert!(result.parameters(&Cursor::Snapshot).unwrap().is_empty());
    let mut page = result.page(&columns, &Cursor::Snapshot).unwrap();
    for _ in 0..3 {
        assert!(page.push(vec![Some(Value::NULL)]).unwrap().is_continue());
    }
    let page = page.finish(MySqlResultEnd::Eof).unwrap();
    assert_eq!(page.completion, QueryCompletion::Complete);
    assert_eq!(page.rows.len(), 3);
    assert!(
        page.rows
            .iter()
            .all(|r| r.cursor == Cursor::Snapshot && r.row.values == [CellValue::Null])
    );
}

/// Scenario: Snapshots hit either limit, stop early, or genuinely reach EOF at the row limit.
/// Guarantees: Only complete results escape; N+1 and byte overflow poison the whole snapshot.
#[test]
fn snapshot_requires_completeness() {
    let columns = columns("snapshot");
    for max_rows in [1, 3] {
        let plan = plan("snapshot", max_rows, one_row_bytes("snapshot", 1), None);
        let mut page = builder(&plan, &columns, &Cursor::Snapshot);
        assert!(page.push(row("snapshot", 0, 0, 1)).unwrap().is_continue());
        assert!(page.push(row("snapshot", 0, 0, 1)).is_err());
        assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
    }
    let plan = plan("snapshot", 1, 65536, None);
    for count in 0..=1 {
        let mut page = builder(&plan, &columns, &Cursor::Snapshot);
        for _ in 0..count {
            assert!(page.push(row("snapshot", 0, 0, 1)).unwrap().is_continue());
        }
        assert_eq!(page.finish(MySqlResultEnd::Stopped), Err(Error::Incomplete));
    }
    assert!(
        builder(&plan, &columns, &Cursor::Snapshot)
            .finish(MySqlResultEnd::Eof)
            .unwrap()
            .is_empty()
    );
}

/// Scenario: Keysets reach EOF at the row ceiling or discard a validated successor before draining.
/// Guarantees: Only actual exhaustion without a deferred row is complete; native EOF after a probe remains incomplete.
#[test]
fn keyset_completion_tracks_deferred_successors() {
    for mode in ["scalar", "composite"] {
        let plan = plan(mode, 1, 65536, None);
        let columns = columns(mode);
        let initial = plan.query().watermark().initial();
        let empty = builder(&plan, &columns, &initial)
            .finish(MySqlResultEnd::Eof)
            .unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.completion, QueryCompletion::Complete);
        let mut complete = builder(&plan, &columns, &initial);
        assert!(complete.push(row(mode, 1, 0, 1)).unwrap().is_continue());
        assert_eq!(
            complete.finish(MySqlResultEnd::Eof).unwrap().completion,
            QueryCompletion::Complete
        );
        for end in [MySqlResultEnd::Eof, MySqlResultEnd::Stopped] {
            let mut page = builder(&plan, &columns, &initial);
            assert!(page.push(row(mode, 1, 0, 1)).unwrap().is_continue());
            assert!(page.push(row(mode, 2, 0, 1)).unwrap().is_break());
            let page = page.finish(end).unwrap();
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.completion, QueryCompletion::Incomplete);
        }
    }
}

/// Scenario: Real plans repeat/reorder named binds and contain a quoted question mark.
/// Guarantees: Typed values follow lexical roles, not SQL character counting or fixed positions.
#[test]
fn native_values_follow_actual_roles() {
    for (mode, sql, cursor, expected) in [
        (
            "scalar",
            "SELECT :id AS previous, id, payload FROM events WHERE id > :id ORDER BY id",
            Cursor::Scalar(ScalarValue::Int64(-7)),
            vec![Value::Int(-7), Value::Int(-7), Value::UInt(3)],
        ),
        (
            "composite",
            "SELECT :id AS previous, ts, id, payload FROM events WHERE ts > :ts OR (ts = :ts AND id > :id) ORDER BY ts, id",
            Cursor::composite("2026-01-01T01:00:00+01:00".into(), -7),
            vec![
                Value::Int(-7),
                Value::Date(2026, 1, 1, 0, 0, 0, 0),
                Value::Date(2026, 1, 1, 0, 0, 0, 0),
                Value::Int(-7),
                Value::UInt(3),
            ],
        ),
        (
            "snapshot",
            "SELECT '?' AS payload FROM events",
            Cursor::Snapshot,
            vec![],
        ),
    ] {
        let plan = plan(mode, 2, 65536, Some(sql));
        let columns = columns(mode);
        assert_eq!(
            prepare(&plan, &columns).parameters(&cursor).unwrap(),
            expected
        );
        for count in [
            plan.parameters().len().checked_sub(1),
            Some(plan.parameters().len() + 1),
        ]
        .into_iter()
        .flatten()
        {
            assert!(matches!(
                MySqlResult::prepare(&plan, &columns, count),
                Err(Error::Parameters)
            ));
        }
    }
}

/// Scenario: Native preparation returns an empty label or repeated projection cursor bindings.
/// Guarantees: Shared column validation checks actual metadata and typed binds retain lexical roles before the incremental limit.
#[test]
fn shared_metadata_and_projection_bind_contract() {
    let snapshot = plan(
        "snapshot",
        1,
        65536,
        Some("SELECT payload AS ` ` FROM events"),
    );
    let invalid = [column(b" ", MYSQL_TYPE_BLOB)];
    assert!(matches!(
        MySqlResult::prepare(&snapshot, &invalid, 0),
        Err(Error::Metadata)
    ));
    let scalar = plan(
        "scalar",
        1,
        65536,
        Some("SELECT :id AS previous, id, payload FROM events WHERE id > :id ORDER BY id"),
    );
    let mut actual = vec![column(b"previous", MYSQL_TYPE_LONGLONG)];
    actual.extend(columns("scalar"));
    let result = prepare(&scalar, &actual);
    assert_eq!(
        result
            .parameters(&Cursor::Scalar(ScalarValue::Int64(-7)))
            .unwrap(),
        [Value::Int(-7), Value::Int(-7), Value::UInt(2)]
    );
}

/// Scenario: Cursor labels are absent, case-folded duplicates, reordered or differently cased.
/// Guarantees: Resolution is unambiguous and follows labels, never assumed result positions.
#[test]
fn cursor_labels_and_order() {
    let plan = plan("composite", 2, 65536, None);
    let mut cols = columns("composite");
    cols.swap(0, 2);
    cols[2] = cols[2].clone().with_name(b"TS");
    assert!(
        prepare(&plan, &cols)
            .parameters(&plan.query().watermark().initial())
            .is_ok()
    );
    cols.push(cols[2].clone().with_name(b"ts"));
    assert!(MySqlResult::prepare(&plan, &cols, 4).is_err());
    _ = cols.pop();
    cols[2] = cols[2].clone().with_name(b"missing");
    assert!(MySqlResult::prepare(&plan, &cols, 4).is_err());
    assert!(MySqlResult::prepare(&plan, &[], 4).is_err());
}

/// Scenario: Native cursor metadata reports unsigned/nullable integers, wrong types or precision.
/// Guarantees: Both initial validation and restored binds use live signed widths/temporal types.
#[test]
fn rejects_incompatible_cursor_metadata_and_values() {
    for mode in ["scalar", "composite"] {
        let plan = plan(mode, 2, 65536, None);
        let mut cols = columns(mode);
        let index = usize::from(mode == "composite");
        for bad in [
            column(b"id", MYSQL_TYPE_LONGLONG)
                .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::UNSIGNED_FLAG),
            column(b"id", MYSQL_TYPE_LONGLONG).with_flags(ColumnFlags::empty()),
            column(b"id", MYSQL_TYPE_DOUBLE),
            column(b"id", MYSQL_TYPE_YEAR),
        ] {
            cols[index] = bad;
            assert!(MySqlResult::prepare(&plan, &cols, plan.parameters().len()).is_err());
        }
        cols[index] = column(b"id", MYSQL_TYPE_TINY);
        let result = prepare(&plan, &cols);
        let cursor = if mode == "scalar" {
            Cursor::Scalar(ScalarValue::Int64(128))
        } else {
            Cursor::composite(TIME.into(), 128)
        };
        assert!(result.parameters(&cursor).is_err());
        assert!(result.page(&cols, &cursor).is_err());
        let mut raw = config(mode, 2, 65536, None);
        if mode == "scalar" {
            raw["watermark"]["initial"]["value"] = json!(128);
        } else {
            raw["watermark"]["tie_breaker"]["initial"] = json!(128);
        }
        let plan = compile(raw);
        assert!(MySqlResult::prepare(&plan, &cols, plan.parameters().len()).is_err());
    }
    let plan = plan("composite", 2, 65536, None);
    let mut cols = columns("composite");
    for bad in [
        column(b"ts", MYSQL_TYPE_DATE),
        column(b"ts", MYSQL_TYPE_TIME),
        column(b"ts", MYSQL_TYPE_DATETIME).with_decimals(7),
        column(b"ts", MYSQL_TYPE_DATETIME).with_flags(ColumnFlags::empty()),
    ] {
        cols[0] = bad;
        assert!(MySqlResult::prepare(&plan, &cols, 4).is_err());
    }
    cols[0] = column(b"ts", MYSQL_TYPE_TIMESTAMP).with_decimals(3);
    let result = prepare(&plan, &cols);
    for text in [
        "2026-01-01T00:00:00.000001Z",
        "1970-01-01T00:00:00Z",
        "2040-01-01T00:00:00Z",
    ] {
        assert!(
            result
                .parameters(&Cursor::composite(text.into(), 1))
                .is_err()
        );
        let mut raw = config("composite", 2, 65536, None);
        raw["watermark"]["timestamp"]["initial"] = json!(text);
        assert!(MySqlResult::prepare(&compile(raw), &cols, 4).is_err());
    }
    assert!(
        result
            .parameters(&Cursor::composite("2026-01-01T00:00:00.123Z".into(), 1))
            .is_ok()
    );
}

/// Scenario: A caller supplies every shared cursor variant to each supported query mode.
/// Guarantees: Unsupported scalar types and wrong modes never fall back to composite behavior.
#[test]
fn cursor_variants_are_explicit() {
    for mode in ["snapshot", "scalar", "composite"] {
        let plan = plan(mode, 2, 65536, None);
        let cols = columns(mode);
        let result = prepare(&plan, &cols);
        for (kind, cursor) in [
            ("snapshot", Cursor::Snapshot),
            ("scalar", Cursor::Scalar(ScalarValue::Int64(0))),
            ("composite", Cursor::composite(TIME.into(), 0)),
            ("unsupported", Cursor::Scalar(ScalarValue::UInt64(0))),
            (
                "unsupported",
                Cursor::Scalar(ScalarValue::String("secret".into())),
            ),
            (
                "unsupported",
                Cursor::Scalar(ScalarValue::Timestamp(TIME.into())),
            ),
        ] {
            assert_eq!(result.parameters(&cursor).is_ok(), kind == mode);
        }
    }
}

/// Scenario: Execute metadata changes conversion/output fields or only physical-origin hints.
/// Guarantees: Empty results enforce the semantic contract without mistaking origin hints for labels.
#[test]
fn rejects_changed_execution_metadata() {
    let plan = plan("scalar", 2, 65536, None);
    let cols = columns("scalar");
    let initial = plan.query().watermark().initial();
    for changed in [
        cols[0].clone().with_name(b"secret"),
        column(b"id", MYSQL_TYPE_LONG),
        cols[0].clone().with_flags(ColumnFlags::empty()),
        cols[0]
            .clone()
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::UNSIGNED_FLAG),
        cols[0].clone().with_decimals(1),
        cols[0].clone().with_character_set(45),
        cols[0].clone().with_column_length(1),
    ] {
        let actual = [changed, cols[1].clone()];
        assert!(matches!(
            prepare(&plan, &cols).page(&actual, &initial),
            Err(Error::Metadata)
        ));
    }
    let hinted = [
        cols[0].clone().with_table(b"another_table"),
        cols[1].clone(),
    ];
    assert!(prepare(&plan, &cols).page(&hinted, &initial).is_ok());
    assert!(prepare(&plan, &cols).page(&cols[..1], &initial).is_err());
    assert_eq!(prepare(&plan, &cols).into_columns().len(), 2);
}

/// Scenario: MySQL 8.4.13 UNION/GROUP BY execution clears BIGINT flag 128 and UNION string decimals.
/// Guarantees: Exact captured 129->1 and VARCHAR 31->0 transitions preserve complete snapshot rows.
#[test]
fn metadata_compatibility_captured_union_and_grouped_snapshot() {
    for grouped in [false, true] {
        let flags = ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG;
        let mut prepared = vec![
            column(b"id", MYSQL_TYPE_LONGLONG).with_flags(flags),
            column(b"payload", MYSQL_TYPE_VAR_STRING)
                .with_character_set(45)
                .with_flags(
                    flags
                        | if grouped {
                            ColumnFlags::NO_DEFAULT_VALUE_FLAG
                        } else {
                            ColumnFlags::empty()
                        },
                )
                .with_decimals(if grouped { 0 } else { 31 }),
        ];
        let mut actual = vec![
            prepared[0].clone().with_flags(ColumnFlags::NOT_NULL_FLAG),
            prepared[1].clone().with_decimals(0),
        ];
        assert_eq!(
            (prepared[0].flags().bits(), actual[0].flags().bits()),
            (129, 1)
        );
        assert_eq!(
            (prepared[1].decimals(), actual[1].decimals()),
            (if grouped { 0 } else { 31 }, 0)
        );
        let mut values = vec![Some(Value::Int(3)), Some(Value::Bytes(b"data".to_vec()))];
        let sql = if grouped {
            prepared.swap(0, 1);
            actual.swap(0, 1);
            values.swap(0, 1);
            "SELECT payload, COUNT(*) AS id FROM events GROUP BY payload"
        } else {
            "SELECT id, payload FROM events UNION ALL SELECT id, payload FROM archive"
        };
        assert_ne!(prepared, actual);
        let plan = plan("snapshot", 1, 65536, Some(sql));
        let expected = normalize_row(&actual, values.clone(), 65536).unwrap();
        let mut page = prepare(&plan, &prepared)
            .page(&actual, &Cursor::Snapshot)
            .unwrap();
        assert!(page.push(values).unwrap().is_continue());
        let page = page.finish(MySqlResultEnd::Eof).unwrap();
        assert_eq!(
            page.rows,
            [CursorRow {
                row: expected,
                cursor: Cursor::Snapshot
            }]
        );
        assert_eq!(page.columns, normalize_columns(&actual, 65536).unwrap().0);
    }
}

/// Scenario: Supported string families report informational flag/decimals variation at either charset.
/// Guarantees: Text versus bytes and ENUM/SET labels still follow unchanged C1 metadata semantics.
#[test]
fn metadata_compatibility_string_families_preserve_conversion() {
    let plan = plan("snapshot", 1, 65536, None);
    for ty in [
        MYSQL_TYPE_STRING,
        MYSQL_TYPE_VAR_STRING,
        MYSQL_TYPE_VARCHAR,
        MYSQL_TYPE_ENUM,
        MYSQL_TYPE_SET,
        MYSQL_TYPE_TINY_BLOB,
        MYSQL_TYPE_MEDIUM_BLOB,
        MYSQL_TYPE_LONG_BLOB,
        MYSQL_TYPE_BLOB,
    ] {
        for charset in [45, 63] {
            let prepared = [column(b"payload", ty)
                .with_character_set(charset)
                .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG)
                .with_decimals(31)];
            let actual = [prepared[0]
                .clone()
                .with_flags(ColumnFlags::NOT_NULL_FLAG)
                .with_decimals(0)];
            for (before, after) in [(&prepared, &actual), (&actual, &prepared)] {
                let values = vec![Some(Value::Bytes(b"data".to_vec()))];
                let expected = normalize_row(after, values.clone(), 65536).unwrap();
                let mut page = prepare(&plan, before)
                    .page(after, &Cursor::Snapshot)
                    .unwrap();
                assert!(page.push(values).unwrap().is_continue());
                let page = page.finish(MySqlResultEnd::Eof).unwrap();
                assert_eq!(page.rows[0].row, expected);
                assert_eq!(page.columns, normalize_columns(after, 65536).unwrap().0);
            }
            assert_eq!(prepared[0].decimals(), 31);
            assert_eq!(actual[0].decimals(), 0);
        }
    }
}

/// Scenario: String metadata hints vary alongside flags, width, encoding or output labels.
/// Guarantees: Ignored hints cannot hide any change to the compared conversion/output contract.
#[test]
fn metadata_compatibility_rejects_combined_unsafe_changes() {
    let plan = plan("snapshot", 1, 65536, None);
    let prepared = [column(b"payload", MYSQL_TYPE_VARCHAR)
        .with_character_set(45)
        .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG)
        .with_decimals(31)];
    let actual = prepared[0]
        .clone()
        .with_flags(ColumnFlags::NOT_NULL_FLAG)
        .with_decimals(0);
    for changed in [
        actual.clone().with_name(b"changed"),
        actual.clone().with_character_set(63),
        actual.clone().with_column_length(4095),
        actual.clone().with_flags(ColumnFlags::empty()),
        actual
            .clone()
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::UNSIGNED_FLAG),
        actual
            .clone()
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::ENUM_FLAG),
        actual
            .clone()
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::SET_FLAG),
        actual
            .clone()
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::PRI_KEY_FLAG),
        column(b"payload", MYSQL_TYPE_VAR_STRING).with_character_set(45),
    ] {
        assert!(matches!(
            prepare(&plan, &prepared).page(&[changed], &Cursor::Snapshot),
            Err(Error::Metadata)
        ));
    }
    for hinted in [
        actual.clone().with_schema(b"changed"),
        actual.clone().with_table(b"changed"),
        actual.clone().with_org_table(b"changed"),
        actual.clone().with_org_name(b"changed"),
    ] {
        assert!(
            prepare(&plan, &prepared)
                .page(&[hinted], &Cursor::Snapshot)
                .is_ok()
        );
    }
}

/// Scenario: Non-string scale/precision or native widths change while BINARY_FLAG clears.
/// Guarantees: Numeric, BIT, JSON and temporal metadata do not inherit the string-only exception.
#[test]
fn metadata_compatibility_preserves_nonstring_precision_and_width() {
    let plan = plan("snapshot", 1, 65536, None);
    for ty in [
        MYSQL_TYPE_LONGLONG,
        MYSQL_TYPE_DECIMAL,
        MYSQL_TYPE_NEWDECIMAL,
        MYSQL_TYPE_BIT,
        MYSQL_TYPE_FLOAT,
        MYSQL_TYPE_DOUBLE,
        MYSQL_TYPE_JSON,
        MYSQL_TYPE_DATE,
        MYSQL_TYPE_TIME,
        MYSQL_TYPE_DATETIME,
        MYSQL_TYPE_TIMESTAMP,
    ] {
        let prepared = [column(b"payload", ty)
            .with_column_length(8)
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG)];
        let actual = prepared[0].clone().with_flags(ColumnFlags::NOT_NULL_FLAG);
        assert!(
            prepare(&plan, &prepared)
                .page(std::slice::from_ref(&actual), &Cursor::Snapshot)
                .is_ok()
        );
        for changed in [
            actual.clone().with_decimals(1),
            actual.with_column_length(9),
        ] {
            assert!(matches!(
                prepare(&plan, &prepared).page(&[changed], &Cursor::Snapshot),
                Err(Error::Metadata)
            ));
        }
    }
}

/// Scenario: MySQL 8.4.13 GROUP BY adds the internal 0x8000 flag to a nullable VARCHAR result.
/// Guarantees: Flags 128->32896 preserve text/NULL rows without masking nullability or sign changes.
#[test]
fn metadata_compatibility_group_flag_preserves_typed_rows() {
    let plan = plan(
        "snapshot",
        2,
        65536,
        Some("SELECT label, COUNT(*) AS total FROM snapshot_rows GROUP BY label"),
    );
    let prepared = [
        column(b"label", MYSQL_TYPE_VAR_STRING)
            .with_schema(b"fixture")
            .with_table(b"snapshot_rows")
            .with_org_table(b"snapshot_rows")
            .with_org_name(b"label")
            .with_character_set(255)
            .with_column_length(128)
            .with_flags(ColumnFlags::BINARY_FLAG),
        column(b"total", MYSQL_TYPE_LONGLONG)
            .with_column_length(21)
            .with_flags(ColumnFlags::NOT_NULL_FLAG | ColumnFlags::BINARY_FLAG),
    ];
    let actual = [
        prepared[0]
            .clone()
            .with_flags(ColumnFlags::BINARY_FLAG | ColumnFlags::NUM_FLAG),
        prepared[1].clone().with_flags(ColumnFlags::NOT_NULL_FLAG),
    ];
    assert_eq!(
        (prepared[0].flags().bits(), actual[0].flags().bits()),
        (128, 32896)
    );
    let mut page = prepare(&plan, &prepared)
        .page(&actual, &Cursor::Snapshot)
        .unwrap();
    for label in [Value::Bytes(b"text".to_vec()), Value::NULL] {
        assert!(
            page.push(vec![Some(label), Some(Value::Int(3))])
                .unwrap()
                .is_continue()
        );
    }
    let page = page.finish(MySqlResultEnd::Eof).unwrap();
    assert_eq!(
        page.rows[0].row.values,
        [CellValue::String("text".into()), CellValue::Int64(3)]
    );
    assert_eq!(
        page.rows[1].row.values,
        [CellValue::Null, CellValue::Int64(3)]
    );
    for bit in 0..16 {
        let bits = 1_u16 << bit;
        if matches!(bits, 128 | 32768) {
            continue;
        }
        let mut changed = actual.clone();
        changed[0] = actual[0]
            .clone()
            .with_flags(actual[0].flags() | ColumnFlags::from_bits_retain(bits));
        assert!(matches!(
            prepare(&plan, &prepared).page(&changed, &Cursor::Snapshot),
            Err(Error::Metadata)
        ));
    }
}

/// Scenario: MySQL UNION execution fills omitted org_name hints while preserving labels and types.
/// Guarantees: The captured empty->label hints, 31->0 decimals and 128->0 flags retain all six rows.
#[test]
fn metadata_compatibility_union_origin_hints_preserve_complete_snapshot() {
    let plan = plan(
        "snapshot",
        6,
        65536,
        Some(
            "SELECT label, value FROM snapshot_rows UNION ALL SELECT label, value FROM snapshot_rows",
        ),
    );
    let prepared = [
        column(b"label", MYSQL_TYPE_VAR_STRING)
            .with_character_set(255)
            .with_column_length(128)
            .with_flags(ColumnFlags::BINARY_FLAG)
            .with_decimals(31),
        column(b"value", MYSQL_TYPE_LONG)
            .with_column_length(11)
            .with_flags(ColumnFlags::BINARY_FLAG),
    ];
    let actual = [
        prepared[0].clone().with_org_name(b"label").with_decimals(0),
        prepared[1]
            .clone()
            .with_org_name(b"value")
            .with_flags(ColumnFlags::empty()),
    ];
    for (before, after) in prepared.iter().zip(&actual) {
        assert!(before.org_name_ref().is_empty());
        assert_eq!(after.org_name_ref(), after.name_ref());
    }
    let mut page = prepare(&plan, &prepared)
        .page(&actual, &Cursor::Snapshot)
        .unwrap();
    for value in 0..6 {
        assert!(
            page.push(vec![
                Some(Value::Bytes(b"same".to_vec())),
                Some(Value::Int(value % 3))
            ])
            .unwrap()
            .is_continue()
        );
    }
    let page = page.finish(MySqlResultEnd::Eof).unwrap();
    assert_eq!(page.rows.len(), 6);
    assert!(page.rows.iter().all(|row| row.cursor == Cursor::Snapshot));
    assert_eq!(page.columns, normalize_columns(&actual, 65536).unwrap().0);
}

/// Scenario: Aliased cursor projections have missing or differing physical-origin hints.
/// Guarantees: Cursor binding/resolution uses the stable output label, never org_name or table hints.
#[test]
fn metadata_compatibility_origin_hints_do_not_define_cursor_labels() {
    let plan = plan(
        "scalar",
        1,
        65536,
        Some(
            "SELECT id, payload FROM (SELECT source_id AS id, payload FROM events) AS source \
         WHERE id > :id ORDER BY id",
        ),
    );
    let mut prepared = columns("scalar");
    prepared[0] = prepared[0]
        .clone()
        .with_org_name(b"source_id")
        .with_schema(b"fixture")
        .with_table(b"source")
        .with_org_table(b"events");
    let initial = plan.query().watermark().initial();
    for origin in [b"".as_slice(), b"source_id", b"different_source_name"] {
        let actual = [
            prepared[0]
                .clone()
                .with_org_name(origin)
                .with_schema(b"")
                .with_table(b"derived_alias")
                .with_org_table(b""),
            prepared[1].clone(),
        ];
        let result = prepare(&plan, &prepared);
        assert_eq!(
            result.parameters(&initial).unwrap(),
            [Value::Int(0), Value::UInt(2)]
        );
        let mut page = result.page(&actual, &initial).unwrap();
        assert!(page.push(row("scalar", 1, 0, 1)).unwrap().is_continue());
        let page = page.finish(MySqlResultEnd::Eof).unwrap();
        assert_eq!(page.columns[0].name, "id");
        assert_eq!(page.rows[0].cursor, Cursor::Scalar(ScalarValue::Int64(1)));
        let renamed = [actual[0].clone().with_name(b"source_id"), actual[1].clone()];
        assert!(matches!(
            prepare(&plan, &prepared).page(&renamed, &initial),
            Err(Error::Metadata)
        ));
    }
}

/// Scenario: Rows tie on timestamps, advance timestamps with smaller IDs, or precede the input.
/// Guarantees: Scalar order and chronological composite lexicographic order are both enforced.
#[test]
fn strict_cursor_order_and_composite_ties() {
    for mode in ["scalar", "composite"] {
        let plan = plan(mode, 4, 65536, None);
        let cols = columns(mode);
        let initial = plan.query().watermark().initial();
        let mut page = builder(&plan, &cols, &initial);
        assert_eq!(page.push(row(mode, 0, 0, 1)), Err(Error::Order));
        assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
        let mut page = builder(&plan, &cols, &initial);
        for (id, second) in [
            (1, 0),
            (2, 0),
            (if mode == "composite" { -1 } else { 3 }, 1),
        ] {
            assert!(page.push(row(mode, id, second, 1)).unwrap().is_continue());
        }
        let result = page.finish(MySqlResultEnd::Eof).unwrap();
        assert_eq!(result.rows.len(), 3);
        if mode == "composite" {
            assert_eq!(
                result.rows[0].cursor,
                Cursor::composite("2026-01-01T00:00:00.000000Z".into(), 1)
            );
        }
    }
}

/// Scenario: The next row duplicates or precedes the last admitted key at either boundary.
/// Guarantees: Row/byte overflow cannot hide invalid scalar or composite boundary ordering.
#[test]
fn boundaries_require_strict_probes() {
    for mode in ["scalar", "composite"] {
        for byte_boundary in [false, true] {
            let bytes = if byte_boundary {
                one_row_bytes(mode, 1)
            } else {
                65536
            };
            let plan = plan(mode, if byte_boundary { 10 } else { 1 }, bytes, None);
            let cols = columns(mode);
            let initial = plan.query().watermark().initial();
            for next_id in [0, 1, 2] {
                let mut page = builder(&plan, &cols, &initial);
                assert!(page.push(row(mode, 1, 0, 1)).unwrap().is_continue());
                let next = page.push(row(mode, next_id, 0, 4096));
                if next_id <= 1 {
                    assert_eq!(next, Err(Error::Order));
                    assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
                } else {
                    assert!(next.unwrap().is_break());
                    let page = page.finish(MySqlResultEnd::Stopped).unwrap();
                    assert_eq!(page.rows.len(), 1);
                    assert!(page_bytes(&page) <= bytes);
                    assert_eq!(
                        page.rows[0].row.values[usize::from(mode == "composite")],
                        CellValue::Int64(1)
                    );
                }
            }
        }
    }
}

/// Scenario: A quota stops the stream without a probe, or a valid boundary is followed by misuse.
/// Guarantees: EOF cannot be inferred from the row count and errors permanently poison a page.
#[test]
fn finish_requires_eof_or_consumed_probe() {
    let plan = plan("scalar", 1, 65536, None);
    let cols = columns("scalar");
    let initial = plan.query().watermark().initial();
    let mut page = builder(&plan, &cols, &initial);
    assert!(page.push(row("scalar", 1, 0, 1)).unwrap().is_continue());
    assert_eq!(page.finish(MySqlResultEnd::Stopped), Err(Error::Incomplete));
    let mut page = builder(&plan, &cols, &initial);
    assert!(page.push(row("scalar", 1, 0, 1)).unwrap().is_continue());
    assert!(page.push(row("scalar", 2, 0, 1)).unwrap().is_break());
    assert_eq!(page.push(row("scalar", 3, 0, 1)), Err(Error::Incomplete));
    assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
}

/// Scenario: A required probe has NULL/taken/mistyped/out-of-range cursor cells or missing columns.
/// Guarantees: Cursor validation failures discard the whole page, even after a filled prefix.
#[test]
fn invalid_probe_cannot_publish_prefix() {
    for mode in ["scalar", "composite"] {
        let plan = plan(mode, 1, 65536, None);
        let mut cols = columns(mode);
        let index = usize::from(mode == "composite");
        cols[index] = column(b"id", MYSQL_TYPE_TINY);
        let initial = plan.query().watermark().initial();
        for bad in [
            None,
            Some(Value::NULL),
            Some(Value::UInt(2)),
            Some(Value::Int(128)),
            Some(Value::Bytes(vec![b's'; 4096])),
        ] {
            let mut page = builder(&plan, &cols, &initial);
            assert!(page.push(row(mode, 1, 0, 1)).unwrap().is_continue());
            let mut values = row(mode, 2, 0, 1);
            values[index] = bad;
            assert!(page.push(values).is_err());
            assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
        }
        let mut page = builder(&plan, &cols, &initial);
        assert!(page.push(Vec::new()).is_err());
        assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
        if mode == "composite" {
            for value in [
                Value::NULL,
                Value::Int(1),
                Value::Date(2026, 1, 0, 0, 0, 1, 0),
            ] {
                let mut page = builder(&plan, &cols, &initial);
                assert!(page.push(row(mode, 1, 0, 1)).unwrap().is_continue());
                let mut values = row(mode, 2, 0, 1);
                values[0] = Some(value);
                assert!(page.push(values).is_err());
                assert_eq!(page.finish(MySqlResultEnd::Stopped), Err(Error::Incomplete));
            }
        }
    }
}

/// Scenario: Every mode admits a row exactly at its retained-capacity charge, then one byte below.
/// Guarantees: Page/column/row headers are charged once, and separate timestamp copies are charged.
#[test]
fn exact_normalized_thresholds() {
    for mode in ["snapshot", "scalar", "composite"] {
        let cols = columns(mode);
        let exact = one_row_bytes(mode, 128);
        for budget in [exact - 1, exact] {
            let plan = plan(mode, 1, budget, None);
            let initial = plan.query().watermark().initial();
            let mut page = builder(&plan, &cols, &initial);
            let result = page.push(row(mode, 1, 0, 128));
            if budget == exact {
                assert!(result.unwrap().is_continue());
                assert_eq!(
                    page_bytes(&page.finish(MySqlResultEnd::Eof).unwrap()),
                    exact
                );
            } else {
                assert!(result.is_err());
                assert_eq!(page.finish(MySqlResultEnd::Eof), Err(Error::Incomplete));
            }
        }
    }
}

/// Scenario: A one-byte cell retains a larger native buffer moved into normalized storage.
/// Guarantees: Admission charges capacity, not length, without cloning the payload.
#[test]
fn retained_cell_capacity_is_not_length() {
    let mut bytes = Vec::with_capacity(1024);
    bytes.push(b'x');
    let pointer = bytes.as_ptr();
    let capacity = bytes.capacity();
    let plan = plan("snapshot", 1, one_row_bytes("snapshot", capacity), None);
    let cols = columns("snapshot");
    let mut page = builder(&plan, &cols, &Cursor::Snapshot);
    assert!(
        page.push(vec![Some(Value::Bytes(bytes))])
            .unwrap()
            .is_continue()
    );
    let page = page.finish(MySqlResultEnd::Eof).unwrap();
    let CellValue::Bytes(value) = &page.rows[0].row.values[0] else {
        panic!("bytes")
    };
    assert_eq!(value.as_ptr(), pointer);
    assert_eq!(value.capacity(), capacity);
    assert_eq!(page_bytes(&page), plan.query().max_normalized_bytes());
}

/// Scenario: Geometric spare slots would exclude a wide next row that fits after reclamation.
/// Guarantees: Actual retained slots are bounded, reclaimed when useful, and never exceed max_rows.
#[test]
fn spare_slots_do_not_veto_a_fitting_row() {
    let cols = columns("scalar");
    let generous = plan("scalar", 10, 65536, None);
    let shape = prepare(&generous, &cols);
    let first = normalize_row(&cols, row("scalar", 1, 0, 1), 65536).unwrap();
    let second = normalize_row(&cols, row("scalar", 2, 0, 1024), 65536).unwrap();
    let budget = shape.metadata_bytes + first.normalized_size() + second.normalized_size()
        - 2 * size_of::<Row>() as u64
        + 2 * size_of::<CursorRow>() as u64;
    let plan = plan("scalar", 10, budget, None);
    let initial = plan.query().watermark().initial();
    let mut page = builder(&plan, &cols, &initial);
    assert!(page.push(row("scalar", 1, 0, 1)).unwrap().is_continue());
    assert!(page.page.rows.capacity() > 2);
    assert!(page.push(row("scalar", 2, 0, 1024)).unwrap().is_continue());
    assert_eq!(page.page.rows.capacity(), 2);
    assert_eq!(
        page_bytes(&page.finish(MySqlResultEnd::Eof).unwrap()),
        budget
    );
}

/// Scenario: Structural arithmetic or metadata/parameter storage cannot fit the configured bound.
/// Guarantees: Checked arithmetic and fallible container admission fail before oversized allocation.
#[test]
fn arithmetic_metadata_and_parameter_limits() {
    assert_eq!(array_bytes::<CursorRow>(usize::MAX), Err(Error::Limit));
    assert_eq!(
        array_bytes::<CellValue>(isize::MAX as usize),
        Err(Error::Limit)
    );
    assert_eq!(add(u64::MAX, 1), Err(Error::Limit));
    assert_eq!(admit(2, 1), Err(Error::Limit));
    let cols = columns("snapshot");
    let plan = plan("snapshot", 1, 1, None);
    assert!(MySqlResult::prepare(&plan, &cols, 1).is_err());
    let sql = format!(
        "SELECT id, payload, CONCAT({}) AS previous FROM events WHERE id > :id ORDER BY id",
        vec![":id"; 19].join(", ")
    );
    let cols = columns("scalar");
    let exact = (size_of::<Vec<Value>>() + 21 * size_of::<Value>()) as u64;
    for budget in [exact - 1, exact] {
        let plan = self::plan("scalar", 1, budget, Some(&sql));
        let values = prepare(&plan, &cols).parameters(&Cursor::Scalar(ScalarValue::Int64(0)));
        assert_eq!(values.is_ok(), budget == exact);
        if let Ok(values) = values {
            assert_eq!(values.len(), 21);
            assert_eq!(values.capacity(), 21);
            assert_eq!(values.last(), Some(&Value::UInt(2)));
        }
    }
}

/// Scenario: Invalid labels, native data and cursor values contain recognizable secrets.
/// Guarantees: Neither Display nor Debug diagnostics retain source text or native values.
#[test]
fn errors_are_data_free() {
    let plan = plan("scalar", 1, 65536, None);
    let cols = [column(b"secret_column_name", MYSQL_TYPE_LONGLONG)];
    let error = MySqlResult::prepare(&plan, &cols, 2).err().unwrap();
    for error in [
        error,
        Error::Cursor,
        Error::Order,
        Error::Parameters,
        Error::Limit,
        Error::Incomplete,
        Error::Value(MySqlValueError::Value),
    ] {
        let text = format!("{error} {error:?}");
        for secret in ["secret_column_name", "mysql.example.test", "SELECT", TIME] {
            assert!(!text.contains(secret));
        }
    }
}
