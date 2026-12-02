// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{MySqlConfigError, MySqlParameter as P, MySqlQueryPlan, MySqlReceiverConfig};
use otel_arrow_dfe_scraper::database::{CompiledWatermark, MAX_QUERY_BYTES, ScalarValue};
use serde_json::{Value, json};
use sqlparser::{
    ast::{
        BinaryOperator as Op, Expr, LimitClause, SetExpr, SetOperator, Statement, TableFactor,
        UnaryOperator, Value as SqlValue,
    },
    dialect::MySqlDialect,
    parser::Parser,
    tokenizer::{Token, Tokenizer},
};

const SNAPSHOT: &str = "SELECT id, payload FROM events";
const SCALAR: &str = "SELECT id, payload FROM events WHERE id > :last_id ORDER BY id";
const COMPOSITE: &str = "SELECT ts, id, payload FROM events \
    WHERE ts > :last_ts OR (ts = :last_ts AND id > :last_id) ORDER BY ts, id";

fn config(sql: &str) -> Value {
    json!({
        "source_id": "query-source",
        "connection": {"host": "mysql.example.test", "database": "events"},
        "query": {"statement": sql, "max_rows_per_poll": 100, "max_batch_bytes": "1MiB"},
        "watermark": {"mode": "snapshot"},
        "checkpoint": {"directory": "state/mysql", "on_nack": "rewind",
            "nack_backoff": "1s", "max_consecutive_failures": 5}
    })
}

fn config_with_mode(sql: &str, mode: &str) -> Value {
    let mut raw = config(sql);
    raw["watermark"] = match mode {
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
        _ => panic!("unexpected fixture mode: {mode}"),
    };
    raw
}

fn prepare(raw: Value) -> Result<MySqlQueryPlan, MySqlConfigError> {
    let config: MySqlReceiverConfig = serde_json::from_value(raw).expect("valid config shape");
    MySqlQueryPlan::prepare(&config)
}

fn preflight(raw: Value) -> Result<MySqlQueryPlan, MySqlConfigError> {
    let config: MySqlReceiverConfig = serde_json::from_value(raw).expect("valid config shape");
    MySqlQueryPlan::preflight(&config)
}

// A finite reference model for the regression queries below, not a MySQL emulator.
// Rows are (timestamp, id, nullable kind/flag); predicates retain SQL NULL truth.
type ModelRow = (i64, i64, Option<i64>);

fn model_config(sql: &str, mode: &str) -> Value {
    let mut raw = config_with_mode(sql, mode);
    raw["query"]["max_rows_per_poll"] = json!(2);
    if mode == "scalar" {
        raw["watermark"]["initial"]["value"] = json!(0);
    } else {
        raw["watermark"]["timestamp"]["initial"] = json!("1970-01-01T00:00:00Z");
        raw["watermark"]["tie_breaker"]["initial"] = json!(0);
    }
    raw
}

fn model_value(expr: &Expr, row: ModelRow, cursor: (i64, i64)) -> Option<Vec<i64>> {
    match expr {
        Expr::Nested(expr) => model_value(expr, row, cursor),
        Expr::Identifier(id) => Some(vec![match id.value.as_str() {
            "ts" => row.0,
            "id" => row.1,
            "kind" | "flag" => row.2?,
            _ => panic!("unexpected model column"),
        }]),
        Expr::Value(value) => Some(vec![match &value.value {
            SqlValue::Number(value, false) => value.parse().expect("model integer"),
            SqlValue::Placeholder(bind) => match bind.as_str() {
                ":last_ts" => cursor.0,
                ":last_id" => cursor.1,
                _ => panic!("unexpected model bind"),
            },
            _ => panic!("unexpected model value"),
        }]),
        Expr::Tuple(values) => values
            .iter()
            .map(|value| model_value(value, row, cursor).map(|value| value[0]))
            .collect(),
        Expr::BinaryOp {
            left,
            op: Op::Plus,
            right,
        } => Some(vec![
            model_value(left, row, cursor)?[0] + model_value(right, row, cursor)?[0],
        ]),
        _ => panic!("unexpected model expression"),
    }
}

fn model_matches(expr: &Expr, row: ModelRow, cursor: (i64, i64)) -> Option<bool> {
    if let Expr::Nested(expr) = expr {
        return model_matches(expr, row, cursor);
    }
    if let Expr::UnaryOp {
        op: UnaryOperator::Not,
        expr,
    } = expr
    {
        return model_matches(expr, row, cursor).map(|value| !value);
    }
    let Expr::BinaryOp { left, op, right } = expr else {
        panic!("unexpected model predicate");
    };
    match op {
        Op::And => match (
            model_matches(left, row, cursor),
            model_matches(right, row, cursor),
        ) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        },
        Op::Or => match (
            model_matches(left, row, cursor),
            model_matches(right, row, cursor),
        ) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        Op::Gt => Some(model_value(left, row, cursor)? > model_value(right, row, cursor)?),
        Op::Eq => Some(model_value(left, row, cursor)? == model_value(right, row, cursor)?),
        _ => panic!("unexpected model operator"),
    }
}

fn model_rows(body: &SetExpr, sources: [&[ModelRow]; 2], cursor: (i64, i64)) -> Vec<ModelRow> {
    match body {
        SetExpr::Select(select) => {
            let TableFactor::Table { name, .. } = &select.from[0].relation else {
                panic!("unexpected model relation");
            };
            let source = match name.0[0].as_ident().expect("model table").value.as_str() {
                "events" => sources[0],
                "archive" => sources[1],
                _ => panic!("unexpected model table"),
            };
            source
                .iter()
                .copied()
                .filter(|row| {
                    select
                        .selection
                        .as_ref()
                        .is_none_or(|expr| model_matches(expr, *row, cursor) == Some(true))
                })
                .collect()
        }
        SetExpr::SetOperation {
            left,
            op: SetOperator::Union,
            right,
            ..
        } => {
            let mut rows = model_rows(left, sources, cursor);
            rows.extend(model_rows(right, sources, cursor));
            rows
        }
        _ => panic!("unexpected model result"),
    }
}

fn model_pages(sql: &str, sources: [&[ModelRow]; 2], max_rows: usize) -> (Vec<(i64, i64)>, usize) {
    let Statement::Query(query) = Parser::parse_sql(&MySqlDialect {}, sql)
        .expect("model SQL")
        .remove(0)
    else {
        panic!("unexpected model statement");
    };
    let mut cursor = (0, 0);
    let mut emitted = Vec::new();
    for page in 1..=sources.iter().map(|rows| rows.len()).sum::<usize>() + 1 {
        let mut rows = model_rows(&query.body, sources, cursor);
        rows.sort_unstable_by_key(|row| (row.0, row.1));
        rows.truncate(max_rows + 1);
        assert!(rows.first().is_none_or(|row| (row.0, row.1) > cursor));
        assert!(
            rows.windows(2)
                .all(|pair| (pair[0].0, pair[0].1) < (pair[1].0, pair[1].1))
        );
        let complete = rows.len() <= max_rows;
        rows.truncate(max_rows);
        emitted.extend(rows.iter().map(|row| (row.0, row.1)));
        if complete {
            return (emitted, page);
        }
        let last = rows.last().expect("nonempty page before probe");
        cursor = (last.0, last.1);
    }
    panic!("finite model failed to finish");
}

/// Scenario: A snapshot is prepared before credentials, metadata or checkpoint acquisition.
/// Guarantees: The shared mapping, bounded native SQL and ordered parameter role are usable now.
#[test]
fn snapshot_builds_real_binding_plan() {
    let plan = prepare(config(SNAPSHOT)).expect("snapshot");
    assert!(matches!(
        plan.query().watermark(),
        CompiledWatermark::Snapshot
    ));
    assert_eq!(plan.query().sql(), SNAPSHOT);
    assert_eq!(plan.driver_sql(), format!("{SNAPSHOT} LIMIT ?"));
    assert_eq!(plan.parameters(), [P::PageLimit]);
    assert_eq!(plan.page_limit(), 101);
    assert_eq!(plan.query().output().timestamp_column, None);
    assert!(plan.query().output().validation_columns.is_empty());
    assert_eq!(format!("{plan:?}"), "MySqlQueryPlan(<redacted>)");
    assert_eq!(format!("{plan:#?}"), "MySqlQueryPlan(<redacted>)");
}

/// Scenario: Scalar or composite configuration reuses snapshot SQL without configured cursor binds.
/// Guarantees: Missing cursor binds fail explicitly instead of bypassing keyset validation.
#[test]
fn incremental_modes_are_explicitly_rejected() {
    for watermark in [
        json!({"mode": "scalar", "column": "id", "bind": "last_id",
            "initial": {"type": "int64", "value": 0}}),
        json!({"mode": "composite",
            "timestamp": {"column": "ts", "bind": "last_ts",
                "initial": "2026-01-02T03:04:05.123456Z", "timezone": "UTC"},
            "tie_breaker": {"column": "id", "bind": "last_id", "initial": 0}}),
    ] {
        let mut raw = config(SNAPSHOT);
        raw["watermark"] = watermark;
        assert!(
            prepare(raw)
                .expect_err("missing configured binds")
                .to_string()
                .contains("every configured cursor bind")
        );
    }
}

/// Scenario: Result queries use joins, CTEs, derived tables, expressions, aggregation or set operations.
/// Guarantees: Snapshot preparation has no cursor requirements or single-table/projection allowlist.
#[test]
fn broad_snapshot_queries() {
    for sql in [
        "SELECT e.*, UPPER(k.name) AS label FROM events e LEFT JOIN kinds k ON e.kind=k.id",
        "WITH src AS (SELECT * FROM events) SELECT id FROM src WHERE EXISTS (SELECT 1 FROM kinds)",
        "WITH RECURSIVE n AS (SELECT 1 AS id UNION ALL SELECT id+1 FROM n WHERE id<3) SELECT * FROM n",
        "SELECT kind, COUNT(*), SUM(id) FROM (SELECT * FROM events LIMIT 30) e GROUP BY kind HAVING COUNT(*)>1",
        "SELECT ROW_NUMBER() OVER (ORDER BY id) AS n, JSON_EXTRACT(payload, '$.key') FROM events",
        "SELECT id FROM events UNION ALL SELECT id FROM archive ORDER BY id",
        "SELECT id FROM events INTERSECT SELECT id FROM archive",
        "SELECT id FROM events EXCEPT SELECT id FROM archive",
        "SELECT REPLACE('a','a','b'), INSERT('aa',1,1,'b'), TRUNCATE(1.23,1)",
        "SELECT LAST_INSERT_ID(), CONCAT('a', 'b'), CAST(1 AS SIGNED)",
        "SELECT @@version, @@SESSION.sql_mode, @session_value",
        "SELECT t.or, t.xor FROM events t WHERE t.or XOR t.xor",
    ] {
        assert!(prepare(config(sql)).is_ok(), "{sql}");
    }
}

/// Scenario: Incremental queries expose direct final cursor columns from richer relational sources.
/// Guarantees: Extra filters, grouping, wildcard projections and positional set-arm correspondence work.
#[test]
fn broad_incremental_queries() {
    for sql in [
        "SELECT e.id, UPPER(k.name) FROM events e JOIN kinds k ON e.kind=k.id WHERE e.id>:last_id ORDER BY e.id",
        "SELECT t.xor AS id FROM events t WHERE t.xor>:last_id ORDER BY id",
        "SELECT e.id, 1 AS truncate FROM events e WHERE e.id>:last_id ORDER BY e.id",
        "SELECT e.for AS id, e.for share FROM (SELECT 1 AS `for`) AS e WHERE e.for>:last_id ORDER BY id",
        "SELECT db.events.ID FROM db.events WHERE db.events.id>:last_id ORDER BY db.events.Id",
        "WITH src AS (SELECT id, payload FROM events) SELECT id FROM src WHERE id>:last_id ORDER BY id",
        "WITH src AS (SELECT id+1 AS id FROM events) SELECT id FROM src WHERE id>:last_id ORDER BY id",
        "SELECT d.id FROM (SELECT MAX(id) AS id FROM events GROUP BY kind) d WHERE d.id>:last_id ORDER BY d.id",
        "SELECT id, COUNT(*) FROM events WHERE id>:last_id GROUP BY id HAVING COUNT(*)>1 ORDER BY id",
        "SELECT id, COUNT(*) FROM events GROUP BY id HAVING id>:last_id ORDER BY id",
        "SELECT * FROM events WHERE id>:last_id ORDER BY id",
        "SELECT e.* FROM events e WHERE e.id>:last_id ORDER BY e.id",
        "SELECT id, payload FROM events WHERE id>:last_id AND EXISTS (SELECT 1 FROM kinds WHERE kinds.id=events.kind) ORDER BY id, payload DESC",
        "SELECT id AS cursor FROM events WHERE id>:last_id ORDER BY cursor",
        "SELECT id FROM events WHERE (id>:last_id AND kind=1) OR (kind=2 AND id>:last_id) ORDER BY 1",
        "SELECT id FROM events WHERE id>:last_id UNION ALL SELECT event_id AS other FROM archive WHERE event_id>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id INTERSECT SELECT event_id FROM archive ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id EXCEPT SELECT event_id FROM archive ORDER BY id",
    ] {
        let mut raw = config_with_mode(sql, "scalar");
        if sql.contains("AS cursor") {
            raw["watermark"]["column"] = json!("cursor");
        }
        assert!(prepare(raw).is_ok(), "{sql}");
    }
}

/// Scenario: INTERSECT/EXCEPT compare window values computed after cursor filtering.
/// Guarantees: Cursor-sensitive membership is rejected in scalar/composite and nested operands; fixed derived sets and snapshots remain usable.
#[test]
fn set_membership_rejects_cursor_sensitive_windows() {
    for mode in ["scalar", "composite"] {
        let (columns, guard, order) = if mode == "scalar" {
            ("id", "id>:last_id", "id")
        } else {
            ("ts,id", "(ts,id)>(:last_ts,:last_id)", "ts,id")
        };
        for operator in ["INTERSECT", "EXCEPT"] {
            let bounded =
                format!("SELECT {columns}, COUNT(*) OVER () AS n FROM events WHERE {guard}");
            let fixed = format!("SELECT {columns}, 3 FROM events");
            for operand in [
                bounded.clone(),
                format!("({bounded})"),
                format!("{bounded} UNION ALL {bounded}"),
            ] {
                let sql = format!("({operand}) {operator} {fixed} ORDER BY {order}");
                assert!(prepare(config_with_mode(&sql, mode)).is_err(), "{sql}");
            }
            let fixed_set =
                format!("SELECT {columns}, COUNT(*) OVER () AS n FROM events {operator} {fixed}");
            let safe = format!(
                "SELECT {columns},n FROM ({fixed_set}) fixed WHERE {guard} ORDER BY {order}"
            );
            assert!(prepare(config_with_mode(&safe, mode)).is_ok(), "{safe}");
            assert!(prepare(config(&fixed_set)).is_ok(), "{fixed_set}");
        }
        let safe = format!(
            "SELECT {columns},3 AS n FROM events WHERE {guard} INTERSECT \
             SELECT {columns},COUNT(*) OVER () FROM events ORDER BY {order}"
        );
        assert!(prepare(config_with_mode(&safe, mode)).is_ok(), "{safe}");
    }
}

/// Scenario: Composite bounds are expanded, reordered, reversed or expressed as tuple comparisons.
/// Guarantees: Equivalent complete strict bounds pass and repeated timestamp slots retain lexical order.
#[test]
fn equivalent_composite_predicates() {
    for predicate in [
        "ts>:last_ts OR (ts=:last_ts AND id>:last_id)",
        "(id>:last_id AND :last_ts=ts) OR :last_ts<ts",
        "(ts,id) > (:last_ts,:last_id)",
        "(:last_ts,:last_id) < (ts,id)",
        "ts>=:last_ts AND (ts<>:last_ts OR id>:last_id)",
        "(kind=1 OR kind=2) AND ((ts,id)>(:last_ts,:last_id))",
        "(ts>:last_ts AND kind=1) OR (ts=:last_ts AND id>:last_id AND kind=1)",
    ] {
        let sql = format!("SELECT ts,id FROM events WHERE {predicate} ORDER BY ts ASC,id ASC");
        let plan = prepare(config_with_mode(&sql, "composite")).expect(predicate);
        if predicate.starts_with("(id>") {
            assert_eq!(
                plan.parameters(),
                [P::TieBreaker, P::Timestamp, P::Timestamp, P::PageLimit]
            );
        }
        if predicate.starts_with("(ts,id)") {
            assert_eq!(
                plan.parameters(),
                [P::Timestamp, P::TieBreaker, P::PageLimit]
            );
        }
    }
    let sql = "SELECT ts,id FROM events WHERE (ts,id)>(:last_ts,:last_id) \
        UNION ALL SELECT changed,event_id FROM archive WHERE (changed,event_id)>(:last_ts,:last_id) ORDER BY ts,id";
    assert!(prepare(config_with_mode(sql, "composite")).is_ok());
}

/// Scenario: An empty complete UNION arm masks a nonempty arm missing equal-timestamp continuations.
/// Guarantees: The lossy query is rejected; independently complete arms retain every row across pages.
#[test]
fn completeness_union_arms_retain_all_pages() {
    let sql = "SELECT ts,id FROM events WHERE ts>:last_ts AND id>:last_id \
        UNION ALL SELECT ts,id FROM archive WHERE (ts,id)>(:last_ts,:last_id) ORDER BY ts,id";
    let events = (1..=5).map(|id| (1, id, Some(1))).collect::<Vec<_>>();
    assert_eq!(
        model_pages(sql, [&events, &[]], 2),
        (vec![(1, 1), (1, 2)], 2)
    );
    assert!(prepare(model_config(sql, "composite")).is_err());
    let safe = sql.replace("ts>:last_ts AND id>:last_id", "(ts,id)>(:last_ts,:last_id)");
    let plan = prepare(model_config(&safe, "composite")).expect("complete arms");
    assert_eq!(plan.page_limit(), 3);
    assert_eq!(
        model_pages(plan.query().sql(), [&events, &[]], plan.query().max_rows()),
        ((1..=5).map(|id| (1, id)).collect(), 3)
    );
    let archive = vec![(2, 1, Some(2)), (2, 2, Some(2))];
    assert_eq!(
        model_pages(
            plan.query().sql(),
            [&events, &archive],
            plan.query().max_rows()
        ),
        (
            events
                .iter()
                .chain(&archive)
                .map(|row| (row.0, row.1))
                .collect(),
            4
        )
    );
}

/// Scenario: An extra scalar predicate shifts its lower bound whenever a page commits its cursor.
/// Guarantees: Moving holes are rejected while a cursor-independent source filter retains all selected rows.
#[test]
fn completeness_scalar_filters_retain_all_pages() {
    let sql = "SELECT id FROM events WHERE id>:last_id AND id>:last_id+1 ORDER BY id";
    let events = (1..=6).map(|id| (0, id, Some(1))).collect::<Vec<_>>();
    assert_eq!(
        model_pages(sql, [&events, &[]], 2),
        (vec![(0, 2), (0, 3), (0, 5), (0, 6)], 2)
    );
    assert!(prepare(model_config(sql, "scalar")).is_err());
    let safe = sql.replace("id>:last_id+1", "id>0");
    let plan = prepare(model_config(&safe, "scalar")).expect("fixed source filter");
    assert_eq!(
        model_pages(plan.query().sql(), [&events, &[]], plan.query().max_rows()),
        ((1..=6).map(|id| (0, id)).collect(), 3)
    );
}

/// Scenario: An OR branch for another fixed source subset masks an incomplete composite predicate.
/// Guarantees: Unknown filters cannot fill missing key states; complete guarded subsets retain all rows.
#[test]
fn completeness_or_domains_retain_all_pages() {
    let sql = "SELECT ts,id FROM events WHERE (ts>:last_ts AND id>:last_id AND kind=1) \
        OR ((ts,id)>(:last_ts,:last_id) AND kind=2) ORDER BY ts,id";
    let events = (1..=5).map(|id| (1, id, Some(1))).collect::<Vec<_>>();
    assert_eq!(
        model_pages(sql, [&events, &[]], 2),
        (vec![(1, 1), (1, 2)], 2)
    );
    assert!(prepare(model_config(sql, "composite")).is_err());
    let safe = sql.replace("ts>:last_ts AND id>:last_id", "(ts,id)>(:last_ts,:last_id)");
    let plan = prepare(model_config(&safe, "composite")).expect("complete filtered branches");
    assert_eq!(
        model_pages(plan.query().sql(), [&events, &[]], plan.query().max_rows()),
        ((1..=5).map(|id| (1, id)).collect(), 3)
    );
}

/// Scenario: Cursor parameters occur outside comparisons proven against the final cursor projection.
/// Guarantees: Nested, arithmetic, source, aggregate and XOR uses cannot move selection behind a valid guard.
#[test]
fn completeness_rejects_unproven_cursor_uses() {
    for sql in [
        "SELECT id FROM events WHERE id>:last_id AND id>:last_id+1 ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id AND id>ABS(:last_id) ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id AND EXISTS (SELECT 1 FROM archive WHERE id>:last_id+1) ORDER BY id",
        "WITH e AS (SELECT id FROM events WHERE id>:last_id+1) SELECT id FROM e WHERE id>:last_id ORDER BY id",
        "SELECT id FROM (SELECT id FROM events WHERE id>:last_id+1) e WHERE id>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id GROUP BY id HAVING COUNT(*)>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id EXCEPT SELECT id FROM archive WHERE id>:last_id+1 ORDER BY id",
    ] {
        assert!(prepare(config_with_mode(sql, "scalar")).is_err(), "{sql}");
    }
    for sql in [
        "SELECT ts,id FROM events WHERE (ts,id)>(:last_ts,:last_id) XOR (ts>:last_ts AND id>:last_id) ORDER BY ts,id",
        "SELECT ts,id FROM events WHERE (ts,id)>(:last_ts,:last_id) AND id>:last_id+1 ORDER BY ts,id",
        "SELECT ts,id FROM events WHERE ts>:last_ts UNION ALL SELECT ts,id FROM events WHERE ts=:last_ts AND id>:last_id ORDER BY ts,id",
    ] {
        assert!(
            prepare(config_with_mode(sql, "composite")).is_err(),
            "{sql}"
        );
    }
}

/// Scenario: A nullable filter appears only in the greater-timestamp branch of a composite keyset.
/// Guarantees: SQL NULL cannot become a Boolean tautology; accepted fixed filters retain page-size-independent results.
#[test]
fn completeness_nullable_filters_retain_all_pages() {
    let sql = "SELECT ts,id FROM events WHERE (ts>:last_ts AND (flag=1 OR NOT(flag=1))) \
        OR (ts=:last_ts AND id>:last_id) ORDER BY ts,id";
    let events = (1..=5)
        .map(|id| (1, id, (id != 2).then_some(1)))
        .collect::<Vec<_>>();
    assert_eq!(
        model_pages(sql, [&events, &[]], 1),
        ((1..=5).map(|id| (1, id)).collect(), 5)
    );
    let fixed_source = vec![(1, 1), (1, 3), (1, 4), (1, 5)];
    assert_eq!(
        model_pages(sql, [&events, &[]], 2),
        (fixed_source.clone(), 2)
    );
    assert!(prepare(model_config(sql, "composite")).is_err());
    let safe = "SELECT ts,id FROM events WHERE (ts,id)>(:last_ts,:last_id) \
        AND (flag=1 OR NOT(flag=1)) ORDER BY ts,id";
    for max_rows in [1, 2] {
        let mut raw = model_config(safe, "composite");
        raw["query"]["max_rows_per_poll"] = json!(max_rows);
        let plan = prepare(raw).expect("fixed nullable source filter");
        assert_eq!(
            model_pages(plan.query().sql(), [&events, &[]], plan.query().max_rows()),
            (fixed_source.clone(), fixed_source.len() / max_rows)
        );
    }
}

/// Scenario: Cursor restrictions are bypassed, stricter than a complete keyset, or applied to other data.
/// Guarantees: An unrelated subquery, OR branch, set arm, alias or projection cannot authorize paging.
#[test]
fn rejects_incomplete_or_bypassed_keysets() {
    for sql in [
        "SELECT id FROM events WHERE id>:last_id OR kind=1 ORDER BY id",
        "SELECT id FROM events WHERE EXISTS (SELECT 1 FROM archive WHERE id>:last_id) ORDER BY id",
        "WITH x AS (SELECT id FROM events WHERE id>:last_id) SELECT id FROM x ORDER BY id",
        "SELECT -id AS id FROM events WHERE id>:last_id ORDER BY id",
        "SELECT a.id FROM events a JOIN archive A ON 1=1 WHERE A.id>:last_id ORDER BY a.id",
        "SELECT db1.events.id FROM db1.events JOIN db2.events ON 1=1 WHERE db2.events.id>:last_id ORDER BY db1.events.id",
        "SELECT b.id FROM a JOIN b ON a.kind=b.kind WHERE a.id>:last_id ORDER BY b.id",
        "SELECT b.id FROM a JOIN b ON a.kind=b.kind WHERE b.id>:last_id ORDER BY a.id",
        "SELECT t.or AS id FROM events t WHERE t.xor>:last_id ORDER BY id",
        "SELECT t.xor AS id FROM events t WHERE t.or>:last_id ORDER BY id",
        "SELECT id FROM events WHERE id>=:last_id ORDER BY id",
        "SELECT id FROM events WHERE NOT (id>:last_id) ORDER BY id",
        "SELECT id FROM events WHERE id>:last_id UNION ALL SELECT id FROM archive ORDER BY id",
        "SELECT id,payload FROM events WHERE id>:last_id UNION ALL SELECT payload,id FROM archive WHERE id>:last_id ORDER BY id",
        "SELECT id,COUNT(*) FROM events WHERE id>:last_id GROUP BY id WITH ROLLUP ORDER BY id",
    ] {
        assert!(prepare(config_with_mode(sql, "scalar")).is_err(), "{sql}");
    }
    for predicate in [
        "ts>:last_ts AND id>:last_id",
        "ts>=:last_ts OR (ts=:last_ts AND id>:last_id)",
        "ts>:last_ts OR (ts=:last_ts AND id>=:last_id)",
        "(ts,id)>(:last_id,:last_ts)",
        "(ts,id)>(:last_ts,:last_id) OR EXISTS (SELECT 1)",
    ] {
        let sql = format!("SELECT ts,id FROM events WHERE {predicate} ORDER BY ts,id");
        assert!(
            prepare(config_with_mode(&sql, "composite")).is_err(),
            "{predicate}"
        );
    }
    let mut shadowed = config_with_mode(
        "SELECT id AS cursor,-id AS id FROM events HAVING id>:last_id ORDER BY cursor",
        "scalar",
    );
    shadowed["watermark"]["column"] = json!("cursor");
    assert!(prepare(shadowed).is_err());
}

/// Scenario: MySQL boolean spellings have precedence different from sqlparser's generic operators.
/// Guarantees: Native OR/XOR bypasses fail while guarded filters preserve the original native operators.
#[test]
fn mysql_boolean_operators_keep_native_precedence() {
    for predicate in [
        "id>:last_id AND kind=1 || 1",
        "id>:last_id AND kind=1 XOR 1",
        "id>:last_id && kind=1 OR 1",
    ] {
        let sql = format!("SELECT id FROM events WHERE {predicate} ORDER BY id");
        assert!(
            prepare(config_with_mode(&sql, "scalar")).is_err(),
            "{predicate}"
        );
    }
    for predicate in [
        "id>:last_id && kind=1",
        "(kind=1 || kind=2) AND id>:last_id",
        "(kind=1 XOR kind=2) AND id>:last_id",
        "(id>:last_id AND kind=1) || (id>:last_id AND kind=2)",
    ] {
        let sql = format!("SELECT id FROM events WHERE {predicate} ORDER BY id");
        let plan = prepare(config_with_mode(&sql, "scalar")).expect(predicate);
        assert_eq!(plan.query().sql(), sql);
        assert_eq!(
            plan.driver_sql(),
            format!("{} LIMIT ?", sql.replace(":last_id", "?"))
        );
    }
}

/// Scenario: The final ordering or declared parameter use differs from the cursor contract.
/// Guarantees: Nested order, descending/reordered keys, constants and missing/foreign binds fail closed.
#[test]
fn rejects_wrong_order_and_binds() {
    for sql in [
        SCALAR.replace("ORDER BY id", ""),
        SCALAR.replace("ORDER BY id", "ORDER BY id DESC"),
        SCALAR.replace("ORDER BY id", "ORDER BY payload,id"),
        SCALAR.replace("ORDER BY id", "ORDER BY 'id'"),
        SCALAR.replace(":last_id", ":other"),
        SCALAR.replace(":last_id", ":LAST_ID"),
        SCALAR.replace(":last_id", "'last_id'"),
        SCALAR.replace(":last_id", "?"),
        SCALAR.replace(":last_id", ": last_id"),
        SCALAR.replace(":last_id", ":/* note */last_id"),
        "SELECT * FROM events WHERE id>:last_id ORDER BY 1.0".into(),
        "SELECT id FROM (SELECT id FROM events ORDER BY id) e WHERE id>:last_id".into(),
    ] {
        assert!(prepare(config_with_mode(&sql, "scalar")).is_err(), "{sql}");
    }
    for sql in [
        COMPOSITE.replace("ORDER BY ts, id", "ORDER BY id, ts"),
        COMPOSITE.replace("ORDER BY ts, id", "ORDER BY ts, id DESC"),
        COMPOSITE.replace("id > :last_id", "id > 0"),
    ] {
        assert!(
            prepare(config_with_mode(&sql, "composite")).is_err(),
            "{sql}"
        );
    }
}

/// Scenario: Literals, quoted identifiers and ordinary comments contain bind or safety lookalikes.
/// Guarantees: Literal escaping and identifier spelling survive, and only the generated limit is bound.
#[test]
fn lexical_snapshot_lookalikes_are_preserved() {
    let sql = r#"/* leading :other */ SELECT id, 'can\'t :last_id ?' AS text,
        "DELETE; :missing /*!" AS quoted, `:last_id`, `GET_LOCK`, 'a''b'
        FROM `odd``table` /* :missing FOR UPDATE */
        ORDER BY id; -- :extra
        # DELETE FROM events
    "#;
    let plan = prepare(config(sql)).expect("literal/comment lookalikes");
    assert_eq!(plan.parameters(), [P::PageLimit]);
    assert!(plan.driver_sql().contains(r#"'can\'t :last_id ?'"#));
    assert!(plan.driver_sql().contains("`odd``table`"));
    assert!(plan.driver_sql().contains("'a''b'"));
    assert!(plan.driver_sql().contains("/* leading :other */"));
    assert!(!plan.query().sql().contains("leading"));
    assert!(prepare(config("SELECT 1--1")).is_ok());
    for sql in [
        "SELECT :last_id",
        "SELECT ?",
        "SELECT id FROM events WHERE id>:id",
    ] {
        assert!(
            prepare(config(sql))
                .expect_err("snapshot bind")
                .to_string()
                .contains("bind parameters")
        );
    }
}

/// Scenario: SQL uses whitespace-sensitive function calls, odd-length hex literals or UTF-8 text.
/// Guarantees: Native lexemes and function adjacency survive; rendering never invents SQL spelling.
#[test]
fn native_lexemes_survive_rendering() {
    for sql in [
        "SELECT COUNT(*), 0x123, B'0101' FROM events",
        "WITH counted (n) AS (SELECT 1) SELECT n FROM counted",
        "SELECT '\u{2603} :not_a_bind', `odd``name` FROM events",
    ] {
        let plan = prepare(config(sql)).expect(sql);
        assert_eq!(plan.driver_sql(), format!("{sql} LIMIT ?"));
    }
}

/// Scenario: Writes, locking, executable comments, session changes or side effects occur anywhere.
/// Guarantees: CTE/subquery nesting and quoting callable names cannot bypass the read-only checks.
#[test]
fn rejects_unsafe_forms_including_ctes() {
    for sql in [
        "DELETE FROM events",
        "SELECT 1; SELECT 2",
        "SELECT 1;;",
        "WITH x AS (SELECT 1) DELETE FROM events",
        "WITH x AS (DELETE FROM events RETURNING id) SELECT * FROM x",
        "WITH x AS (SELECT id FROM events FOR UPDATE) SELECT * FROM x",
        "SELECT id FROM events FOR SHARE",
        "SELECT id FROM events LOCK IN SHARE MODE",
        "SELECT (SELECT id FROM events FOR UPDATE)",
        "SELECT id INTO OUTFILE 'private_file' FROM events",
        "SELECT id FROM events INTO DUMPFILE 'private_file'",
        "SELECT id INTO @result FROM events",
        "SELECT @result:=1",
        "SELECT GET_LOCK('private_lock', 1)",
        "SELECT `GET_LOCK`('private_lock', 1)",
        "SELECT RELEASE_LOCK('private_lock')",
        "SELECT RELEASE_ALL_LOCKS()",
        "SELECT LOAD_FILE('private_file')",
        "SELECT LAST_INSERT_ID(123)",
        "SELECT SLEEP(1)",
        "SELECT BENCHMARK(3,1)",
        "WITH x AS (SELECT GET_LOCK('private_lock', 0)) SELECT * FROM x",
        "SELECT 1 /*!80000 FOR UPDATE */",
        "SELECT /*! */ 1",
        "SELECT /*M!100000 1 */ 1",
        "SELECT /*+ SET_VAR(sql_mode='ANSI_QUOTES') */ 1",
        "SELECT /*+ MAX_EXECUTION_TIME(0) */ 1",
    ] {
        let error = prepare(config(sql)).expect_err(sql).to_string();
        assert!(!error.contains("private_"));
    }
    for mode in [
        "NO_BACKSLASH_ESCAPES",
        "ANSI_QUOTES",
        "HIGH_NOT_PRECEDENCE",
        "PIPES_AS_CONCAT",
    ] {
        for sql in [
            format!("SELECT /*+ SET_VAR(sql_mode='{mode}') */ 1"),
            format!("/*!80000 SET SESSION sql_mode='{mode}' */ SELECT 1"),
        ] {
            assert!(
                prepare(config(&sql))
                    .expect_err("SQL mode override")
                    .to_string()
                    .contains("executable comments and optimizer hints")
            );
        }
    }
}

/// Scenario: Authored final limits or offsets could suppress the bounded snapshot overflow probe.
/// Guarantees: They are rejected explicitly while nested relational limits remain operator-owned.
#[test]
fn final_limits_are_deliberate_and_probe_is_bounded() {
    for suffix in [
        "LIMIT 10",
        "LIMIT 0,10",
        "LIMIT 10 OFFSET 1",
        "OFFSET 1",
        "LIMIT :last_id",
    ] {
        let error = prepare(config(&format!("{SNAPSHOT} {suffix}"))).expect_err(suffix);
        assert!(
            error.to_string().contains("final LIMIT/OFFSET/FETCH")
                || error.to_string().contains("bind parameters"),
            "{error}"
        );
    }
    for max_rows in [1, 10_000] {
        let mut raw = config(SNAPSHOT);
        raw["query"]["max_rows_per_poll"] = json!(max_rows);
        let plan = prepare(raw).expect("row bound");
        assert_eq!(plan.page_limit(), max_rows + 1);
        assert_eq!(plan.driver_sql(), format!("{SNAPSHOT} LIMIT ?"));
        assert_eq!(plan.parameters(), [P::PageLimit]);
    }
    let plan = prepare(config(
        "SELECT * FROM (SELECT id FROM events LIMIT 5 OFFSET 2) e",
    ))
    .expect("nested limit");
    assert!(plan.driver_sql().contains("LIMIT 5 OFFSET 2"));
    for sql in [
        "SELECT id FROM events UNION ALL (SELECT id FROM archive LIMIT 1) ORDER BY id",
        "WITH x AS (SELECT id FROM events) (SELECT id FROM x LIMIT 1 OFFSET 1) ORDER BY id",
    ] {
        assert!(
            prepare(config(sql))
                .expect_err("result-arm limit")
                .to_string()
                .contains("final LIMIT/OFFSET/FETCH")
        );
    }
}

/// Scenario: Incremental row or byte ceilings end a page before the query's result is exhausted.
/// Guarantees: Every mode retains distinct emission budgets and one extra bound row for adapter probing.
#[test]
fn incremental_limits_keep_probe_and_byte_budgets() {
    for (sql, mode) in [
        (SNAPSHOT, "snapshot"),
        (SCALAR, "scalar"),
        (COMPOSITE, "composite"),
    ] {
        for suffix in [
            "LIMIT 10",
            "LIMIT 0,10",
            "LIMIT 10 OFFSET 1",
            "OFFSET 1",
            "LIMIT :last_id",
        ] {
            assert!(
                prepare(config_with_mode(&format!("{sql} {suffix}"), mode))
                    .expect_err(suffix)
                    .to_string()
                    .contains("final LIMIT/OFFSET/FETCH")
            );
        }
        for max_rows in [1, 10_000] {
            for max_bytes in [1, 1_048_576] {
                let mut raw = config_with_mode(sql, mode);
                raw["query"]["max_rows_per_poll"] = json!(max_rows);
                raw["query"]["max_batch_bytes"] = json!(max_bytes);
                let plan = prepare(raw).expect("independent page bounds");
                assert_eq!(plan.page_limit(), max_rows + 1);
                assert_eq!(plan.query().max_rows(), max_rows);
                assert_eq!(plan.query().max_batch_bytes(), max_bytes);
                assert_eq!(plan.query().max_normalized_bytes(), max_bytes);
                assert_eq!(plan.parameters().last(), Some(&P::PageLimit));
                assert!(plan.driver_sql().ends_with("LIMIT ?"));
            }
        }
    }
    for sql in [
        "SELECT id FROM events WHERE id>:last_id UNION ALL (SELECT id FROM archive WHERE id>:last_id LIMIT 1) ORDER BY id",
        "WITH x AS (SELECT id FROM events) (SELECT id FROM x WHERE id>:last_id LIMIT 1 OFFSET 1) ORDER BY id",
    ] {
        assert!(
            prepare(config_with_mode(sql, "scalar"))
                .expect_err("result-arm limit")
                .to_string()
                .contains("final LIMIT/OFFSET/FETCH")
        );
    }
}

/// Scenario: A query or predicate approaches parser resource ceilings or has unmatched nesting.
/// Guarantees: Query bytes, tokens, parentheses and boolean-tree depth are bounded before execution.
#[test]
fn parser_resource_bounds() {
    let sql = format!("SELECT '{}'", "x".repeat(MAX_QUERY_BYTES - 9));
    assert!(prepare(config(&sql)).is_ok());
    assert!(serde_json::from_value::<MySqlReceiverConfig>(config(&(sql + " "))).is_err());
    let tokens = format!("SELECT {}1", "1,".repeat(2048));
    assert!(
        prepare(config(&tokens))
            .expect_err("token bound")
            .to_string()
            .contains("token limit")
    );
    let nested = format!("SELECT {}1{}", "(".repeat(33), ")".repeat(33));
    assert!(prepare(config(&nested)).is_err());
    for sql in ["SELECT (1", "SELECT 1)", "/* only a comment */"] {
        assert!(prepare(config(sql)).is_err(), "{sql}");
    }
    let deep = SCALAR.replace(
        "id > :last_id",
        &format!("id>:last_id{}", " AND kind=1".repeat(40)),
    );
    assert!(prepare(config_with_mode(&deep, "scalar")).is_err());
}

/// Scenario: Snapshot source semantics change independently of TLS files and operational budgets.
/// Guarantees: The versioned fingerprint distinguishes source/query identity and ignores harmless tuning.
#[test]
fn snapshot_semantic_fingerprint_boundaries() {
    let raw = config(SNAPSHOT);
    let base = prepare(raw.clone()).expect("base");
    assert_eq!(base.config_fingerprint().len(), 64);
    let snapshot_v1 = br#"["mysql_query_v1","query-source",["mysql.example.test",3306,"events"],"SELECT id, payload FROM events",["snapshot"],["all_columns_v1",null,[]]]"#;
    assert_eq!(
        base.config_fingerprint(),
        blake3::hash(snapshot_v1).to_hex().as_str()
    );
    let mut operational = raw.clone();
    operational["query"]["statement"] =
        json!(format!("/* note */ {};", SNAPSHOT.replace(' ', "\n")));
    operational["query"]["interval"] = json!("5s");
    operational["query"]["timeout"] = json!("10s");
    operational["query"]["max_rows_per_poll"] = json!(20);
    operational["query"]["fetch_size_rows"] = json!(2);
    operational["query"]["max_batch_bytes"] = json!("2MiB");
    operational["connection"]["connect_timeout"] = json!("5s");
    operational["connection"]["tls"] =
        json!({"ca_file": "new-ca.pem", "server_name_override": "new.example.test"});
    operational["checkpoint"]["directory"] = json!("new-state");
    assert_eq!(
        base.config_fingerprint(),
        prepare(operational).expect("tuning").config_fingerprint()
    );
    for (pointer, value) in [
        ("/source_id", json!("other-source")),
        ("/connection/host", json!("other.example.test")),
        ("/connection/database", json!("other_database")),
        (
            "/query/statement",
            json!(SNAPSHOT.replace("payload", "UPPER(payload) AS payload")),
        ),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(pointer).expect("fixture field") = value;
        assert_ne!(
            base.config_fingerprint(),
            prepare(changed).expect(pointer).config_fingerprint()
        );
    }

    let mut port = raw;
    port["connection"]["port"] = json!(3307);
    assert_ne!(
        base.config_fingerprint(),
        prepare(port).expect("port").config_fingerprint()
    );
}

/// Scenario: Removing a comment near operators could create a new line comment or consume LIMIT.
/// Guarantees: Both SQL representations preserve significant tokens and the driver has one real bound.
#[test]
fn comments_preserve_token_boundaries_and_native_limit() {
    fn significant(sql: &str) -> Vec<Token> {
        let mut tokens = Tokenizer::new(&MySqlDialect {}, sql)
            .with_unescape(false)
            .tokenize()
            .expect("tokenize")
            .into_iter()
            .filter(|token| !matches!(token, Token::Whitespace(_)))
            .collect::<Vec<_>>();
        if tokens.last() == Some(&Token::SemiColon) {
            _ = tokens.pop();
        }
        tokens
    }
    for sql in [
        "SELECT 1--/**/1",
        "SELECT 1--/* boundary */1",
        "SELECT 1--# boundary\n1",
        "SELECT 1-/* boundary */-1",
        "SELECT id FROM events WHERE id>1--/**/1 ORDER BY id",
        "SELECT 1 -- trailing comment",
        "SELECT 1 # trailing comment",
        "/* leading */ SELECT 1; -- trailing\n# another trailing comment",
        "SELECT COUNT(*), 0x123 FROM events /* trailing block */",
    ] {
        let plan = prepare(config(sql)).expect(sql);
        let mut expected = significant(sql);
        assert_eq!(significant(plan.query().sql()), expected, "{sql}");
        expected.extend([
            Token::make_word("LIMIT", None),
            Token::Placeholder("?".into()),
        ]);
        assert_eq!(significant(plan.driver_sql()), expected, "{sql}");
        let statements =
            Parser::parse_sql(&MySqlDialect {}, plan.driver_sql()).expect("native query");
        let [Statement::Query(query)] = statements.as_slice() else {
            panic!("expected exactly one query");
        };
        assert!(
            matches!(
                &query.limit_clause,
                Some(LimitClause::LimitOffset { limit: Some(Expr::Value(value)), offset: None, limit_by })
                    if matches!(&value.value, SqlValue::Placeholder(p) if p == "?") && limit_by.is_empty()
            ),
            "{sql}"
        );
        assert_eq!(plan.parameters(), [P::PageLimit]);
    }
    let first = prepare(config("SELECT 1--/* first */1")).expect("first comment");
    let second = prepare(config("SELECT 1--/* second */1")).expect("second comment");
    assert_eq!(first.config_fingerprint(), second.config_fingerprint());
}

/// Scenario: Non-reserved aliases and qualified identifiers resemble write or lock keywords.
/// Guarantees: Identifier positions do not trigger operation rejection.
#[test]
fn identifier_keywords_are_not_operations() {
    for sql in [
        "SELECT 1 AS truncate",
        "SELECT 1 truncate",
        "SELECT e.for share FROM (SELECT 1 AS `for`) AS e",
        "WITH get_lock(n) AS (SELECT 1) SELECT n FROM get_lock",
    ] {
        assert!(prepare(config(sql)).is_ok(), "{sql}");
    }
}

/// Scenario: Real unsafe operations are nested where harmless aliases must still be accepted.
/// Guarantees: Context-aware validation continues rejecting nested row locks, writes and functions.
#[test]
fn nested_operations_remain_rejected() {
    for sql in [
        "WITH x AS (SELECT id FROM events FOR SHARE) SELECT * FROM x",
        "SELECT id FROM (SELECT id FROM events FOR UPDATE) e",
        "SELECT (SELECT GET_LOCK('private_lock', 0))",
        "SELECT id FROM events WHERE EXISTS (SELECT 1 FROM archive FOR UPDATE)",
        "WITH x AS (DELETE FROM events RETURNING id) SELECT * FROM x",
        "SELECT id FROM (SELECT id INTO OUTFILE 'private_file' FROM events) e",
    ] {
        assert!(prepare(config(sql)).is_err(), "{sql}");
    }
}

/// Scenario: Each mode is prepared before credentials, metadata or checkpoint acquisition.
/// Guarantees: Exact cursors, output mapping, native placeholders and typed roles are retained without values in SQL.
#[test]
fn modes_build_real_binding_plans() {
    for (sql, mode, parameters) in [
        ("SELECT payload FROM events", "snapshot", vec![P::PageLimit]),
        (SCALAR, "scalar", vec![P::ScalarInt64, P::PageLimit]),
        (
            COMPOSITE,
            "composite",
            vec![P::Timestamp, P::Timestamp, P::TieBreaker, P::PageLimit],
        ),
    ] {
        let plan = prepare(config_with_mode(sql, mode)).expect(mode);
        assert_eq!(plan.parameters(), parameters);
        assert_eq!(plan.driver_sql().matches('?').count(), parameters.len());
        assert!(plan.driver_sql().ends_with("LIMIT ?"));
        assert!(!plan.driver_sql().contains(":last"));
        assert!(!plan.driver_sql().contains("-7654321"));
        assert!(!plan.driver_sql().contains("2026-01-02"));
        assert_eq!(plan.page_limit(), 101);
        let output = plan.query().output();
        match plan.query().watermark() {
            CompiledWatermark::Snapshot => assert!(output.validation_columns.is_empty()),
            CompiledWatermark::Scalar(w) => {
                assert_eq!(w.initial, ScalarValue::Int64(-7654321));
                assert_eq!(output.validation_columns, ["id"]);
                assert_eq!(output.timestamp_column, None);
            }
            CompiledWatermark::Composite(w) => {
                assert_eq!(w.initial.timestamp, "2026-01-02T03:04:05.123456Z");
                assert_eq!(w.initial.tie_breaker, -7654321);
                assert_eq!(output.timestamp_column.as_deref(), Some("ts"));
                assert_eq!(output.validation_columns, ["id"]);
            }
        }
        let mut changed = config_with_mode(sql, mode);
        if mode == "scalar" {
            changed["watermark"]["initial"]["value"] = json!(i64::MAX);
        } else if mode == "composite" {
            changed["watermark"]["timestamp"]["initial"] = json!("2030-01-01T00:00:00Z");
            changed["watermark"]["tie_breaker"]["initial"] = json!(i64::MIN);
        }
        assert_eq!(
            plan.driver_sql(),
            prepare(changed).expect("different values").driver_sql()
        );
        assert_eq!(format!("{plan:?}"), "MySqlQueryPlan(<redacted>)");
    }
}

/// Scenario: Private preflight receives undeclared, missing, positional or malformed cursor binds.
/// Guarantees: Each configured role must be present and only adjacent, exactly named tokens become slots.
#[test]
fn preflight_rejects_invalid_bind_contracts() {
    for sql in [
        SCALAR.replace(":last_id", ":other"),
        SCALAR.replace(":last_id", ":LAST_ID"),
        SCALAR.replace(":last_id", "'last_id'"),
        SCALAR.replace(":last_id", "?"),
        SCALAR.replace(":last_id", ": last_id"),
        SCALAR.replace(":last_id", ":/* note */last_id"),
    ] {
        assert!(
            preflight(config_with_mode(&sql, "scalar")).is_err(),
            "{sql}"
        );
    }
    let sql = COMPOSITE.replace("id > :last_id", "id > 0");
    assert!(
        preflight(config_with_mode(&sql, "composite"))
            .expect_err("missing tie-breaker bind")
            .to_string()
            .contains("every configured cursor bind")
    );
}

/// Scenario: Incremental SQL contains literal/comment bind lookalikes and escaped cursor identifiers.
/// Guarantees: Only real bind tokens become parameters, with unchanged original UTF-8 spans and lexemes.
#[test]
fn lexical_lookalikes_are_not_sql_operations() {
    let sql = r#"/* leading :other */ SELECT id, 'can\'t :last_id ?' AS text,
        "DELETE; :missing /*!" AS quoted, `:last_id`, `GET_LOCK`, 'a''b'
        FROM `odd``table` WHERE id>:last_id /* :missing FOR UPDATE */
        ORDER BY id; -- :extra
        # DELETE FROM events
    "#;
    let plan = prepare(config_with_mode(sql, "scalar")).expect("literal/comment lookalikes");
    assert_eq!(plan.parameters(), [P::ScalarInt64, P::PageLimit]);
    assert!(plan.driver_sql().contains(r#"'can\'t :last_id ?'"#));
    assert!(plan.driver_sql().contains("`odd``table`"));
    assert!(plan.driver_sql().contains("'a''b'"));
    assert!(plan.driver_sql().contains("/* leading :other */"));
    assert!(!plan.query().sql().contains("leading"));
    let mut raw = config_with_mode(
        "SELECT `ev``id` FROM events WHERE `ev``id`>:last_id ORDER BY `ev``id`",
        "scalar",
    );
    raw["watermark"]["column"] = json!("ev`id");
    assert!(prepare(raw).is_ok());
    let sql = "SELECT id, '\u{2603}' AS text, COUNT(*), 0x123 FROM events \
        WHERE id>:last_id GROUP BY id ORDER BY id";
    let plan = prepare(config_with_mode(sql, "scalar")).expect("native incremental lexemes");
    assert_eq!(plan.query().sql(), sql);
    assert_eq!(
        plan.driver_sql(),
        format!("{} LIMIT ?", sql.replace(":last_id", "?"))
    );
}

/// Scenario: Incremental binds follow UTF-8 text, operator/comment boundaries or trailing line comments.
/// Guarantees: Only genuine bind spans and the terminal delimiter change; all positional binds and LIMIT remain real.
#[test]
fn incremental_native_binding_preserves_comment_boundaries() {
    for (sql, mode, line_comment) in [
        (
            "SELECT id, '\u{2603} :last_id ?' AS note, 0x123 FROM events \
                WHERE id>:last_id AND 1--/**/1>0 ORDER BY id",
            "scalar",
            false,
        ),
        (
            "/* :last_id ? */ SELECT id FROM events\r\nWHERE id>:last_id \
                ORDER BY id; -- :last_id ?\r\n# trailing :last_id",
            "scalar",
            true,
        ),
        (
            "SELECT ts,id,payload FROM events \
                WHERE ts>:last_ts OR (ts=:last_ts AND id>:last_id) \
                ORDER BY ts,id; # :last_ts :last_id ?",
            "composite",
            true,
        ),
    ] {
        let plan = prepare(config_with_mode(sql, mode)).expect(sql);
        let body = sql
            .replace("id>:last_id", "id>?")
            .replace("ts>:last_ts", "ts>?")
            .replace("ts=:last_ts", "ts=?")
            .replace("ORDER BY id;", "ORDER BY id")
            .replace("ORDER BY ts,id;", "ORDER BY ts,id");
        assert_eq!(
            plan.driver_sql(),
            format!("{body}{}LIMIT ?", if line_comment { "\n" } else { " " })
        );
        let binds = Tokenizer::new(&MySqlDialect {}, plan.driver_sql())
            .tokenize()
            .expect("native tokens")
            .into_iter()
            .filter(|token| matches!(token, Token::Placeholder(_)))
            .count();
        assert_eq!(binds, plan.parameters().len());
        assert_eq!(
            plan.parameters(),
            if mode == "scalar" {
                vec![P::ScalarInt64, P::PageLimit]
            } else {
                vec![P::Timestamp, P::Timestamp, P::TieBreaker, P::PageLimit]
            }
        );
    }
}

/// Scenario: Scalar semantics change independently of credentials, TLS files and operational budgets.
/// Guarantees: Versioned fingerprints distinguish data/cursor identity but ignore harmless tuning/spacing.
#[test]
fn semantic_fingerprint_boundaries() {
    let raw = config_with_mode(SCALAR, "scalar");
    let base = prepare(raw.clone()).expect("base");
    assert_eq!(base.config_fingerprint().len(), 64);
    let mut operational = raw.clone();
    operational["query"]["statement"] = json!(format!("/* note */ {};", SCALAR.replace(' ', "\n")));
    operational["query"]["interval"] = json!("5s");
    operational["query"]["timeout"] = json!("10s");
    operational["query"]["max_rows_per_poll"] = json!(20);
    operational["query"]["fetch_size_rows"] = json!(2);
    operational["query"]["max_batch_bytes"] = json!("2MiB");
    operational["connection"]["connect_timeout"] = json!("5s");
    operational["connection"]["tls"] =
        json!({"ca_file": "new-ca.pem", "server_name_override": "new.example.test"});
    operational["checkpoint"]["directory"] = json!("new-state");
    assert_eq!(
        base.config_fingerprint(),
        prepare(operational).expect("tuning").config_fingerprint()
    );
    for (pointer, value) in [
        ("/source_id", json!("other-source")),
        ("/connection/host", json!("other.example.test")),
        ("/connection/database", json!("other_database")),
        ("/watermark/initial/value", json!(42)),
        (
            "/query/statement",
            json!(SCALAR.replace("payload", "UPPER(payload) AS payload")),
        ),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(pointer).expect("fixture field") = value;
        assert_ne!(
            base.config_fingerprint(),
            prepare(changed).expect(pointer).config_fingerprint()
        );
    }
    let mut port = raw.clone();
    port["connection"]["port"] = json!(3307);
    assert_ne!(
        base.config_fingerprint(),
        prepare(port).expect("port").config_fingerprint()
    );
    let mut bind = raw;
    bind["watermark"]["bind"] = json!("other_bind");
    bind["query"]["statement"] = json!(SCALAR.replace(":last_id", ":other_bind"));
    assert_ne!(
        base.config_fingerprint(),
        prepare(bind).expect("bind").config_fingerprint()
    );
}

/// Scenario: Either composite cursor component, bind or output mapping changes.
/// Guarantees: Checkpoint identity includes both exact initials and column/bind roles, but canonicalizes UTC.
#[test]
fn composite_fingerprint_tracks_both_cursor_components() {
    let raw = config_with_mode(COMPOSITE, "composite");
    let base = prepare(raw.clone()).expect("base");
    for (pointer, value, from, to) in [
        (
            "/watermark/timestamp/initial",
            json!("2030-01-01T00:00:00Z"),
            "",
            "",
        ),
        ("/watermark/tie_breaker/initial", json!(i64::MIN), "", ""),
        (
            "/watermark/timestamp/bind",
            json!("since"),
            ":last_ts",
            ":since",
        ),
        (
            "/watermark/tie_breaker/bind",
            json!("after_id"),
            ":last_id",
            ":after_id",
        ),
        (
            "/watermark/timestamp/column",
            json!("changed"),
            "ts",
            "changed",
        ),
        ("/watermark/tie_breaker/column", json!("key"), "id", "key"),
    ] {
        let mut changed = raw.clone();
        *changed.pointer_mut(pointer).expect("fixture field") = value;
        if !from.is_empty() {
            let sql = if from.starts_with(':') {
                COMPOSITE.replace(from, to)
            } else {
                COMPOSITE
                    .replacen(from, &format!("{from} AS `{to}`"), 1)
                    .replace(
                        "ORDER BY ts, id",
                        &format!(
                            "ORDER BY `{}`, `{}`",
                            if from == "ts" { to } else { "ts" },
                            if from == "id" { to } else { "id" }
                        ),
                    )
            };
            changed["query"]["statement"] = json!(sql);
        }
        assert_ne!(
            base.config_fingerprint(),
            prepare(changed).expect(pointer).config_fingerprint()
        );
    }
    let mut utc = raw;
    utc["watermark"]["timestamp"]["timezone"] = json!("utc");
    assert_eq!(
        base.config_fingerprint(),
        prepare(utc).expect("UTC spelling").config_fingerprint()
    );
}
