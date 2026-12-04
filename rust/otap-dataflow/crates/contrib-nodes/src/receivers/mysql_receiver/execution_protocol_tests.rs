// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Controlled protocol faults reuse D1's TLS fixture, not production session qualification.

use super::*;
use crate::receivers::mysql_receiver::worker::tests::{
    EOF, Fixture, OK, closed, command, listen, packet,
};
use tokio::net::TcpStream;
use tokio_rustls::server::TlsStream;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Complete,
    Empty,
    ExcessRows,
    MoreRows,
    MoreEmpty,
    FollowingError,
    DrainError,
    Cancel,
    Metadata,
    Parameters,
    DuplicateProbe,
    DecreasingProbe,
}

pub(in super::super::super) fn column(name: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for field in [b"def".as_slice(), b"", b"", b"", name, b""] {
        bytes.push(u8::try_from(field.len()).unwrap());
        bytes.extend_from_slice(field);
    }
    bytes.extend_from_slice(&[12, 63, 0, 20, 0, 0, 0, 8, 1, 0, 0, 0, 0]);
    bytes
}

pub(in super::super::super) async fn budget(stream: &mut TlsStream<TcpStream>) {
    assert!(command(stream, 3).await[1..].starts_with(b"SET SESSION max_execution_time = "));
    packet(stream, 1, OK).await;
}

pub(in super::super::super) async fn row(
    stream: &mut TlsStream<TcpStream>,
    sequence: u8,
    value: i64,
) {
    let mut bytes = vec![0, 0];
    bytes.extend_from_slice(&value.to_le_bytes());
    packet(stream, sequence, &bytes).await;
}

pub(in super::super::super) async fn server_error(
    stream: &mut TlsStream<TcpStream>,
    sequence: u8,
    code: u16,
) {
    let mut bytes = vec![0xff];
    bytes.extend_from_slice(&code.to_le_bytes());
    bytes.extend_from_slice(b"#HY000secret-native-diagnostic");
    packet(stream, sequence, &bytes).await;
}

/// Scenario: Prepared binary results are empty, overflow, change metadata, fail a probe/drain, or continue with rows, empty OK or deferred errors.
/// Guarantees: Exact SQL/count/binds and all-result completion are checked; no failed page escapes, outer errors retire, and every owner joins.
#[tokio::test]
async fn bounded_protocol_and_drain_failures() {
    // Real socket handoffs select failure points; this is only a failure guard.
    tokio::time::timeout(Duration::from_secs(90), async {
        for case in [
            Case::Complete,
            Case::Empty,
            Case::ExcessRows,
            Case::MoreRows,
            Case::MoreEmpty,
            Case::FollowingError,
            Case::DrainError,
            Case::Cancel,
            Case::Metadata,
            Case::Parameters,
            Case::DuplicateProbe,
            Case::DecreasingProbe,
        ] {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let options = fixture.options(port);
            let mut input = raw("scalar");
            input["query"]["statement"] =
                json!("SELECT event_id FROM scalar_events WHERE event_id > :id ORDER BY event_id");
            input["query"]["max_rows_per_poll"] = json!(1);
            input["watermark"]["initial"]["value"] = json!(0);
            let plan = plan(input);
            let sql = plan.driver_sql().to_owned();
            let (ready, observed) = tokio::sync::oneshot::channel();
            let server = async {
                let mut stream = fixture.authenticated(&listener).await;
                budget(&mut stream).await;
                assert_eq!(&command(&mut stream, 0x16).await[1..], sql.as_bytes());
                let count = if case == Case::Parameters { 1 } else { 2 };
                packet(&mut stream, 1, &[0, 1, 0, 0, 0, 1, 0, count, 0, 0, 0, 0]).await;
                let definition = column(b"event_id");
                for index in 0..count {
                    packet(&mut stream, 2 + index, &definition).await;
                }

                packet(&mut stream, 2 + count, EOF).await;
                packet(&mut stream, 3 + count, &definition).await;
                packet(&mut stream, 4 + count, EOF).await;
                if case != Case::Parameters {
                    budget(&mut stream).await;
                    let execute = command(&mut stream, 0x17).await;
                    assert_eq!(
                        &execute[execute.len() - 16..execute.len() - 8],
                        &0_i64.to_le_bytes()
                    );
                    assert_eq!(&execute[execute.len() - 8..], &2_u64.to_le_bytes());
                    packet(&mut stream, 1, &[1]).await;
                    packet(
                        &mut stream,
                        2,
                        &column(if case == Case::Metadata {
                            b"changed"
                        } else {
                            b"event_id"
                        }),
                    )
                    .await;
                    packet(&mut stream, 3, EOF).await;
                    if matches!(case, Case::Metadata | Case::Empty) {
                        packet(&mut stream, 4, EOF).await;
                    } else {
                        row(&mut stream, 4, 1).await;
                        row(
                            &mut stream,
                            5,
                            match case {
                                Case::DuplicateProbe => 1,
                                Case::DecreasingProbe => 0,
                                _ => 2,
                            },
                        )
                        .await;
                        match case {
                            Case::Complete => packet(&mut stream, 6, EOF).await,
                            Case::ExcessRows => row(&mut stream, 6, 3).await,
                            Case::MoreRows | Case::MoreEmpty | Case::FollowingError => {
                                packet(&mut stream, 6, &[0xfe, 0, 0, 10, 0]).await;
                                match case {
                                    Case::MoreRows => {
                                        packet(&mut stream, 7, &[1]).await;
                                        packet(&mut stream, 8, &definition).await;
                                        packet(&mut stream, 9, EOF).await;
                                    }
                                    Case::MoreEmpty => packet(&mut stream, 7, OK).await,
                                    _ => server_error(&mut stream, 7, 1064).await,
                                }
                            }
                            Case::DrainError => server_error(&mut stream, 6, 1158).await,
                            Case::Cancel => ready.send(()).unwrap(),
                            Case::DuplicateProbe | Case::DecreasingProbe => {}
                            Case::Metadata | Case::Parameters | Case::Empty => unreachable!(),
                        }
                    }
                }
                closed(stream.get_mut().0).await;
            };
            let client = async {
                let mut session = Owned::new(plan.query().timeout());
                // TEST ONLY: verified D2b setup is exercised by the real-server tests.
                session
                    .worker_for_test()
                    .run::<_, MySqlExecutionError>(
                        &MySqlOperation::new(plan.query().timeout()).unwrap(),
                        move |slot| {
                            Box::pin(async move {
                                *slot = Some(
                                    Conn::new(options).await.map_err(MySqlSessionError::from)?,
                                );
                                Ok(())
                            })
                        },
                    )
                    .await
                    .unwrap();
                let validation = prepare_on(&mut session, &plan).await;
                if case == Case::Parameters {
                    assert_eq!(validation, Err(MySqlResultError::Parameters.into()));
                    assert_retired(&mut session).await;
                } else {
                    let columns = validation.unwrap();
                    assert_eq!(columns.len(), 1);
                    assert_eq!(columns[0].name, "event_id");
                    let operation = MySqlOperation::new(plan.query().timeout()).unwrap();
                    let cancel = async {
                        if case == Case::Cancel {
                            observed.await.unwrap();
                            operation.cancel();
                        }
                    };
                    let initial = plan.query().watermark().initial();
                    let (result, ()) = tokio::join!(
                        execute_on(&mut session, &plan, &initial, &operation),
                        cancel
                    );
                    if matches!(case, Case::Complete | Case::Empty) {
                        let page = result.unwrap();
                        assert_eq!(page.columns, columns);
                        assert_eq!(page.rows.len(), usize::from(case == Case::Complete));
                        if case == Case::Complete {
                            assert_eq!(page.rows[0].cursor, Cursor::Scalar(ScalarValue::Int64(1)));
                        }
                    } else {
                        let error = result.unwrap_err();
                        assert!(!format!("{error:?} {error}").contains("secret"));
                        let expected = match case {
                            Case::Metadata => MySqlResultError::Metadata.into(),
                            Case::DrainError => MySqlSessionError::Unavailable.into(),
                            Case::FollowingError => MySqlSessionError::Statement.into(),
                            Case::Cancel => MySqlWorkerError::Cancelled.into(),
                            Case::DuplicateProbe | Case::DecreasingProbe => {
                                MySqlResultError::Order.into()
                            }
                            _ => MySqlSessionError::Protocol.into(),
                        };
                        assert_eq!(error, expected, "{case:?}");
                        assert_retired(&mut session).await;
                    }
                }
                session.shutdown().await.unwrap();
            };
            tokio::join!(server, client);
        }
    })
    .await
    .expect("bounded protocol scenario");
}

/// Scenario: Snapshot SQL retains an authored LIMIT/OFFSET and native preparation reports no parameters.
/// Guarantees: A complete result reaches EOF, while row overflow retires and joins without waiting for or draining the suffix.
#[tokio::test]
async fn snapshots_keep_native_sql_and_stop_on_overflow() {
    tokio::time::timeout(Duration::from_secs(60), async {
        for overflow in [false, true] {
            let fixture = Fixture::new("localhost");
            let (listener, port) = listen().await;
            let options = fixture.options(port);
            let mut input = raw("snapshot");
            let sql = "SELECT event_id FROM scalar_events LIMIT 2 OFFSET 1";
            input["query"]["statement"] = json!(sql);
            input["query"]["max_rows_per_poll"] = json!(1);
            let plan = plan(input);
            assert_eq!(plan.driver_sql(), sql);
            assert!(plan.parameters().is_empty());
            let server = async {
                let mut stream = fixture.authenticated(&listener).await;
                budget(&mut stream).await;
                assert_eq!(&command(&mut stream, 0x16).await[1..], sql.as_bytes());
                packet(&mut stream, 1, &[0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
                packet(&mut stream, 2, &column(b"event_id")).await;
                packet(&mut stream, 3, EOF).await;
                let execute = command(&mut stream, 0x17).await;
                assert_eq!(execute.len(), 10, "no native snapshot bind payload");
                packet(&mut stream, 1, &[1]).await;
                packet(&mut stream, 2, &column(b"event_id")).await;
                packet(&mut stream, 3, EOF).await;
                row(&mut stream, 4, 1).await;
                if overflow {
                    row(&mut stream, 5, 2).await;
                    // No EOF: failure must not wait for an unbounded drain.
                } else {
                    packet(&mut stream, 5, EOF).await;
                }
                closed(stream.get_mut().0).await;
            };
            let client = async {
                let mut session = Owned::new(plan.query().timeout());
                session
                    .worker_for_test()
                    .run::<_, MySqlExecutionError>(
                        &MySqlOperation::new(plan.query().timeout()).unwrap(),
                        move |slot| {
                            Box::pin(async move {
                                *slot = Some(
                                    Conn::new(options).await.map_err(MySqlSessionError::from)?,
                                );
                                Ok(())
                            })
                        },
                    )
                    .await
                    .unwrap();
                let result = execute_on(
                    &mut session,
                    &plan,
                    &Cursor::Snapshot,
                    &MySqlOperation::new(plan.query().timeout()).unwrap(),
                )
                .await;
                if overflow {
                    assert_eq!(result, Err(MySqlResultError::Limit.into()));
                    assert_retired(&mut session).await;
                } else {
                    let page = result.unwrap();
                    assert_eq!(page.rows.len(), 1);
                    assert_eq!(
                        page.completion,
                        otel_arrow_dfe_scraper::database::QueryCompletion::Complete
                    );
                }
                session.shutdown().await.unwrap();
            };
            tokio::join!(server, client);
        }
    })
    .await
    .expect("snapshot failure must not wait for an unbounded drain");
}
