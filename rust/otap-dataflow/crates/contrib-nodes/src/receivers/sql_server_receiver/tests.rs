// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{SqlServerConnectionConfig, SqlServerParameter as Parameter, SqlServerReceiverConfig};
use otel_arrow_dfe_scraper::database::{
    ColumnMetadata, CompiledWatermark, MAX_QUERY_BYTES, ScalarValue,
};
use serde_json::{Value, json};
use std::time::Duration;

fn composite() -> Value {
    json!({
        "source_id": "sql-events",
        "connection": {
            "host": "sql.example.test",
            "database": "telemetry"
        },
        "query": {
            "statement": "SELECT EVENT_ID, EVENT_TS, PAYLOAD FROM dbo.EVENTS \
                WHERE EVENT_TS > @last_timestamp \
                OR (EVENT_TS = @last_timestamp AND EVENT_ID > @last_id) \
                ORDER BY EVENT_TS ASC, EVENT_ID ASC",
            "max_rows_per_poll": 1000,
            "max_batch_bytes": "4MiB"
        },
        "watermark": {
            "mode": "composite",
            "timestamp": {
                "column": "EVENT_TS", "bind": "last_timestamp",
                "initial": "2026-01-01T00:00:00Z", "timezone": "UTC"
            },
            "tie_breaker": {
                "column": "EVENT_ID", "bind": "last_id", "initial": 0
            }
        },
        "checkpoint": {
            "directory": "state/sql-server",
            "on_nack": "rewind",
            "nack_backoff": "1s",
            "max_consecutive_failures": 5
        }
    })
}

fn scalar(initial: Value) -> Value {
    let mut config = composite();
    config["query"]["statement"] = json!(
        "SELECT EVENT_ID, PAYLOAD FROM dbo.EVENTS WHERE EVENT_ID > @last_key ORDER BY EVENT_ID"
    );
    config["watermark"] = json!({
        "mode": "scalar", "column": "EVENT_ID", "bind": "last_key", "initial": initial
    });
    config
}

fn snapshot(statement: &str) -> Value {
    let mut config = composite();
    config["query"]["statement"] = json!(statement);
    config["watermark"] = json!({"mode":"snapshot"});
    config
}

fn parse(value: Value) -> SqlServerReceiverConfig {
    serde_json::from_value(value).expect("valid configuration")
}

fn rejects(value: Value) {
    assert!(serde_json::from_value::<SqlServerReceiverConfig>(value).is_err());
}

fn driver_sql(config: &SqlServerReceiverConfig) -> String {
    let names = match config.query().watermark() {
        CompiledWatermark::Snapshot => vec!["result"],
        CompiledWatermark::Scalar(cursor) => vec![cursor.column.as_str()],
        CompiledWatermark::Composite(cursor) => vec![
            cursor.timestamp_column.as_str(),
            cursor.tie_breaker_column.as_str(),
        ],
    };
    let columns = names
        .into_iter()
        .map(|name| ColumnMetadata {
            name: name.into(),
            source_type: "bigint".into(),
            nullable: true,
        })
        .collect::<Vec<_>>();
    config
        .statement()
        .driver_sql(config.query(), &columns)
        .unwrap()
}

/// Scenario: SQL Server labels, state paths, host case, or initial positions change.
/// Guarantees: Logical identity ignores deployment details and overlapping start positions while retaining endpoint and canonical SQL semantics.
#[test]
fn logical_identity_is_path_independent() {
    let original = parse(composite());
    let mut changed = composite();
    changed["source_id"] = "another-label".into();
    changed["checkpoint"]["directory"] = "another-state-dir".into();
    changed["connection"]["host"] = "SQL.EXAMPLE.TEST".into();
    changed["watermark"]["tie_breaker"]["initial"] = 100.into();
    assert_eq!(
        original.logical_source_id(),
        parse(changed).logical_source_id()
    );
    let mut changed = composite();
    changed["connection"]["database"] = "another-database".into();
    assert_ne!(
        original.logical_source_id(),
        parse(changed).logical_source_id()
    );
    let mut changed = composite();
    changed["query"]["statement"] =
        format!("  {} ; ", changed["query"]["statement"].as_str().unwrap()).into();
    assert_eq!(
        original.logical_source_id(),
        parse(changed).logical_source_id()
    );
}

/// Scenario: SQL Server principal, default schema, or visibility revision is explicitly declared.
/// Guarantees: Context introduction and changes invalidate saved-progress compatibility for every watermark mode.
#[test]
fn source_context_invalidates_progress() {
    for mut raw in [
        composite(),
        scalar(json!({"type":"int64","value":0})),
        snapshot("SELECT PAYLOAD FROM dbo.EVENTS"),
    ] {
        let legacy = parse(raw.clone());
        raw["source_context"] = json!({"principal":"reader","schema":"dbo"});
        let contextual = parse(raw.clone());
        assert_ne!(legacy.config_fingerprint(), contextual.config_fingerprint());
        assert_ne!(legacy.logical_source_id(), contextual.logical_source_id());
        for field in ["principal", "schema", "revision"] {
            let mut changed = raw.clone();
            changed["source_context"][field] = "changed".into();
            let changed = parse(changed);
            assert_ne!(
                contextual.config_fingerprint(),
                changed.config_fingerprint()
            );
            assert_ne!(contextual.logical_source_id(), changed.logical_source_id());
        }
    }
}

/// Scenario: A SQL Server integer cursor query projects an independent event timestamp.
/// Guarantees: Event-time configuration preserves checkpoint identity and rejects blank names.
#[test]
fn scalar_event_time_column_is_independent_of_sql_server_cursor() {
    let mut raw = scalar(json!({"type": "int64", "value": 0}));
    raw["query"]["statement"] = json!(
        "SELECT EVENT_ID, EVENT_TS FROM dbo.EVENTS WHERE EVENT_ID > @last_key ORDER BY EVENT_ID"
    );
    let original = parse(raw.clone());
    raw["query"]["event_time_column"] = json!("EVENT_TS");
    let config = parse(raw.clone());
    assert_eq!(
        config.query().output().timestamp_column.as_deref(),
        Some("EVENT_TS")
    );
    assert_eq!(config.query().output().validation_columns, ["EVENT_ID"]);
    assert_eq!(config.config_fingerprint(), original.config_fingerprint());
    raw["query"]["event_time_column"] = json!(" ");
    rejects(raw.clone());
    raw["query"]["event_time_column"] = json!(null);
    rejects(raw.clone());
    raw["query"]["event_time_column"] = json!("event_id");
    rejects(raw);
}

/// Scenario: An explicit SQL Server event alias is blank, oversized, or contains controls.
/// Guarantees: Shared blank-name errors precede vendor checks, which still enforce 128 UTF-16 units and reject controls.
#[test]
fn event_time_alias_validation_preserves_shared_and_vendor_rules() {
    let mut raw = snapshot("SELECT CREATED_AT AS EVENT_TS FROM dbo.EVENTS");
    for name in ["", " "] {
        raw["query"]["event_time_column"] = json!(name);
        let error = serde_json::from_value::<SqlServerReceiverConfig>(raw.clone())
            .expect_err("blank alias");
        assert_eq!(
            error.to_string(),
            "query.event_time_column names must not be empty"
        );
    }
    for name in [
        "x".repeat(129),
        "\u{1f680}".repeat(65),
        "EVENT\nTS".into(),
        "EVENT\0TS".into(),
    ] {
        raw["query"]["event_time_column"] = json!(name);
        let error = serde_json::from_value::<SqlServerReceiverConfig>(raw.clone())
            .expect_err("invalid vendor alias");
        assert_eq!(
            error.to_string(),
            "SQL Server result names must contain 1..128 UTF-16 units without control characters",
        );
    }
    for name in ["x".repeat(128), "\u{1f680}".repeat(64)] {
        raw["query"]["statement"] = json!(format!("SELECT CREATED_AT AS [{name}] FROM dbo.EVENTS"));
        raw["query"]["event_time_column"] = json!(name);
        assert!(serde_json::from_value::<SqlServerReceiverConfig>(raw.clone()).is_ok());
    }
}

/// Scenario: A SQL Server snapshot projects a timestamp alias without defining a cursor.
/// Guarantees: The alias becomes the event-time column without changing snapshot checkpoint identity.
#[test]
fn snapshot_event_time_column_preserves_sql_server_checkpoint_identity() {
    let mut raw = snapshot("SELECT CREATED_AT AS EVENT_TS FROM dbo.EVENTS");
    let original = parse(raw.clone());
    raw["query"]["event_time_column"] = json!("EVENT_TS");
    let config = parse(raw.clone());
    assert_eq!(
        config.query().output().timestamp_column.as_deref(),
        Some("EVENT_TS")
    );
    assert!(matches!(
        config.query().watermark(),
        CompiledWatermark::Snapshot
    ));
    assert_eq!(config.config_fingerprint(), original.config_fingerprint());
}

/// Scenario: A composite cursor pages by update time while logs use creation time.
/// Guarantees: An explicit result alias overrides the event timestamp without changing
/// the cursor or checkpoint identity; the integer tie-breaker cannot supply event time.
#[test]
fn composite_event_time_column_preserves_sql_server_checkpoint_identity() {
    let mut raw = composite();
    raw["query"]["statement"] = json!(
        raw["query"]["statement"]
            .as_str()
            .unwrap()
            .replace("PAYLOAD", "CREATED_AT AS EVENT_TIME")
    );
    let original = parse(raw.clone());
    raw["query"]["event_time_column"] = json!("EVENT_TIME");
    let config = parse(raw.clone());
    assert_eq!(
        config.query().output().timestamp_column.as_deref(),
        Some("EVENT_TIME")
    );
    assert_eq!(
        config.query().watermark().initial(),
        original.query().watermark().initial()
    );
    assert_eq!(driver_sql(&config), driver_sql(&original));
    assert_eq!(config.config_fingerprint(), original.config_fingerprint());
    raw["query"]["event_time_column"] = json!("event_id");
    rejects(raw);
}

/// Scenario: The documented composite query omits optional operating settings.
/// Guarantees: Shared defaults survive and typed cursor slots precede a bound TOP limit.
#[test]
fn composite_defaults_and_native_binding_plan() {
    let config = parse(composite());
    assert_eq!(config.source_id(), "sql-events");
    assert_eq!(config.connection().host(), "sql.example.test");
    assert_eq!(config.connection().port(), 1433);
    assert_eq!(config.connection().database(), "telemetry");
    assert_eq!(
        config.connection().connect_timeout(),
        Duration::from_secs(10)
    );
    assert!(config.connection().ca_file().is_none());
    assert!(config.connection().tls_enabled());
    assert!(!config.connection().trust_server_certificate());
    assert!(config.connection().server_name_override().is_none());
    assert_eq!(config.query().interval(), Duration::from_secs(60));
    assert_eq!(config.query().timeout(), Duration::from_secs(30));
    assert_eq!(config.query().fetch_size_rows(), 300);
    assert_eq!(config.query().max_batch_bytes(), 4 * 1024 * 1024);
    assert_eq!(config.query().catch_up().max_pages, 32);
    assert_eq!(config.checkpoint().max_consecutive_failures, 5);
    assert_eq!(config.page_limit(), 1001);
    assert_eq!(
        config.statement().parameters(),
        [
            Parameter::Timestamp,
            Parameter::TieBreaker,
            Parameter::PageLimit
        ]
    );
    let sql = driver_sql(&config);
    assert!(sql.contains("SELECT TOP (@P3) EVENT_ID"));
    assert!(sql.contains("EVENT_TS > @P1"));
    assert!(sql.contains("EVENT_ID > @P2"));
    assert!(!sql.contains("IS NULL"));
    assert!(config.query().sql().contains("@last_timestamp"));
    assert!(!sql.contains("2026"));
}

/// Scenario: Unchanged configurations reopen checkpoints created by the original SQL Server receiver.
/// Guarantees: Frozen v1 identity payloads preserve all three modes without cursor resets or new directories.
#[test]
fn original_fingerprints_reopen_committed_checkpoints() {
    use otel_arrow_dfe_scraper::database::Cursor;
    use otel_arrow_dfe_scraper::{CheckpointStore, SourceLease};
    // Frozen serialization from 9145c0f config.rs/sql.rs, independent of the current identity builder.
    const COMPOSITE: &str = r#"{"version":1,"database_system":"microsoft.sql_server","source_id":"sql-events","host":"sql.example.test","port":1433,"database":"telemetry","statement":"SELECT EVENT_ID , EVENT_TS , PAYLOAD FROM dbo . EVENTS WHERE EVENT_TS > @last_timestamp OR ( EVENT_TS = @last_timestamp AND EVENT_ID > @last_id ) ORDER BY EVENT_TS ASC , EVENT_ID ASC","watermark":{"mode":"composite","timestamp_column":"EVENT_TS","timestamp_bind":"last_timestamp","timestamp_initial":"2026-01-01T00:00:00.0000000Z","tie_breaker_column":"EVENT_ID","tie_breaker_bind":"last_id","tie_breaker_initial":0}}"#;
    const SCALAR: &str = r#"{"version":1,"database_system":"microsoft.sql_server","source_id":"sql-events","host":"sql.example.test","port":1433,"database":"telemetry","statement":"SELECT EVENT_ID , PAYLOAD FROM dbo . EVENTS WHERE EVENT_ID > @last_key ORDER BY EVENT_ID","watermark":{"mode":"scalar","column":"EVENT_ID","bind":"last_key","initial":{"type":"int64","value":0}}}"#;
    const SNAPSHOT: &str = r#"{"version":1,"database_system":"microsoft.sql_server","source_id":"sql-events","host":"sql.example.test","port":1433,"database":"telemetry","statement":"SELECT EVENT_ID FROM dbo . EVENTS","watermark":{"mode":"snapshot"}}"#;
    for (raw, legacy) in [
        (composite(), COMPOSITE),
        (scalar(json!({"type":"int64","value":0})), SCALAR),
        (snapshot("SELECT EVENT_ID FROM dbo.EVENTS"), SNAPSHOT),
    ] {
        let config = parse(raw);
        let expected = blake3::hash(legacy.as_bytes()).to_hex().to_string();
        assert_eq!(config.config_fingerprint(), expected);
        let dir = tempfile::tempdir().unwrap();
        let old = CheckpointStore::new(dir.path(), "group", "pipeline", "sql", "source", expected);
        let lease = SourceLease::acquire(old.lease_key()).unwrap();
        let progress = match config.query().watermark().initial() {
            Cursor::Composite(mut cursor) => {
                cursor.tie_breaker = 17;
                Cursor::Composite(cursor)
            }
            Cursor::Scalar(_) => ScalarValue::Int64(17).into(),
            Cursor::Snapshot => Cursor::Snapshot,
        };
        let (committed, _) = old.write(0, &progress).unwrap();
        drop(lease);
        let current = CheckpointStore::new(
            dir.path(),
            "group",
            "pipeline",
            "sql",
            "source",
            config.config_fingerprint().into(),
        );
        assert_eq!(current.read().unwrap(), Some(committed));
    }
}

/// Scenario: An existing explicit keyset adds a join and a fixed datetime AND condition.
/// Guarantees: Broad source SQL is accepted while original typed cursor bindings stay authoritative.
#[test]
fn explicit_keyset_supports_join_and_datetime_filter() {
    let mut raw = composite();
    raw["query"]["statement"] = json!(
        "SELECT e.EVENT_ID,e.EVENT_TS,COALESCE(c.NAME,'unknown') AS CUSTOMER \
         FROM dbo.EVENTS e LEFT JOIN dbo.CUSTOMERS c ON c.ID=e.CUSTOMER_ID \
         WHERE (e.EVENT_TS > @last_timestamp OR (e.EVENT_TS = @last_timestamp AND e.EVENT_ID > @last_id)) \
         AND e.CREATED_AT >= CAST('2026-11-01T00:00:00' AS datetime2(7)) \
         AND (e.STATUS IN ('ready','retry') OR c.PRIORITY >= 5) ORDER BY e.EVENT_TS,e.EVENT_ID"
    );
    let config = parse(raw);
    let sql = driver_sql(&config);
    assert!(sql.contains("LEFT JOIN dbo.CUSTOMERS"));
    assert!(sql.contains("CAST('2026-11-01T00:00:00' AS datetime2(7))"));
    assert!(sql.contains("e.EVENT_TS > @P1"));
    assert!(sql.contains("e.EVENT_ID > @P2"));
}
/// Scenario: Snapshot, scalar, and composite queries omit fetch size at small and large row limits.
/// Guarantees: The default is capped by the row limit and matches an explicit equivalent configuration.
#[test]
fn omitted_fetch_size_respects_row_limit() {
    for base in [
        snapshot("SELECT EVENT_ID FROM dbo.EVENTS"),
        scalar(json!({"type":"int64","value":0})),
        composite(),
    ] {
        for limit in [1, 100, 299, 300, 301, 10_000] {
            let mut raw = base.clone();
            raw["query"]["max_rows_per_poll"] = json!(limit);
            let defaulted = parse(raw.clone());
            let expected = usize::min(300, limit);
            assert_eq!(defaulted.query().fetch_size_rows(), expected);
            raw["query"]["fetch_size_rows"] = json!(expected);
            let explicit = parse(raw);
            assert_eq!(explicit.query().fetch_size_rows(), expected);
            assert_eq!(
                defaulted.config_fingerprint(),
                explicit.config_fingerprint()
            );
        }
    }
}

/// Scenario: A query explicitly supplies fetch sizes below, at, and above its row limit.
/// Guarantees: Valid values are preserved; oversized, zero, null, and mistyped values are not defaulted.
#[test]
fn explicit_fetch_size_is_never_clamped_or_defaulted() {
    let mut raw = composite();
    raw["query"]["max_rows_per_poll"] = json!(100);
    for size in [1, 50, 100] {
        raw["query"]["fetch_size_rows"] = json!(size);
        assert_eq!(parse(raw.clone()).query().fetch_size_rows(), size);
    }
    for size in [
        json!(101),
        json!(300),
        json!(0),
        Value::Null,
        json!("100"),
        json!(1.5),
        json!(-1),
        json!(false),
    ] {
        raw["query"]["fetch_size_rows"] = size;
        rejects(raw.clone());
    }
}

/// Scenario: Scalar keys are signed integers or exactly representable datetime2 timestamps.
/// Guarantees: Binding order and event-time mapping reflect the declared scalar type.
#[test]
fn scalar_modes_preserve_declared_types() {
    for (initial, expected) in [
        (
            json!({"type":"int64", "value":i64::MIN}),
            Parameter::ScalarInt64,
        ),
        (
            json!({"type":"timestamp", "value":"2026-01-01T00:00:00.1234567Z"}),
            Parameter::Timestamp,
        ),
    ] {
        let config = parse(scalar(initial));
        assert_eq!(
            config.statement().parameters(),
            [expected, Parameter::PageLimit]
        );
        let sql = driver_sql(&config);
        assert!(sql.contains("TOP (@P2)"));
        assert!(sql.contains("EVENT_ID > @P1"));
        assert_eq!(
            config.query().output().timestamp_column.is_some(),
            expected == Parameter::Timestamp
        );
        assert!(matches!(
            config.query().watermark(),
            CompiledWatermark::Scalar(_)
        ));
    }
    for initial in [
        json!({"type":"uint64", "value":0}),
        json!({"type":"string", "value":"0"}),
        json!({"type":"int64", "value":1.5}),
    ] {
        rejects(scalar(initial));
    }
}

/// Scenario: Snapshot queries use projections, expressions, aggregates, filtering, and grouping.
/// Guarantees: Snapshots preserve native SQL without binds and use a bounded driver overflow probe.
#[test]
fn snapshot_queries_use_complete_result_probe() {
    for statement in [
        "SELECT EVENT_ID, PAYLOAD FROM dbo.EVENTS",
        "SELECT STATUS, COUNT(*) AS TOTAL FROM dbo.EVENTS GROUP BY STATUS HAVING COUNT(*) > 0",
        "SELECT COALESCE(PAYLOAD, N'empty') AS MESSAGE FROM dbo.EVENTS WHERE STATUS = 'ready' ORDER BY MESSAGE DESC",
        "SELECT CAST(AMOUNT AS decimal(19,4)) AS AMOUNT FROM dbo.EVENTS",
    ] {
        let config = parse(snapshot(statement));
        assert_eq!(config.page_limit(), 1001);
        assert!(config.statement().parameters().is_empty());
        assert_eq!(driver_sql(&config), statement);
        assert!(matches!(
            config.query().watermark(),
            CompiledWatermark::Snapshot
        ));
        assert!(config.query().output().timestamp_column.is_none());
    }
}

/// Scenario: Decimal casts use supported precision and scale, with or without an ARRAY modifier.
/// Guarantees: Cast syntax is retained verbatim for native validation, never silently normalized to another type.
#[test]
fn preserves_native_cast_syntax() {
    for expression in [
        "CAST(AMOUNT AS decimal(19,4))",
        "CAST(AMOUNT AS decimal(1,0))",
        "CAST(AMOUNT AS decimal(38,38))",
        "ABS(CAST(AMOUNT AS decimal(19,4)))",
        "CAST(AMOUNT AS decimal(19,4)) + 1",
    ] {
        let statement = format!("SELECT {expression} AS RESULT FROM dbo.EVENTS");
        _ = parse(snapshot(&statement));
        let array_statement = statement
            .replace("decimal(19,4)", "decimal(19,4) ARRAY")
            .replace("decimal(1,0)", "decimal(1,0) ARRAY")
            .replace("decimal(38,38)", "decimal(38,38) ARRAY");
        assert_eq!(
            parse(snapshot(&array_statement))
                .statement()
                .canonical_sql(),
            array_statement
        );
    }
}

/// Scenario: Native functions are supplied with different argument lists.
/// Guarantees: Offline preparation preserves calls for SQL Server to validate without a function allowlist.
#[test]
fn delegates_function_arities_to_database() {
    for name in [
        "ABS",
        "COALESCE",
        "ISNULL",
        "LOWER",
        "UPPER",
        "LEN",
        "DATALENGTH",
        "COUNT",
        "COUNT_BIG",
        "MIN",
        "MAX",
        "SUM",
        "AVG",
        "abs",
        "coalesce",
        "isnull",
    ] {
        for arguments in ["", "EVENT_ID", "EVENT_ID, 1", "EVENT_ID, 1, 2"] {
            let statement = format!("SELECT {name}({arguments}) AS RESULT FROM dbo.EVENTS");
            assert_eq!(
                parse(snapshot(&statement)).statement().canonical_sql(),
                statement
            );
        }
    }
}

/// Scenario: Function calls contain wildcards or invalid nested calls.
/// Guarantees: Calls remain unchanged for native arity and type checks.
#[test]
fn preserves_wildcard_and_nested_function_calls() {
    for expression in ["COUNT(*)", "COUNT_BIG(*)", "ABS(ABS(EVENT_ID))"] {
        _ = parse(snapshot(&format!(
            "SELECT {expression} AS RESULT FROM dbo.EVENTS"
        )));
    }
    for expression in [
        "COUNT(*, EVENT_ID)",
        "COUNT_BIG(*, EVENT_ID)",
        "SUM(*)",
        "COALESCE(*, EVENT_ID)",
        "ABS(ABS())",
        "COALESCE(EVENT_ID, ISNULL(EVENT_ID))",
    ] {
        let statement = format!("SELECT {expression} AS RESULT FROM dbo.EVENTS");
        assert_eq!(
            parse(snapshot(&statement)).statement().canonical_sql(),
            statement
        );
    }
}

/// Scenario: Snapshot projections, HAVING, and ORDER BY wrap aggregates in allowed scalar functions.
/// Guarantees: Scalar wrappers preserve aggregate permission, including through multiple wrappers.
#[test]
fn accepts_snapshot_aggregate_wrappers() {
    for expression in [
        "COALESCE(SUM(AMOUNT), 0)",
        "ABS(AVG(AMOUNT))",
        "ISNULL(MIN(AMOUNT), 0)",
        "LOWER(MAX(PAYLOAD))",
        "UPPER(MIN(PAYLOAD))",
        "LEN(MAX(PAYLOAD))",
        "DATALENGTH(MIN(PAYLOAD))",
        "COALESCE(COUNT(*), 0)",
        "ISNULL(COUNT_BIG(*), 0)",
        "ABS(COALESCE(SUM(AMOUNT), 0))",
        "coalesce(sum(AMOUNT), 0)",
        "COALESCE(SUM(AMOUNT), MAX(AMOUNT), 0)",
        "COALESCE(SUM(ABS(AMOUNT)), 0)",
        "ABS(CAST(SUM(AMOUNT) AS decimal(19,4)) + 1)",
    ] {
        let statement = format!("SELECT {expression} AS RESULT FROM dbo.EVENTS");
        let config = parse(snapshot(&statement));
        assert!(config.statement().parameters().is_empty());
        assert_eq!(config.page_limit(), 1001);
    }
    _ = parse(snapshot(
        "SELECT STATUS, COALESCE(SUM(AMOUNT), 0) AS TOTAL FROM dbo.EVENTS \
         GROUP BY STATUS HAVING COALESCE(SUM(AMOUNT), 0) > 0 \
         ORDER BY ABS(SUM(AMOUNT))",
    ));
}

/// Scenario: An aggregate contains another aggregate directly or through scalar wrappers.
/// Guarantees: Offline preparation cannot rewrite invalid aggregate calls into different native SQL.
#[test]
fn preserves_nested_aggregate_syntax() {
    for expression in [
        "SUM(AVG(AMOUNT))",
        "SUM(ABS(AVG(AMOUNT)))",
        "SUM(COALESCE(AMOUNT, AVG(AMOUNT)))",
        "SUM(ABS(COALESCE(AVG(AMOUNT), 0)))",
        "COALESCE(SUM(ABS(AVG(AMOUNT))), 0)",
        "COUNT(ISNULL(COUNT_BIG(*), 0))",
        "MAX(LEN(MIN(PAYLOAD)))",
        "SUM(CAST(AVG(AMOUNT) AS decimal(19,4)))",
    ] {
        let statement = format!("SELECT {expression} AS RESULT FROM dbo.EVENTS");
        assert_eq!(
            parse(snapshot(&statement)).statement().canonical_sql(),
            statement
        );
    }
}

/// Scenario: Source expressions contain aggregates in several SQL contexts.
/// Guarantees: Native validity is delegated to SQL Server rather than a second aggregate grammar.
#[test]
fn delegates_aggregate_contexts_to_database() {
    for expression in [
        "COALESCE(SUM(EVENT_ID), 0)",
        "ABS(COALESCE(SUM(EVENT_ID), 0))",
    ] {
        for mut value in [scalar(json!({"type":"int64","value":0})), composite()] {
            let statement = value["query"]["statement"]
                .as_str()
                .unwrap()
                .replace("PAYLOAD", &format!("{expression} AS TOTAL"));
            value["query"]["statement"] = json!(statement);
            assert_eq!(parse(value).query().sql(), statement);
        }
        let statement = format!("SELECT COUNT(*) AS TOTAL FROM dbo.EVENTS GROUP BY {expression}");
        assert_eq!(
            parse(snapshot(&statement)).statement().canonical_sql(),
            statement
        );
    }
}

/// Scenario: Cursor-like text appears inside quoted strings or bracketed identifiers.
/// Guarantees: Only real configured parameters are rewritten; literals retain their exact content.
#[test]
fn rewriting_respects_literals_and_brackets() {
    let mut value = composite();
    value["query"]["statement"] = json!(
        "SELECT [EVENT_ID], [EVENT_TS], N'@last_timestamp; -- /* ''x''' AS MESSAGE, \
         [payload@last_id] FROM [audit schema].[event]]rows] \
         WHERE [EVENT_TS] > @last_timestamp \
         OR ([EVENT_TS] = @last_timestamp AND [EVENT_ID] > @last_id) \
         ORDER BY [EVENT_TS], [EVENT_ID]"
    );
    let config = parse(value);
    let sql = driver_sql(&config);
    assert!(sql.contains("N'@last_timestamp; -- /* ''x'''"));
    assert!(sql.contains("[payload@last_id]"));
    assert!(sql.contains("[event]]rows]"));
    assert!(sql.contains("[EVENT_TS] > @P1"));
    assert!(sql.contains("[EVENT_ID] > @P2"));
}

/// Scenario: Logical bind names use the same spelling as the generated positional slots.
/// Guarantees: Rewriting is one-pass and cannot accidentally rewrite an already-generated slot.
#[test]
fn logical_bind_slot_collisions_are_unambiguous() {
    let mut value = composite();
    value["watermark"]["timestamp"]["bind"] = json!("P2");
    value["watermark"]["tie_breaker"]["bind"] = json!("P1");
    let original = value["query"]["statement"].as_str().unwrap();
    value["query"]["statement"] = json!(
        original
            .replace("@last_timestamp", "@P2")
            .replace("@last_id", "@P1")
    );
    let config = parse(value);
    assert!(driver_sql(&config).contains("EVENT_TS > @P1"));
    assert!(driver_sql(&config).contains("EVENT_ID > @P2"));
}

/// Scenario: SQL contains extra statements, writes, parameters, locks, or non-tabular clauses.
/// Guarantees: The shared read-only statement boundary applies before native preparation.
#[test]
fn rejects_unsupported_statement_shapes() {
    for statement in [
        "SELECT EVENT_ID FROM dbo.EVENTS; DELETE FROM dbo.EVENTS",
        "SELECT EVENT_ID FROM dbo.EVENTS;;",
        "SELECT EVENT_ID INTO dbo.COPY FROM dbo.EVENTS",
        "SELECT @out = EVENT_ID FROM dbo.EVENTS",
        "SELECT EVENT_ID FROM dbo.EVENTS WITH (NOLOCK)",
        "SELECT EVENT_ID FROM dbo.EVENTS WITH (UPDLOCK, HOLDLOCK)",
        "SELECT EVENT_ID FROM dbo.EVENTS (READPAST)",
        "SELECT EVENT_ID FROM dbo.EVENTS FOR JSON AUTO",
        "SELECT EVENT_ID FROM dbo.EVENTS WHERE EVENT_ID > @undeclared",
        "SELECT EVENT_ID FROM dbo.EVENTS OPTION (MAXDOP 1)",
        "SELECT EVENT_ID FROM dbo.EVENTS; EXEC sp_who",
    ] {
        assert!(
            serde_json::from_value::<SqlServerReceiverConfig>(snapshot(statement)).is_err(),
            "accepted unsupported statement: {statement}"
        );
    }
}

/// Scenario: The parser accepts a non-T-SQL equality spelling in filters and cursor predicates.
/// Guarantees: Double-equals operators never reach native SQL, and rejection redacts query content.
#[test]
fn rejects_double_equals_operators() {
    for mut raw in [
        snapshot("SELECT EVENT_ID FROM dbo.EVENTS WHERE PAYLOAD = 'SENSITIVE'"),
        snapshot("SELECT EVENT_ID FROM dbo.EVENTS WHERE STATUS = 'SENSITIVE'"),
    ] {
        let statement = raw["query"]["statement"]
            .as_str()
            .unwrap()
            .replace(" = ", " == ");
        raw["query"]["statement"] = json!(statement);
        let error = serde_json::from_value::<SqlServerReceiverConfig>(raw).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("SENSITIVE"));
    }
}

/// Scenario: Supported comparisons and quoted double-equals text appear in snapshot queries.
/// Guarantees: Token validation preserves T-SQL comparisons, literal contents, and bracketed names.
#[test]
fn accepts_supported_operators_and_quoted_double_equals() {
    for operator in ["=", "!=", "<>", ">", ">=", "<", "<="] {
        let config = parse(snapshot(&format!(
            "SELECT [==], 'a==b' AS TEXT, N'==' AS NTEXT FROM dbo.EVENTS WHERE EVENT_ID {operator} 1"
        )));
        let sql = driver_sql(&config);
        assert!(sql.contains("[==]"));
        assert!(sql.contains("'a==b'"));
        assert!(sql.contains("N'=='"));
        assert!(sql.contains(&format!("EVENT_ID {operator} 1")));
    }
}

/// Scenario: END stops statement parsing before the end of a snapshot, scalar, or composite query.
/// Guarantees: Unconsumed tokens never reach a prepared plan, and rejection does not expose them.
#[test]
fn rejects_unconsumed_statement_suffixes() {
    for base in [
        snapshot("SELECT EVENT_ID FROM dbo.EVENTS ORDER BY EVENT_ID"),
        scalar(json!({"type":"int64","value":0})),
        composite(),
    ] {
        for suffix in [
            " END",
            " END;",
            " END DELETE FROM dbo.SENSITIVE",
            " END SELECT SENSITIVE FROM dbo.EVENTS",
            "\nEND\nDELETE FROM dbo.SENSITIVE;",
        ] {
            let mut value = base.clone();
            let statement = format!("{}{suffix}", base["query"]["statement"].as_str().unwrap());
            value["query"]["statement"] = json!(statement);
            let result = serde_json::from_value::<SqlServerReceiverConfig>(value);
            assert!(result.is_err(), "accepted unchecked suffix: {statement}");
            let error = result.unwrap_err();
            assert!(!format!("{error} {error:?}").contains("SENSITIVE"));
        }
    }
}

/// Scenario: END appears only inside bracketed identifiers or literals in a complete SELECT.
/// Guarantees: EOF validation preserves quoted content and accepts one optional trailing semicolon.
#[test]
fn accepts_complete_statements_with_quoted_end_tokens() {
    let statement = "SELECT [END], 'END DELETE FROM dbo.EVENTS' AS MESSAGE, N'END' AS TEXT \
                     FROM dbo.EVENTS ORDER BY [END]";
    let expected = parse(snapshot(statement));
    for suffix in ["", ";", ";\n"] {
        let config = parse(snapshot(&format!("{statement}{suffix}")));
        assert_eq!(driver_sql(&config), driver_sql(&expected));
        assert!(driver_sql(&config).contains("[END]"));
        assert!(driver_sql(&config).contains("'END DELETE FROM dbo.EVENTS'"));
        assert!(driver_sql(&config).contains("N'END'"));
    }
}

/// Scenario: A source specifies conflicting outer ordering or an incomplete composite guard.
/// Guarantees: Broad source SQL retains the mandatory cursor contract.
#[test]
fn rejects_manual_paging_and_conflicting_order() {
    let base = composite();
    let sql = base["query"]["statement"].as_str().unwrap();
    for statement in [
        "SELECT EVENT_ID, EVENT_TS FROM dbo.EVENTS WHERE EVENT_TS > @last_timestamp".into(),
        sql.replace("EVENT_ID ASC", "EVENT_ID DESC"),
        sql.replace(
            "ORDER BY EVENT_TS ASC, EVENT_ID ASC",
            "ORDER BY EVENT_ID, EVENT_TS",
        ),
        sql.replace(
            "ORDER BY EVENT_TS ASC",
            "ORDER BY EVENT_TS COLLATE Latin1_General_BIN2 ASC",
        ),
    ] {
        let mut value = base.clone();
        value["query"]["statement"] = json!(statement);
        rejects(value);
    }
}

/// Scenario: Scalar predicates, key projections, or orderings violate exclusive keyset semantics.
/// Guarantees: Handwritten predicates remain strict and ordered even with permissive business filters.
#[test]
fn rejects_invalid_scalar_guards() {
    let base = scalar(json!({"type":"int64","value":0}));
    for statement in [
        "SELECT EVENT_ID, PAYLOAD FROM dbo.EVENTS WHERE EVENT_ID >= @last_key ORDER BY EVENT_ID",
        "SELECT EVENT_ID FROM dbo.EVENTS WHERE EVENT_ID > @last_key ORDER BY EVENT_ID DESC",
        "SELECT EVENT_ID FROM dbo.EVENTS WHERE EVENT_ID > @last_key",
        "SELECT EVENT_ID FROM dbo.EVENTS WHERE EVENT_ID > @last_key ORDER BY EVENT_ID, PAYLOAD",
    ] {
        let mut value = base.clone();
        value["query"]["statement"] = json!(statement);
        rejects(value);
    }
}

/// Scenario: Source projections use expressions, aliases, and wildcard-compatible result discovery.
/// Guarantees: SQL preparation does not infer a result schema before native metadata is available.
#[test]
fn defers_result_schema_to_native_metadata() {
    for statement in [
        "SELECT EVENT_ID, event_id FROM dbo.EVENTS",
        "SELECT EVENT_ID, PAYLOAD AS event_id FROM dbo.EVENTS",
        "SELECT COUNT(*) FROM dbo.EVENTS",
        "SELECT 1 + 2 FROM dbo.EVENTS",
        "SELECT [@last_key] FROM dbo.EVENTS",
        "SELECT [bad\nname] FROM dbo.EVENTS",
    ] {
        _ = parse(snapshot(statement));
    }
    let projection = |count| {
        (0..count)
            .map(|n| format!("C{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    _ = parse(snapshot(&format!(
        "SELECT {} FROM dbo.EVENTS",
        projection(256)
    )));
    _ = parse(snapshot(&format!(
        "SELECT {} FROM dbo.EVENTS",
        projection(257)
    )));
}

/// Scenario: SQL is oversized, malformed, unterminated, or deeply nested.
/// Guarantees: Parsing fails with bounded work and never returns raw parser diagnostics.
#[test]
fn bounds_and_redacts_parser_failures() {
    for statement in [
        format!(
            "SELECT '{}' AS PAYLOAD FROM dbo.EVENTS",
            "x".repeat(MAX_QUERY_BYTES)
        ),
        format!(
            "SELECT {}1{} AS N FROM dbo.EVENTS",
            "(".repeat(256),
            ")".repeat(256)
        ),
        format!(
            "SELECT {} AS N FROM dbo.EVENTS",
            vec!["1"; 1100].join(" + ")
        ),
        "SELECT 'sensitive_unterminated".to_owned(),
        "SELECT [sensitive_unterminated FROM dbo.EVENTS".to_owned(),
        "EXEC sensitive_procedure".to_owned(),
    ] {
        let error = serde_json::from_value::<SqlServerReceiverConfig>(snapshot(&statement))
            .unwrap_err()
            .to_string();
        assert!(!error.contains("sensitive"));
        assert!(!error.contains(&statement));
    }
}

/// Scenario: Input reaches or exceeds the shared byte limit.
/// Guarantees: The exact limit passes without AST-rendering expansion and oversized input fails locally.
#[test]
fn enforces_shared_query_byte_limit() {
    let overhead = "SELECT '' AS PAYLOAD FROM dbo . EVENTS".len();
    let statement = format!(
        "SELECT '{}' AS PAYLOAD FROM dbo . EVENTS",
        "x".repeat(MAX_QUERY_BYTES - overhead)
    );
    assert_eq!(statement.len(), MAX_QUERY_BYTES);
    let config = parse(snapshot(&statement));
    assert_eq!(config.statement().canonical_sql().len(), MAX_QUERY_BYTES);

    let error =
        serde_json::from_value::<SqlServerReceiverConfig>(snapshot(&format!(" {statement}")))
            .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!("query.statement must be at most {MAX_QUERY_BYTES} bytes")
    );

    let compact = statement
        .replace("dbo . EVENTS", "dbo.EVENTS")
        .replacen("'x", "'xx", 1);
    assert!(compact.len() < MAX_QUERY_BYTES);
    assert_eq!(
        parse(snapshot(&compact)).statement().canonical_sql(),
        compact
    );
}

/// Scenario: Equivalent UTC instants arrive with offsets or timezone-less UTC spelling.
/// Guarantees: Fingerprints and source positions use one exact seven-digit datetime2 representation.
#[test]
fn canonicalizes_exact_datetime2_values() {
    let mut baseline = None;
    for value in [
        "2026-01-01T00:00:00.1234567Z",
        "2026-01-01T02:00:00.123456700+02:00",
        "2026-01-01 00:00:00.1234567",
    ] {
        let mut raw = composite();
        raw["watermark"]["timestamp"]["initial"] = json!(value);
        let config = parse(raw);
        let CompiledWatermark::Composite(cursor) = config.query().watermark() else {
            panic!("expected composite");
        };
        assert_eq!(cursor.initial.timestamp, "2026-01-01T00:00:00.1234567Z");
        if let Some(fingerprint) = &baseline {
            assert_eq!(config.config_fingerprint(), fingerprint);
        } else {
            baseline = Some(config.config_fingerprint().to_owned());
        }
    }
}

/// Scenario: Cursor text would round, overflow SQL Server dates, or encode a leap second.
/// Guarantees: No lossy timestamp is accepted, including input beyond chrono's nanosecond precision.
#[test]
fn rejects_lossy_or_invalid_timestamps() {
    for initial in [
        "2026-01-01T00:00:00.12345678Z",
        "2026-01-01T00:00:00.123456789Z",
        "2026-01-01T00:00:00.1234567001Z",
        "0000-01-01T00:00:00Z",
        "+10000-01-01T00:00:00Z",
        "0001-01-01T00:00:00+01:00",
        "2016-12-31T23:59:60Z",
        "2026-01-01T00:00:00+99:99",
        "not-a-timestamp",
    ] {
        let mut raw = composite();
        raw["watermark"]["timestamp"]["initial"] = json!(initial);
        rejects(raw);
        rejects(scalar(json!({"type":"timestamp","value":initial})));
    }
}

/// Scenario: Supported datetime2 boundary dates and integer extremes initialize a scalar cursor.
/// Guarantees: Valid source positions are preserved even outside OTLP's event-time range.
#[test]
fn accepts_source_cursor_boundaries() {
    for value in ["0001-01-01T00:00:00Z", "9999-12-31T23:59:59.9999999Z"] {
        let config = parse(scalar(json!({"type":"timestamp","value":value})));
        assert!(matches!(
            config.query().watermark(),
            CompiledWatermark::Scalar(_)
        ));
    }
    for value in [i64::MIN, 0, i64::MAX] {
        let config = parse(scalar(json!({"type":"int64","value":value})));
        let CompiledWatermark::Scalar(cursor) = config.query().watermark() else {
            panic!("expected scalar");
        };
        assert_eq!(cursor.initial, ScalarValue::Int64(value));
    }
}

/// Scenario: An operator changes only polling budgets, TLS file paths, or checkpoint operations.
/// Guarantees: Operational tuning and secret-location changes cannot silently reset compatibility.
#[test]
fn fingerprint_excludes_operational_configuration() {
    let expected = parse(composite()).config_fingerprint().to_owned();
    for (path, value) in [
        ("/query/interval", json!("2m")),
        ("/query/timeout", json!("60s")),
        ("/query/fetch_size_rows", json!(100)),
        ("/query/max_rows_per_poll", json!(2000)),
        ("/query/max_batch_bytes", json!("8MiB")),
        ("/connection/connect_timeout", json!("20s")),
        ("/checkpoint/directory", json!("elsewhere")),
        ("/checkpoint/nack_backoff", json!("2s")),
        ("/checkpoint/max_consecutive_failures", json!(10)),
    ] {
        let mut raw = composite();
        let (object, field) = path.trim_start_matches('/').split_once('/').unwrap();
        raw[object][field] = value;
        assert_eq!(parse(raw).config_fingerprint(), expected);
    }
    let mut raw = composite();
    raw["connection"]["tls"] = json!({"ca_file":"certs/enterprise.pem"});
    raw["query"]["catch_up"] = json!({"max_pages":1});
    assert_eq!(parse(raw).config_fingerprint(), expected);
}

/// Scenario: A semantic source/query/cursor input changes, or only harmless formatting changes.
/// Guarantees: Semantic changes invalidate the fingerprint while SQL whitespace does not.
#[test]
fn fingerprint_tracks_source_semantics() {
    let original = composite();
    let expected = parse(original.clone()).config_fingerprint().to_owned();
    for (path, value) in [
        ("/source_id", json!("other-source")),
        ("/connection/host", json!("other.example.test")),
        ("/connection/database", json!("other-database")),
        (
            "/watermark/timestamp/initial",
            json!("2026-01-02T00:00:00Z"),
        ),
        ("/watermark/tie_breaker/initial", json!(1)),
    ] {
        let mut raw = original.clone();
        *raw.pointer_mut(path).unwrap() = value;
        assert_ne!(parse(raw).config_fingerprint(), expected);
    }
    let mut raw = original.clone();
    raw["query"]["statement"] = json!(
        original["query"]["statement"]
            .as_str()
            .unwrap()
            .replace("PAYLOAD", "OTHER_PAYLOAD")
    );
    assert_ne!(parse(raw).config_fingerprint(), expected);
    let mut raw = original.clone();
    raw["query"]["statement"] = json!(format!(
        "\n{}\n;",
        original["query"]["statement"]
            .as_str()
            .unwrap()
            .replace(' ', "\n")
    ));
    assert_eq!(parse(raw).config_fingerprint(), expected);
    let mut raw = original;
    raw["connection"]["host"] = json!("SQL.EXAMPLE.TEST");
    assert_eq!(parse(raw).config_fingerprint(), expected);
}

/// Scenario: Unknown fields attempt to supply credentials or unsupported connection/TLS settings.
/// Guarantees: Secrets, misplaced TLS options, unsupported aliases, and null CA settings fail closed.
#[test]
fn rejects_credentials_and_unknown_fields() {
    for (object, field, value) in [
        ("connection", "password", json!("secret")),
        ("connection", "username", json!("reader")),
        (
            "connection",
            "connect_string",
            json!("Server=host;Password=secret"),
        ),
        ("connection", "trust_server_certificate", json!(true)),
        ("connection", "encrypt", json!(false)),
        ("connection", "tls", json!({"insecure_skip_verify":true})),
        ("connection", "tls", json!({"ca_file":null})),
        ("query", "fetch_size", json!(100)),
        ("query", "output", json!({})),
    ] {
        let mut raw = composite();
        raw[object][field] = value;
        rejects(raw);
    }
    let mut raw = composite();
    raw["authentication"] = json!({"password_file":"secret"});
    rejects(raw);
}

/// Scenario: Connection settings are deserialized directly instead of through receiver preparation.
/// Guarantees: Invalid endpoints, timeouts, TLS combinations, and field types fail without leaking input.
#[test]
fn direct_connection_deserialization_rejects_invalid_values() {
    for (field, value) in [
        ("port", json!(0)),
        ("host", json!("SENSITIVE;invalid")),
        ("database", json!("")),
        ("database", json!("x".repeat(129))),
        ("connect_timeout", json!("0s")),
        ("connect_timeout", json!("1.5s")),
        ("connect_timeout", json!("SENSITIVE")),
        ("port", json!("SENSITIVE")),
        ("SENSITIVE", json!("unknown")),
        ("tls", Value::Null),
        ("tls", json!({"ca_file":""})),
        ("tls", json!({"enabled":false,"ca_file":"SENSITIVE.pem"})),
        (
            "tls",
            json!({"trust_server_certificate":true,"ca_file":"SENSITIVE.pem"}),
        ),
        ("tls", json!({"server_name_override":"SENSITIVE;invalid"})),
        (
            "tls",
            json!({"trust_server_certificate":true,"server_name_override":"SENSITIVE.example"}),
        ),
        ("tls", json!({"enabled":"SENSITIVE"})),
    ] {
        let mut raw = composite()["connection"].clone();
        raw[field] = value;
        let error = serde_json::from_value::<SqlServerConnectionConfig>(raw).unwrap_err();
        assert!(!format!("{error} {error:?}").contains("SENSITIVE"));
    }
}

/// Scenario: Valid connection settings are deserialized through both public entry points.
/// Guarantees: Direct construction applies identical defaults, normalization, and TLS validation.
#[test]
fn direct_connection_deserialization_matches_receiver_preparation() {
    for tls in [
        json!({}),
        json!({"server_name_override":"TLS.EXAMPLE.TEST","ca_file":"not-loaded.pem"}),
        json!({"enabled":false}),
        json!({"trust_server_certificate":true}),
    ] {
        let mut raw = composite();
        raw["connection"]["host"] = json!("SQL.EXAMPLE.TEST");
        raw["connection"]["tls"] = tls;
        let direct =
            serde_json::from_value::<SqlServerConnectionConfig>(raw["connection"].clone()).unwrap();
        let receiver = parse(raw);
        let nested = receiver.connection();
        assert_eq!(direct.host(), "sql.example.test");
        assert_eq!(direct.host(), nested.host());
        assert_eq!(direct.port(), nested.port());
        assert_eq!(direct.database(), nested.database());
        assert_eq!(direct.connect_timeout(), nested.connect_timeout());
        assert_eq!(direct.tls_enabled(), nested.tls_enabled());
        assert_eq!(
            direct.trust_server_certificate(),
            nested.trust_server_certificate()
        );
        assert_eq!(direct.server_name_override(), nested.server_name_override());
        assert_eq!(direct.ca_file(), nested.ca_file());
    }
}

/// Scenario: TLS is omitted, empty, or explicitly configured with secure defaults.
/// Guarantees: Every form requires TLS and verification, with no implicit identity override.
#[test]
fn tls_defaults_require_encryption_and_verification() {
    for tls in [
        None,
        Some(json!({})),
        Some(json!({"enabled":true, "trust_server_certificate":false})),
    ] {
        let mut raw = composite();
        if let Some(tls) = tls {
            raw["connection"]["tls"] = tls;
        }
        let config = parse(raw);
        assert!(config.connection().tls_enabled());
        assert!(!config.connection().trust_server_certificate());
        assert!(config.connection().ca_file().is_none());
        assert!(config.connection().server_name_override().is_none());
        assert_eq!(config.connection().host(), "sql.example.test");
    }
}

/// Scenario: All combinations of TLS, trust bypass, CA path, and identity override are prepared.
/// Guarantees: Conflicting options fail, including a name override with native TLS trust bypass.
#[test]
fn validates_tls_option_combinations() {
    for enabled in [false, true] {
        for trust in [false, true] {
            for ca in [false, true] {
                for override_name in [false, true] {
                    let mut tls = json!({
                        "enabled":enabled, "trust_server_certificate":trust
                    });
                    if ca {
                        tls["ca_file"] = json!("not-loaded.pem");
                    }
                    if override_name {
                        tls["server_name_override"] = json!("TLS.EXAMPLE.TEST");
                    }
                    let mut raw = composite();
                    raw["connection"]["tls"] = tls;
                    let result = serde_json::from_value::<SqlServerReceiverConfig>(raw);
                    let valid = if enabled {
                        !(trust && (ca || override_name))
                    } else {
                        !trust && !ca && !override_name
                    };
                    assert_eq!(
                        result.is_ok(),
                        valid,
                        "enabled={enabled}, trust={trust}, ca={ca}, override={override_name}"
                    );
                    if valid {
                        let config = result.unwrap();
                        assert_eq!(config.connection().tls_enabled(), enabled);
                        assert_eq!(config.connection().trust_server_certificate(), trust);
                        assert_eq!(
                            config.connection().server_name_override(),
                            override_name.then_some("tls.example.test")
                        );
                        assert_eq!(config.connection().ca_file().is_some(), ca);
                        assert_eq!(config.connection().host(), "sql.example.test");
                    }
                }
            }
        }
    }
    let mut raw = composite();
    raw["connection"]["tls"] = json!({"enabled":false});
    let config = parse(raw);
    assert!(!config.connection().tls_enabled());
    assert!(!config.connection().trust_server_certificate());
}

/// Scenario: Explicit TLS fields contain null, nonboolean flags, or invalid optional string values.
/// Guarantees: Invalid fields never silently become secure defaults or omitted transport options.
#[test]
fn rejects_invalid_tls_field_types_and_ca_paths() {
    for field in ["enabled", "trust_server_certificate"] {
        for value in [
            Value::Null,
            json!("true"),
            json!("false"),
            json!(0),
            json!(1),
            json!([]),
            json!({}),
        ] {
            let mut raw = composite();
            raw["connection"]["tls"] = json!({field:value});
            rejects(raw);
        }
    }
    for field in ["ca_file", "server_name_override"] {
        for value in [Value::Null, json!(true), json!(1), json!([]), json!({})] {
            let mut raw = composite();
            raw["connection"]["tls"] = json!({field:value});
            rejects(raw);
        }
    }
    for path in ["", " \t ", "invalid\0path"] {
        let mut raw = composite();
        raw["connection"]["tls"] = json!({"ca_file":path});
        rejects(raw);
    }
    let mut raw = composite();
    raw["connection"]["tls"] = Value::Null;
    rejects(raw);
}

/// Scenario: A TLS identity is a DNS name or unbracketed IP, including exact DNS length boundaries.
/// Guarantees: Identity and host use identical syntax/normalization rules without changing the endpoint.
#[test]
fn validates_tls_server_name_with_host_rules() {
    let max_dns = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    for name in [
        "TLS.EXAMPLE.TEST",
        "localhost",
        "127.0.0.1",
        "2001:db8::1",
        &max_dns,
    ] {
        let mut raw = composite();
        raw["connection"]["tls"] = json!({"server_name_override":name});
        let config = parse(raw);
        assert_eq!(
            config.connection().server_name_override(),
            Some(name.to_ascii_lowercase().as_str())
        );
        assert_eq!(config.connection().host(), "sql.example.test");
    }
    for name in [
        "",
        " ",
        "*.example.test",
        "https://sql.example.test",
        "sql.example.test:1433",
        "user@sql.example.test",
        "[::1]",
        "sql\\instance",
        "bad_name",
        "-bad.test",
        "bad-.test",
        "bad..test",
        ".bad",
        "bad.",
        "bad\nname",
        "bad\0name",
        "non-ascii-\u{00e9}.test",
        &"a".repeat(64),
        &format!("{max_dns}d"),
    ] {
        for trust in [false, true] {
            let mut raw = composite();
            raw["connection"]["tls"] = json!({
                "server_name_override":name, "trust_server_certificate":trust
            });
            rejects(raw);
        }
        let mut raw = composite();
        raw["connection"]["host"] = json!(name);
        rejects(raw);
    }
}

/// Scenario: Only TLS transport options change for the same logical source and query.
/// Guarantees: Encryption mode, trust policy, CA path, and TLS identity never change cursor compatibility.
#[test]
fn fingerprint_excludes_tls_transport_settings() {
    let expected = parse(composite()).config_fingerprint().to_owned();
    for tls in [
        json!({}),
        json!({"enabled":true, "trust_server_certificate":false}),
        json!({"enabled":false}),
        json!({"trust_server_certificate":true}),
        json!({"ca_file":"not-loaded.pem"}),
        json!({"server_name_override":"different.example.test"}),
        json!({"ca_file":"not-loaded.pem", "server_name_override":"127.0.0.1"}),
    ] {
        let mut raw = composite();
        raw["connection"]["tls"] = tls;
        assert_eq!(parse(raw).config_fingerprint(), expected);
    }
}

/// Scenario: Required sections are missing or nested policy objects contain unknown fields.
/// Guarantees: Preparation preserves strict shared schemas instead of silently ignoring input.
#[test]
fn rejects_missing_sections_and_unknown_nested_fields() {
    for field in [
        "source_id",
        "connection",
        "query",
        "watermark",
        "checkpoint",
    ] {
        let mut raw = composite();
        _ = raw.as_object_mut().unwrap().remove(field);
        rejects(raw);
    }
    for path in [
        "/watermark",
        "/watermark/timestamp",
        "/watermark/tie_breaker",
        "/checkpoint",
    ] {
        let mut raw = composite();
        raw.pointer_mut(path).unwrap()["unknown"] = json!(true);
        rejects(raw);
    }
    let mut raw = composite();
    raw["query"]["catch_up"] = json!({"unknown":true});
    rejects(raw);
}

/// Scenario: Source identity, cursor relationships, or shared checkpoint/catch-up policy is invalid.
/// Guarantees: Only bounded, distinct cursor plans with valid shared persistence policy compile.
#[test]
fn rejects_invalid_identity_cursor_and_shared_policy() {
    for source_id in ["", "bad/source", "non-ascii-\u{00e9}", &"x".repeat(257)] {
        let mut raw = composite();
        raw["source_id"] = json!(source_id);
        rejects(raw);
    }
    let mut raw = composite();
    raw["source_id"] = json!("x".repeat(256));
    _ = parse(raw);
    for (path, value) in [
        ("/watermark/timestamp/timezone", json!("Europe/Paris")),
        ("/watermark/timestamp/bind", json!("@last_timestamp")),
        ("/watermark/tie_breaker/bind", json!("LAST_TIMESTAMP")),
        ("/watermark/tie_breaker/column", json!("event_ts")),
        ("/checkpoint/directory", json!("")),
        ("/checkpoint/directory", json!("state/../other")),
        ("/checkpoint/on_nack", json!("skip")),
        ("/checkpoint/nack_backoff", json!("0s")),
        ("/checkpoint/max_consecutive_failures", json!(0)),
    ] {
        let mut raw = composite();
        *raw.pointer_mut(path).unwrap() = value;
        rejects(raw);
    }
    for catch_up in [
        json!({"max_pages":0}),
        json!({"max_pages":1025}),
        json!({"max_duration":"0s"}),
        json!({"max_duration":"301s"}),
    ] {
        let mut raw = composite();
        raw["query"]["catch_up"] = catch_up;
        rejects(raw);
    }
}

/// Scenario: Bounds, field types, endpoint syntax, or duration precision are invalid.
/// Guarantees: Invalid input never falls back to defaults or changes endpoint interpretation.
#[test]
fn rejects_invalid_operational_values() {
    for (object, field, values) in [
        (
            "query",
            "interval",
            vec![json!("59s"), json!("60.5s"), json!("25h"), Value::Null],
        ),
        (
            "query",
            "timeout",
            vec![json!("0s"), json!("301s"), json!("1.5s"), Value::Null],
        ),
        ("query", "max_rows_per_poll", vec![json!(0), json!(10001)]),
        (
            "query",
            "fetch_size_rows",
            vec![json!(0), json!(1001), Value::Null],
        ),
        (
            "query",
            "max_batch_bytes",
            vec![json!(0), json!("257MiB"), Value::Null],
        ),
        (
            "connection",
            "host",
            vec![
                json!(""),
                json!("host;Password=x"),
                json!("host\\instance"),
                json!("user@host"),
                json!("https://host"),
                json!("host:1433"),
            ],
        ),
        (
            "connection",
            "port",
            vec![json!(0), json!(65536), Value::Null],
        ),
        (
            "connection",
            "database",
            vec![json!(""), json!("db\nname"), json!("a".repeat(129))],
        ),
        (
            "connection",
            "connect_timeout",
            vec![json!("0s"), json!("301s"), Value::Null],
        ),
    ] {
        for value in values {
            let mut raw = composite();
            raw[object][field] = value;
            rejects(raw);
        }
    }
    for host in ["127.0.0.1", "::1", "localhost"] {
        let mut raw = composite();
        raw["connection"]["host"] = json!(host);
        _ = parse(raw);
    }
}

/// Scenario: Configuration or parser failures and Debug formatting handle sensitive sentinels.
/// Guarantees: No endpoint, SQL, source value, cursor, or supplied credential appears in diagnostics.
#[test]
fn all_preparation_diagnostics_are_redacted() {
    let mut raw = composite();
    raw["connection"]["host"] = json!("sensitive-host.example");
    raw["connection"]["database"] = json!("sensitive-database");
    raw["connection"]["tls"] = json!({
        "server_name_override":"sensitive-tls.example",
        "ca_file":"sensitive-ca.pem"
    });
    raw["query"]["statement"] = json!(
        raw["query"]["statement"]
            .as_str()
            .unwrap()
            .replace("PAYLOAD", "'sensitive-row' AS PAYLOAD")
    );
    let config = parse(raw.clone());
    let debug = format!(
        "{config:?} {:#?} {:?} {:?}",
        config.connection(),
        config.statement(),
        config.query()
    );
    for sentinel in [
        "sensitive-host",
        "sensitive-database",
        "sensitive-tls",
        "sensitive-ca",
        "sensitive-row",
        "2026-01-01",
    ] {
        assert!(!debug.contains(sentinel), "{debug}");
    }
    for (object, field) in [
        ("connection", "host"),
        ("query", "interval"),
        ("query", "statement"),
        ("watermark", "initial"),
    ] {
        let mut invalid = raw.clone();
        invalid[object][field] = json!("SENSITIVE;customer-data");
        let err = serde_json::from_value::<SqlServerReceiverConfig>(invalid).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("SENSITIVE"));
    }
    for tls in [
        json!({"server_name_override":"SENSITIVE;invalid"}),
        json!({"enabled":false, "server_name_override":"SENSITIVE.example"}),
        json!({"trust_server_certificate":true, "ca_file":"SENSITIVE.pem"}),
        json!({"trust_server_certificate":true, "server_name_override":"SENSITIVE.example"}),
        json!({"server_name_override":null, "ca_file":"SENSITIVE.pem"}),
    ] {
        let mut invalid = raw.clone();
        invalid["connection"]["tls"] = tls;
        let err = serde_json::from_value::<SqlServerReceiverConfig>(invalid).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("SENSITIVE"));
    }
}

/// Scenario: Preparation uses a nonexistent CA file and checkpoint directory.
/// Guarantees: Configuration validation neither opens secrets/network sessions nor creates state.
#[test]
fn preparation_has_no_filesystem_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("not-created");
    let ca = dir.path().join("not-loaded.pem");
    let mut raw = composite();
    raw["checkpoint"]["directory"] = json!(state);
    raw["connection"]["tls"] = json!({
        "ca_file":ca, "server_name_override":"not-resolved.example"
    });
    let config = parse(raw);
    assert_eq!(config.connection().ca_file(), Some(ca.as_path()));
    assert!(!state.exists());
    assert!(!ca.exists());
}

/// Scenario: Quoted payloads and escaped identifiers contain SQL-looking delimiters.
/// Guarantees: The emitted native SQL still parses as one query with unchanged projections.
#[test]
fn native_sql_preserves_literal_and_identifier_semantics() {
    use sqlparser::{ast::Statement, dialect::MsSqlDialect, parser::Parser};

    let dialect = MsSqlDialect {};
    for literal in [
        "'ordinary''quote; -- text'",
        "N'unicode \u{1f30d}''; DELETE FROM dbo.EVENTS; --'",
        "N'@P1 @P2 @last_key /* still text */'",
    ] {
        let original = format!(
            "SELECT {literal} AS [message]]name], EVENT_ID FROM [audit schema].[event]]rows]"
        );
        let config = parse(snapshot(&original));
        let original_ast = Parser::parse_sql(&dialect, &original).unwrap();
        let native_ast = Parser::parse_sql(&dialect, &driver_sql(&config)).unwrap();
        assert_eq!(native_ast.len(), 1);
        let (Statement::Query(original), Statement::Query(native)) =
            (&original_ast[0], &native_ast[0])
        else {
            panic!("expected SELECT queries");
        };
        let original = original.body.as_select().unwrap();
        let native = native.body.as_select().unwrap();
        assert_eq!(original.projection, native.projection);
        assert_eq!(original.from, native.from);
        assert!(original.top.is_none());
        assert!(native.top.is_none());
    }
}

/// Scenario: Configuration is exactly at the shared row/byte and operational time ceilings.
/// Guarantees: Boundary values are accepted and the snapshot overflow probe cannot overflow.
#[test]
fn accepts_exact_shared_limits() {
    let mut raw = snapshot("SELECT EVENT_ID FROM dbo.EVENTS");
    raw["query"]["max_rows_per_poll"] = json!(10000);
    raw["query"]["fetch_size_rows"] = json!(10000);
    raw["query"]["max_batch_bytes"] = json!(256 * 1024 * 1024);
    raw["query"]["interval"] = json!("24h");
    raw["query"]["timeout"] = json!("5m");
    raw["query"]["catch_up"] = json!({"max_pages":1024,"max_duration":"5m"});
    raw["connection"]["connect_timeout"] = json!("5m");
    let config = parse(raw);
    assert_eq!(config.page_limit(), 10001);
    assert_eq!(config.query().max_batch_bytes(), 256 * 1024 * 1024);
    assert_eq!(config.query().catch_up().max_pages, 1024);
}

/// Scenario: The SQL Server feature is linked into a host.
/// Guarantees: Exactly one receiver factory exposes the documented URN.
#[test]
fn runtime_factory_is_registered() {
    assert_eq!(
        otel_arrow_dfe_otap::OTAP_RECEIVER_FACTORIES
            .iter()
            .filter(|factory| factory.name == super::SQL_SERVER_RECEIVER_URN)
            .count(),
        1,
    );
}

/// Scenario: The runtime attempts multicore placement or omits the credential capability.
/// Guarantees: Factory validation prevents duplicate pollers and unauthenticated construction.
#[test]
fn factory_requires_single_core_and_credentials() {
    use otel_arrow_dfe_config::node::NodeUserConfig;
    use otel_arrow_dfe_engine::{
        capability::registry::Capabilities,
        context::ControllerContext,
        testing::{receiver::TestRuntime, test_node},
    };
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::sync::Arc;
    for (cores, expected) in [
        (0, "single-core"),
        (2, "single-core"),
        (1, "basic_auth_provider"),
    ] {
        let context = ControllerContext::new(TelemetryRegistryHandle::new()).pipeline_context_with(
            "group".into(),
            "pipeline".into(),
            0,
            cores,
            0,
        );
        let runtime = TestRuntime::<OtapPdata>::new();
        let result = (super::SQL_SERVER_RECEIVER.create)(
            context,
            test_node("sql-server-test"),
            Arc::new(NodeUserConfig::new_receiver_config(
                super::SQL_SERVER_RECEIVER_URN,
            )),
            runtime.config(),
            &Capabilities::empty(),
        );
        let Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig { error }) = result else {
            panic!("expected configuration error");
        };
        assert!(error.contains(expected));
    }
}

mod factory {
    use super::*;
    use async_trait::async_trait;
    use otel_arrow_dfe_config::{error::Error, node::NodeUserConfig};
    use otel_arrow_dfe_engine::{
        capability::{
            CapabilityError,
            auth::{
                BasicAuthCredential,
                basic_auth_provider::{
                    BasicAuthCredentialStream, BasicAuthProvider as Registration,
                },
            },
            registry::{CapabilityRegistry, LocalCapabilityEntry},
        },
        context::{ControllerContext, PipelineContext},
        local::capability::auth::basic_auth_provider::BasicAuthProvider,
        receiver::ReceiverWrapper,
        testing::{capability::resolve_bindings_for_test, receiver::TestRuntime, test_node},
    };
    use otel_arrow_dfe_otap::pdata::OtapPdata;
    use otel_arrow_dfe_scraper::{CheckpointStore, LeaseError, SourceLease};
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use std::sync::Arc;

    struct NoCredentials;

    #[async_trait(?Send)]
    impl BasicAuthProvider for NoCredentials {
        async fn get_credential(&self) -> Result<BasicAuthCredential, CapabilityError> {
            panic!("construction and hard-pressure admission must not acquire credentials");
        }

        fn credential_stream(&self) -> BasicAuthCredentialStream {
            Box::pin(futures::stream::empty())
        }
    }

    fn context() -> PipelineContext {
        ControllerContext::new(TelemetryRegistryHandle::new()).pipeline_context_with(
            "group".into(),
            "pipeline".into(),
            0,
            1,
            0,
        )
    }

    fn build(
        context: PipelineContext,
        raw: Value,
        runtime: &TestRuntime<OtapPdata>,
    ) -> Result<ReceiverWrapper<OtapPdata>, Error> {
        let mut registry = CapabilityRegistry::new();
        registry
            .register_local(
                std::any::TypeId::of::<Registration>(),
                LocalCapabilityEntry::new("test".into(), || -> Box<dyn std::any::Any> {
                    let provider: Box<dyn BasicAuthProvider> = Box::new(NoCredentials);
                    Box::new(provider)
                }),
            )
            .unwrap();
        let capabilities = resolve_bindings_for_test(
            &std::collections::HashMap::from([("basic_auth_provider".into(), "test".into())]),
            &registry,
            &std::collections::HashSet::from(["test".into()]),
        )
        .unwrap();
        let mut node = NodeUserConfig::new_receiver_config(super::super::SQL_SERVER_RECEIVER_URN);
        node.config = raw;
        (super::super::SQL_SERVER_RECEIVER.create)(
            context,
            test_node("sql-server-test"),
            Arc::new(node),
            runtime.config(),
            &capabilities,
        )
    }

    /// Scenario: The factory validates and builds against existing shared-format checkpoint progress.
    /// Guarantees: Validation is side-effect-free; construction leases the same source without resetting it.
    #[test]
    fn shared_checkpoint_identity_and_exclusive_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state-\u{e9}");
        let mut raw = scalar(json!({"type":"int64","value":0}));
        raw["checkpoint"]["directory"] = json!(state);
        for _ in 0..2 {
            (super::super::SQL_SERVER_RECEIVER.validate_config)(&raw).unwrap();
        }
        assert!(!state.exists());
        let parsed = parse(raw.clone());
        let runtime = TestRuntime::<OtapPdata>::new();
        let store = CheckpointStore::new(
            &state,
            "group",
            "pipeline",
            runtime.config().name.as_ref(),
            parsed.source_id(),
            parsed.config_fingerprint().to_owned(),
        );
        let cursor = otel_arrow_dfe_scraper::database::Cursor::Scalar(ScalarValue::Int64(42));
        let (before, _) = store.write(0, &cursor).unwrap();
        let first = build(context(), raw.clone(), &runtime).unwrap();
        assert!(matches!(
            SourceLease::acquire(store.lease_key()),
            Err(LeaseError::AlreadyOwned)
        ));
        assert!(build(context(), raw.clone(), &runtime).is_err());
        assert_eq!(store.read().unwrap(), Some(before.clone()));
        drop(first);
        let second = build(context(), raw, &runtime).unwrap();
        assert_eq!(store.read().unwrap(), Some(before));
        drop(second);
        let _lease = SourceLease::acquire(store.lease_key()).unwrap();
    }

    /// Scenario: A sensitive checkpoint path names a file instead of a usable state directory.
    /// Guarantees: Factory failure reports a safe I/O category without exposing the path.
    #[test]
    fn lease_failure_redacts_paths() {
        let directory = tempfile::tempdir().unwrap();
        let blocked = directory.path().join("SENSITIVE-checkpoint");
        std::fs::write(&blocked, b"not a directory").unwrap();
        let mut raw = composite();
        raw["checkpoint"]["directory"] = json!(blocked);
        let Err(error) = build(context(), raw, &TestRuntime::<OtapPdata>::new()) else {
            panic!("expected lease error");
        };
        assert!(error.to_string().contains("lease I/O"));
        assert!(!format!("{error} {error:?}").contains("SENSITIVE"));
    }

    /// Scenario: Process memory pressure is already hard before the factory builds the receiver.
    /// Guarantees: Initial admission prevents credentials/connection work and shutdown releases ownership.
    #[test]
    fn initial_hard_pressure_prevents_connection() {
        use otel_arrow_dfe_engine::{control::NodeControlMsg, memory_limiter::MemoryPressureLevel};
        let directory = tempfile::tempdir().unwrap();
        let mut raw = composite();
        raw["checkpoint"]["directory"] = json!(directory.path());
        let context = context();
        context
            .memory_pressure_state()
            .set_level_for_tests(MemoryPressureLevel::Hard);
        let runtime = TestRuntime::<OtapPdata>::new();
        let wrapper = build(context, raw.clone(), &runtime).unwrap();
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation_concurrent(|mut ctx| async move {
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), ctx.recv())
                        .await
                        .is_err()
                );
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(2),
                    reason: "hard-pressure test complete".into(),
                })
                .await
                .unwrap();
            });
        let _replacement = build(self::context(), raw, &TestRuntime::<OtapPdata>::new()).unwrap();
    }
}
