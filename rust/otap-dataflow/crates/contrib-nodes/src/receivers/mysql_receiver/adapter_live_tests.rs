// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Explicit selection requires the owned verified-TLS fixture, never an implicit skip.

use super::*;
use crate::receivers::mysql_receiver::{
    execution::tests::live::configured,
    session::live_tests::{Metadata, session_id},
    value::MySqlValueError,
};

async fn validate(adapter: &mut MySqlAdapter) -> CompiledQuery {
    let query = adapter.plan().query().clone();
    _ = adapter.begin_operation().unwrap();
    let _ = adapter
        .validate_query(&query)
        .await
        .expect("live validation");
    query
}

async fn execute(adapter: &mut MySqlAdapter, query: &CompiledQuery) -> QueryPage {
    _ = adapter.begin_operation().unwrap();
    adapter
        .execute(query, &query.watermark().initial(), &|| {})
        .await
        .expect("live prepared page")
}

fn paused_and_disposed(adapter: &MySqlAdapter, error: &MySqlAdapterError) {
    assert!(MySqlAdapter::should_pause_source(error) && !MySqlAdapter::is_retryable(error));
    assert_eq!(
        MySqlAdapter::classify_error(error),
        ReceiverErrorKind::Configuration
    );
    assert!(adapter.session.is_none() && adapter.state == State::Disconnected);
}

/// Scenario: The real restricted fixture executes every cursor mode through DriverAdapter, then reconnects.
/// Guarantees: Cached reuse keeps one session; reconnect gets fresh credentials, changes session ID and requires fresh validation.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_adapter_modes() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    for mode in ["snapshot", "scalar", "composite"] {
        let mut input = configured(&metadata, mode, directory.path());
        let count = if mode == "snapshot" { 3 } else { 2 };
        input["query"]["max_rows_per_poll"] = json!(count);
        let provider = metadata.credentials();
        let calls = provider.calls.clone();
        let mut adapter = Owned::new(input, provider);
        let query = validate(&mut adapter).await;
        let original_id = session_id(adapter.session.as_mut().unwrap()).await;
        for _ in 0..2 {
            assert_eq!(execute(&mut adapter, &query).await.rows.len(), count);
            assert_eq!(
                session_id(adapter.session.as_mut().unwrap()).await,
                original_id
            );
            assert!(adapter.state == State::Validated);
            assert_eq!(calls.get(), 1);
        }
        _ = adapter.begin_operation().unwrap();
        adapter.reconnect(&query).await.unwrap();
        assert_eq!(calls.get(), 2);
        assert_ne!(
            session_id(adapter.session.as_mut().unwrap()).await,
            original_id
        );
        assert!(adapter.state == State::Connected);
        let query = validate(&mut adapter).await;
        assert_eq!(execute(&mut adapter, &query).await.rows.len(), count);
        adapter.shutdown().await.unwrap();
        assert!(adapter.session.is_none());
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
    let mut adapter = Owned::new(input, metadata.credentials());
    let query = validate(&mut adapter).await;
    for _ in 0..2 {
        let page = execute(&mut adapter, &query).await;
        assert_eq!(page.rows.len(), count);
        assert!(page.rows.iter().all(|row| row.cursor == Cursor::Snapshot));
    }
    adapter.shutdown().await.unwrap();
}

/// Scenario: Real UNION ALL metadata passes through the adapter and prepared executor.
/// Guarantees: Both initial execution and cached reuse accept semantic metadata without weakening inherited compatibility checks.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_adapter_union_snapshot() {
    snapshot_shape(
        "SELECT label, value FROM snapshot_rows UNION ALL SELECT label, value FROM snapshot_rows",
        6,
    )
    .await;
}

/// Scenario: Real grouped COUNT metadata passes through the adapter and prepared executor.
/// Guarantees: Both initial execution and cached reuse return the complete aggregate snapshot.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_adapter_grouped_snapshot() {
    snapshot_shape(
        "SELECT label, COUNT(*) AS total FROM snapshot_rows GROUP BY label",
        2,
    )
    .await;
}

/// Scenario: A real snapshot exceeds the configured row or normalized byte boundary.
/// Guarantees: Overflow pauses the source without retry permission or a retained disposed owner, never returning a partial page.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_adapter_byte_boundaries() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().unwrap();
    for (rows, bytes) in [(2, 65536), (3, 1024)] {
        let mut input = configured(&metadata, "snapshot", directory.path());
        input["query"]["max_rows_per_poll"] = json!(rows);
        input["query"]["max_batch_bytes"] = json!(bytes);
        input["query"]["statement"] =
            json!("SELECT REPEAT('x', 1000) AS payload FROM snapshot_rows");
        let mut adapter = Owned::new(input, metadata.credentials());
        let query = validate(&mut adapter).await;
        _ = adapter.begin_operation().unwrap();
        let error = adapter
            .execute(&query, &Cursor::Snapshot, &|| {})
            .await
            .unwrap_err();
        assert_eq!(error, MySqlResultError::Limit.into());
        paused_and_disposed(&adapter, &error);
        adapter.shutdown().await.unwrap();
    }
}

/// Scenario: Real native types, temporal values, row storage and authentication violate deterministic contracts.
/// Guarantees: Each error is exact and source-local, not retryable, and only confirmed disposal clears the session owner.
#[tokio::test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
async fn mysql_native_adapter_permanent_failures() {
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
        let mut adapter = Owned::new(input, metadata.credentials());
        let query = adapter.plan().query().clone();
        _ = adapter.begin_operation().unwrap();
        let validation = adapter.validate_query(&query).await;
        let error = if during_validation {
            validation.unwrap_err()
        } else {
            let _ = validation.unwrap();
            _ = adapter.begin_operation().unwrap();
            adapter
                .execute(&query, &Cursor::Snapshot, &|| {})
                .await
                .unwrap_err()
        };
        assert_eq!(error, MySqlAdapterError::Result(expected));
        paused_and_disposed(&adapter, &error);
        adapter.shutdown().await.unwrap();
    }
    let mut provider = metadata.credentials();
    provider.credential = otel_arrow_dfe_engine::capability::auth::BasicAuthCredential::new(
        provider.credential.expose_username(),
        "not-the-password",
    )
    .unwrap();
    let mut adapter = Owned::new(
        configured(&metadata, "snapshot", directory.path()),
        provider,
    );
    let query = adapter.plan().query().clone();
    _ = adapter.begin_operation().unwrap();
    let error = adapter.validate_query(&query).await.unwrap_err();
    assert_eq!(error, MySqlSessionError::Authentication.into());
    paused_and_disposed(&adapter, &error);
    adapter.shutdown().await.unwrap();
}
