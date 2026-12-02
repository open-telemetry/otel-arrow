// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::receivers::mysql_receiver::{
    MySqlReceiverConfig, MySqlSession, result::tests::page_bytes, session::tests::Owned,
};
use otel_arrow_dfe_scraper::database::ScalarValue;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

pub(in super::super) fn raw(mode: &str) -> Value {
    let (sql, watermark) = match mode {
        "snapshot" => (
            "SELECT label, value FROM snapshot_rows",
            json!({"mode": mode}),
        ),
        "scalar" => (
            "SELECT event_id, payload FROM scalar_events WHERE event_id > :id ORDER BY event_id",
            json!({"mode": mode, "column": "event_id", "bind": "id",
                "initial": {"type": "int64", "value": i64::MIN}}),
        ),
        "composite" => (
            "SELECT event_ts, event_id, payload FROM composite_events WHERE (event_id > :id AND event_ts = :ts) OR event_ts > :ts ORDER BY event_ts, event_id",
            json!({"mode": mode, "timestamp": {"column": "event_ts", "bind": "ts",
                "initial": "2026-10-05T00:00:00.000000Z", "timezone": "UTC"},
                "tie_breaker": {"column": "event_id", "bind": "id", "initial": -1}}),
        ),
        _ => panic!("fixture mode"),
    };
    json!({
        "source_id": "execution-test", "connection": {"host": "localhost", "database": "fixture"},
        "query": {"statement": sql, "max_rows_per_poll": 3, "fetch_size_rows": 1, "max_batch_bytes": 65536,
            "catch_up": {"max_pages": 32, "max_duration": "10s"}},
        "watermark": watermark,
        "checkpoint": {"directory": "unused", "on_nack": "rewind", "nack_backoff": "1s", "max_consecutive_failures": 5}
    })
}

fn plan(input: Value) -> Arc<MySqlQueryPlan> {
    let config: MySqlReceiverConfig = serde_json::from_value(input).unwrap();
    Arc::new(MySqlQueryPlan::prepare(&config).unwrap())
}

async fn prepare_on(
    session: &mut MySqlSession,
    plan: &Arc<MySqlQueryPlan>,
) -> Result<Vec<ColumnMetadata>> {
    let operation = MySqlOperation::new(plan.query().timeout()).unwrap();
    let scope = operation.clone();
    let plan = Arc::clone(plan);
    session
        .run(&operation, move |conn| {
            Box::pin(async move { prepare(conn, &plan, &scope).await })
        })
        .await
}

async fn execute_on(
    session: &mut MySqlSession,
    plan: &Arc<MySqlQueryPlan>,
    cursor: &Cursor,
    operation: &MySqlOperation,
) -> Result<QueryPage> {
    let scope = operation.clone();
    let plan = Arc::clone(plan);
    let cursor = cursor.clone();
    session
        .run(operation, move |conn| {
            Box::pin(async move { execute(conn, &plan, &cursor, &scope).await })
        })
        .await
}

async fn assert_retired(session: &mut MySqlSession) {
    assert_eq!(
        session
            .run::<(), MySqlExecutionError>(
                &MySqlOperation::new(Duration::from_secs(30)).unwrap(),
                |_| Box::pin(async { panic!("retired worker must not invoke callback") }),
            )
            .await,
        Err(MySqlWorkerError::Retired.into())
    );
}

#[path = "execution_live_tests.rs"]
pub(in super::super) mod live;
#[path = "execution_protocol_tests.rs"]
pub(in super::super) mod protocol;
