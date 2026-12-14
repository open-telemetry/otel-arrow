// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

/// Scenario: Driver-constructed historical fixtures span the native fallback cutoff and calendar-disagreement leap days.
/// Guarantees: Only mapped native event times gain fallback provenance; body, scalar/composite cursor text, and checkpoint bytes remain unchanged.
#[test]
fn mapped_native_historical_event_time_preserves_body_and_cursor_text() {
    use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value;
    use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogsData;
    use otel_arrow_dfe_scraper::database::{OutputConfig, encode_page};
    use prost::Message;

    for (year, month, day, date, native_fallback) in [
        (-1, 1, 2, "-001-01-02", true),
        (-12, 1, 2, "-012-01-02", true),
        (-100, 2, 29, "-100-02-29", true),
        (1400, 2, 29, "1400-02-29", true),
        (1500, 2, 29, "1500-02-29", true),
        (-4712, 1, 2, "-4712-01-02", true),
        (1, 1, 2, "0001-01-02", true),
        (1200, 2, 29, "1200-02-29", true),
        (1500, 2, 28, "1500-02-28", true),
        (1504, 2, 29, "1504-02-29", true),
        (1581, 12, 31, "1581-12-31", true),
        (1582, 1, 1, "1582-01-01", false),
        (1700, 2, 29, "1700-02-29", false),
        (1969, 12, 31, "1969-12-31", false),
        (2026, 1, 2, "2026-01-02", false),
    ] {
        for (offset, suffix) in [(19_800, "+05:30"), (-19_800, "-05:30")] {
            let timestamp = Timestamp::new(year, month, day, 3, 4, 5, 123_456_789)
                .expect("driver-constructed fixture, not a live Oracle result")
                .and_tz_offset(offset)
                .expect("native timezone");
            for zoned in [false, true] {
                let expected = format!(
                    "{date}T03:04:05.123456789{}",
                    if zoned { suffix } else { "" }
                );
                let plain = normalize_native_timestamp(timestamp, zoned, false);
                let event = normalize_native_timestamp(timestamp, zoned, true);
                assert_eq!(
                    plain,
                    if zoned {
                        CellValue::TimestampTz(expected.clone())
                    } else {
                        CellValue::Timestamp(expected.clone())
                    },
                );
                if !native_fallback {
                    assert_eq!(event, plain);
                    continue;
                }
                let has_native_provenance = matches!(&event, CellValue::NativeTimestampBeforeEpoch(text) if text == &expected);
                assert!(!format!("{event:?}").contains(&expected));
                let row = |value| Row {
                    values: vec![value, CellValue::Int64(42)],
                };
                for columns in [
                    CursorColumns::Scalar {
                        index: 0,
                        kind: ScalarKind::Timestamp,
                    },
                    CursorColumns::Composite {
                        timestamp: 0,
                        tie_breaker: 1,
                    },
                ] {
                    let original = extract_normalized_watermark(&row(plain.clone()), columns)
                        .map_err(|error| error.to_string());
                    let marked = extract_normalized_watermark(&row(event.clone()), columns)
                        .map_err(|error| error.to_string());
                    assert_eq!(marked, original);
                    if let (Ok(marked), Ok(original)) = (marked, original) {
                        assert_eq!(marked.validate(), original.validate());
                        assert_eq!(
                            serde_json::to_vec(&marked).expect("marked checkpoint"),
                            serde_json::to_vec(&original).expect("original checkpoint"),
                        );
                    }
                }
                let candidate: Cursor = ScalarValue::Int64(42).into();
                let encoded = encode_page(
                    QueryPage {
                        completion: QueryCompletion::Complete,
                        columns: vec![ColumnMetadata {
                            name: "EVENT_TS".into(),
                            source_type: "TIMESTAMP".into(),
                            nullable: false,
                        }],
                        rows: vec![CursorRow {
                            row: Row {
                                values: vec![event],
                            },
                            cursor: candidate.clone(),
                        }],
                    },
                    DatabaseSystem::Oracle,
                    "oracle-fixture",
                    &OutputConfig {
                        timestamp_column: Some("EVENT_TS".into()),
                        ..OutputConfig::default()
                    },
                    123,
                    4096,
                )
                .expect("native event time encodes")
                .expect("one row");
                assert!(has_native_provenance);
                assert_eq!(encoded.event_time_fallbacks, 1);
                assert_eq!(encoded.candidate, candidate);
                let logs = LogsData::decode(
                    encoded
                        .pdata
                        .payload_ref()
                        .encoded_bytes()
                        .expect("OTLP bytes")
                        .as_ref(),
                )
                .expect("OTLP logs");
                let record = &logs.resource_logs[0].scope_logs[0].log_records[0];
                assert_eq!(record.time_unix_nano, 123);
                assert_eq!(record.observed_time_unix_nano, 123);
                let Some(any_value::Value::KvlistValue(body)) =
                    record.body.as_ref().and_then(|value| value.value.as_ref())
                else {
                    panic!("structured body");
                };
                assert!(matches!(
                    body.values[0].value.as_ref().and_then(|value| value.value.as_ref()),
                    Some(any_value::Value::StringValue(text)) if text == &expected
                ));
            }
        }
    }
}

/// Scenario: Mapped and unmapped native timestamps fall immediately before or in the cutoff year.
/// Guarantees: Only mapped years below 1582 gain native fallback provenance, for both zoned and unzoned values.
#[test]
fn native_event_time_fallback_cutoff_is_exclusive() {
    for (year, before_cutoff) in [(1581, true), (1582, false)] {
        let timestamp = Timestamp::new(year, 1, 1, 0, 0, 0, 0)
            .expect("driver-constructed fixture, not a live Oracle result")
            .and_tz_offset(0)
            .expect("native timezone");
        for zoned in [false, true] {
            for mapped in [false, true] {
                let value = normalize_native_timestamp(timestamp, zoned, mapped);
                assert_eq!(
                    matches!(value, CellValue::NativeTimestampBeforeEpoch(_)),
                    mapped && before_cutoff,
                );
            }
        }
    }
}

/// Scenario: A driver-constructed historical AD leap day also serves as a timestamp watermark.
/// Guarantees: Event-time provenance does not bypass existing scalar/composite cursor validation, ordering, or zoned binding failures.
#[test]
fn native_historical_ad_event_time_does_not_relax_cursor_validation() {
    use otel_arrow_dfe_scraper::database::CursorError;

    let timestamp = Timestamp::new(1500, 2, 29, 3, 4, 5, 0)
        .expect("driver-constructed fixture, not a live Oracle result");
    let row = Row {
        values: vec![
            normalize_native_timestamp(timestamp, false, true),
            CellValue::Int64(42),
        ],
    };
    assert!(matches!(
        extract_normalized_watermark(
            &row,
            CursorColumns::Scalar {
                index: 0,
                kind: ScalarKind::Timestamp,
            },
        ),
        Err(OracleAdapterError::InvalidScalarCursor)
    ));
    let cursor = extract_normalized_watermark(
        &row,
        CursorColumns::Composite {
            timestamp: 0,
            tie_breaker: 1,
        },
    )
    .expect("composite cursor preserves native text");
    assert_eq!(cursor.validate(), Err(CursorError::InvalidTimestamp));
    assert_eq!(cursor.compare(&cursor), Err(CursorError::InvalidTimestamp));
    assert!(matches!(
        cursor_bind_timestamp(
            timestamp.and_tz_offset(0).expect("native timezone"),
            &OracleType::TimestampTZ(9),
        ),
        Err(OracleAdapterError::InvalidCursorTimestamp)
    ));
}

/// Scenario: Snapshot metadata contains only nullable, non-cursor columns.
/// Guarantees: No key column, timestamp type, or value extraction is required.
#[test]
fn snapshot_metadata_and_rows_have_no_cursor_columns() {
    let columns = [("PAYLOAD".into(), OracleType::Varchar2(100))];
    let plan =
        validate_described_watermark(&columns, &CompiledWatermark::Snapshot).expect("metadata");
    assert_eq!(plan, CursorColumns::Snapshot);
    assert_eq!(
        timestamp_type_for_cursor(plan, &[]).expect("no timestamp bind"),
        None
    );
    for values in [
        vec![],
        vec![CellValue::Null],
        vec![CellValue::String("duplicate".into())],
    ] {
        let cursor =
            extract_normalized_watermark(&Row { values }, plan).expect("no key extraction");
        assert_eq!(cursor, Cursor::Snapshot);
        assert_eq!(
            otel_arrow_dfe_scraper::database::row_heap_bytes(&CursorRow {
                row: Row { values: vec![] },
                cursor,
            }),
            0
        );
    }
}

/// Scenario: Snapshot metadata describes an explicit event-time alias.
/// Guarantees: Native temporal aliases are accepted case-insensitively; missing or textual aliases fail without exposing their names.
#[test]
fn snapshot_event_time_column_requires_native_oracle_metadata() {
    let columns = [
        ("PRIVATE_DATE".into(), OracleType::Date),
        ("PRIVATE_TIMESTAMP".into(), OracleType::TimestampTZ(9)),
        ("PRIVATE_TEXT".into(), OracleType::Varchar2(100)),
    ];
    assert!(validate_event_time_metadata(&columns, Some("private_date")).is_ok());
    assert!(validate_event_time_metadata(&columns, Some("private_timestamp")).is_ok());
    for name in ["PRIVATE_TEXT", "PRIVATE_MISSING"] {
        let error = validate_event_time_metadata(&columns, Some(name)).expect_err("invalid alias");
        assert!(matches!(error, OracleAdapterError::InvalidEventTimeColumn));
        assert!(!error.to_string().contains(name));
    }
}

/// Scenario: An oversized snapshot is reported by the native fetch loop.
/// Guarantees: Its configuration feedback pauses only this source rather than retrying or terminating the pipeline.
#[test]
fn snapshot_limit_is_not_retryable() {
    for error in [
        OracleAdapterError::SnapshotRowLimit { limit: 100 },
        OracleAdapterError::SnapshotNormalizedByteLimit {
            rows: 10,
            limit: 4096,
        },
    ] {
        assert!(!OracleAdapter::is_retryable(&error));
        assert!(OracleAdapter::should_pause_source(&error));
        assert_eq!(
            OracleAdapter::classify_error(&error),
            ReceiverErrorKind::Configuration
        );
    }
    assert!(
        OracleAdapterError::SnapshotRowLimit { limit: 100 }
            .to_string()
            .contains("100 rows")
    );
    let normalized = OracleAdapterError::SnapshotNormalizedByteLimit {
        rows: 10,
        limit: 4096,
    }
    .to_string();
    assert!(normalized.contains("4096 bytes"));
    assert!(normalized.contains("10 complete rows"));
}

/// Scenario: A snapshot limit or configuration failure precedes native teardown crossing operation or cleanup expiry.
/// Guarantees: Confirmed cleanup preserves deterministic errors and pause policy; unconfirmed cleanup stays terminal, with failure metrics recorded once before cleanup.
#[tokio::test]
async fn snapshot_failure_metrics_precede_native_cleanup() {
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::testing::test_pipeline_ctx_with_interests;
    use otel_arrow_dfe_otap::metrics::ReceiverPullMetrics;
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    use std::cell::Cell;
    use std::time::Duration;

    struct NativeCleanup(std::sync::mpsc::Receiver<()>);
    impl Drop for NativeCleanup {
        fn drop(&mut self) {
            self.0
                .recv_timeout(Duration::from_secs(10))
                .expect("native cleanup released");
        }
    }

    for (failure_kind, boundary) in
        (0..5).flat_map(|failure| (0..4).map(move |boundary| (failure, boundary)))
    {
        let failure = match failure_kind {
            0 => OracleAdapterError::SnapshotRowLimit { limit: 1 },
            1 => OracleAdapterError::SnapshotNormalizedByteLimit {
                rows: 1,
                limit: 4096,
            },
            2 => OracleAdapterError::UnsupportedType,
            3 => OracleAdapterError::Query(OracleErrorCodes {
                oci: Some(1013),
                dpi: None,
            }),
            _ => OracleAdapterError::Cancelled,
        };
        let expected = std::mem::discriminant(&failure);
        let expected_message = failure.to_string();
        let config: super::super::OracleReceiverConfig =
            serde_json::from_value(super::super::tests::documented_config()).expect("config");
        let mut adapter = config.adapter(super::super::tests::credential_provider(
            BasicAuthCredential::new("user", "password").expect("credential"),
        ));
        if boundary == 3 {
            let (discarded, discard) = tokio::sync::oneshot::channel();
            adapter.discard_gate = Some(discard);
            discarded
                .send(Err(OracleAdapterError::Worker(
                    std::io::Error::from(std::io::ErrorKind::BrokenPipe).into(),
                )))
                .expect("failed discard");
        }
        let operation_cancellation = adapter.begin_operation().expect("query operation");
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = ReceiverPullMetrics::register(&pipeline);
        let attempt = metrics.processing();
        let cancellation = attempt.cancellation_handle();
        let observed = tokio::sync::Notify::new();
        let failures = Cell::new(0);
        let on_failure = || {
            failures.set(failures.get() + 1);
            cancellation.cancel();
            observed.notify_one();
        };
        let (release, gate) = std::sync::mpsc::sync_channel(1);
        let query = config.query();
        let cursor = query.watermark().initial();
        {
            let execution = adapter.run_blocking::<(), _>(
                &query,
                &cursor,
                &on_failure,
                move |_, _, _, _, _, _, on_failure| {
                    let _cleanup = NativeCleanup(gate);
                    on_failure();
                    on_failure();
                    Err(failure)
                },
            );
            tokio::pin!(execution);
            tokio::select! {
                biased;
                result = &mut execution => panic!("execution returned before cleanup: {result:?}"),
                () = observed.notified() => {}
                () = tokio::time::sleep(Duration::from_secs(10)) => panic!("native failure was not observed"),
            }
            let snapshots = metrics.terminal_snapshots();
            assert_eq!(snapshots.len(), 2);
            for snapshot in snapshots {
                if let MetricValue::Distribution(duration) = &snapshot.get_metrics()[0] {
                    assert_eq!(duration.summary().0, 1);
                } else {
                    assert_eq!(
                        snapshot.measurement_attribute_value("outcome"),
                        Some("failure")
                    );
                    assert_eq!(snapshot.get_metrics()[0].to_u64_lossy(), 1);
                }
            }
            assert!(futures::poll!(&mut execution).is_pending());
            if boundary != 0 {
                let requested = operation_cancellation.requested.notified();
                tokio::pin!(requested);
                assert!(futures::poll!(&mut requested).is_pending());
                tokio::time::pause();
                tokio::time::advance(query.timeout()).await;
                tokio::select! {
                    () = requested => {}
                    result = &mut execution => panic!("execution returned before cleanup: {result:?}"),
                }
                assert!(futures::poll!(&mut execution).is_pending());
                if boundary == 2 {
                    tokio::time::advance(QUERY_CLEANUP_TIMEOUT).await;
                    let error = (&mut execution).await.expect_err("cleanup deadline");
                    assert!(matches!(error, OracleAdapterError::QueryTimeoutCleanup));
                    assert!(!OracleAdapter::is_retryable(&error));
                }
                tokio::time::resume();
            }
            release.send(()).expect("release native teardown");
            if boundary != 2 {
                let error = execution.await.expect_err("snapshot failure");
                if boundary == 3 {
                    assert!(matches!(error, OracleAdapterError::QueryTimeoutCleanup));
                    assert!(!OracleAdapter::is_retryable(&error));
                } else if boundary == 1 && failure_kind >= 3 {
                    assert!(matches!(error, OracleAdapterError::QueryTimeout));
                    assert!(OracleAdapter::is_retryable(&error));
                } else {
                    assert_eq!(std::mem::discriminant(&error), expected, "{error:?}");
                    assert_eq!(error.to_string(), expected_message);
                    assert!(!OracleAdapter::is_retryable(&error));
                    assert_eq!(OracleAdapter::should_pause_source(&error), failure_kind < 2);
                }
            }
        }
        if boundary >= 2 {
            assert!(
                adapter.begin_operation().is_err(),
                "cleanup must fail closed"
            );
        }
        attempt.success();
        adapter.shutdown().await.expect("native worker joined");
        assert_eq!(failures.get(), 1);
        assert!(
            metrics.terminal_snapshots().is_empty(),
            "cleanup cannot record another observation"
        );
    }
}

/// Scenario: Live Oracle returns empty, exact-fit, extra-row, or oversized normalized results.
/// Guarantees: Only exhausted snapshots are complete; overflow fails without returning a row or byte prefix.
#[tokio::test]
#[ignore = "requires ORACLE_SNAPSHOT_TEST_CONFIG, ORACLE_USERNAME, and ORACLE_PASSWORD_FILE"]
async fn live_snapshot_bounds_are_all_or_nothing() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::var("ORACLE_SNAPSHOT_TEST_CONFIG")?;
    let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let credential = super::super::tests::fixture_credential(
        &std::env::var("ORACLE_USERNAME")?,
        &std::env::var("ORACLE_PASSWORD_FILE")?,
    );
    for (sql, max_rows, bytes, expected_rows) in [
        (
            "SELECT CAST(NULL AS VARCHAR2(10)) AS PAYLOAD FROM DUAL WHERE 1 = 0",
            1,
            4096,
            Some(0),
        ),
        (
            "SELECT CAST(NULL AS VARCHAR2(10)) AS PAYLOAD FROM DUAL",
            1,
            4096,
            Some(1),
        ),
        (
            "SELECT LEVEL AS VALUE FROM DUAL CONNECT BY LEVEL <= 2",
            2,
            4096,
            Some(2),
        ),
        (
            "SELECT LEVEL AS VALUE FROM DUAL CONNECT BY LEVEL <= 2",
            1,
            4096,
            None,
        ),
        (
            "SELECT RPAD('x', 2000, 'x') AS PAYLOAD FROM DUAL CONNECT BY LEVEL <= 2",
            10,
            3000,
            None,
        ),
    ] {
        let mut value = raw.clone();
        value["watermark"] = serde_json::json!({"mode":"snapshot"});
        value["query"]["statement"] = sql.into();
        value["query"]["max_rows_per_poll"] = max_rows.into();
        value["query"]["fetch_size_rows"] = 1.into();
        value["query"]["max_batch_bytes"] = bytes.into();
        let config: super::super::OracleReceiverConfig = serde_json::from_value(value)?;
        let query = config.query();
        let mut adapter =
            config.adapter(super::super::tests::credential_provider(credential.clone()));
        let result = async {
            _ = adapter.begin_operation()?;
            _ = adapter.validate_query(&query).await?;
            _ = adapter.begin_operation()?;
            adapter.execute(&query, &Cursor::Snapshot, &|| {}).await
        }
        .await;
        adapter.shutdown().await?;
        if let Some(expected_rows) = expected_rows {
            let page = result?;
            assert_eq!(page.rows.len(), expected_rows);
            assert!(page.rows.iter().all(|row| row.cursor == Cursor::Snapshot));
            assert_eq!(page.completion, QueryCompletion::Complete);
        } else {
            assert!(matches!(
                result,
                Err(OracleAdapterError::SnapshotRowLimit { .. }
                    | OracleAdapterError::SnapshotNormalizedByteLimit { .. })
            ));
        }
    }
    Ok(())
}
