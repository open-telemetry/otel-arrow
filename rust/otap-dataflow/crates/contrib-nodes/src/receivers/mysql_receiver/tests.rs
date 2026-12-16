// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{MySqlConnectionConfig, MySqlReceiverConfig};
use otel_arrow_dfe_scraper::database::{
    MAX_QUERY_BYTES, OnPermanentNack, ScalarValue, WatermarkConfig,
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

fn composite() -> Value {
    json!({
        "source_id": "mysql-events",
        "connection": {"host": "mysql.example.test", "database": "telemetry"},
        "query": {
            "statement": "SELECT event_id, event_ts, payload FROM events \
                WHERE event_ts > :last_timestamp \
                OR (event_ts = :last_timestamp AND event_id > :last_id) \
                ORDER BY event_ts, event_id",
            "max_rows_per_poll": 1000,
            "max_batch_bytes": "4MiB"
        },
        "watermark": {
            "mode": "composite",
            "timestamp": {
                "column": "event_ts", "bind": "last_timestamp",
                "initial": "2026-01-01T00:00:00.123456Z", "timezone": "UTC"
            },
            "tie_breaker": {"column": "event_id", "bind": "last_id", "initial": 0}
        },
        "checkpoint": {
            "directory": "state/mysql", "on_nack": "rewind",
            "nack_backoff": "1s", "max_consecutive_failures": 5
        }
    })
}

fn scalar(initial: Value) -> Value {
    let mut raw = composite();
    raw["watermark"] = json!({
        "mode": "scalar", "column": "event_id", "bind": "last_id", "initial": initial
    });
    raw
}

fn parse(raw: Value) -> MySqlReceiverConfig {
    serde_json::from_value(raw).expect("valid configuration")
}

fn rejects(raw: Value) -> String {
    let yaml = serde_yaml::to_string(&raw).unwrap();
    assert!(serde_yaml::from_str::<MySqlReceiverConfig>(&yaml).is_err());
    serde_json::from_value::<MySqlReceiverConfig>(raw)
        .expect_err("invalid configuration")
        .to_string()
}

/// Scenario: Composite configuration omits optional operational and TLS settings.
/// Guarantees: Defaults and shared policies are exposed without compiling or rewriting SQL/cursors.
#[test]
fn defaults_expose_preparation_contract() {
    let raw = composite();
    let config = parse(raw.clone());
    assert_eq!(config.source_id(), "mysql-events");
    assert_eq!(
        config.statement(),
        raw["query"]["statement"].as_str().unwrap()
    );
    assert_eq!(config.connection().host(), "mysql.example.test");
    assert_eq!(config.connection().database(), "telemetry");
    assert_eq!(config.connection().port(), 3306);
    assert_eq!(
        config.connection().connect_timeout(),
        Duration::from_secs(10)
    );
    assert!(config.connection().tls_enabled());
    assert_eq!(config.connection().ca_file(), None);
    assert_eq!(config.connection().server_name_override(), None);
    assert_eq!(config.polling().interval, Duration::from_secs(60));
    assert_eq!(config.polling().timeout, Duration::from_secs(30));
    assert_eq!(config.polling().fetch_size_rows, 300);
    assert_eq!(config.polling().max_rows_per_poll, 1000);
    assert_eq!(config.polling().max_batch_bytes, 4 * 1024 * 1024);
    assert_eq!(config.polling().catch_up.max_pages, 32);
    assert_eq!(
        config.polling().catch_up.max_duration,
        Duration::from_secs(10)
    );
    assert_eq!(
        config.checkpoint().on_permanent_nack,
        OnPermanentNack::Pause
    );
    assert_eq!(config.checkpoint().max_consecutive_failures, 5);
    let WatermarkConfig::Composite {
        timestamp,
        tie_breaker,
    } = config.watermark()
    else {
        panic!("expected composite watermark");
    };
    assert_eq!(timestamp.initial, "2026-01-01T00:00:00.123456Z");
    assert_eq!(tie_breaker.initial, 0);
}

/// Scenario: Snapshot and signed scalar modes are selected, including both int64 extremes.
/// Guarantees: Shared mode identities and exact initial values survive without inferred cursor types.
#[test]
fn snapshot_and_signed_scalar_modes() {
    let mut raw = composite();
    raw["watermark"] = json!({"mode": "snapshot"});
    assert!(matches!(
        parse(raw).watermark(),
        WatermarkConfig::Snapshot {}
    ));
    for value in [i64::MIN, 0, i64::MAX] {
        let config = parse(scalar(json!({"type": "int64", "value": value})));
        let WatermarkConfig::Scalar { initial, .. } = config.watermark() else {
            panic!("expected scalar watermark");
        };
        assert_eq!(initial, &ScalarValue::Int64(value));
    }
    for initial in [
        json!({"type": "uint64", "value": 0}),
        json!({"type": "string", "value": "0"}),
        json!({"type": "timestamp", "value": "2026-01-01T00:00:00Z"}),
        json!({"type": "int64", "value": 1.5}),
        json!({"type": "int64", "value": u64::MAX}),
    ] {
        _ = rejects(scalar(initial));
    }
}

/// Scenario: Operator SQL includes CTEs, joins, grouping, set operations, or even unsafe syntax.
/// Guarantees: Configuration preparation preserves text and never substitutes for later SQL validation.
#[test]
fn preparation_does_not_restrict_sql_patterns() {
    for statement in [
        "WITH events AS (SELECT 1 AS id) SELECT id FROM events",
        "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.id > :last_id ORDER BY a.id",
        "SELECT kind, COUNT(*) FROM (SELECT kind FROM events) AS e GROUP BY kind",
        "SELECT id FROM a UNION ALL SELECT id FROM b ORDER BY id",
        "  /* operator comment */ SELECT 1;  ",
        "DELETE FROM events; SELECT 1",
    ] {
        let mut raw = composite();
        raw["query"]["statement"] = json!(statement);
        assert_eq!(parse(raw).statement(), statement);
    }
}

/// Scenario: A statement is empty, whitespace-only, or at the shared byte-size boundary.
/// Guarantees: Only basic presence and resource bounds apply at this layer.
#[test]
fn statement_presence_and_byte_bound() {
    let mut raw = composite();
    raw["query"]["statement"] = json!("x".repeat(MAX_QUERY_BYTES));
    assert_eq!(parse(raw.clone()).statement().len(), MAX_QUERY_BYTES);
    for statement in [
        String::new(),
        " \t\n ".into(),
        "x".repeat(MAX_QUERY_BYTES + 1),
    ] {
        raw["query"]["statement"] = json!(statement);
        assert!(rejects(raw.clone()).contains("query.statement"));
    }
}

/// Scenario: Fetch size is omitted or explicitly configured near the page limit.
/// Guarantees: Omitted values use min(300, page limit), while explicit invalid values fail.
#[test]
fn fetch_size_defaults_are_not_explicit_value_clamping() {
    for limit in [1, 299, 300, 301, 10_000] {
        let mut raw = composite();
        raw["query"]["max_rows_per_poll"] = json!(limit);
        assert_eq!(parse(raw.clone()).polling().fetch_size_rows, 300.min(limit));
        for size in [1, limit] {
            raw["query"]["fetch_size_rows"] = json!(size);
            assert_eq!(parse(raw.clone()).polling().fetch_size_rows, size);
        }
        for size in [
            json!(0),
            json!(limit + 1),
            json!("1"),
            json!(1.5),
            Value::Null,
        ] {
            raw["query"]["fetch_size_rows"] = size;
            _ = rejects(raw.clone());
        }
    }
}

/// Scenario: Timing, row, byte, catch-up, and checkpoint budgets are at their supported boundaries.
/// Guarantees: MySQL accepts the shared lower/upper bounds and preserves explicit policies.
#[test]
fn budget_boundaries_and_policy_overrides() {
    for (interval, timeout, rows, bytes, pages, failures) in [
        ("1ms", "1ms", 1, 1, 1, 1),
        ("24h", "5min", 10_000, 256 * 1024 * 1024, 1024, 1000),
    ] {
        let mut raw = composite();
        raw["connection"]["connect_timeout"] = json!(timeout);
        raw["query"]["interval"] = json!(interval);
        raw["query"]["timeout"] = json!(timeout);
        raw["query"]["max_rows_per_poll"] = json!(rows);
        raw["query"]["fetch_size_rows"] = json!(rows);
        raw["query"]["max_batch_bytes"] = json!(bytes);
        raw["query"]["catch_up"] = json!({"max_pages": pages, "max_duration": timeout});
        raw["checkpoint"]["nack_backoff"] = json!(timeout);
        raw["checkpoint"]["max_consecutive_failures"] = json!(failures);
        raw["checkpoint"]["on_permanent_nack"] = json!("retry");
        let config = parse(raw);
        assert_eq!(config.polling().max_batch_bytes, bytes);
        assert_eq!(config.polling().fetch_size_rows, rows);
        assert_eq!(config.polling().catch_up.max_pages, pages);
        assert_eq!(config.checkpoint().max_consecutive_failures, failures);
        assert_eq!(
            config.checkpoint().on_permanent_nack,
            OnPermanentNack::Retry
        );
    }
    for catch_up in [
        json!({}),
        json!({"max_pages": 1}),
        json!({"max_duration": "1s"}),
    ] {
        let mut raw = composite();
        raw["query"]["catch_up"] = catch_up;
        _ = parse(raw);
    }
}

/// Scenario: Operators supply zero, excessive, or malformed budgets and checkpoint policies.
/// Guarantees: Shared validation failures are explicit rather than defaulted or silently reduced.
#[test]
fn invalid_budgets_and_checkpoint_policies_fail() {
    for (field, value) in [
        ("/query/interval", json!("0s")),
        ("/query/interval", json!("999us")),
        ("/query/interval", json!("86401s")),
        ("/query/timeout", json!("0s")),
        ("/query/timeout", json!("301s")),
        ("/connection/connect_timeout", json!("999us")),
        ("/connection/connect_timeout", json!("301s")),
        ("/query/max_rows_per_poll", json!(0)),
        ("/query/max_rows_per_poll", json!(10_001)),
        ("/query/max_batch_bytes", json!(0)),
        ("/query/max_batch_bytes", json!(256 * 1024 * 1024 + 1)),
        ("/query/max_batch_bytes", json!("not bytes")),
        ("/checkpoint/directory", json!("")),
        ("/checkpoint/directory", json!("../state")),
        ("/checkpoint/nack_backoff", json!("0s")),
        ("/checkpoint/nack_backoff", json!("301s")),
        ("/checkpoint/max_consecutive_failures", json!(0)),
        ("/checkpoint/max_consecutive_failures", json!(1001)),
        ("/checkpoint/on_nack", json!("drop")),
    ] {
        let mut raw = composite();
        let (parent, name) = field.rsplit_once('/').unwrap();
        raw.pointer_mut(parent).unwrap()[name] = value;
        _ = rejects(raw);
    }
    for catch_up in [
        json!({"max_pages": 0}),
        json!({"max_pages": 1025}),
        json!({"max_duration": "0s"}),
        json!({"max_duration": "301s"}),
    ] {
        let mut raw = composite();
        raw["query"]["catch_up"] = catch_up;
        _ = rejects(raw);
    }
}

/// Scenario: Endpoints and verified TLS identities are DNS names or unbracketed IP addresses.
/// Guarantees: Names normalize safely; the CA path is retained without opening it or connecting.
#[test]
fn connection_preparation_preserves_verified_tls_settings() {
    for (host, expected) in [
        ("MYSQL.EXAMPLE.TEST", "mysql.example.test"),
        ("127.0.0.1", "127.0.0.1"),
        ("::1", "::1"),
    ] {
        let connection: MySqlConnectionConfig = serde_json::from_value(json!({
            "host": host, "database": "events-archive", "port": 65535,
            "tls": {"ca_file": "missing-ca.pem", "server_name_override": "MYSQL.EXAMPLE.TEST"}
        }))
        .unwrap();
        assert_eq!(connection.host(), expected);
        assert_eq!(connection.port(), 65535);
        assert!(connection.tls_enabled());
        assert_eq!(connection.ca_file(), Some(Path::new("missing-ca.pem")));
        assert_eq!(
            connection.server_name_override(),
            Some("mysql.example.test")
        );
    }
}

/// Scenario: TLS is omitted, empty, explicitly enabled, or disabled with and without CA/identity overrides.
/// Guarantees: Verified TLS defaults on, plaintext requires explicit opt-out without CA/override fields, and non-boolean values fail redacted.
#[test]
fn tls_enablement_defaults_and_option_combinations() {
    for tls in [None, Some(json!({})), Some(json!({"enabled": true}))] {
        let mut raw = composite();
        if let Some(tls) = tls {
            raw["connection"]["tls"] = tls;
        }
        let direct: MySqlConnectionConfig =
            serde_json::from_value(raw["connection"].clone()).unwrap();
        let config = parse(raw);
        assert!(direct.tls_enabled());
        assert!(config.connection().tls_enabled());
        assert_eq!(config.connection().ca_file(), None);
        assert_eq!(config.connection().server_name_override(), None);
    }

    for enabled in [false, true] {
        for ca in [false, true] {
            for override_name in [false, true] {
                let mut tls = json!({"enabled": enabled});
                if ca {
                    tls["ca_file"] = json!("SENSITIVE-CA.pem");
                }
                if override_name {
                    tls["server_name_override"] = json!("SENSITIVE.EXAMPLE.TEST");
                }
                let mut raw = composite();
                raw["connection"]["tls"] = tls;
                let valid = enabled || (!ca && !override_name);
                if valid {
                    let config = parse(raw);
                    assert_eq!(config.connection().tls_enabled(), enabled);
                    assert_eq!(
                        config.connection().ca_file(),
                        ca.then_some(Path::new("SENSITIVE-CA.pem"))
                    );
                    assert_eq!(
                        config.connection().server_name_override(),
                        override_name.then_some("sensitive.example.test")
                    );
                } else {
                    let message = rejects(raw);
                    assert!(message.contains("connection.tls.enabled=false"));
                    assert!(!message.contains("SENSITIVE"));
                    assert!(!message.contains("sensitive"));
                }
            }
        }
    }

    for invalid in [
        Value::Null,
        json!("true"),
        json!("false"),
        json!(0),
        json!(1),
        json!([]),
        json!({}),
    ] {
        let mut raw = composite();
        raw["connection"]["tls"] = json!({"enabled": invalid});
        _ = rejects(raw);
    }
}

/// Scenario: Source identities, endpoints, ports, database names, and CA paths are malformed.
/// Guarantees: Invalid local options fail before any transport or filesystem operation.
#[test]
fn invalid_identity_and_connection_fields_fail() {
    for source in ["", "contains spaces", "../source", "\u{e9}"] {
        let mut raw = composite();
        raw["source_id"] = json!(source);
        _ = rejects(raw);
    }
    let mut raw = composite();
    raw["source_id"] = json!("x".repeat(256));
    assert_eq!(parse(raw.clone()).source_id().len(), 256);
    raw["source_id"] = json!("x".repeat(257));
    _ = rejects(raw);
    for host in [
        "",
        " host",
        "*.example.test",
        "mysql://user:password@host/db",
        "host:3306",
        "[::1]",
        "host/name",
        "host\n",
    ] {
        let mut raw = composite();
        raw["connection"]["host"] = json!(host);
        _ = rejects(raw);
        let mut raw = composite();
        raw["connection"]["tls"] = json!({"server_name_override": host});
        _ = rejects(raw);
    }
    for port in [json!(0), json!(65536), json!(-1), json!("3306"), json!(3.5)] {
        let mut raw = composite();
        raw["connection"]["port"] = port;
        _ = rejects(raw);
    }
    for database in [
        "".to_owned(),
        "x".repeat(65),
        "bad/name".into(),
        "bad.name".into(),
        "trailing ".into(),
        "bad\0name".into(),
    ] {
        let mut raw = composite();
        raw["connection"]["database"] = json!(database);
        _ = rejects(raw);
    }
    for path in ["", " ", "bad\0path"] {
        let mut raw = composite();
        raw["connection"]["tls"] = json!({"ca_file": path});
        _ = rejects(raw);
    }
}

/// Scenario: Configurations contain credentials, DSNs, bypass flags, or unrecognized nested fields.
/// Guarantees: No hidden insecure option or misspelled setting is ignored at any configuration level.
#[test]
fn unknown_and_insecure_fields_are_rejected() {
    for object in [
        "",
        "/connection",
        "/connection/tls",
        "/query",
        "/query/catch_up",
        "/watermark",
        "/watermark/timestamp",
        "/watermark/tie_breaker",
        "/checkpoint",
    ] {
        let mut raw = composite();
        raw["connection"]["tls"] = json!({});
        raw["query"]["catch_up"] = json!({});
        _ = raw
            .pointer_mut(object)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), json!("sensitive"));
        _ = rejects(raw);
    }
    for field in [
        "user",
        "username",
        "password",
        "credentials",
        "dsn",
        "url",
        "connection_string",
    ] {
        let mut raw = composite();
        raw["connection"][field] = json!("sensitive");
        _ = rejects(raw);
    }
    for field in [
        "enable",
        "insecure",
        "trust_server_certificate",
        "skip_verify",
    ] {
        for value in [true, false] {
            let mut raw = composite();
            raw["connection"]["tls"] = json!({(field): value});
            _ = rejects(raw);
        }
    }
}

/// Scenario: Required fields and optional fields with defaults are explicitly null.
/// Guarantees: Null never becomes an omitted setting, including nested shared configurations.
#[test]
fn explicit_nulls_are_rejected() {
    let mut base = composite();
    base["connection"]["port"] = json!(3306);
    base["connection"]["connect_timeout"] = json!("10s");
    base["connection"]["tls"] =
        json!({"enabled": true, "ca_file": "ca.pem", "server_name_override": "db.test"});
    base["query"]["interval"] = json!("60s");
    base["query"]["timeout"] = json!("30s");
    base["query"]["fetch_size_rows"] = json!(300);
    base["query"]["catch_up"] = json!({"max_pages": 32, "max_duration": "10s"});
    base["checkpoint"]["on_permanent_nack"] = json!("pause");
    for field in [
        "",
        "/source_id",
        "/connection",
        "/connection/host",
        "/connection/port",
        "/connection/database",
        "/connection/connect_timeout",
        "/connection/tls",
        "/connection/tls/enabled",
        "/connection/tls/ca_file",
        "/connection/tls/server_name_override",
        "/query",
        "/query/statement",
        "/query/interval",
        "/query/timeout",
        "/query/fetch_size_rows",
        "/query/max_rows_per_poll",
        "/query/max_batch_bytes",
        "/query/catch_up",
        "/query/catch_up/max_pages",
        "/query/catch_up/max_duration",
        "/watermark",
        "/watermark/mode",
        "/watermark/timestamp",
        "/watermark/timestamp/column",
        "/watermark/timestamp/bind",
        "/watermark/timestamp/initial",
        "/watermark/timestamp/timezone",
        "/watermark/tie_breaker",
        "/watermark/tie_breaker/column",
        "/watermark/tie_breaker/bind",
        "/watermark/tie_breaker/initial",
        "/checkpoint",
        "/checkpoint/directory",
        "/checkpoint/on_nack",
        "/checkpoint/on_permanent_nack",
        "/checkpoint/nack_backoff",
        "/checkpoint/max_consecutive_failures",
    ] {
        let mut raw = base.clone();
        *raw.pointer_mut(field).unwrap() = Value::Null;
        _ = rejects(raw);
    }
    for field in [
        "/watermark/column",
        "/watermark/bind",
        "/watermark/initial",
        "/watermark/initial/type",
        "/watermark/initial/value",
    ] {
        let mut raw = scalar(json!({"type": "int64", "value": 0}));
        *raw.pointer_mut(field).unwrap() = Value::Null;
        _ = rejects(raw);
    }
}

/// Scenario: Watermarks have invalid names, duplicate roles, missing values, or malformed timestamps.
/// Guarantees: Shared cursor configuration is validated without inspecting SQL or live result metadata.
#[test]
fn invalid_watermark_fields_fail() {
    for (field, value) in [
        ("/watermark/mode", json!("unknown")),
        ("/watermark/timestamp/column", json!("")),
        ("/watermark/timestamp/bind", json!(":timestamp")),
        (
            "/watermark/timestamp/initial",
            json!("2026-02-30T00:00:00Z"),
        ),
        ("/watermark/timestamp/timezone", json!("local")),
        ("/watermark/tie_breaker/column", json!("EVENT_TS")),
        ("/watermark/tie_breaker/bind", json!("LAST_TIMESTAMP")),
        ("/watermark/tie_breaker/initial", json!(1.5)),
    ] {
        let mut raw = composite();
        *raw.pointer_mut(field).unwrap() = value;
        _ = rejects(raw);
    }
    for field in [
        "source_id",
        "connection",
        "query",
        "watermark",
        "checkpoint",
    ] {
        let mut raw = composite();
        _ = raw.as_object_mut().unwrap().remove(field);
        _ = rejects(raw);
    }
}

/// Scenario: JSON and YAML parsing fail on data containing endpoint, SQL, credential, or cursor markers.
/// Guarantees: Public diagnostics and Debug output never echo operator values or underlying parse errors.
#[test]
fn diagnostics_and_debug_are_redacted() {
    let marker = "SENSITIVE-MARKER-123";
    let mut raw = composite();
    raw["source_id"] = json!(marker);
    raw["connection"]["host"] = json!(marker);
    raw["connection"]["database"] = json!(marker);
    raw["query"]["statement"] = json!(marker);
    raw["watermark"]["timestamp"]["initial"] = json!("2026-01-01T00:00:00.123456Z");
    let config = parse(raw.clone());
    for diagnostic in [format!("{config:?}"), format!("{:?}", config.connection())] {
        assert!(!diagnostic.contains(marker));
        assert!(!diagnostic.contains("2026-01-01"));
    }
    for (field, value) in [
        ("/source_id", json!(format!("{marker}/invalid"))),
        (
            "/connection",
            json!({"host": marker, "database": marker, "password": marker}),
        ),
        ("/watermark/timestamp/initial", json!(marker)),
        ("/query/max_rows_per_poll", json!(marker)),
        ("/checkpoint/nack_backoff", json!(marker)),
    ] {
        let mut invalid = raw.clone();
        *invalid.pointer_mut(field).unwrap() = value;
        assert!(!rejects(invalid.clone()).contains(marker));
        let yaml = serde_yaml::to_string(&invalid).unwrap();
        let error = serde_yaml::from_str::<MySqlReceiverConfig>(&yaml).unwrap_err();
        assert!(!format!("{error:?} {error}").contains(marker));
    }
    let yaml = serde_yaml::to_string(&raw).unwrap();
    let config = serde_yaml::from_str::<MySqlReceiverConfig>(&yaml).unwrap();
    assert_eq!(config.statement(), marker);
}

/// Scenario: Direct YAML input supplies nulls, booleans, or numbers in string fields.
/// Guarantees: Both public configuration types reject scalar coercion, including nested shared fields.
#[test]
fn yaml_string_fields_reject_non_string_scalars() {
    let mut base = composite();
    base["connection"]["tls"] = json!({"ca_file": "ca.pem", "server_name_override": "db.test"});
    for field in [
        "/source_id",
        "/connection/host",
        "/connection/database",
        "/connection/tls/ca_file",
        "/connection/tls/server_name_override",
        "/query/statement",
        "/watermark/timestamp/column",
        "/watermark/timestamp/bind",
        "/watermark/timestamp/initial",
        "/watermark/timestamp/timezone",
        "/watermark/tie_breaker/column",
        "/watermark/tie_breaker/bind",
        "/checkpoint/directory",
    ] {
        let mut raw = base.clone();
        *raw.pointer_mut(field).unwrap() = json!("STRICT_YAML_VALUE");
        for scalar in [
            "null",
            "~",
            "",
            "false",
            "true",
            "987654321",
            "-987654321",
            "1.5",
        ] {
            let yaml = serde_yaml::to_string(&raw)
                .unwrap()
                .replace("STRICT_YAML_VALUE", scalar);
            let error = serde_yaml::from_str::<MySqlReceiverConfig>(&yaml).expect_err(field);
            assert!(!format!("{error:?} {error}").contains("987654321"));
            if field.starts_with("/connection/") {
                let yaml = serde_yaml::to_string(&raw["connection"])
                    .unwrap()
                    .replace("STRICT_YAML_VALUE", scalar);
                let error = serde_yaml::from_str::<MySqlConnectionConfig>(&yaml).expect_err(field);
                assert!(!format!("{error:?} {error}").contains("987654321"));
            }
        }
    }
    for field in ["column", "bind"] {
        for value in [Value::Null, json!(true), json!(123)] {
            let mut raw = scalar(json!({"type": "int64", "value": 0}));
            raw["watermark"][field] = value;
            _ = rejects(raw);
        }
    }
}

/// Scenario: YAML quotes or explicitly tags strings that resemble other scalar types.
/// Guarantees: Actual strings remain accepted; strictness does not ban their literal contents.
#[test]
fn yaml_quoted_scalars_remain_strings() {
    let yaml = "host: 'false'\ndatabase: 'null'\ntls:\n  ca_file: !!str 123\n  server_name_override: 'true'";
    let connection: MySqlConnectionConfig = serde_yaml::from_str(yaml).unwrap();
    assert_eq!(connection.host(), "false");
    assert_eq!(connection.database(), "null");
    assert_eq!(connection.ca_file(), Some(Path::new("123")));
    assert_eq!(connection.server_name_override(), Some("true"));
    let mut raw = composite();
    raw["source_id"] = json!("123");
    raw["query"]["statement"] = json!("false");
    raw["checkpoint"]["directory"] = json!("null");
    let yaml = serde_yaml::to_string(&raw).unwrap();
    let config: MySqlReceiverConfig = serde_yaml::from_str(&yaml).unwrap();
    assert_eq!(config.source_id(), "123");
    assert_eq!(config.statement(), "false");
    assert_eq!(config.checkpoint().directory, "null");
}

/// Scenario: YAML or JSON repeats fields, or a standalone YAML connection has an unknown field.
/// Guarantees: Type-preserving deserialization retains duplicate detection and redacts parser errors.
#[test]
fn yaml_and_json_duplicate_fields_remain_rejected() {
    fn rejects_duplicates<T: serde::de::DeserializeOwned>(raw: &Value) {
        let yaml = serde_yaml::to_string(raw).unwrap();
        for line in yaml.lines() {
            let duplicate = yaml.replacen(line, &format!("{line}\n{line}"), 1);
            assert!(serde_yaml::from_str::<T>(&duplicate).is_err(), "{line}");
        }
        let json = serde_json::to_string(raw).unwrap();
        for field in [r#""host":"mysql.example.test""#, r#""ca_file":"ca.pem""#] {
            assert!(json.contains(field));
            let duplicate = json.replace(field, &format!("{field},{field}"));
            assert!(serde_json::from_str::<T>(&duplicate).is_err());
        }
    }
    let mut raw = composite();
    raw["query"]["statement"] = json!("SELECT 1");
    raw["connection"]["tls"] = json!({"ca_file": "ca.pem"});
    rejects_duplicates::<MySqlReceiverConfig>(&raw);
    rejects_duplicates::<MySqlConnectionConfig>(&raw["connection"]);
    for field in ["unknown", "password", "dsn"] {
        let yaml = format!("host: db.test\ndatabase: events\n{field}: SENSITIVE-MARKER");
        let error = serde_yaml::from_str::<MySqlConnectionConfig>(&yaml).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("SENSITIVE-MARKER"));
    }
}
