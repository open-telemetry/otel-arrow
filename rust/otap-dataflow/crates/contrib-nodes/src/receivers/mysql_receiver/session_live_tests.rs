// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Explicitly selected tests run inside the fixture's owned server lifetime.

use super::{
    tests::{Credentials, LIMIT, Owned, operation},
    *,
};
use mysql_async::Value;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize)]
pub(in super::super) struct Metadata {
    host: String,
    port: u16,
    server_name: String,
    database: String,
    ca_file: PathBuf,
    username_file: PathBuf,
    password_file: PathBuf,
}

impl Metadata {
    pub(in super::super) fn load() -> Self {
        let path =
            std::env::var_os("MYSQL_FIXTURE_METADATA").expect("scoped fixture metadata required");
        serde_json::from_slice(&std::fs::read(path).expect("metadata file"))
            .expect("metadata shape")
    }

    pub(in super::super) fn config(&self) -> MySqlConnectionConfig {
        serde_json::from_value(serde_json::json!({
            "host": self.host, "port": self.port, "database": self.database,
            "connect_timeout": "30s",
            "tls": {"ca_file": self.ca_file, "server_name_override": self.server_name}
        }))
        .expect("fixture connection")
    }

    pub(in super::super) fn credentials(&self) -> Credentials {
        let user = std::fs::read_to_string(&self.username_file).expect("username file");
        let password = std::fs::read_to_string(&self.password_file).expect("password file");
        Credentials::new(BasicAuthCredential::new(user, password).expect("fixture credential"))
    }
}

pub(in super::super) async fn session_id(session: &mut MySqlSession) -> u32 {
    session
        .run::<_, MySqlSessionError>(&operation(), |conn| Box::pin(async move { Ok(conn.id()) }))
        .await
        .expect("connection identity")
}

async fn active(observer: &mut MySqlSession, id: u32, sleeping: bool) -> bool {
    observer.run::<_, MySqlSessionError>(&operation(), move |conn| Box::pin(async move {
        let mut result = conn.exec_iter(
            "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE ID = ? AND (? = 0 OR STATE = 'User sleep')",
            (id, u8::from(sleeping)),
        ).await?;
        let row = result.next().await?.ok_or(MySqlSessionError::Protocol)?;
        let (count,): (u64,) = mysql_async::from_row_opt(row).map_err(|_| MySqlSessionError::Protocol)?;
        if result.next().await?.is_some() || !result.is_empty() {
            return Err(MySqlSessionError::Protocol);
        }
        result.drop_result().await?;
        Ok(count != 0)
    })).await.expect("server-side observation")
}

async fn wait_for_state(observer: &mut MySqlSession, id: u32, present: bool) {
    // A real server is observed, not inferred from a sleep or client socket EOF.
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            if active(observer, id, present).await == present {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("observed server query/session transition");
}

/// Scenario: An official Oracle MySQL 8.4 TLS fixture supplies a restricted caching_sha2_password account.
/// Guarantees: Production setup, verified trust/name, binary rows, native timeout, retirement, and fresh reconnect work on the real server.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_session() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let config = metadata.config();
    let mut provider = metadata.credentials();
    let mut session = Owned::new(LIMIT);
    session
        .connect(&operation(), &config, &provider)
        .await
        .expect("verified production setup");
    let first_id = session_id(&mut session).await;
    session
        .run::<_, MySqlSessionError>(&operation(), |conn| {
            Box::pin(async move {
                conn.exec_drop(
                    "SET SESSION sql_mode = ?",
                    ("ANSI,NO_BACKSLASH_ESCAPES,HIGH_NOT_PRECEDENCE,STRICT_TRANS_TABLES",),
                )
                .await?;
                initialize(conn, LIMIT).await?;
                let (modes,): (String,) =
                    mysql_async::from_row_opt(one_row(conn, "SELECT @@session.sql_mode").await?)
                        .map_err(|_| MySqlSessionError::Protocol)?;
                assert!(modes.split(',').any(|mode| mode == "STRICT_TRANS_TABLES"));
                let statement = conn
                    .prep("SELECT CAST(? AS UNSIGNED), CAST(? AS CHAR CHARACTER SET utf8mb4)")
                    .await?;
                let mut result = conn.exec_iter(statement, (u64::MAX, "\u{1f642}")).await?;
                assert!(
                    result.columns_ref()[0]
                        .flags()
                        .contains(mysql_async::consts::ColumnFlags::UNSIGNED_FLAG)
                );
                let row = result.next().await?.ok_or(MySqlSessionError::Protocol)?;
                let (number, text): (u64, String) =
                    mysql_async::from_row_opt(row).map_err(|_| MySqlSessionError::Protocol)?;
                assert_eq!(number, u64::MAX);
                assert_eq!(text, "\u{1f642}");
                assert!(result.next().await?.is_none() && result.is_empty());
                result.drop_result().await?;
                Ok(())
            })
        })
        .await
        .expect("prepared binary unsigned/text");
    assert_eq!(session_id(&mut session).await, first_id);
    session.shutdown().await.expect("first owner joined");

    let mut reconnected = Owned::new(LIMIT);
    reconnected
        .connect(&operation(), &config, &provider)
        .await
        .expect("fresh verified reconnect");
    assert_ne!(session_id(&mut reconnected).await, first_id);
    assert_eq!(provider.calls.get(), 2);
    reconnected
        .shutdown()
        .await
        .expect("reconnected owner joined");

    let mut wrong_name = metadata;
    wrong_name.server_name = "not-mysql.invalid".into();
    let mut rejected = Owned::new(LIMIT);
    assert_eq!(
        rejected
            .connect(&operation(), &wrong_name.config(), &provider)
            .await,
        Err(MySqlSessionError::Tls)
    );
    rejected.shutdown().await.expect("name rejection joined");
    let ca = tempfile::tempdir().expect("untrusted CA directory");
    let path = ca.path().join("ca.pem");
    std::fs::write(
        &path,
        otel_arrow_dfe_test_tls_certs::generate_ca("untrusted fixture CA").cert_pem,
    )
    .expect("untrusted CA");
    wrong_name.server_name = "localhost".into();
    wrong_name.ca_file = path;
    let mut rejected = Owned::new(LIMIT);
    assert_eq!(
        rejected
            .connect(&operation(), &wrong_name.config(), &provider)
            .await,
        Err(MySqlSessionError::Tls)
    );
    rejected.shutdown().await.expect("CA rejection joined");
    let good_credential = provider.credential.clone();
    provider.credential =
        BasicAuthCredential::new(good_credential.expose_username(), "not-the-password")
            .expect("invalid login fixture");
    let mut rejected = Owned::new(LIMIT);
    assert_eq!(
        rejected.connect(&operation(), &config, &provider).await,
        Err(MySqlSessionError::Authentication)
    );
    rejected.shutdown().await.expect("auth rejection joined");
    provider.credential = good_credential;

    let mut observer = Owned::new(LIMIT);
    observer
        .connect(&operation(), &config, &provider)
        .await
        .expect("independent server observer");
    let mut timed = Owned::new(Duration::from_secs(1));
    timed
        .connect(&operation(), &config, &provider)
        .await
        .expect("native deadline session");
    let id = session_id(&mut timed).await;
    let deadline = timed
        .run::<_, MySqlSessionError>(&operation(), |conn| {
            Box::pin(async move {
                // SLEEP can return a success-shaped interruption sentinel.
                // A CPU-bound read-only SELECT exercises the native error path.
                let Err(error) = conn.exec_drop("SELECT COUNT(*) FROM information_schema.COLLATIONS a CROSS JOIN information_schema.COLLATIONS b CROSS JOIN information_schema.COLLATIONS c CROSS JOIN information_schema.COLLATIONS d WHERE a.ID + b.ID + c.ID + d.ID > 0", ()).await else {
                    return Err(MySqlSessionError::Protocol);
                };
                assert!(matches!(&error, mysql_async::Error::Server(server) if server.code == 3024), "native query timeout code");
                Err::<(), MySqlSessionError>(error.into())
            })
        })
        .await;
    assert_eq!(deadline, Err(MySqlSessionError::StatementDeadline));
    timed
        .shutdown()
        .await
        .expect("native deadline owner joined");
    wait_for_state(&mut observer, id, false).await;

    let mut cancelled = Owned::new(LIMIT);
    cancelled
        .connect(&operation(), &config, &provider)
        .await
        .expect("cancellation session");
    let id = session_id(&mut cancelled).await;
    let scope = operation();
    let query = cancelled.run::<_, MySqlSessionError>(&scope, |conn| {
        Box::pin(async move {
            let _ = one_row(conn, "SELECT SLEEP(60), 7").await?;
            Ok(())
        })
    });
    let cancel = async {
        wait_for_state(&mut observer, id, true).await;
        scope.cancel();
    };
    let (outcome, ()) = tokio::join!(query, cancel);
    assert_eq!(
        outcome,
        Err(MySqlSessionError::Worker(MySqlWorkerError::Cancelled))
    );
    cancelled.shutdown().await.expect("cancelled owner joined");
    let remote_active_after_local_shutdown = active(&mut observer, id, true).await;
    wait_for_state(&mut observer, id, false).await;

    let mut limited = Owned::new(LIMIT);
    limited
        .connect(&operation(), &config, &provider)
        .await
        .expect("packet limit session");
    let too_large = limited
        .run::<_, MySqlSessionError>(&operation(), |conn| {
            Box::pin(async move {
                // Each fixture value fits the server's 4 MiB expression limit;
                // their combined binary row exceeds the client's packet cap.
                let _ = one_row(
                    conn,
                    "SELECT payload, payload, payload, payload FROM oversize_rows",
                )
                .await?;
                Ok(())
            })
        })
        .await;
    assert_eq!(too_large, Err(MySqlSessionError::Limit));
    limited.shutdown().await.expect("packet rejection joined");

    let mut readonly = Owned::new(LIMIT);
    readonly
        .connect(&operation(), &config, &provider)
        .await
        .expect("read-only session");
    let write = readonly
        .run::<_, MySqlSessionError>(&operation(), |conn| {
            Box::pin(async move {
                conn.exec_drop(
                    "CREATE TEMPORARY TABLE must_not_exist (id BIGINT)",
                    Vec::<Value>::new(),
                )
                .await?;
                Err::<(), _>(MySqlSessionError::Protocol)
            })
        })
        .await;
    assert_eq!(write, Err(MySqlSessionError::Authentication));
    readonly.shutdown().await.expect("write rejection joined");
    observer.shutdown().await.expect("observer joined");
    if let Some(path) = std::env::var_os("MYSQL_SESSION_EVIDENCE") {
        let report = serde_json::json!({
            "verified_tls_and_caching_sha2_password": true,
            "binary_unsigned_and_utf8mb4": true,
            "fresh_reconnect": true,
            "wrong_ca_name_and_password_rejected": true,
            "native_deadline_error_3024": true,
            "remote_active_after_local_shutdown": remote_active_after_local_shutdown,
            "remote_session_disappearance_observed": true,
            "packet_over_4mib_rejected": true,
            "all_owners_joined": true
        });
        std::fs::write(path, report.to_string()).expect("redacted qualification evidence");
    }
}

async fn rollback_count(conn: &mut Conn) -> Result<u64, MySqlSessionError> {
    let row = one_row(conn, "SHOW SESSION STATUS LIKE 'Handler_rollback'").await?;
    let (_, count): (String, String) =
        mysql_async::from_row_opt(row).map_err(|_| MySqlSessionError::Protocol)?;
    count.parse().map_err(|_| MySqlSessionError::Protocol)
}

/// Scenario: Production initialization inherits autocommit off or an explicit open InnoDB snapshot.
/// Guarantees: The engine rolls back before enabling autocommit, reads back read-only policy, and leaves no snapshot across polls.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn inherited_transactions_are_rolled_back() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let mut session = Owned::new(LIMIT);
    session
        .connect(&operation(), &metadata.config(), &metadata.credentials())
        .await
        .expect("transaction policy session");
    for inherited_autocommit in [0_u8, 1] {
        session
            .run::<_, MySqlSessionError>(&operation(), move |conn| {
                Box::pin(async move {
                    conn.exec_drop(
                        "SET SESSION transaction_read_only = 0, autocommit = ?",
                        (inherited_autocommit,),
                    )
                    .await?;
                    let before = rollback_count(conn).await?;
                    conn.query_drop("START TRANSACTION WITH CONSISTENT SNAPSHOT")
                        .await?;
                    let _ = one_row(conn, "SELECT COUNT(*) FROM scalar_events").await?;
                    initialize(conn, LIMIT).await?;
                    // A ROLLBACK after an implicit commit would not reach InnoDB.
                    assert!(
                        rollback_count(conn).await? > before,
                        "storage-engine rollback"
                    );
                    let row = one_row(
                        conn,
                        "SELECT @@session.autocommit, @@session.transaction_read_only",
                    )
                    .await?;
                    let policy: (u64, u64) =
                        mysql_async::from_row_opt(row).map_err(|_| MySqlSessionError::Protocol)?;
                    assert_eq!(policy, (1, 1));
                    Ok(())
                })
            })
            .await
            .expect("inherited transaction discarded");
        for _ in 0..2 {
            session
                .run::<_, MySqlSessionError>(&operation(), |conn| {
                    Box::pin(async move {
                        let _ = one_row(conn, "SELECT COUNT(*) FROM scalar_events").await?;
                        // MySQL rejects this if a transaction/snapshot remains active.
                        conn.query_drop("SET TRANSACTION READ ONLY").await?;
                        Ok(())
                    })
                })
                .await
                .expect("poll completed its transaction");
        }
    }

    session.shutdown().await.expect("transaction owner joined");
    if let Some(path) = std::env::var_os("MYSQL_TRANSACTION_EVIDENCE") {
        let report = serde_json::json!({
            "inherited_autocommit_off_repaired": true,
            "explicit_transaction_rolled_back": true,
            "storage_engine_rollback_observed": true,
            "autocommit_and_read_only_verified": true,
            "no_active_transaction_between_polls": true,
            "owner_joined": true
        });
        std::fs::write(path, report.to_string()).expect("redacted transaction evidence");
    }
}

/// Scenario: A worker-local non-Send callback fails conversion with an adapter-specific error.
/// Guarantees: Generic outer errors propagate unchanged and permanently retire the verified session.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn conversion_errors_retire_local_callbacks() {
    #[derive(Debug, PartialEq, thiserror::Error)]
    enum PollError {
        #[error(transparent)]
        Session(#[from] MySqlSessionError),
        #[error(transparent)]
        Worker(#[from] MySqlWorkerError),
        #[error("mysql: conversion rejected")]
        Conversion,
    }

    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let mut session = Owned::new(LIMIT);
    session
        .connect(&operation(), &metadata.config(), &metadata.credentials())
        .await
        .expect("conversion session");
    let result = session
        .run::<(), PollError>(&operation(), |conn| {
            Box::pin(async move {
                let local = std::rc::Rc::new(());
                let row = one_row(conn, "SELECT 1").await?;
                assert_eq!(std::rc::Rc::strong_count(&local), 1);
                let _: (u64, u64) =
                    mysql_async::from_row_opt(row).map_err(|_| PollError::Conversion)?;
                Ok(())
            })
        })
        .await;
    assert_eq!(result, Err(PollError::Conversion));
    let result = session
        .run::<(), PollError>(&operation(), |_| {
            Box::pin(async { panic!("conversion-retired callback") })
        })
        .await;
    assert_eq!(result, Err(PollError::Worker(MySqlWorkerError::Retired)));
    session.shutdown().await.expect("conversion owner joined");
}

/// Scenario: Prepared parameter and column blocks reach and exceed the configured driver count cap.
/// Guarantees: The selected bounded driver accepts the exact limit, rejects overflow, and retires without reusing uncertain state.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn metadata_limits_retire_sessions() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    for parameters in [false, true] {
        let mut session = Owned::new(LIMIT);
        session
            .connect(&operation(), &metadata.config(), &metadata.credentials())
            .await
            .expect("bounded metadata session");
        for count in [METADATA_COUNT, METADATA_COUNT + 1] {
            let sql = if parameters {
                format!("SELECT 1 WHERE {}", vec!["?"; count].join(" OR "))
            } else {
                format!("SELECT {}", vec!["1"; count].join(","))
            };
            let outcome = session
                .run::<(), MySqlSessionError>(&operation(), move |conn| {
                    Box::pin(async move {
                        let _ = conn.prep(sql).await?;
                        Ok(())
                    })
                })
                .await;
            if count == METADATA_COUNT {
                assert_eq!(outcome, Ok(()));
            } else {
                assert_eq!(outcome, Err(MySqlSessionError::Protocol));
            }
        }
        assert_eq!(
            session
                .run::<(), MySqlSessionError>(&operation(), |_| {
                    Box::pin(async { panic!("metadata-retired callback") })
                })
                .await,
            Err(MySqlSessionError::Worker(MySqlWorkerError::Retired))
        );
        session.shutdown().await.expect("metadata owner joined");
    }
}
