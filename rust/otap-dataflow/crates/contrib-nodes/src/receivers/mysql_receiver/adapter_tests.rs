// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::receivers::mysql_receiver::{
    execution::tests::raw,
    session::tests::{Credentials, credential},
};
use futures::poll;
use otel_arrow_dfe_scraper::database::OutputConfig;
use serde_json::{Value, json};
use std::ops::{Deref, DerefMut};

struct Owned(MySqlAdapter, bool);

impl Owned {
    fn new(raw: Value, credentials: Credentials) -> Self {
        Self(
            MySqlAdapter::new(serde_json::from_value(raw).unwrap(), Box::new(credentials)).unwrap(),
            false,
        )
    }
}

impl Deref for Owned {
    type Target = MySqlAdapter;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Owned {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if let Some(mut session) = self.0.session.take() {
            // Test-only assertion fallback; production never blocks the pipeline.
            let result = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(session.shutdown())
            })
            .join();
            if !std::thread::panicking() {
                assert_eq!(
                    result.expect("fallback cleanup thread joined"),
                    if self.1 {
                        Err(MySqlWorkerError::Completion)
                    } else {
                        Ok(())
                    }
                );
            }
        }
    }
}

fn query(raw: Value, output: OutputConfig) -> CompiledQuery {
    let config: MySqlReceiverConfig = serde_json::from_value(raw).unwrap();
    CompiledQuery::compile(
        config.statement().into(),
        config.polling().clone(),
        config.watermark(),
        config.checkpoint(),
        output,
    )
    .unwrap()
}

/// Scenario: Construction, query substitution and execution before validation occur without a server.
/// Guarantees: Preparation is side-effect free and every operation checks all logical options before credentials or work.
#[tokio::test]
async fn query_identity_and_lazy_validation() {
    let dir = tempfile::tempdir().unwrap();
    let mut input = raw("scalar");
    input["checkpoint"]["directory"] = json!(dir.path().join("must-not-exist"));
    let provider = Credentials::new(credential());
    let calls = provider.calls.clone();
    let mut adapter = Owned::new(input.clone(), provider);
    let original = adapter.plan().query().clone();
    assert_eq!(
        adapter.config().statement(),
        input["query"]["statement"].as_str().unwrap()
    );
    assert_eq!(adapter.system(), DatabaseSystem::MySql);
    assert!(adapter.session.is_none() && calls.get() == 0);
    assert!(!dir.path().join("must-not-exist").exists());
    assert!(same_query(&original, &original.clone()));
    for (pointer, value) in [
        (
            "/query/statement",
            json!("SELECT event_id FROM scalar_events"),
        ),
        ("/query/interval", json!("2s")),
        ("/query/timeout", json!("2s")),
        ("/query/fetch_size_rows", json!(2)),
        ("/query/max_rows_per_poll", json!(4)),
        ("/query/max_batch_bytes", json!(32768)),
        ("/query/catch_up/max_pages", json!(1)),
        ("/query/catch_up/max_duration", json!("1s")),
        ("/checkpoint/on_permanent_nack", json!("retry")),
        ("/watermark/column", json!("other")),
        ("/watermark/bind", json!("other")),
        ("/watermark/initial/value", json!(0)),
        ("/watermark", json!({"mode": "snapshot"})),
    ] {
        let mut changed = input.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        changed.pointer_mut(parent).unwrap()[key] = value;
        let changed = query(changed, original.output().clone());
        for action in 0..3 {
            _ = adapter.begin_operation().unwrap();
            let result = match action {
                0 => adapter.validate_query(&changed).await.map(|_| ()),
                1 => adapter
                    .execute(&changed, &Cursor::Snapshot, &|| {})
                    .await
                    .map(|_| ()),
                _ => adapter.reconnect(&changed).await,
            };
            assert_eq!(result, Err(MySqlAdapterError::QueryMismatch));
        }
    }
    for output in [
        OutputConfig {
            timestamp_column: Some("other".into()),
            ..original.output().clone()
        },
        OutputConfig {
            validation_columns: vec!["other".into()],
            ..original.output().clone()
        },
    ] {
        assert!(!same_query(&original, &query(input.clone(), output)));
    }
    _ = adapter.begin_operation().unwrap();
    assert_eq!(
        adapter
            .execute(&original, &original.watermark().initial(), &|| {})
            .await,
        Err(MySqlAdapterError::NotValidated)
    );
    assert_eq!(calls.get(), 0);
    adapter.shutdown().await.unwrap();
}

/// Scenario: All cursor modes/types, composite metadata fields and oversized timestamp inputs are supplied.
/// Guarantees: Unsupported modes never fall through to composite binding; shape identity includes initial values and both binds.
#[test]
fn explicit_cursor_and_watermark_modes() {
    let cursors = [
        Cursor::Snapshot,
        Cursor::Scalar(ScalarValue::Int64(0)),
        Cursor::Scalar(ScalarValue::UInt64(0)),
        Cursor::Scalar(ScalarValue::String("0".into())),
        Cursor::Scalar(ScalarValue::Timestamp("2026-10-05T00:00:00Z".into())),
        Cursor::composite("2026-10-05T00:00:00Z".into(), 0),
        Cursor::composite(" ".repeat(1000), 0),
    ];
    for (mode, valid) in [("snapshot", 0), ("scalar", 1), ("composite", 5)] {
        let adapter = Owned::new(raw(mode), Credentials::new(credential()));
        for (index, cursor) in cursors.iter().enumerate() {
            assert_eq!(
                check_cursor(adapter.plan().query(), cursor).is_ok(),
                index == valid
            );
        }
    }
    let original = query(raw("composite"), OutputConfig::default());
    for (group, field, value) in [
        ("timestamp", "column", json!("other")),
        ("timestamp", "bind", json!("other")),
        ("timestamp", "initial", json!("2026-10-06T00:00:00Z")),
        ("tie_breaker", "column", json!("other")),
        ("tie_breaker", "bind", json!("other")),
        ("tie_breaker", "initial", json!(1)),
    ] {
        let mut changed = raw("composite");
        changed["watermark"][group][field] = value;
        assert!(!same_query(
            &original,
            &query(changed, OutputConfig::default())
        ));
    }
}

/// Scenario: A non-Send local provider is suspended, a stale handle is cancelled, then work is cancelled or dropped.
/// Guarantees: Cancellation is operation-scoped even while disconnected; abandonment retires rather than permitting another operation.
#[tokio::test]
async fn local_provider_cancellation_and_abandonment() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    for abandon in [false, true] {
        let mut provider = Credentials::new(credential());
        provider.pending = true;
        let calls = provider.calls.clone();
        let mut adapter = Owned::new(raw("snapshot"), provider);
        let query = adapter.plan().query().clone();
        let old = adapter.begin_operation().unwrap();
        let active = adapter.begin_operation().unwrap();
        let mut work = Box::pin(adapter.validate_query(&query));
        assert!(poll!(work.as_mut()).is_pending());
        assert_eq!(calls.get(), 1);
        old.cancel().await.unwrap();
        assert!(poll!(work.as_mut()).is_pending());
        if !abandon {
            active.cancel().await.unwrap();
            assert_eq!(work.as_mut().await, Err(MySqlWorkerError::Cancelled.into()));
        }
        drop(work);
        if abandon {
            assert!(matches!(
                adapter.begin_operation(),
                Err(MySqlAdapterError::Cleanup(_))
            ));
            assert!(adapter.session.is_some());
        } else {
            assert!(adapter.session.is_none());
        }
        adapter.shutdown().await.unwrap();
        assert!(adapter.session.is_none());
        assert!(matches!(
            adapter.begin_operation(),
            Err(MySqlAdapterError::Stopped)
        ));
    }
}

/// Scenario: Expired execution fails while observed native blocking work withholds cleanup.
/// Guarantees: Failure accounting ends before awaited cleanup; expired timers and dropped shutdown cannot release the owner or permit reconnect.
#[tokio::test]
async fn unconfirmed_cleanup_retains_ownership() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let mut adapter = Owned::new(raw("snapshot"), Credentials::new(credential()));
    adapter.session = Some(MySqlSession::new(Duration::from_secs(30)).unwrap());
    let (release, gate) = std::sync::mpsc::sync_channel(1);
    let (started, observed) = tokio::sync::oneshot::channel();
    let operation = MySqlOperation::new(Duration::from_secs(30)).unwrap();
    adapter
        .session
        .as_mut()
        .unwrap()
        .worker_for_test()
        .run::<_, MySqlWorkerError>(&operation, move |_| {
            Box::pin(async move {
                let _native = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    let _ = gate.recv();
                });
                Ok(())
            })
        })
        .await
        .unwrap();
    observed.await.unwrap();
    tokio::time::pause();
    adapter.state = State::Validated;
    adapter.operation = Some(operation.clone());
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(operation.remaining(), Err(MySqlWorkerError::Deadline));
    let query = adapter.plan().query().clone();
    let failures = std::cell::Cell::new(0);
    let on_failure = || failures.set(failures.get() + 1);
    let mut failure = Box::pin(adapter.execute(&query, &Cursor::Snapshot, &on_failure));
    assert!(poll!(failure.as_mut()).is_pending());
    assert_eq!(
        failures.get(),
        1,
        "account before waiting for native cleanup"
    );
    tokio::time::advance(CLEANUP_TIMEOUT).await;
    assert_eq!(
        failure.await,
        Err(MySqlAdapterError::Cleanup(MySqlWorkerError::Deadline))
    );
    assert_eq!(failures.get(), 1);
    assert!(adapter.session.is_some());
    assert!(matches!(
        adapter.begin_operation(),
        Err(MySqlAdapterError::Cleanup(_))
    ));
    let query = adapter.plan().query().clone();
    assert!(matches!(
        adapter.reconnect(&query).await,
        Err(MySqlAdapterError::Cleanup(_))
    ));
    let mut shutdown = Box::pin(adapter.shutdown());
    assert!(poll!(shutdown.as_mut()).is_pending());
    drop(shutdown);
    assert!(adapter.session.is_some());
    tokio::time::resume();
    release.send(()).unwrap();
    adapter.shutdown().await.unwrap();
    assert!(adapter.session.is_none());
    adapter.shutdown().await.unwrap();
}

/// Scenario: Raw transport, deterministic failures and a worker panic reach adapter classification and shutdown.
/// Guarantees: Only observed successful cleanup promotes availability; permanent or permanently unconfirmed failures never retry.
#[tokio::test]
async fn error_classification_and_failed_join() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    for cause in [
        MySqlSessionError::Unavailable,
        MySqlSessionError::Authentication,
        MySqlSessionError::ProcessConfiguration,
        MySqlSessionError::Statement,
        MySqlSessionError::Protocol,
        MySqlSessionError::Limit,
    ] {
        let before: MySqlAdapterError = MySqlExecutionError::Session(cause).into();
        assert!(!MySqlAdapter::is_retryable(&before));
        assert_eq!(
            MySqlAdapter::should_pause_source(&before),
            cause != MySqlSessionError::Unavailable
        );
        assert_eq!(
            MySqlAdapter::classify_error(&before),
            if cause == MySqlSessionError::Unavailable {
                ReceiverErrorKind::Connect
            } else {
                ReceiverErrorKind::Configuration
            }
        );
        let mut adapter = Owned::new(raw("snapshot"), Credentials::new(credential()));
        adapter.session = Some(MySqlSession::new(Duration::from_secs(30)).unwrap());
        adapter.state = State::Retired;
        let error = adapter.failed::<()>(before).await.unwrap_err();
        assert_eq!(
            MySqlAdapter::is_retryable(&error),
            cause == MySqlSessionError::Unavailable
        );
        assert!(adapter.session.is_none());
    }
    let mut adapter = Owned::new(raw("snapshot"), Credentials::new(credential()));
    adapter.session = Some(MySqlSession::new(Duration::from_secs(30)).unwrap());
    let outcome = adapter
        .session
        .as_mut()
        .unwrap()
        .worker_for_test()
        .run::<(), MySqlWorkerError>(
            &MySqlOperation::new(Duration::from_secs(30)).unwrap(),
            |_| Box::pin(async { panic!("intentional worker completion failure") }),
        )
        .await;
    assert_eq!(outcome, Err(MySqlWorkerError::Completion));
    for _ in 0..2 {
        assert_eq!(
            adapter.shutdown().await,
            Err(MySqlAdapterError::Cleanup(MySqlWorkerError::Completion))
        );
        assert!(adapter.session.is_some());
        assert!(matches!(
            adapter.begin_operation(),
            Err(MySqlAdapterError::Stopped)
        ));
    }
    adapter.1 = true;
}

#[path = "adapter_live_tests.rs"]
mod live;
#[path = "adapter_protocol_tests.rs"]
mod protocol;
