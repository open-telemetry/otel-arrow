// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Adapter policy/deadlines reuse the executor's protocol and D1's TLS fixtures.

use super::*;
use crate::receivers::mysql_receiver::{
    execution::tests::protocol::{budget, column, row, server_error},
    worker::tests::{
        EOF, Fixture, after_current_job, closed, command, listen, observe_retirement, packet,
    },
};

async fn fixture_connect(adapter: &mut MySqlAdapter, options: mysql_async::OptsBuilder) {
    // TEST ONLY: verified setup is covered by the real-adapter tests.
    assert!(adapter.session.is_none());
    let timeout = adapter.plan().query().timeout();
    adapter.session = Some(MySqlSession::new(timeout).unwrap());
    adapter
        .session
        .as_mut()
        .unwrap()
        .worker_for_test()
        .run::<_, MySqlAdapterError>(&MySqlOperation::new(timeout).unwrap(), move |slot| {
            Box::pin(async move {
                *slot = Some(
                    mysql_async::Conn::new(options)
                        .await
                        .map_err(MySqlSessionError::from)?,
                );
                Ok(())
            })
        })
        .await
        .unwrap();
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Reply {
    Withheld,
    Cancelled,
    OnTime,
    Late,
}

async fn metadata_deadline(connect_seconds: u64, query_seconds: u64, reply: Reply) {
    let fixture = Fixture::new("localhost");
    let (listener, port) = listen().await;
    let options = fixture.options(port);
    let mut input = raw("snapshot");
    input["connection"]["connect_timeout"] = json!(format!("{connect_seconds}s"));
    input["query"]["timeout"] = json!(format!("{query_seconds}s"));
    input["query"]["statement"] = json!("SELECT event_id FROM scalar_events");
    let mut adapter = Owned::new(input, Credentials::new(credential()));
    let query = adapter.plan().query().clone();
    let sql = adapter.plan().driver_sql().to_owned();
    // Begin disconnected, then inject the fixture at the post-connect boundary.
    let stale = adapter.begin_operation().unwrap();
    let active = adapter.begin_operation().unwrap();
    let ready = matches!(reply, Reply::OnTime | Reply::Late);
    let (started, observed) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let server = async {
        let mut stream = fixture.authenticated(&listener).await;
        budget(&mut stream).await;
        assert_eq!(&command(&mut stream, 0x16).await[1..], sql.as_bytes());
        started.send(()).unwrap();
        if ready {
            released.await.unwrap();
            packet(&mut stream, 1, &[0, 1, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0]).await;
            packet(&mut stream, 2, &column(b"event_id")).await;
            packet(&mut stream, 3, EOF).await;
            packet(&mut stream, 4, &column(b"event_id")).await;
            packet(&mut stream, 5, EOF).await;
        }
        closed(stream.get_mut().0).await;
    };
    let client = async {
        fixture_connect(&mut adapter, options).await;
        let worker = adapter.session.as_mut().unwrap().worker_for_test();
        let retirement = observe_retirement(worker);
        let after_current = after_current_job(worker);
        let mut validation = Box::pin(adapter.validate_query(&query));
        tokio::select! {
            result = validation.as_mut() => panic!("prepare completed before its response: {result:?}"),
            result = observed => result.unwrap(),
        }
        stale.cancel().await.unwrap();
        assert!(poll!(validation.as_mut()).is_pending());
        assert!(!*retirement.borrow());
        if ready {
            let completed = after_current();
            release.send(()).unwrap();
            // Do not poll validation: the queue barrier proves its reply is ready.
            completed.await.unwrap();
        }
        let expired = matches!(reply, Reply::Withheld | Reply::Late);
        if reply == Reply::Cancelled {
            active.cancel().await.unwrap();
        } else if expired {
            // Pause only after real TLS/prepare (and, for Late, a queued reply).
            // Resume before native cleanup; timer-wheel deadlines round up to 1ms.
            tokio::time::pause();
            tokio::time::advance(
                Duration::from_secs(connect_seconds.min(query_seconds)) + Duration::from_millis(1),
            )
            .await;
            assert_eq!(
                active.0.remaining().is_ok(),
                query_seconds < connect_seconds
            );
        } else {
            assert!(active.0.remaining().is_ok());
        }
        let outcome = poll!(validation.as_mut());
        assert_eq!(
            *retirement.borrow(),
            reply != Reply::OnTime,
            "{reply:?}: {outcome:?}"
        );
        if expired {
            tokio::time::resume();
        }
        let result = match outcome {
            std::task::Poll::Ready(result) => result,
            std::task::Poll::Pending => validation.as_mut().await,
        };
        match reply {
            Reply::OnTime => assert_eq!(result.unwrap().len(), 1),
            Reply::Cancelled => assert_eq!(result, Err(MySqlWorkerError::Cancelled.into())),
            Reply::Withheld | Reply::Late => {
                assert_eq!(result, Err(MySqlWorkerError::Deadline.into()))
            }
        }
        drop(validation);
        assert_eq!(adapter.session.is_none(), reply != Reply::OnTime);
        adapter.shutdown().await.unwrap();
    };
    tokio::join!(server, client);
}

/// Scenario: Initial validation has unequal connect/query budgets and a withheld COM_STMT_PREPARE response.
/// Guarantees: The earlier deadline retires metadata work; stale cancellation is isolated and current cancellation joins cleanup.
#[tokio::test]
async fn initial_metadata_honors_query_timeout() {
    tokio::time::timeout(Duration::from_secs(120), async {
        for (connect, query, reply) in [
            (300, 30, Reply::Withheld),
            (30, 300, Reply::Withheld),
            (300, 30, Reply::Cancelled),
        ] {
            metadata_deadline(connect, query, reply).await;
        }
    })
    .await
    .expect("bounded metadata deadline scenario");
}

/// Scenario: Valid metadata is already queued when validation resumes before or after the query deadline.
/// Guarantees: A late inner Ready cannot bypass the query ceiling; an on-time reply succeeds despite stale cancellation.
#[tokio::test]
async fn ready_metadata_cannot_bypass_query_deadline() {
    tokio::time::timeout(Duration::from_secs(90), async {
        for reply in [Reply::OnTime, Reply::Late] {
            metadata_deadline(300, 30, reply).await;
        }
    })
    .await
    .expect("bounded ready metadata scenario");
}

/// Scenario: Native availability or statement failure arrives while draining after a valid row probe.
/// Guarantees: No page escapes; only availability after joined cleanup is retryable, and the adapter clears the disposed owner.
#[tokio::test]
async fn drain_failure_cleanup_policy() {
    tokio::time::timeout(Duration::from_secs(90), async {
        for available in [false, true] {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let options = fixture.options(port);
            let mut input = raw("scalar");
            input["query"]["statement"] =
                json!("SELECT event_id FROM scalar_events WHERE event_id > :id ORDER BY event_id");
            input["query"]["max_rows_per_poll"] = json!(1);
            input["watermark"]["initial"]["value"] = json!(0);
            let mut adapter = Owned::new(input, Credentials::new(credential()));
            let query = adapter.plan().query().clone();
            let sql = adapter.plan().driver_sql().to_owned();
            let server = async {
                let mut stream = fixture.authenticated(&listener).await;
                budget(&mut stream).await;
                assert_eq!(&command(&mut stream, 0x16).await[1..], sql.as_bytes());
                packet(&mut stream, 1, &[0, 1, 0, 0, 0, 1, 0, 2, 0, 0, 0, 0]).await;
                for sequence in [2, 3, 5] {
                    packet(&mut stream, sequence, &column(b"event_id")).await;
                    if sequence != 2 {
                        packet(&mut stream, sequence + 1, EOF).await;
                    }
                }
                budget(&mut stream).await;
                let _ = command(&mut stream, 0x17).await;
                packet(&mut stream, 1, &[1]).await;
                packet(&mut stream, 2, &column(b"event_id")).await;
                packet(&mut stream, 3, EOF).await;
                row(&mut stream, 4, 1).await;
                row(&mut stream, 5, 2).await;
                server_error(&mut stream, 6, if available { 1158 } else { 1064 }).await;
                closed(stream.get_mut().0).await;
            };
            let client = async {
                fixture_connect(&mut adapter, options).await;
                adapter.state = State::Connected;
                _ = adapter.begin_operation().unwrap();
                let _ = adapter.validate_query(&query).await.unwrap();
                _ = adapter.begin_operation().unwrap();
                let error = adapter
                    .execute(&query, &query.watermark().initial(), &|| {})
                    .await
                    .unwrap_err();
                assert_eq!(
                    error,
                    if available {
                        MySqlAdapterError::UnavailableAfterCleanup
                    } else {
                        MySqlSessionError::Statement.into()
                    }
                );
                assert!(!format!("{error:?} {error}").contains("secret"));
                assert_eq!(MySqlAdapter::is_retryable(&error), available);
                assert_eq!(MySqlAdapter::should_pause_source(&error), !available);
                assert!(adapter.session.is_none() && adapter.state == State::Disconnected);
                adapter.shutdown().await.unwrap();
            };
            tokio::join!(server, client);
        }
    })
    .await
    .expect("bounded adapter drain policy scenario");
}
