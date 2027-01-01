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
            "SELECT event_ts, event_id, payload FROM composite_events WHERE event_ts > :ts OR (event_ts = :ts AND event_id > :id) ORDER BY event_ts, event_id",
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

/// Scenario: All decoded rows are immediately ready, including a byte-deferred probe and discarded suffix.
/// Guarantees: Configured chunks yield without more reads, preserve page limits, and recheck cancellation or the original deadline before resuming.
#[tokio::test(start_paused = true)]
async fn ready_rows_yield_in_configured_chunks() {
    use mysql_async::{
        Column, Value as NativeValue,
        consts::{ColumnFlags, ColumnType},
    };
    use std::{cell::Cell, task::Poll};
    let columns = [Column::new(ColumnType::MYSQL_TYPE_LONGLONG)
        .with_name(b"event_id")
        .with_flags(ColumnFlags::NOT_NULL_FLAG)
        .with_character_set(63)
        .with_column_length(20)];
    let mut input = raw("scalar");
    input["query"]["statement"] =
        json!("SELECT event_id FROM scalar_events WHERE event_id > :id ORDER BY event_id");
    input["query"]["max_rows_per_poll"] = json!(4);
    input["watermark"]["initial"]["value"] = json!(0);
    let mut baseline = input.clone();
    baseline["query"]["max_rows_per_poll"] = json!(1);
    let generous = plan(baseline);
    let initial = generous.query().watermark().initial();
    let mut single = MySqlResult::prepare(&generous, &columns, 2)
        .unwrap()
        .page(&columns, &initial)
        .unwrap();
    assert!(
        single
            .push(vec![Some(NativeValue::Int(1))])
            .unwrap()
            .is_continue()
    );
    let one_row = page_bytes(&single.finish(MySqlResultEnd::Eof).unwrap());
    for chunk in [1, 2, 4] {
        for stop in 0..3 {
            input["query"]["fetch_size_rows"] = json!(chunk);
            input["query"]["max_batch_bytes"] = json!(one_row);
            let plan = plan(input.clone());
            let page = MySqlResult::prepare(&plan, &columns, 2)
                .unwrap()
                .page(&columns, &initial)
                .unwrap();
            let read = Cell::new(0);
            let operation = MySqlOperation::new(Duration::from_secs(30)).unwrap();
            let mut work = Box::pin(collect_rows(
                async || {
                    let index = read.get() + 1;
                    read.set(index);
                    Ok((index <= 5).then(|| vec![Some(NativeValue::Int(index))]))
                },
                page,
                &plan,
                &operation,
            ));
            assert!(matches!(futures::poll!(work.as_mut()), Poll::Pending));
            assert_eq!(read.get(), chunk as i64, "no read past the decode handoff");
            if stop == 1 {
                operation.cancel();
            } else if stop == 2 {
                tokio::time::advance(Duration::from_secs(31)).await;
            }
            if stop != 0 {
                let result = work.await;
                let expected = if stop == 1 {
                    MySqlWorkerError::Cancelled
                } else {
                    MySqlWorkerError::Deadline
                };
                assert!(
                    matches!(result, Err(MySqlExecutionError::Session(MySqlSessionError::Worker(error))) if error == expected)
                );
                assert_eq!(
                    read.get(),
                    chunk as i64,
                    "expired work cannot fetch another row"
                );
            } else {
                let (page, stopped) = work.await.unwrap();
                assert!(stopped);
                let page = page.finish(MySqlResultEnd::Stopped).unwrap();
                assert_eq!(page.rows.len(), 1);
                assert_eq!(
                    read.get(),
                    6,
                    "bounded probe and discarded suffix reached EOF"
                );
            }
        }
    }
}

/// Scenario: An unbounded ready snapshot exceeds rows or bytes, or is cancelled/expired at a decode handoff.
/// Guarantees: No partial page escapes and no extra row is read or drained after the first failed bound.
#[tokio::test(start_paused = true)]
async fn snapshot_overflow_and_interruption_stop_reading() {
    use mysql_async::{Column, Value as NativeValue, consts::ColumnType};
    use std::{cell::Cell, task::Poll};
    let columns = [Column::new(ColumnType::MYSQL_TYPE_BLOB)
        .with_name(b"payload")
        .with_column_length(4096)
        .with_character_set(63)];
    for stop in 0..4 {
        let mut input = raw("snapshot");
        input["query"]["statement"] = json!("SELECT payload FROM snapshot_rows LIMIT 100 OFFSET 1");
        input["query"]["max_rows_per_poll"] = json!(1);
        input["query"]["max_batch_bytes"] = json!(if stop == 1 { 1024 } else { 65536 });
        let plan = plan(input);
        assert!(plan.parameters().is_empty());
        assert_eq!(
            plan.driver_sql(),
            "SELECT payload FROM snapshot_rows LIMIT 100 OFFSET 1"
        );
        let page = MySqlResult::prepare(&plan, &columns, 0)
            .unwrap()
            .page(&columns, &Cursor::Snapshot)
            .unwrap();
        let reads = Cell::new(0);
        let operation = MySqlOperation::new(Duration::from_secs(30)).unwrap();
        let mut work = Box::pin(collect_rows(
            async || {
                reads.set(reads.get() + 1);
                Ok(Some(vec![Some(NativeValue::Bytes(vec![
                    b'x';
                    if stop == 1 {
                        2048
                    } else {
                        1
                    }
                ]))]))
            },
            page,
            &plan,
            &operation,
        ));
        if stop >= 2 {
            assert!(matches!(futures::poll!(work.as_mut()), Poll::Pending));
            assert_eq!(reads.get(), 1);
            if stop == 2 {
                operation.cancel();
            } else {
                tokio::time::advance(Duration::from_secs(31)).await;
            }
        }
        let error = work
            .await
            .err()
            .expect("bounded snapshot cannot emit a prefix");
        match stop {
            0 | 1 => assert_eq!(error, MySqlResultError::Limit.into()),
            2 => assert_eq!(error, MySqlWorkerError::Cancelled.into()),
            _ => assert_eq!(error, MySqlWorkerError::Deadline.into()),
        }
        assert_eq!(reads.get(), if stop == 0 { 2 } else { 1 });
    }
}

#[path = "execution_live_tests.rs"]
pub(in super::super) mod live;
#[path = "execution_protocol_tests.rs"]
pub(in super::super) mod protocol;
