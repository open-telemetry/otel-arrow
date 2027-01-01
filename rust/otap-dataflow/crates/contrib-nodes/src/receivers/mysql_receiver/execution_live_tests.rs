// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Explicit selection requires the owned verified-TLS fixture, never an implicit skip.

use super::*;
use crate::receivers::mysql_receiver::{
    session::live_tests::{Metadata, session_id},
    value::MySqlValueError,
};
use otel_arrow_dfe_scraper::database::CellValue;

pub(in super::super::super) fn configured(
    metadata: &Metadata,
    mode: &str,
    directory: &std::path::Path,
) -> Value {
    let mut input = raw(mode);
    let connection = metadata.config();
    input["connection"] = json!({
        "host": connection.host(), "port": connection.port(), "database": connection.database(),
        "connect_timeout": "30s",
        "tls": {"ca_file": connection.ca_file(), "server_name_override": connection.server_name_override()}
    });
    input["checkpoint"]["directory"] = json!(directory.join("unused-checkpoint"));
    input
}

async fn connected(input: Value, metadata: &Metadata) -> (Owned, Arc<MySqlQueryPlan>) {
    let plan = plan(input);
    let mut session = Owned::new(plan.query().timeout());
    let config = metadata.config();
    session
        .connect(
            &MySqlOperation::new(config.connect_timeout()).unwrap(),
            &config,
            &metadata.credentials(),
        )
        .await
        .expect("verified production setup");
    (session, plan)
}

async fn page(
    session: &mut MySqlSession,
    plan: &Arc<MySqlQueryPlan>,
    cursor: &Cursor,
) -> QueryPage {
    execute_on(
        session,
        plan,
        cursor,
        &MySqlOperation::new(plan.query().timeout()).unwrap(),
    )
    .await
    .expect("live prepared page")
}

/// Scenario: The restricted MySQL 8.4 fixture executes an authored-limit snapshot, projection/repeated scalar binds and canonical composite guards.
/// Guarantees: Zero-bind snapshot EOF, lexical typed binds, exact metadata/cursors, row probes and cached reuse work inside the verified session.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_executor_modes() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    for mode in ["snapshot", "scalar", "composite"] {
        let mut input = configured(&metadata, mode, directory.path());
        if mode == "snapshot" {
            input["query"]["statement"] =
                json!("SELECT label, value FROM snapshot_rows LIMIT 3 OFFSET 0");
        } else {
            input["query"]["max_rows_per_poll"] = json!(2);
        }
        if mode == "scalar" {
            input["query"]["statement"] = json!(
                "SELECT event_id, payload, CAST(:id AS SIGNED) AS previous, CAST(:id AS SIGNED) AS repeated, '?' AS marker FROM scalar_events WHERE event_id > :id ORDER BY event_id"
            );
        }
        let (mut session, plan) = connected(input, &metadata).await;
        let columns = prepare_on(&mut session, &plan).await.unwrap();
        let original_id = session_id(&mut session).await;
        let mut cursor = plan.query().watermark().initial();
        let mut positions = Vec::new();
        for count in match mode {
            "snapshot" => vec![3, 3],
            "scalar" => vec![2, 2, 0],
            _ => vec![2, 2, 1, 0],
        } {
            let page = page(&mut session, &plan, &cursor).await;
            assert_eq!(page.columns, columns);
            assert_eq!(page.rows.len(), count);
            if mode == "snapshot" {
                assert!(page.rows.iter().all(|row| row.cursor == Cursor::Snapshot));
                assert_eq!(
                    page.rows
                        .iter()
                        .filter(|r| r.row.values == [CellValue::Null, CellValue::Null])
                        .count(),
                    1
                );
                assert_eq!(
                    page.rows
                        .iter()
                        .filter(|r| r.row.values
                            == [CellValue::String("duplicate".into()), CellValue::Int64(7)])
                        .count(),
                    2
                );
            } else {
                if let Cursor::Scalar(ScalarValue::Int64(previous)) = &cursor {
                    for row in &page.rows {
                        assert_eq!(
                            &row.row.values[2..4],
                            &[CellValue::Int64(*previous), CellValue::Int64(*previous)]
                        );
                    }
                }
                for row in page.rows {
                    positions.push(match &row.cursor {
                        Cursor::Scalar(ScalarValue::Int64(value)) => *value,
                        Cursor::Composite(value) => value.tie_breaker,
                        _ => panic!("explicit cursor mode"),
                    });
                    cursor = row.cursor;
                }
            }
            assert_eq!(session_id(&mut session).await, original_id);
        }
        if mode == "scalar" {
            assert_eq!(positions, [-1, 0, 1, i64::MAX]);
        }
        if mode == "composite" {
            assert_eq!(positions, [-1, 0, 1, 2, 3]);
            assert_eq!(
                cursor,
                Cursor::composite("2026-10-05T00:00:02.123456Z".into(), 3)
            );
        }
        session.shutdown().await.unwrap();
    }
    assert!(!directory.path().join("unused-checkpoint").exists());
}

async fn snapshot_shape(sql: &str, count: usize) {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    let mut input = configured(&metadata, "snapshot", directory.path());
    input["query"]["statement"] = json!(sql);
    input["query"]["max_rows_per_poll"] = json!(count);
    let (mut session, plan) = connected(input, &metadata).await;
    let columns = prepare_on(&mut session, &plan).await.unwrap();
    for _ in 0..2 {
        let page = page(&mut session, &plan, &Cursor::Snapshot).await;
        assert_eq!(page.columns, columns);
        assert_eq!(page.rows.len(), count);
        assert!(page.rows.iter().all(|row| row.cursor == Cursor::Snapshot));
    }
    session.shutdown().await.unwrap();
}

/// Scenario: A real UNION ALL snapshot changes informational native metadata between prepare and execute.
/// Guarantees: Relevant metadata remains enforced without rejecting harmless BINARY_FLAG or VARCHAR decimal changes.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_executor_union_snapshot() {
    snapshot_shape(
        "SELECT label, value FROM snapshot_rows UNION ALL SELECT label, value FROM snapshot_rows",
        6,
    )
    .await;
}

/// Scenario: A real grouped COUNT snapshot reports different informational prepared and execution flags.
/// Guarantees: Both first execution and cached reuse accept the same semantic schema and complete aggregate result.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_executor_grouped_snapshot() {
    snapshot_shape(
        "SELECT label, COUNT(*) AS total FROM snapshot_rows GROUP BY label",
        2,
    )
    .await;
}

/// Scenario: Real binary rows exactly fill one retained scalar row, with later rows still arriving inside the native limit.
/// Guarantees: Byte-boundary probes and discarded tails do not skip progress, and snapshots fail instead of returning a partial prefix.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_executor_byte_boundaries() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    let mut input = configured(&metadata, "scalar", directory.path());
    input["query"]["statement"] = json!(
        "SELECT event_id, REPEAT('x', 1000) AS payload FROM scalar_events WHERE event_id > :id ORDER BY event_id"
    );
    input["query"]["max_rows_per_poll"] = json!(1);
    let (mut probe, probe_plan) = connected(input.clone(), &metadata).await;
    let _ = prepare_on(&mut probe, &probe_plan).await.unwrap();
    let first = page(
        &mut probe,
        &probe_plan,
        &probe_plan.query().watermark().initial(),
    )
    .await;
    let budget = page_bytes(&first);
    probe.shutdown().await.unwrap();
    input["query"]["max_rows_per_poll"] = json!(4);
    input["query"]["max_batch_bytes"] = json!(budget);
    let (mut session, plan) = connected(input, &metadata).await;
    let _ = prepare_on(&mut session, &plan).await.unwrap();
    let mut cursor = plan.query().watermark().initial();
    for expected in [-1, 0, 1, i64::MAX] {
        let page = page(&mut session, &plan, &cursor).await;
        assert_eq!(page.rows.len(), 1);
        assert!(page_bytes(&page) <= budget);
        cursor = page.rows[0].cursor.clone();
        assert_eq!(cursor, Cursor::Scalar(ScalarValue::Int64(expected)));
    }
    assert!(page(&mut session, &plan, &cursor).await.is_empty());
    session.shutdown().await.unwrap();
    for (rows, bytes) in [(2, 65536), (3, 1024)] {
        let mut input = configured(&metadata, "snapshot", directory.path());
        input["query"]["max_rows_per_poll"] = json!(rows);
        input["query"]["max_batch_bytes"] = json!(bytes);
        input["query"]["statement"] =
            json!("SELECT REPEAT('x', 1000) AS payload FROM snapshot_rows");
        let (mut session, plan) = connected(input, &metadata).await;
        let _ = prepare_on(&mut session, &plan).await.unwrap();
        assert_eq!(
            execute_on(
                &mut session,
                &plan,
                &Cursor::Snapshot,
                &MySqlOperation::new(plan.query().timeout()).unwrap(),
            )
            .await,
            Err(MySqlResultError::Limit.into())
        );
        assert_retired(&mut session).await;
        session.shutdown().await.unwrap();
    }
}

/// Scenario: Real prepared metadata, temporal values or row storage violate deterministic conversion contracts.
/// Guarantees: Unsupported types, invalid values and overflow remain exact outer errors; the owner retires and joins without returning a prefix.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_executor_permanent_failures() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    for (sql, during_validation, expected) in [
        (
            "SELECT geometry_value FROM invalid_values",
            true,
            MySqlResultError::Value(MySqlValueError::UnsupportedType),
        ),
        (
            "SELECT zero_date FROM invalid_values",
            false,
            MySqlResultError::Value(MySqlValueError::Value),
        ),
        (
            "SELECT payload FROM oversize_rows",
            false,
            MySqlResultError::Limit,
        ),
    ] {
        let mut input = configured(&metadata, "snapshot", directory.path());
        input["query"]["statement"] = json!(sql);
        let (mut session, plan) = connected(input, &metadata).await;
        let validation = prepare_on(&mut session, &plan).await;
        let error = if during_validation {
            validation.unwrap_err()
        } else {
            let _ = validation.unwrap();
            execute_on(
                &mut session,
                &plan,
                &Cursor::Snapshot,
                &MySqlOperation::new(plan.query().timeout()).unwrap(),
            )
            .await
            .unwrap_err()
        };
        assert_eq!(error, MySqlExecutionError::Result(expected));
        assert_retired(&mut session).await;
        session.shutdown().await.unwrap();
    }
}
