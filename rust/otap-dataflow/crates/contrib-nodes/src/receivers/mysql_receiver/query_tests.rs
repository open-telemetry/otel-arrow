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

/// Scenario: A poller moves checkpoints, changes its output name, or starts at a later cursor.
/// Guarantees: Logical identity follows the database and query, not the storage or starting point.
#[test]
fn logical_source_identity_tracks_query_range() {
    let mut raw = config(SCALAR, "scalar");
    let plan = prepare(raw.clone()).unwrap();
    raw["source_id"] = json!("renamed");
    raw["checkpoint"]["directory"] = json!("state/moved");
    raw["watermark"]["initial"]["value"] = json!(42);
    let moved = prepare(raw.clone()).unwrap();
    assert_eq!(plan.logical_source_id, moved.logical_source_id);
    assert_ne!(plan.config_fingerprint(), moved.config_fingerprint());

    raw["connection"]["database"] = json!("archive");
    assert_ne!(
        plan.logical_source_id,
        prepare(raw).unwrap().logical_source_id
    );
    let other = prepare(config(&SCALAR.replace("events", "history"), "scalar")).unwrap();
    assert_ne!(plan.logical_source_id, other.logical_source_id);
}

/// Scenario: An operator declares a principal and schema, then revises their visibility.
/// Guarantees: Each context change invalidates both logical identity and checkpoint compatibility.
#[test]
fn source_context_changes_both_identities() {
    let mut raw = config(SCALAR, "scalar");
    let legacy = prepare(raw.clone()).unwrap();
    raw["source_context"] = json!({"principal": "reader", "schema": "events"});
    let declared = prepare(raw.clone()).unwrap();
    raw["source_context"]["revision"] = json!("2");
    let revised = prepare(raw).unwrap();
    for other in [legacy, revised] {
        assert_ne!(declared.logical_source_id, other.logical_source_id);
        assert_ne!(declared.config_fingerprint(), other.config_fingerprint());
    }
}

/// Scenario: An event-time alias names an integer cursor or tie-breaker with different casing.
/// Guarantees: The receiver rejects the conflict before connecting to MySQL.
#[test]
fn event_time_column_rejects_integer_keys() {
    for (sql, mode) in [(SCALAR, "scalar"), (COMPOSITE, "composite")] {
        let mut raw = config(sql, mode);
        raw["query"]["event_time_column"] = json!("ID");
        assert!(serde_json::from_value::<MySqlReceiverConfig>(raw).is_err());
    }
}

/// Scenario: An event-time alias is malformed or at the MySQL result alias limit.
/// Guarantees: Invalid aliases fail before connection while 256-character aliases remain valid.
#[test]
fn event_time_column_alias_validation() {
    let mut raw = config("SELECT created_at FROM events", "snapshot");
    for name in [
        json!(null),
        json!(" "),
        json!("a\nb"),
        json!("x".repeat(257)),
    ] {
        raw["query"]["event_time_column"] = name;
        assert!(serde_json::from_value::<MySqlReceiverConfig>(raw.clone()).is_err());
    }
    raw["query"]["event_time_column"] = json!("x".repeat(256));
    assert!(prepare(raw).is_ok());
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

/// Scenario: MySQL bit and hex literals contain quote or escape sequences that diverge from sqlparser.
/// Guarantees: Malformed byte/hex literals that could hide SQL are rejected while valid bit/hex literals pass.
#[test]
fn bit_and_hex_literals_cannot_smuggle_sql() {
    let smuggled_incremental = r#"SELECT e.id, b'01''p\'' FROM events e WHERE SLEEP(5) OR /*' AS x FROM events e WHERE e.id > /**/ :last_id ORDER BY e.id"#;
    assert!(prepare(config(smuggled_incremental, "scalar")).is_err());

    let smuggled_snapshot = r#"WITH c AS (SELECT 1 AS b) SELECT b"\"" FROM c WHERE GET_LOCK('x', 10) INTO OUTFILE '/tmp/out' -- ""#;
    assert!(prepare(config(smuggled_snapshot, "snapshot")).is_err());

    let smuggled_hex = r#"SELECT X'01''p\'' FROM events WHERE SLEEP(1) -- '"#;
    assert!(prepare(config(smuggled_hex, "snapshot")).is_err());

    for valid in [
        "SELECT b'0101', B'', 0b0101, X'1A2B', 0x123 FROM events",
        "SELECT id, b'01', X'AB', 0x123 FROM events WHERE id > :last_id ORDER BY id",
    ] {
        let mode = if valid.contains(":last_id") {
            "scalar"
        } else {
            "snapshot"
        };
        assert!(prepare(config(valid, mode)).is_ok(), "{valid}");
    }
}

/// Scenario: MySQL string-literal aliases or backtick-escaped identifiers interact with ORDER BY and metadata.
/// Guarantees: String-literal aliases cannot shadow cursor ordering and backtick-escaped cursor columns unescape to live names.
#[test]
fn alias_unescaping_and_backtick_cursors_match_mysql() {
    let mut shadowing = config(
        r#"SELECT id AS cursor_id, bad_col AS "\i\d" FROM events WHERE id > :last_id ORDER BY id"#,
        "scalar",
    );
    shadowing["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(shadowing).is_err());

    let mut backtick = config(
        "SELECT `a``b`, payload FROM events WHERE `a``b` > :last_id ORDER BY `a``b`",
        "scalar",
    );
    backtick["watermark"]["column"] = json!("a`b");
    let plan = prepare(backtick).expect("backtick-escaped cursor column should unescape");
    let col = |name: &str| ColumnMetadata {
        name: name.into(),
        source_type: "BIGINT".into(),
        nullable: false,
    };
    assert!(plan.validate_columns(&[col("a`b"), col("payload")]).is_ok());
}

/// Scenario: A non-LATERAL derived table in MySQL references a cursor-dependent grandparent query, or an inner differently-cased CTE tries to shadow an outer paginated CTE.
/// Guarantees: Both cursor-dependent nested pagination patterns fail closed while genuinely independent derived limits remain accepted.
#[test]
fn mysql_nested_pagination_tracks_grandparent_and_cte_case() {
    let grandparent_dependent = "\
        SELECT e.id \
        FROM events e CROSS JOIN (SELECT :last_id AS mark) p \
        WHERE e.id > :last_id AND EXISTS ( \
            SELECT 1 FROM ( \
                SELECT n.id FROM events n \
                WHERE n.id > p.mark ORDER BY n.id LIMIT 2 OFFSET 1 \
            ) cut WHERE cut.id = e.id \
        ) ORDER BY e.id";
    assert!(prepare(config(grandparent_dependent, "scalar")).is_err());

    let grandparent_independent = "\
        SELECT e.id \
        FROM events e CROSS JOIN (SELECT 1 AS mark) p \
        WHERE e.id > :last_id AND EXISTS ( \
            SELECT 1 FROM ( \
                SELECT n.id FROM events n \
                WHERE n.id > p.mark ORDER BY n.id LIMIT 2 OFFSET 1 \
            ) cut WHERE cut.id = e.id \
        ) ORDER BY e.id";
    assert!(prepare(config(grandparent_independent, "scalar")).is_ok());

    let cte_case_shadow = "\
        WITH e AS (SELECT id FROM events WHERE id > :last_id LIMIT 5) \
        SELECT id FROM ( \
            WITH E AS (SELECT 1 AS id) \
            SELECT id FROM e \
        ) sub WHERE id > :last_id ORDER BY id";
    assert!(prepare(config(cte_case_shadow, "scalar")).is_err());

    let cte_exact_shadow = "\
        WITH e AS (SELECT id FROM events WHERE id > :last_id LIMIT 5) \
        SELECT id FROM ( \
            WITH e AS (SELECT 1 AS id) \
            SELECT id FROM e \
        ) sub WHERE id > :last_id ORDER BY id";
    assert!(prepare(config(cte_exact_shadow, "scalar")).is_ok());
}

/// Scenario: Valid MySQL SQL triggers mysql_common's named-parameter scanner bug on `-'`.
/// Guarantees: Preparation fails closed rather than letting the driver silently rewrite a string literal.
#[test]
fn rejects_sql_that_driver_named_param_parser_would_rewrite() {
    let rewritten = "SELECT 1-'2' AS n, ':tag' AS label";
    assert!(prepare(config(rewritten, "snapshot")).is_err());

    let safe = "SELECT 1 - '2' AS n, ':tag' AS label";
    let plan = prepare(config(safe, "snapshot")).expect("spaced subtraction stays byte-identical");
    let parsed = mysql_common::named_params::ParsedNamedParams::parse(plan.driver_sql().as_bytes())
        .expect("no mixed params");
    assert!(parsed.params().is_empty());
    assert_eq!(parsed.query(), plan.driver_sql().as_bytes());
}

/// Scenario: Inner non-recursive CTE reuses the name of an outer cursor-dependent paginated CTE in MySQL.
/// Guarantees: Self-reference resolves outward in MySQL 8.4 and fails pagination validation instead of shadowing.
#[test]
fn mysql_non_recursive_cte_does_not_shadow_outer_paginated_cte() {
    let sql = "\
        WITH e AS (SELECT id FROM events WHERE id > :last_id ORDER BY id LIMIT 2 OFFSET 1) \
        SELECT id FROM ( \
            WITH e AS (SELECT id FROM e) \
            SELECT id FROM e \
        ) d WHERE id > :last_id ORDER BY id";
    assert!(prepare(config(sql, "scalar")).is_err());
}

/// Scenario: Non-ASCII aliases could fold onto ASCII or Unicode cursor names in MySQL ORDER BY.
/// Guarantees: Bare ORDER BY fails closed when a non-ASCII alias denotes another expression, while qualified ORDER BY passes.
#[test]
fn mysql_unicode_aliases_cannot_shadow_cursor_ordering() {
    let mut turkish_i = config(
        "SELECT id AS cursor_id, bad_col AS \u{0130}d FROM events WHERE id > :last_id ORDER BY id",
        "scalar",
    );
    turkish_i["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(turkish_i).is_err());

    let mut umlaut = config(
        "SELECT `\u{00e4}` AS cursor_id, priority AS `\u{00c4}` FROM events WHERE `\u{00e4}` > :last_id ORDER BY `\u{00e4}`",
        "scalar",
    );
    umlaut["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(umlaut).is_err());

    let mut qualified = config(
        "SELECT events.`\u{00e4}` AS cursor_id, priority AS `\u{00c4}` FROM events WHERE events.`\u{00e4}` > :last_id ORDER BY events.`\u{00e4}`",
        "scalar",
    );
    qualified["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(qualified).is_ok());
}

/// Scenario: MySQL `--` comments are followed by non-ASCII Unicode whitespace rather than ASCII whitespace.
/// Guarantees: Non-ASCII whitespace after `--` is rejected while ASCII space and tab comments remain accepted.
#[test]
fn mysql_dash_comment_rejects_unicode_whitespace() {
    let nbsp_snapshot = "WITH c AS (SELECT 0 AS `\u{00a0}`) SELECT 1 FROM c WHERE 1--\u{00a0}+ GET_LOCK('x', 10) FOR UPDATE";
    assert!(prepare(config(nbsp_snapshot, "snapshot")).is_err());

    let em_space_incremental =
        "SELECT id FROM events WHERE id > :last_id ORDER BY id--\u{2003}delta";
    assert!(prepare(config(em_space_incremental, "scalar")).is_err());

    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id ORDER BY id -- ok",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id ORDER BY id --\tok",
            "scalar"
        ))
        .is_ok()
    );
}

/// Scenario: Quoted MySQL hex literals use backslash escapes or odd digit counts.
/// Guarantees: Raw span validation rejects invalid quoted hex literals while preserving valid even quoted hex and odd `0x` literals.
#[test]
fn mysql_hex_literals_validate_raw_span_and_parity() {
    assert!(prepare(config(r#"SELECT X'\41'"#, "snapshot")).is_err());
    assert!(prepare(config("SELECT X'F'", "snapshot")).is_err());
    assert!(prepare(config("SELECT X'', X'41', x'0aFF', 0xF, 0x123", "snapshot")).is_ok());

    let hex_ident_split = "SELECT e.id FROM events e \
        LEFT JOIN (SELECT 0 AS `0x1where`) c ON 0x1where + 1 AND e.id > :last_id ORDER BY e.id";
    assert!(prepare(config(hex_ident_split, "scalar")).is_err());
}

/// Scenario: MySQL WITH RECURSIVE forward CTE references, bare session variables, and unquoted 0b bit literals.
/// Guarantees: Forward CTEs cannot shadow outer paginated CTEs, bare `@k` cannot satisfy ORDER BY, and `0b1` is treated as a literal rather than an alias.
#[test]
fn mysql_recursive_cte_session_var_and_bit_literal_guards() {
    let forward_cte = "\
        WITH e AS (SELECT id FROM events WHERE id > :last_id ORDER BY id LIMIT 1 OFFSET 1) \
        SELECT id FROM ( \
            WITH RECURSIVE a AS (SELECT id FROM e), e AS (SELECT 0 AS id) \
            SELECT id FROM a \
        ) d WHERE id > :last_id ORDER BY id";
    assert!(prepare(config(forward_cte, "scalar")).is_err());

    let session_var_order = "SELECT id, id AS `@k` FROM events WHERE id > :last_id ORDER BY @k";
    assert!(prepare(config(session_var_order, "scalar")).is_err());

    let quoted_at_order = "SELECT id, id AS `@k` FROM events WHERE id > :last_id ORDER BY `@k`";
    assert!(prepare(config(quoted_at_order, "scalar")).is_ok());

    let mut bit_literal_order = config(
        "SELECT id AS `0b1`, payload FROM events WHERE id > :last_id ORDER BY 0b1",
        "scalar",
    );
    bit_literal_order["watermark"]["column"] = json!("0b1");
    assert!(prepare(bit_literal_order).is_err());

    let mut quoted_bit_order = config(
        "SELECT id AS `0b1`, payload FROM events WHERE id > :last_id ORDER BY `0b1`",
        "scalar",
    );
    quoted_bit_order["watermark"]["column"] = json!("0b1");
    assert!(prepare(quoted_bit_order).is_ok());
}

/// Scenario: Dotted MySQL session variables, bare built-in functions, and decimal/exponent lexer divergences.
/// Guarantees: Dotted `@` variables and bare built-ins cannot satisfy cursor ordering, and numeric-keyword merges or `L` suffixes are rejected.
#[test]
fn mysql_dotted_session_vars_bare_builtins_and_numeric_boundaries() {
    let dotted_var =
        "SELECT `@e`.id, payload FROM events AS `@e` WHERE `@e`.id > :last_id ORDER BY @e.id";
    assert!(prepare(config(dotted_var, "scalar")).is_err());

    let quoted_dotted =
        "SELECT `@e`.id, payload FROM events AS `@e` WHERE `@e`.id > :last_id ORDER BY `@e`.id";
    assert!(prepare(config(quoted_dotted, "scalar")).is_ok());

    let bare_builtin =
        "SELECT id, id AS `CURRENT_USER` FROM events WHERE id > :last_id ORDER BY CURRENT_USER";
    assert!(prepare(config(bare_builtin, "scalar")).is_err());

    let quoted_builtin =
        "SELECT id, id AS `CURRENT_USER` FROM events WHERE id > :last_id ORDER BY `CURRENT_USER`";
    assert!(prepare(config(quoted_builtin, "scalar")).is_ok());

    let decimal_keyword =
        "SELECT id, payload FROM events WHERE id > :last_id AND 1.0or + 1 ORDER BY id";
    assert!(prepare(config(decimal_keyword, "scalar")).is_err());

    let post_dot_exponent = "SELECT e.id FROM events e \
        LEFT JOIN (SELECT 0 AS `1e1where`) c ON c.1e1where + 1 AND e.id > :last_id ORDER BY e.id";
    assert!(prepare(config(post_dot_exponent, "scalar")).is_err());

    let long_suffix = "SELECT 1e1L FROM events";
    assert!(prepare(config(long_suffix, "snapshot")).is_err());
}

/// Scenario: Prefix BINARY precedence, unaliased dotted system variables, and snapshot string aliases.
/// Guarantees: Prefix BINARY binds tightly so OR bypasses fail, unaliased `@@session.*` cannot shadow ORDER BY, and snapshots accept string aliases.
#[test]
fn mysql_binary_prefix_precedence_and_snapshot_string_aliases() {
    for bypass in [
        "SELECT id, payload FROM events WHERE id > :last_id AND BINARY 0 OR 1 ORDER BY id",
        "SELECT id, payload FROM events WHERE id > :last_id AND BINARY 'a' = 'a' OR 1 ORDER BY id",
        "SELECT id, payload FROM events WHERE id > :last_id AND BINARY (0) OR 1 ORDER BY id",
    ] {
        assert!(prepare(config(bypass, "scalar")).is_err(), "{bypass}");
    }
    assert!(
        prepare(config(
            "SELECT id, payload FROM events WHERE id > :last_id AND BINARY payload = 'a' ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT id, CAST(payload AS BINARY(8)) AS b FROM events WHERE id > :last_id ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );

    let mut sys_var_shadow = config(
        "SELECT `@@session.time_zone` AS cursor_id, @@session.time_zone \
         FROM events WHERE `@@session.time_zone` > :last_id ORDER BY `@@session.time_zone`",
        "scalar",
    );
    sys_var_shadow["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(sys_var_shadow).is_err());

    assert!(prepare(config("SELECT 1 AS 'value'", "snapshot")).is_ok());

    let bang_snapshot = prepare(config("SELECT !0 AS enabled", "snapshot")).unwrap();
    assert_eq!(bang_snapshot.driver_sql(), "SELECT !0 AS enabled");
    let bang_filter = "SELECT id FROM events WHERE id > :last_id AND !archived ORDER BY id";
    let bang_plan = prepare(config(bang_filter, "scalar")).unwrap();
    assert_eq!(
        bang_plan.driver_sql(),
        format!("{}\nLIMIT ?", bang_filter.replace(":last_id", "?"))
    );
    // Prefix `!` binds tighter than `>` in MySQL 8.4 (`(!id) > :last_id`), so it is not a valid cursor guard.
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE !id > :last_id ORDER BY id",
            "scalar"
        ))
        .is_err()
    );
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id AND !0 = 1 ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    let double_bang = prepare(config("SELECT !!0 AS enabled", "snapshot")).unwrap();
    assert_eq!(double_bang.driver_sql(), "SELECT !!0 AS enabled");
    let bang_tilde = prepare(config("SELECT !~0 AS flag", "snapshot")).unwrap();
    assert_eq!(bang_tilde.driver_sql(), "SELECT !~0 AS flag");
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id AND !!archived ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id AND payload !~ 'x' ORDER BY id",
            "scalar"
        ))
        .is_err()
    );
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id AND payload !~* 'x' ORDER BY id",
            "scalar"
        ))
        .is_err()
    );
}

/// Scenario: Unaliased expressions, wildcards, or Unicode-colliding live column names attempt to shadow bare ORDER BY.
/// Guarantees: Ambiguous bare ORDER BY fails closed while qualified ORDER BY and non-colliding function/numeric projections remain accepted.
#[test]
fn mysql_unnamed_projections_and_unicode_metadata_cannot_shadow_order() {
    for shadowed in [
        "SELECT '\u{0130}d', e.id AS id FROM events e WHERE e.id > :last_id ORDER BY id",
        "SELECT e.id, 0 + (e.id = 1) + LENGTH('\u{0130}'), e.id AS `0 + (e.id = 1) + length('i')` \
         FROM events e WHERE e.id > :last_id ORDER BY `0 + (e.id = 1) + length('i')`",
        "SELECT v.*, v.id AS id FROM v WHERE v.id > :last_id ORDER BY id",
        "SELECT NAME_CONST('id', 1), e.id AS id FROM events e WHERE e.id > :last_id ORDER BY id",
    ] {
        assert!(prepare(config(shadowed, "scalar")).is_err(), "{shadowed}");
    }
    assert!(
        prepare(config(
            "SELECT v.*, v.id AS id FROM v WHERE v.id > :last_id ORDER BY v.id",
            "scalar"
        ))
        .is_ok()
    );
    let plan = prepare(config(SCALAR, "scalar")).unwrap();
    let col = |name: &str| ColumnMetadata {
        name: name.into(),
        source_type: "BIGINT".into(),
        nullable: false,
    };
    assert!(
        plan.validate_columns(&[col("id"), col("\u{0130}d")])
            .is_err()
    );
    assert!(
        plan.validate_columns(&[col("\u{0130}d"), col("payload")])
            .is_err()
    );
    assert!(plan.validate_columns(&[col("id"), col("payload")]).is_ok());

    let snapshot_eszett = prepare(config(
        "SELECT 1 AS `\u{00df}`, 2 AS `\u{1e9e}`",
        "snapshot",
    ))
    .unwrap();
    assert!(
        snapshot_eszett
            .validate_columns(&[col("\u{00df}"), col("\u{1e9e}")])
            .is_ok()
    );

    let mut leading_space_alias = config(
        "SELECT (id = 1) AS ` id`, id AS cursor_id FROM events WHERE id > :last_id ORDER BY id",
        "scalar",
    );
    leading_space_alias["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(leading_space_alias).is_err());

    let mut leading_vtab_alias = config(
        "SELECT -id AS `\u{000b}id`, id AS cursor_id FROM events WHERE id > :last_id ORDER BY id",
        "scalar",
    );
    leading_vtab_alias["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(leading_vtab_alias).is_err());

    let mut false_space_order = config(
        "SELECT e.real_id AS cursor_id, e.real_id AS ` id` FROM events e WHERE e.real_id > :last_id ORDER BY ` id`",
        "scalar",
    );
    false_space_order["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(false_space_order).is_err());

    let nbsp_ident = "SELECT 1 FROM events WHERE flag\u{00a0}";
    let nbsp_with_semi = "SELECT 1 FROM events WHERE flag\u{00a0};";
    assert_eq!(
        prepare(config(nbsp_ident, "snapshot"))
            .unwrap()
            .driver_sql(),
        nbsp_ident
    );
    assert_eq!(
        prepare(config(nbsp_with_semi, "snapshot"))
            .unwrap()
            .driver_sql(),
        nbsp_ident
    );

    let mut wildcard_space_cursor = config(
        "SELECT e.*, e.seq AS ` id` FROM events AS e WHERE e.seq > :last_id ORDER BY e.seq",
        "scalar",
    );
    wildcard_space_cursor["watermark"]["column"] = json!(" id");
    assert!(prepare(wildcard_space_cursor.clone()).is_err());
    wildcard_space_cursor["watermark"]["column"] = json!("id");
    assert!(prepare(wildcard_space_cursor).is_ok());

    let a256 = "a".repeat(256);
    let a257 = format!("{a256}x");
    let mut long_alias = config(
        &format!(
            "WITH sub AS (SELECT id AS {a256}, -id AS bad_col FROM events) \
             SELECT {a256} AS cursor_id, (bad_col + 0) AS {a257} \
             FROM sub WHERE {a256} > :last_id ORDER BY {a256}"
        ),
        "scalar",
    );
    long_alias["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(long_alias).is_err());

    let having_alias_corr = "\
        SELECT e.id, :last_id AS mark FROM events e \
        WHERE e.id > :last_id \
        HAVING EXISTS ( \
            SELECT 1 FROM ( \
                SELECT n.id FROM events n WHERE n.id > mark ORDER BY n.id LIMIT 2 OFFSET 1 \
            ) cut WHERE cut.id = e.id \
        ) ORDER BY e.id";
    assert!(prepare(config(having_alias_corr, "scalar")).is_err());

    let select_alias_corr = "\
        SELECT id FROM ( \
            SELECT e.id, :last_id AS mark, \
                (SELECT n.id FROM events n WHERE n.id > mark ORDER BY n.id LIMIT 1 OFFSET 1) AS cut_id \
            FROM events e \
        ) sub WHERE id > :last_id AND id = cut_id ORDER BY id";
    assert!(prepare(config(select_alias_corr, "scalar")).is_err());

    let independent_where_limit = "\
        SELECT e.id, :last_id AS mark FROM events e \
        WHERE e.id > :last_id AND EXISTS (SELECT 1 FROM events n ORDER BY n.id LIMIT 1) \
        ORDER BY e.id";
    assert!(prepare(config(independent_where_limit, "scalar")).is_ok());

    let independent_join_on_limit = "\
        SELECT e.id, :last_id AS mark FROM events AS e \
        JOIN kinds AS k ON k.id = (SELECT 1 LIMIT 1) \
        WHERE e.id > :last_id ORDER BY e.id";
    assert!(prepare(config(independent_join_on_limit, "scalar")).is_ok());

    let dependent_join_on_limit = "\
        SELECT e.id, :last_id AS mark FROM events AS e \
        JOIN kinds AS k ON k.id = (SELECT :last_id LIMIT 1) \
        WHERE e.id > :last_id ORDER BY e.id";
    assert!(prepare(config(dependent_join_on_limit, "scalar")).is_err());

    let mut niladic_temporal_shadow = config(
        "SELECT CURRENT_TIMESTAMP, e.id AS `CURRENT_TIMESTAMP`, e.id AS cursor_id \
         FROM events e WHERE e.id > :last_id ORDER BY `CURRENT_TIMESTAMP`",
        "scalar",
    );
    niladic_temporal_shadow["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(niladic_temporal_shadow).is_err());

    assert!(
        prepare(config(
            "SELECT id, CURRENT_TIMESTAMP FROM events WHERE id > :last_id ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT id, UTC_TIMESTAMP FROM events WHERE id > :last_id ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    let mut utc_shadow = config(
        "SELECT UTC_TIMESTAMP, e.id AS `UTC_TIMESTAMP`, e.id AS cursor_id \
         FROM events e WHERE e.id > :last_id ORDER BY `UTC_TIMESTAMP`",
        "scalar",
    );
    utc_shadow["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(utc_shadow).is_err());

    let mut utc_aliased_cursor = config(
        "SELECT id AS cursor_id, UTC_TIMESTAMP FROM events WHERE id > :last_id ORDER BY id",
        "scalar",
    );
    utc_aliased_cursor["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(utc_aliased_cursor).is_ok());

    assert!(
        prepare(config(
            "SELECT e.id, :last_id AS previous, (SELECT 1 LIMIT 1) AS fixed \
             FROM events AS e WHERE e.id > :last_id ORDER BY e.id",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT e.id, :last_id AS previous, \
             (SELECT k.id FROM kinds AS k ORDER BY k.id LIMIT 1) AS first_kind \
             FROM events AS e WHERE e.id > :last_id ORDER BY e.id",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT e.id, :last_id AS previous, (SELECT previous LIMIT 1) AS dep \
             FROM events AS e WHERE e.id > :last_id ORDER BY e.id",
            "scalar"
        ))
        .is_err()
    );

    let mut rollup_shadow = config(
        "SELECT e.bad AS id, e.id AS cursor_id FROM events AS e \
         WHERE e.id > :last_id GROUP BY e.bad, e.id WITH ROLLUP ORDER BY e.id",
        "scalar",
    );
    rollup_shadow["watermark"]["column"] = json!("cursor_id");
    assert!(prepare(rollup_shadow).is_err());

    assert!(
        prepare(config(
            "SELECT e.id, 0 FROM events AS e WHERE e.id > :last_id ORDER BY `id`",
            "scalar"
        ))
        .is_ok()
    );
    assert!(
        prepare(config(
            "SELECT e.id, 0 FROM events AS e WHERE e.id > :last_id ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
    let mod_filter = "SELECT id FROM events WHERE id > :last_id AND id MOD 2 = 0 ORDER BY id";
    let mod_plan = prepare(config(mod_filter, "scalar")).unwrap();
    assert_eq!(
        mod_plan.driver_sql(),
        format!("{}\nLIMIT ?", mod_filter.replace(":last_id", "?"))
    );
    assert!(
        prepare(config(
            "SELECT id FROM events WHERE id > :last_id AND MOD(id, 2) = 0 ORDER BY id",
            "scalar"
        ))
        .is_ok()
    );
}
