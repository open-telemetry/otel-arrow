// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Opt-in OCI qualification against the disposable schema provisioned by ci/run.sh.

use super::*;
use crate::receivers::oracle_receiver::{OracleReceiverConfig, tests};
use std::time::Duration;

const GUARD: Duration = Duration::from_secs(60);

fn enabled() -> bool {
    std::env::var_os("OTAP_ORACLE_RECEIVER_E2E").is_some()
}

fn config() -> OracleReceiverConfig {
    let mut value = tests::documented_config();
    value["connection"]["connect_string"] = std::env::var("ORACLE_CONNECT_STRING")
        .expect("live fixture endpoint")
        .into();
    value["connection"]["instant_client_dir"] = std::env::var("ORACLE_INSTANT_CLIENT_DIR")
        .expect("live fixture Instant Client")
        .into();
    value["query"]["statement"] = "SELECT EVENT_ID, EVENT_TS, PAYLOAD FROM OTAP_ORACLE_EVENTS \
        WHERE (EVENT_TS > :last_timestamp OR (EVENT_TS = :last_timestamp \
        AND EVENT_ID > :last_tie_breaker)) ORDER BY EVENT_TS, EVENT_ID"
        .into();
    value["query"]["fetch_size_rows"] = 1.into();
    value["query"]["max_rows_per_poll"] = 2.into();
    value["watermark"]["timestamp"]["column"] = "EVENT_TS".into();
    value["watermark"]["tie_breaker"]["column"] = "EVENT_ID".into();
    serde_json::from_value(value).expect("live configuration")
}

fn credential() -> BasicAuthCredential {
    tests::fixture_credential(
        &std::env::var("ORACLE_USERNAME").expect("live fixture username"),
        &std::env::var("ORACLE_PASSWORD_FILE").expect("live fixture password file"),
    )
}

fn adapter() -> OracleAdapter {
    config().adapter(tests::credential_provider(credential()))
}

fn short_query() -> CompiledQuery {
    let mut value = tests::documented_config();
    value["query"]["timeout"] = "5s".into();
    serde_json::from_value::<OracleReceiverConfig>(value)
        .expect("short operation configuration")
        .query()
}

fn native(error: oracle::Error) -> OracleAdapterError {
    OracleAdapterError::Query(error.into())
}

// Fixture SQL stays on its own OS worker, like production OCI calls. It must
// not prevent the local Tokio runtime from driving cancellation/deadlines.
struct Observer(NativeWorker<Option<Connection>>);

impl Observer {
    async fn new() -> Self {
        let worker = NativeWorker::new("oracle-live-observer").expect("observer worker");
        let credential = credential();
        let config = adapter().config;
        tokio::time::timeout(
            GUARD,
            receive(
                worker
                    .run(move |state| {
                        let connection = connect(
                            &config,
                            &credential,
                            Duration::from_secs(5),
                            &OracleCancellation::default(),
                        )?;
                        connection
                            .set_call_timeout(Some(Duration::from_secs(5)))
                            .map_err(native)?;
                        *state = Some(connection);
                        Ok::<_, OracleAdapterError>(())
                    })
                    .expect("connect job"),
            ),
        )
        .await
        .expect("observer connect deadline")
        .expect("observer join")
        .expect("observer connection");
        Self(worker)
    }

    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Connection) -> Result<T, OracleAdapterError> + Send + 'static,
    ) -> T {
        tokio::time::timeout(
            GUARD,
            receive(
                self.0
                    .run(move |state| work(state.as_ref().expect("observer connection")))
                    .expect("observer job"),
            ),
        )
        .await
        .expect("observer deadline")
        .expect("observer join")
        .expect("observer SQL")
    }

    async fn stop(&mut self) {
        tokio::time::timeout(GUARD, self.0.stop())
            .await
            .expect("observer stop deadline")
            .expect("observer stopped");
    }

    async fn wait_for_marker(&self, table: &str) {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let table = table.to_owned();
                let count: i64 = self
                    .run(move |connection| {
                        connection
                            .query_row_as(
                                &format!("SELECT COUNT(*) FROM {table} WHERE READY = 1"),
                                &[],
                            )
                            .map_err(native)
                    })
                    .await;
                if count > 0 {
                    return;
                }
                // Poll committed external state, not assumed worker progress.
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Oracle readiness marker not observed");
    }
}

async fn discarded(adapter: &OracleAdapter) {
    let empty = tokio::time::timeout(
        GUARD,
        receive(
            adapter
                .worker
                .as_ref()
                .expect("native worker")
                .run(|session| session.is_none())
                .expect("session inspection"),
        ),
    )
    .await
    .expect("inspection deadline")
    .expect("inspection joined");
    assert!(empty, "timed-out session must not remain cached");
}

async fn shutdown(adapter: &mut OracleAdapter) {
    tokio::time::timeout(GUARD, adapter.shutdown())
        .await
        .expect("shutdown deadline")
        .expect("both native workers joined");
}

/// Scenario: Several real OCI calls individually finish inside the budget, but their sequence exceeds it.
/// Guarantees: The overall deadline cancels native work, discards the session, and allows reconnect from durable progress.
#[tokio::test]
async fn qualifies_oracle_deadline_when_live_test_is_enabled() {
    if !enabled() {
        return;
    }
    let mut adapter = adapter();
    let query = config().query();
    _ = adapter.begin_operation().expect("validation operation");
    _ = adapter.validate_query(&query).await.expect("live metadata");
    _ = adapter.begin_operation().expect("first page operation");
    let page = adapter
        .execute(&query, &query.watermark().initial(), &|| {})
        .await
        .expect("first page");
    assert_eq!(page.rows.len(), 2);
    let directory = tempfile::tempdir().expect("checkpoint directory");
    let store = otel_arrow_dfe_scraper::CheckpointStore::new(
        directory.path(),
        "live",
        "oracle",
        "deadline",
        "fixture",
        "live-v1".to_owned(),
    );
    let committed = page.rows.last().expect("last row").cursor.clone();
    _ = store.write(0, &committed).expect("acknowledged progress");

    // The counter proves completed database calls, not elapsed host time.
    // Shared only with the native worker whose completion is awaited below.
    let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls = Arc::clone(&completed);
    let (ownership, owned) = tokio::sync::oneshot::channel();
    _ = adapter.begin_operation().expect("slow operation");
    let short = short_query();
    let error = tokio::time::timeout(
        GUARD,
        adapter.run_blocking(
            &short,
            &short.watermark().initial(),
            &|| {},
            move |session, config, credential, query, _, cancellation, on_failure| {
                let (session, _active) =
                    prepare_session(session, config, credential, query, cancellation, on_failure)?;
                _ = ownership.send(Arc::downgrade(&session.connection));
                for _ in 0..80 {
                    cancellation.native_call(|| {
                        session
                            .connection
                            .execute("BEGIN DBMS_SESSION.SLEEP(0.25); END;", &[])
                            .map(|_| ())
                            .map_err(native)
                    })?;
                    _ = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                Ok((session, ()))
            },
        ),
    )
    .await
    .expect("operation and cleanup bounded")
    .expect_err("overall deadline");
    assert!(
        matches!(error, OracleAdapterError::QueryTimeout),
        "{error:?}"
    );
    assert!(OracleAdapter::is_retryable(&error));
    let completed = completed.load(std::sync::atomic::Ordering::SeqCst);
    assert!(
        completed > 0 && completed < 80,
        "completed native calls: {completed}"
    );
    assert_eq!(owned.await.expect("session ownership").strong_count(), 0);
    discarded(&adapter).await;

    _ = adapter.begin_operation().expect("reconnect operation");
    adapter.reconnect(&query).await.expect("reconnect");
    _ = adapter.begin_operation().expect("revalidation operation");
    _ = adapter.validate_query(&query).await.expect("revalidate");
    let checkpoint = store
        .read()
        .expect("read progress")
        .expect("committed checkpoint");
    assert_eq!(checkpoint.cursor, committed);
    _ = adapter.begin_operation().expect("resumed page operation");
    let resumed = adapter
        .execute(&query, &checkpoint.cursor, &|| {})
        .await
        .expect("resumed page");
    assert_eq!(resumed.rows.len(), 2);
    for (row, expected_id) in resumed.rows.iter().zip([3, 4]) {
        let Cursor::Composite(cursor) = &row.cursor else {
            panic!("composite cursor")
        };
        assert_eq!(
            cursor.tie_breaker, expected_id,
            "resume must not skip or replay rows"
        );
    }
    assert_eq!(
        resumed.rows[0]
            .cursor
            .compare(&committed)
            .expect("cursor order"),
        std::cmp::Ordering::Greater
    );
    assert_eq!(
        store
            .read()
            .expect("unchanged progress")
            .expect("checkpoint")
            .cursor,
        committed
    );
    shutdown(&mut adapter).await;
}

/// Scenario: Native execute and a production page fetch commit readiness before a bounded database sleep.
/// Guarantees: OCI break interrupts observed work before its completion marker, and both workers join after session discard.
#[tokio::test]
async fn cancels_oracle_execute_and_fetch_when_live_test_is_enabled() {
    if !enabled() {
        return;
    }
    let mut adapter = adapter();
    let query = config().query();
    _ = adapter.begin_operation().expect("initialization");
    _ = adapter
        .validate_query(&query)
        .await
        .expect("initialize client");
    let mut observer = Observer::new().await;
    let suffix: String = observer
        .run(|connection| {
            connection
                .query_row_as("SELECT SUBSTR(RAWTOHEX(SYS_GUID()), 1, 12) FROM DUAL", &[])
                .map_err(native)
        })
        .await;
    let table = format!("OTAP_Q_{suffix}");
    let function = format!("OTAP_F_{suffix}");
    let marker_table = table.clone();
    let slow_function = function.clone();
    observer
        .run(move |connection| {
            _ = connection
                .execute(&format!("CREATE TABLE {marker_table} (READY NUMBER)"), &[])
                .map_err(native)?;
            _ = connection
                .execute(
                    &format!(
                        "CREATE FUNCTION {slow_function}(p_value VARCHAR2) RETURN VARCHAR2 IS
            PRAGMA AUTONOMOUS_TRANSACTION;
            BEGIN
                INSERT INTO {marker_table} VALUES (1);
                COMMIT;
                DBMS_SESSION.SLEEP(15);
                INSERT INTO {marker_table} VALUES (2);
                COMMIT;
                RETURN p_value;
            END;"
                    ),
                    &[],
                )
                .map_err(native)?;
            Ok(())
        })
        .await;

    // Use the ordinary production page path, including prefetch_rows(0), so
    // execute/metadata validation cannot consume a slow row before this fetch.
    let mut value = tests::documented_config();
    value["query"]["statement"] = format!(
        "SELECT EVENT_ID, EVENT_TS, \
        {function}(PAYLOAD) AS PAYLOAD FROM OTAP_ORACLE_EVENTS \
        WHERE (EVENT_TS > :last_timestamp OR (EVENT_TS = :last_timestamp \
        AND EVENT_ID > :last_tie_breaker)) ORDER BY EVENT_TS, EVENT_ID"
    )
    .into();
    value["query"]["fetch_size_rows"] = 1.into();
    value["watermark"]["timestamp"]["column"] = "EVENT_TS".into();
    value["watermark"]["tie_breaker"]["column"] = "EVENT_ID".into();
    let slow = serde_json::from_value::<OracleReceiverConfig>(value)
        .expect("slow query")
        .query();
    // A prepared query is tied to its SQL. Replace it on the owning worker,
    // rather than changing the supported production query-lifetime contract.
    for execute in [true, false] {
        let clear = table.clone();
        observer
            .run(move |connection| {
                _ = connection
                    .execute(&format!("DELETE FROM {clear}"), &[])
                    .map_err(native)?;
                connection.commit().map_err(native)
            })
            .await;
        adapter.discard_session().await.expect("fresh slow session");
        let cancellation = adapter.begin_operation().expect("slow operation");
        let initial = slow.watermark().initial();
        let slow_function = function.clone();
        let outcome = {
            let operation = async {
                if execute {
                    adapter
                        .run_blocking(
                            &slow,
                            &initial,
                            &|| {},
                            move |session,
                                  config,
                                  credential,
                                  query,
                                  _,
                                  cancellation,
                                  on_failure| {
                                let (session, _active) = prepare_session(
                                    session,
                                    config,
                                    credential,
                                    query,
                                    cancellation,
                                    on_failure,
                                )?;
                                cancellation.native_call(|| {
                                    session
                                        .connection
                                        .execute(
                                            &format!(
                                                "DECLARE result VARCHAR2(200); BEGIN result := \
                                {slow_function}('fixture'); END;"
                                            ),
                                            &[],
                                        )
                                        .map(|_| ())
                                        .map_err(native)
                                })?;
                                Ok((session, ()))
                            },
                        )
                        .await
                } else {
                    adapter.execute(&slow, &initial, &|| {}).await.map(|_| ())
                }
            };
            tokio::pin!(operation);
            tokio::time::timeout(GUARD, async {
                tokio::select! {
                    _ = observer.wait_for_marker(&table) => {}
                    result = &mut operation => panic!("native work ended before readiness: {result:?}"),
                }
                cancellation.cancel().await.expect("OCI break acknowledged");
                operation.await
            }).await.expect("cancel/operation deadline")
        };
        assert!(
            matches!(
                outcome,
                Err(OracleAdapterError::Query(_)
                    | OracleAdapterError::Fetch(_)
                    | OracleAdapterError::Cancelled)
            ),
            "unexpected cancellation outcome: {outcome:?}"
        );
        let inspect = table.clone();
        let finished: i64 = observer
            .run(move |connection| {
                connection
                    .query_row_as(
                        &format!("SELECT COUNT(*) FROM {inspect} WHERE READY = 2"),
                        &[],
                    )
                    .map_err(native)
            })
            .await;
        assert_eq!(
            finished, 0,
            "native work must be interrupted, not merely rejected after completing"
        );
        adapter
            .discard_session()
            .await
            .expect("discard after cancellation");
        discarded(&adapter).await;
    }
    shutdown(&mut adapter).await;
    observer
        .run(move |connection| {
            _ = connection
                .execute(&format!("DROP FUNCTION {function}"), &[])
                .map_err(native)?;
            _ = connection
                .execute(&format!("DROP TABLE {table} PURGE"), &[])
                .map_err(native)?;
            Ok(())
        })
        .await;
    observer.stop().await;
}

/// Scenario: A local listener accepts TCP but never speaks Oracle Net during connection establishment.
/// Guarantees: Cancelling before connection registration cannot admit a late session; shutdown joins native connect cleanup.
#[tokio::test]
async fn cancels_oracle_connect_when_live_test_is_enabled() {
    if !enabled() {
        return;
    }
    // Initialize the process-global client with the same configured directory.
    let mut initialized = adapter();
    _ = initialized.begin_operation().expect("initialize operation");
    _ = initialized
        .validate_query(&config().query())
        .await
        .expect("initialize client");
    shutdown(&mut initialized).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("owned listener");
    let endpoint = listener.local_addr().expect("listener address");
    let mut adapter = OracleAdapter::new(
        OracleAdapterConfig {
            connect_string: format!("//{endpoint}/FREEPDB1"),
            instant_client_dir: std::env::var("ORACLE_INSTANT_CLIENT_DIR")
                .expect("client directory"),
        },
        tests::credential_provider(credential()),
    );
    let cancellation = adapter.begin_operation().expect("connect operation");
    let query = config().query();
    {
        let connecting = adapter.validate_query(&query);
        tokio::pin!(connecting);
        let (socket, _) = tokio::time::timeout(GUARD, async {
            tokio::select! {
                accepted = listener.accept() => accepted.expect("accepted Oracle client"),
                result = &mut connecting => panic!("connect ended before accept: {result:?}"),
            }
        })
        .await
        .expect("connect acceptance deadline");
        cancellation
            .cancel()
            .await
            .expect("pre-registration cancellation");
        assert!(matches!(
            cancellation.ensure_not_requested(),
            Err(OracleAdapterError::Cancelled)
        ));
        // Keep the accepted socket alive until native connect's own bounded
        // timeout returns: dropping it here would test peer EOF, not a stall.
        let error = tokio::time::timeout(GUARD, connecting)
            .await
            .expect("connect deadline")
            .expect_err("nonresponsive peer cannot validate metadata");
        assert!(
            matches!(
                error,
                OracleAdapterError::Connect(_)
                    | OracleAdapterError::Cancelled
                    | OracleAdapterError::QueryTimeout
            ),
            "unexpected connect outcome: {error:?}"
        );
        drop(socket);
    }
    discarded(&adapter).await;
    shutdown(&mut adapter).await;
}
