// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{MySqlConfigError, MySqlParameter as P, MySqlQueryPlan, MySqlReceiverConfig};
use otel_arrow_dfe_scraper::database::{ColumnMetadata, CompiledWatermark, ScalarValue};
use serde_json::{Value, json};

const SCALAR: &str = "SELECT id, payload FROM events WHERE id > :last_id ORDER BY id";
const COMPOSITE: &str = "SELECT ts, id, payload FROM events \
    WHERE ts > :last_ts OR (ts = :last_ts AND id > :last_id) ORDER BY ts, id";

fn config(sql: &str, mode: &str) -> Value {
    let watermark = match mode {
        "snapshot" => json!({"mode": "snapshot"}),
        "scalar" => json!({
            "mode": "scalar", "column": "id", "bind": "last_id",
            "initial": {"type": "int64", "value": -7654321}
        }),
        "composite" => json!({
            "mode": "composite",
            "timestamp": {"column": "ts", "bind": "last_ts",
                "initial": "2026-01-02T03:04:05.123456Z", "timezone": "UTC"},
            "tie_breaker": {"column": "id", "bind": "last_id", "initial": -7654321}
        }),
        _ => panic!("unexpected fixture mode"),
    };
    json!({
        "source_id": "query-source",
        "connection": {"host": "mysql.example.test", "database": "events"},
        "query": {"statement": sql, "max_rows_per_poll": 100, "max_batch_bytes": "1MiB"},
        "watermark": watermark,
        "checkpoint": {"directory": "state/mysql", "on_nack": "rewind",
            "nack_backoff": "1s", "max_consecutive_failures": 5}
    })
}

fn prepare(raw: Value) -> Result<MySqlQueryPlan, MySqlConfigError> {
    let config: MySqlReceiverConfig = serde_json::from_value(raw).expect("valid config shape");
    MySqlQueryPlan::prepare(&config)
}

/// Scenario: Snapshot, scalar and composite plans use shared compilation with MySQL placeholders.
/// Guarantees: Only incremental queries bind a page limit and repeated timestamp roles stay ordered.
#[test]
fn shared_plans_preserve_typed_binding_order() {
    for (sql, mode, roles) in [
        ("SELECT payload FROM events", "snapshot", vec![]),
        (SCALAR, "scalar", vec![P::ScalarInt64, P::PageLimit]),
        (
            COMPOSITE,
            "composite",
            vec![P::Timestamp, P::Timestamp, P::TieBreaker, P::PageLimit],
        ),
    ] {
        let plan = prepare(config(sql, mode)).expect(mode);
        assert_eq!(plan.parameters(), roles);
        let expected = sql.replace(":last_ts", "?").replace(":last_id", "?");
        assert_eq!(
            plan.driver_sql(),
            if mode == "snapshot" {
                expected
            } else {
                format!("{expected}\nLIMIT ?")
            }
        );
        assert_eq!(plan.page_limit(), 101);
        match plan.query().watermark() {
            CompiledWatermark::Snapshot => {
                assert!(plan.query().output().validation_columns.is_empty());
            }
            CompiledWatermark::Scalar(cursor) => {
                assert_eq!(cursor.initial, ScalarValue::Int64(-7654321));
                assert_eq!(plan.query().output().validation_columns, ["id"]);
            }
            CompiledWatermark::Composite(_) => {
                assert_eq!(
                    plan.query().output().timestamp_column.as_deref(),
                    Some("ts")
                );
                assert_eq!(plan.query().output().validation_columns, ["id"]);
            }
        }
    }
}

/// Scenario: Cursor parameters also occur in projections and additional filters.
/// Guarantees: Shared-policy uses are accepted and every native occurrence has its correct typed role.
#[test]
fn shared_cursor_uses_are_not_subject_to_a_second_proof() {
    let sql = "SELECT id, :last_id AS previous FROM events \
        WHERE id > :last_id AND id > :last_id+1 ORDER BY id";
    let plan = prepare(config(sql, "scalar")).unwrap();
    assert_eq!(
        plan.parameters(),
        [P::ScalarInt64, P::ScalarInt64, P::ScalarInt64, P::PageLimit]
    );
    assert_eq!(
        plan.driver_sql(),
        format!("{}\nLIMIT ?", sql.replace(":last_id", "?"))
    );
    let sql = format!("SELECT :last_id AS previous, {}", &COMPOSITE[7..]);
    let plan = prepare(config(&sql, "composite")).unwrap();
    assert_eq!(
        plan.parameters(),
        [
            P::TieBreaker,
            P::Timestamp,
            P::Timestamp,
            P::TieBreaker,
            P::PageLimit
        ]
    );
}

/// Scenario: Incremental queries use shapes rejected by the existing shared compiler.
/// Guarantees: MySQL no longer accepts set arms, HAVING-only guards, wildcards or extra ordering keys.
#[test]
fn query_shapes_match_the_other_engines() {
    for sql in [
        "SELECT id FROM events WHERE id>:last_id UNION ALL SELECT id FROM archive WHERE id>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id INTERSECT SELECT id FROM archive ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id EXCEPT SELECT id FROM archive ORDER BY id",
        "SELECT id, COUNT(*) FROM events GROUP BY id HAVING id>:last_id ORDER BY id",
        "SELECT * FROM events WHERE id>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id ORDER BY 1",
        "SELECT id,payload FROM events WHERE id>:last_id ORDER BY id,payload DESC",
        "SELECT id FROM events WHERE id>:last_id ORDER BY id LIMIT 2",
    ] {
        assert!(prepare(config(sql, "scalar")).is_err(), "{sql}");
    }
    for sql in [
        SCALAR,
        "WITH e AS (SELECT id FROM events) SELECT id FROM e WHERE id>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id AND kind=1 ORDER BY id",
    ] {
        assert!(prepare(config(sql, "scalar")).is_ok(), "{sql}");
    }
}

/// Scenario: Snapshots author their own limits and offsets without cursor parameters.
/// Guarantees: Their SQL is preserved and no hidden LIMIT parameter changes snapshot semantics.
#[test]
fn snapshots_follow_the_shared_contract() {
    for sql in [
        "SELECT payload FROM events",
        "SELECT payload FROM events LIMIT 3 OFFSET 1",
        "SELECT payload FROM events LIMIT 1,3",
        "SELECT id FROM events UNION ALL SELECT id FROM archive",
        "SELECT id,COUNT(*) OVER () FROM events INTERSECT SELECT id,3 FROM archive",
    ] {
        let plan = prepare(config(sql, "snapshot")).unwrap();
        assert_eq!(plan.driver_sql(), sql);
        assert!(plan.parameters().is_empty());
    }
    assert!(prepare(config("SELECT :last_id", "snapshot")).is_err());
}

/// Scenario: Actual prepared-result metadata is empty, duplicated, or missing a cursor column.
/// Guarantees: The shared metadata check runs before result admission and accepts valid columns.
#[test]
fn validates_actual_columns_through_source_query() {
    let plan = prepare(config(SCALAR, "scalar")).unwrap();
    let column = |name: &str| ColumnMetadata {
        name: name.into(),
        source_type: "BIGINT".into(),
        nullable: false,
    };
    assert!(plan.validate_columns(&[]).is_err());
    assert!(plan.validate_columns(&[column("payload")]).is_err());
    assert!(
        plan.validate_columns(&[column("id"), column("ID")])
            .is_err()
    );
    assert!(
        plan.validate_columns(&[column("id"), column("payload")])
            .is_ok()
    );
}

/// Scenario: MySQL operator spellings differ from generic parser precedence.
/// Guarantees: Guard bypasses fail while guarded filters retain their original executable SQL.
#[test]
fn native_boolean_precedence_is_preserved() {
    for filter in [
        "id>:last_id AND kind=1 || 1",
        "id>:last_id AND kind=1 XOR 1",
        "id>:last_id && kind=1 OR 1",
    ] {
        let sql = format!("SELECT id FROM events WHERE {filter} ORDER BY id");
        assert!(prepare(config(&sql, "scalar")).is_err(), "{sql}");
    }
    for filter in [
        "id>:last_id && kind=1",
        "(kind=1 || kind=2) AND id>:last_id",
        "(kind=1 XOR kind=2) AND id>:last_id",
    ] {
        let sql = format!("SELECT id FROM events WHERE {filter} ORDER BY id");
        let plan = prepare(config(&sql, "scalar")).expect(&sql);
        assert_eq!(
            plan.driver_sql(),
            format!("{}\nLIMIT ?", sql.replace(":last_id", "?"))
        );
    }
}

/// Scenario: SQL contains UTF-8, escaped literals, native lexemes and parameter lookalikes.
/// Guarantees: Span editing changes only genuine binds and terminators, not source values or comments.
#[test]
fn original_native_sql_survives_binding() {
    let sql = r#"SELECT id, 'caf\u{e9} can\'t :last_id ?' AS text, 0x123, COUNT(*)
FROM `odd``table` WHERE id>:last_id ORDER BY id; -- :other"#;
    let plan = prepare(config(sql, "scalar")).unwrap();
    assert_eq!(
        plan.driver_sql(),
        format!(
            "{}\nLIMIT ?",
            sql.replace("id>:last_id", "id>?")
                .replace("id; --", "id --")
        )
    );
    let sql = "SELECT id, '\u{e9}' AS text FROM events WHERE id>:last_id ORDER BY id # :other";
    let plan = prepare(config(sql, "scalar")).unwrap();
    assert_eq!(
        plan.driver_sql(),
        format!("{}\nLIMIT ?", sql.replace("id>:last_id", "id>?"))
    );
}

/// Scenario: Queries contain writes, locking, executable comments, side effects or foreign binds.
/// Guarantees: Shared validation retains the MySQL-specific read-only and parameter boundaries.
#[test]
fn rejects_native_side_effects_and_invalid_binds() {
    for sql in [
        "DELETE FROM events",
        "SELECT 1; SELECT 2",
        "SELECT * FROM events FOR UPDATE",
        "SELECT 1 INTO OUTFILE '/tmp/out'",
        "SELECT @x:=1",
        "SELECT SLEEP(1)",
        "SELECT GET_LOCK('x',1)",
        "SELECT LAST_INSERT_ID(1)",
        "SELECT /*!80000 SQL_NO_CACHE */ 1",
        "SELECT /*+ SET_VAR(sql_mode='ANSI_QUOTES') */ 1",
    ] {
        assert!(prepare(config(sql, "snapshot")).is_err(), "{sql}");
    }
    for bind in [":unknown", ":LAST_ID", "?", ": last_id", ":/*x*/last_id"] {
        assert!(
            prepare(config(&SCALAR.replace(":last_id", bind), "scalar")).is_err(),
            "{bind}"
        );
    }
    assert!(
        prepare(config(
            "SELECT LAST_INSERT_ID(), @@version, @session_value",
            "snapshot"
        ))
        .is_ok()
    );
}

/// Scenario: Cursor-dependent nested pagination differs from a fixed bounded source.
/// Guarantees: MySQL uses the existing shared dependency check rather than its removed completeness proof.
#[test]
fn nested_pagination_uses_the_shared_check() {
    let safe = "SELECT id FROM (SELECT id FROM events LIMIT 5) e WHERE id>:last_id ORDER BY id";
    assert!(prepare(config(safe, "scalar")).is_ok());
    let unsafe_sql = "WITH e AS (SELECT id FROM events WHERE id>:last_id LIMIT 5) \
        SELECT id FROM e WHERE id>:last_id ORDER BY id";
    assert!(prepare(config(unsafe_sql, "scalar")).is_err());
}

/// Scenario: Source identity changes independently of operational budgets or secret-like SQL text.
/// Guarantees: Fingerprints track authored semantics and diagnostics never include configured values.
#[test]
fn fingerprint_and_diagnostics_are_redacted() {
    let raw = config(SCALAR, "scalar");
    let plan = prepare(raw.clone()).unwrap();
    let mut tuning = raw.clone();
    tuning["query"]["max_rows_per_poll"] = json!(2);
    assert_eq!(
        plan.config_fingerprint(),
        prepare(tuning).unwrap().config_fingerprint()
    );
    let mut identity = raw;
    identity["source_id"] = json!("another-source");
    assert_ne!(
        plan.config_fingerprint(),
        prepare(identity).unwrap().config_fingerprint()
    );
    assert_eq!(format!("{plan:?}"), "MySqlQueryPlan(<redacted>)");
    let error = prepare(config(
        "SELECT SECRET_SQL FROM events WHERE id>:unknown",
        "scalar",
    ))
    .unwrap_err();
    assert!(!format!("{error:?} {error}").contains("SECRET_SQL"));
    let deep = format!("SELECT {}1{}", "(".repeat(200), ")".repeat(200));
    assert!(prepare(config(&deep, "snapshot")).is_err());
}
