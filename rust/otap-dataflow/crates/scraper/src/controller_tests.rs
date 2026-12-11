// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

impl ReceiverState {
    fn send_test_page(&mut self, candidate: Cursor) {
        if let Some(retained) = &self.retained {
            assert_eq!(retained.encoded.candidate, candidate);
        } else {
            self.retain(
                EncodedPage {
                    pdata: OtapPdata::new_todo_context(
                        OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into(),
                    ),
                    candidate,
                    row_count: 1,
                    encoded_bytes: 0,
                    deferred_rows: 0,
                    event_time_fallbacks: 0,
                },
                Duration::ZERO,
            );
        }
        self.record_sent();
    }
}

/// Scenario: A candidate predates the committed timestamp but has a larger tie-breaker.
/// Guarantees: The durable composite watermark cannot move backwards.
#[test]
fn rejects_older_timestamp_with_larger_tie_breaker() {
    assert!(
        ensure_cursor_advanced(
            &Cursor::composite("2026-01-02 00:00:00".into(), 1),
            &Cursor::composite("2026-01-01 00:00:00".into(), 100),
        )
        .is_err()
    );
}

/// Scenario: A duplicate cursor lies just beyond the largest prefix that fits the encoded-byte limit.
/// Guarantees: Entire-page validation rejects the duplicate rather than allowing encoding to hide it.
#[test]
fn rejects_duplicate_beyond_an_encodable_prefix() {
    use crate::database::encode_page;

    let page = QueryPage {
        completion: crate::database::QueryCompletion::Complete,
        columns: vec![ColumnMetadata {
            name: "id".into(),
            source_type: "int8".into(),
            nullable: false,
        }],
        rows: [1, 2, 2]
            .into_iter()
            .map(|id| CursorRow {
                row: Row {
                    values: vec![CellValue::Int64(id)],
                },
                cursor: Cursor::composite("2026-01-01 00:00:00".into(), id),
            })
            .collect(),
    };
    let mut prefix = page.clone();
    prefix.rows.truncate(2);
    let output = OutputConfig::default();
    let limit = encode_page(
        prefix,
        DatabaseSystem::PostgreSQL,
        "boundary",
        &output,
        0,
        u64::MAX,
    )
    .unwrap()
    .unwrap()
    .encoded_bytes as u64;
    let encoded = encode_page(
        page.clone(),
        DatabaseSystem::PostgreSQL,
        "boundary",
        &output,
        0,
        limit,
    )
    .unwrap()
    .unwrap();
    assert_eq!(encoded.row_count, 2);
    assert_eq!(encoded.deferred_rows, 1);
    assert!(
        ensure_page_advanced(&Cursor::composite("2026-01-01 00:00:00".into(), 0), &page).is_err()
    );
}

use crate::checkpoint::WriteControl;
use crate::database::{
    CellValue, CheckpointConfig, ColumnMetadata, CursorRow, DatabaseSystem, OnNack, OutputConfig,
    PollingConfig, QueryPage, Row, TieBreakerCursorConfig, TimestampCursorConfig, WatermarkConfig,
};
use otel_arrow_dfe_channel::mpsc::Channel;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::policy::MemoryLimiterMode;
use otel_arrow_dfe_engine::control::{AckMsg, NackMsg};
use otel_arrow_dfe_engine::local::message::LocalReceiver;
use otel_arrow_dfe_engine::memory_limiter::{
    MemoryPressureBehaviorConfig, MemoryPressureLevel, MemoryPressureState,
};
use otel_arrow_dfe_engine::message::Receiver;
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::testing::exporter::create_test_pipeline_context;
use otel_arrow_dfe_engine::testing::{
    receiver::TestRuntime, test_node, test_pipeline_ctx_with_interests,
};
use otel_arrow_dfe_otap::testing::{next_ack, next_nack};
use otel_arrow_dfe_pdata::otlp::OtlpProtoBytes;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value;
use otel_arrow_dfe_pdata::proto::opentelemetry::logs::v1::LogsData;
use otel_arrow_dfe_pdata_codec::PdataEncoding;
use otel_arrow_dfe_telemetry::common_attributes::OutcomeAttributes;
use otel_arrow_dfe_telemetry::metrics::MetricValue;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use prost::Message;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[path = "controller_recovery_tests.rs"]
mod recovery_tests;

#[path = "controller_rejection_tests.rs"]
mod rejection_tests;

#[path = "controller_replay_tests.rs"]
mod replay_tests;

fn control_channel(message: NodeControlMsg<OtapPdata>) -> local::ControlChannel<OtapPdata> {
    let (sender, receiver) = Channel::new(1);
    sender
        .send(message)
        .expect("control channel should have capacity");
    local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)))
}

fn closed_control_channel() -> local::ControlChannel<OtapPdata> {
    let (sender, receiver) = Channel::new(1);
    drop(sender);
    local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)))
}

fn checkpoint(revision: u64, tie_breaker: i64) -> CheckpointState {
    CheckpointState {
        revision,
        cursor: Cursor::composite("2026-01-01 00:00:00".to_owned(), tie_breaker),
    }
}

fn normal_admission() -> LocalReceiverAdmissionState {
    LocalReceiverAdmissionState::from_process_state(&MemoryPressureState::default())
}

fn poll_admission() -> PollAdmission {
    PollAdmission {
        state: normal_admission(),
        cycle_interrupted: Cell::new(false),
        output_stalled: Cell::new(false),
    }
}

fn pressure(generation: u64, level: MemoryPressureLevel) -> NodeControlMsg<OtapPdata> {
    NodeControlMsg::MemoryPressureChanged {
        update: MemoryPressureChanged {
            generation,
            level,
            ..MemoryPressureChanged::initial()
        },
    }
}

#[derive(Clone)]
struct TestCancellation {
    cancelled: Rc<Cell<bool>>,
}

#[derive(Debug, thiserror::Error)]
#[error("test cancellation failed")]
struct TestCancellationError;

#[async_trait(?Send)]
impl DriverCancellation for TestCancellation {
    type Error = TestCancellationError;

    async fn cancel(&self) -> Result<(), Self::Error> {
        self.cancelled.set(true);
        Ok(())
    }
}

struct FakeAdapter {
    shutdown_joined: Rc<Cell<bool>>,
    lease_key: std::path::PathBuf,
}

fn fake_columns() -> Vec<ColumnMetadata> {
    vec![
        ColumnMetadata {
            name: "EVENT_ID".to_owned(),
            source_type: "NUMBER".to_owned(),
            nullable: false,
        },
        ColumnMetadata {
            name: "EVENT_TS".to_owned(),
            source_type: "TIMESTAMP".to_owned(),
            nullable: false,
        },
    ]
}

#[async_trait(?Send)]
impl DriverAdapter for FakeAdapter {
    type Error = TestCancellationError;
    type Cancellation = TestCancellation;

    fn system(&self) -> DatabaseSystem {
        DatabaseSystem::Oracle
    }

    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error> {
        Ok(TestCancellation {
            cancelled: Rc::new(Cell::new(false)),
        })
    }

    fn is_retryable(_error: &Self::Error) -> bool {
        false
    }

    async fn reconnect(&mut self, _query: &CompiledQuery) -> Result<(), Self::Error> {
        panic!("non-retryable fake adapter must not reconnect");
    }

    async fn validate_query(
        &mut self,
        _query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        Ok(fake_columns())
    }

    async fn execute(
        &mut self,
        _query: &CompiledQuery,
        committed: &Cursor,
        _on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        let cursor = Cursor::composite(
            "2026-01-01 00:00:00".to_owned(),
            committed
                .as_composite()
                .expect("composite fixture")
                .tie_breaker
                + 1,
        );
        Ok(QueryPage {
            completion: crate::database::QueryCompletion::Complete,
            columns: fake_columns(),
            rows: vec![CursorRow {
                row: Row {
                    values: vec![
                        CellValue::Decimal(
                            cursor
                                .as_composite()
                                .expect("composite fixture")
                                .tie_breaker
                                .to_string(),
                        ),
                        CellValue::Timestamp("2026-01-01T00:00:00".to_owned()),
                    ],
                },
                cursor,
            }],
        })
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        assert_cleanup_owns_lease(&self.lease_key, Instant::now).await;
        self.shutdown_joined.set(true);
        Ok(())
    }
}

async fn assert_cleanup_owns_lease(lease_key: &std::path::Path, now: fn() -> Instant) {
    let key = lease_key.to_path_buf();
    // Lease acquisition touches disk, even when used as a test assertion.
    let worker = ScraperWorker::new().expect("lease probe worker");
    let competing_lease = worker
        .run(move || SourceLease::acquire(&key))
        .expect("lease probe accepted")
        .await
        .expect("lease probe worker");
    assert!(
        competing_lease.is_err(),
        "cleanup still owns the storage lease"
    );
    worker
        .stop(now() + Duration::from_secs(1))
        .await
        .expect("lease probe stopped");
}

fn fake_query(checkpoint: &CheckpointConfig) -> CompiledQuery {
    query_with_polling(checkpoint, Duration::from_millis(1), None)
}

fn query_with_polling(
    checkpoint: &CheckpointConfig,
    interval: Duration,
    budget_override: Option<CatchUpConfig>,
) -> CompiledQuery {
    let watermark = WatermarkConfig::Composite {
        timestamp: TimestampCursorConfig {
            column: "EVENT_TS".to_owned(),
            bind: "last_timestamp".to_owned(),
            initial: "1970-01-01 00:00:00".to_owned(),
            timezone: "UTC".to_owned(),
        },
        tie_breaker: TieBreakerCursorConfig {
            column: "EVENT_ID".to_owned(),
            bind: "last_tie_breaker".to_owned(),
            initial: 0,
        },
    };
    CompiledQuery::compile(
        "SELECT EVENT_ID, EVENT_TS FROM EVENTS".to_owned(),
        PollingConfig {
            interval,
            catch_up: budget_override.unwrap_or_default(),
            timeout: Duration::from_secs(1),
            fetch_size_rows: 10,
            max_rows_per_poll: 10,
            max_batch_bytes: 1024 * 1024,
        },
        &watermark,
        checkpoint,
        OutputConfig {
            timestamp_column: Some("EVENT_TS".to_owned()),
            validation_columns: vec!["EVENT_ID".to_owned()],
        },
    )
    .expect("fake query should compile")
}

/// Scenario: Stop requests arrive with long, short, or expired remaining budgets.
/// Guarantees: Cleanup reserves at most five seconds and half the remaining time without extending the deadline.
#[test]
fn stop_budget_reserves_cleanup_within_original_deadline() {
    let now = Instant::now();
    for (remaining, reserve) in [
        (Duration::from_secs(30), Duration::from_secs(5)),
        (Duration::from_secs(5), Duration::from_millis(2500)),
        (Duration::from_millis(20), Duration::from_millis(10)),
        (Duration::ZERO, Duration::ZERO),
    ] {
        let stopping = StopState::default();
        let deadline = now + remaining;
        let stop = stopping.record(StopRequest::Drain(deadline), now);
        assert_eq!(stop.deadline(), deadline);
        assert_eq!(stopping.wait_deadline.get(), Some(deadline - reserve));
    }
    let stopping = StopState::default();
    let expired = now - Duration::from_secs(1);
    _ = stopping.record(StopRequest::Shutdown(expired), now);
    assert_eq!(stopping.wait_deadline.get(), Some(expired));
}

/// Scenario: A fatal receiver has a long pipeline reporting budget with or without a local stop request.
/// Guarantees: Final metrics keep that deadline and one failed attempt, without replacing the error.
#[test]
fn fatal_metrics_preserve_original_stop_deadline() {
    let deadline = Instant::now() + Duration::from_secs(60);
    for stop in [
        Some(StopRequest::Drain(deadline)),
        Some(StopRequest::Shutdown(deadline)),
        None,
    ] {
        let stopping = StopState::default();
        if let Some(stop) = stop {
            _ = stopping.record(stop, Instant::now());
        }
        let (pipeline, _registry) =
            test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
        let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
        _ = metrics.as_mut().expect("metrics").begin_collection();
        let (terminal, result) = receiver_terminal_state(
            Err(Error::RuntimeMsgError {
                error: "fatal receiver failure".into(),
            }),
            &stopping,
            &mut metrics,
            || {
                assert!(stop.is_none(), "a stop request supplies its own deadline");
                deadline
            },
        );
        assert_eq!(terminal.deadline(), deadline);
        assert!(matches!(
            result,
            Err(Error::RuntimeMsgError { error }) if error == "fatal receiver failure"
        ));
        assert_eq!(
            attributed_counter(
                terminal.metrics(),
                "receiver.pulled",
                "attempts",
                "outcome",
                "failure"
            ),
            1
        );
        assert!(
            metrics
                .expect("metrics")
                .terminal_snapshots()
                .iter()
                .all(|snapshot| snapshot.descriptor().name != "receiver.pulled")
        );
    }
}

/// Scenario: Duplicate drain controls and a subsequent shutdown arrive after the first reservation.
/// Guarantees: Neither cutoff can move later, earlier deadlines tighten the budget, and shutdown takes precedence.
#[test]
fn repeated_stops_preserve_cleanup_reservation() {
    let now = Instant::now();
    let stopping = StopState::default();
    let deadline = now + Duration::from_secs(4);
    _ = stopping.record(StopRequest::Drain(deadline), now);
    let wait_deadline = stopping.wait_deadline.get();
    _ = stopping.record(StopRequest::Drain(deadline), now + Duration::from_secs(1));
    assert_eq!(stopping.wait_deadline.get(), wait_deadline);
    let stop = stopping.record(
        StopRequest::Shutdown(deadline + Duration::from_secs(10)),
        now,
    );
    assert!(matches!(stop, StopRequest::Shutdown(value) if value == deadline));
    assert_eq!(stopping.wait_deadline.get(), wait_deadline);
    let earlier = now + Duration::from_secs(1);
    let stop = stopping.record(StopRequest::Drain(earlier), now);
    assert!(matches!(stop, StopRequest::Shutdown(value) if value == earlier));
    assert_eq!(
        stopping.wait_deadline.get(),
        Some(now + Duration::from_millis(500))
    );
}

/// Scenario: Shutdown arrives after a native database operation has started.
/// Guarantees: Cancellation is requested and the operation is joined before termination is
/// reported, so a replacement receiver cannot overlap an in-flight database call.
#[tokio::test]
async fn stop_cancels_and_joins_active_operation() {
    let deadline = Instant::now() + Duration::from_secs(1);
    let mut control = control_channel(NodeControlMsg::Shutdown {
        deadline,
        reason: "test".to_owned(),
    });
    let cancelled = Rc::new(Cell::new(false));
    let completed = Rc::new(Cell::new(false));
    let operation_cancelled = Rc::clone(&cancelled);
    let operation_completed = Rc::clone(&completed);
    let operation = async move {
        while !operation_cancelled.get() {
            tokio::task::yield_now().await;
        }
        operation_completed.set(true);
    };

    let outcome = await_database_operation_or_stop(
        operation,
        TestCancellation {
            cancelled: Rc::clone(&cancelled),
        },
        &mut control,
        &mut None,
        &Cell::new(false),
        &poll_admission(),
        &StopState::default(),
    )
    .await
    .expect("controlled operation should finish");

    assert!(matches!(
        outcome,
        OperationOutcome::Stopped(StopRequest::Shutdown(value)) if value == deadline
    ));
    assert!(cancelled.get());
    assert!(completed.get());
}

/// Scenario: The control channel closes while a native database operation is active.
/// Guarantees: Channel failure still cancels and joins the operation before returning an error,
/// so no orphaned blocking worker keeps a database connection open.
#[tokio::test]
async fn closed_control_channel_cancels_and_joins_active_operation() {
    let mut control = closed_control_channel();
    let cancelled = Rc::new(Cell::new(false));
    let completed = Rc::new(Cell::new(false));
    let operation_cancelled = Rc::clone(&cancelled);
    let operation_completed = Rc::clone(&completed);
    let operation = async move {
        while !operation_cancelled.get() {
            tokio::task::yield_now().await;
        }
        operation_completed.set(true);
    };

    let result = await_database_operation_or_stop(
        operation,
        TestCancellation {
            cancelled: Rc::clone(&cancelled),
        },
        &mut control,
        &mut None,
        &Cell::new(false),
        &poll_admission(),
        &StopState::default(),
    )
    .await;

    assert!(matches!(result, Err(Error::ChannelRecvError(_))));
    assert!(cancelled.get());
    assert!(completed.get());
}

/// Scenario: a matching ACK is durably committed after a page is sent downstream.
/// Guarantees: the in-memory cursor advances to the last emitted row only through a committed
/// checkpoint; ACK releases replay bytes without admitting another query or accepting stale
/// feedback, and memory pressure still gates the next poll after commit.
#[test]
fn ack_commit_advances_cursor_and_clears_pending() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(3, 10), now, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 20).cursor);
    let candidate = state.ack_candidate(1).expect("matching candidate");
    assert!(state.retained.is_none(), "ACK releases the encoded page");
    assert!(
        !state.can_fetch_or_replay(false),
        "checkpoint still gates work"
    );
    assert!(!state.can_fetch_or_replay(true));
    assert!(state.ack_candidate(1).is_none());
    assert!(state.nack(1, now, Duration::ZERO).is_none());
    assert_eq!(state.committed, checkpoint(0, 10).cursor);

    state.commit(CheckpointState {
        revision: 4,
        cursor: candidate,
    });

    assert_eq!(state.revision, 4);
    assert_eq!(
        state
            .committed
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        20
    );
    assert!(state.pending_id().is_none());
    assert!(state.can_poll());
    assert!(state.can_fetch_or_replay(false));
    assert!(!state.can_fetch_or_replay(true), "Hard gates new SQL");
}

/// Scenario: a page is negatively acknowledged while one batch is in flight.
/// Guarantees: the durable cursor is retained and the next poll is deferred to the configured
/// replay instant without advancing or skipping the candidate.
#[test]
fn nack_retains_cursor_and_schedules_replay() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(3, 10), now, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 20).cursor);
    state.retained.as_mut().unwrap().backoff.next = Duration::from_secs(2);
    let replay_at = now + Duration::from_secs(2);

    assert_eq!(
        state.nack(1, now, Duration::from_secs(2)),
        Some(Duration::from_secs(2))
    );
    assert_eq!(state.revision, 3);
    assert_eq!(
        state
            .committed
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        10
    );
    assert_eq!(state.next_poll, replay_at);
    assert!(state.pending_id().is_none());
    assert!(
        state.can_fetch_or_replay(true),
        "Hard must allow retained retry"
    );
    assert!(!state.can_poll(), "retry does not admit new SQL");
}

/// Scenario: exactly one page is emitted and awaits feedback.
/// Guarantees: no second query starts while a page is in flight, bounding both in-memory rows
/// and the number of unacknowledged rows to a single page.
#[test]
fn only_one_page_is_in_flight_per_source() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(0, 0), now, CatchUpConfig::default());

    assert!(state.can_poll());
    state.send_test_page(checkpoint(0, 1).cursor);
    assert!(!state.can_poll());
}

/// Scenario: a receiver begins draining while a page is still awaiting ACK/NACK.
/// Guarantees: no new query is admitted and the pending cursor remains uncommitted.
#[test]
fn drain_stops_new_polls_without_committing_pending_progress() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(0, 0), now, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 1).cursor);
    state.begin_drain();

    assert!(!state.can_poll());
    assert!(state.pending_id().is_some());
}

/// Scenario: delayed or duplicate feedback arrives for a page that is no longer in flight.
/// Guarantees: stale feedback cannot commit, clear, or reschedule state, so a late ACK for an
/// older page can never advance the checkpoint past unacknowledged rows.
#[test]
fn stale_feedback_does_not_change_state() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(2, 10), now, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 20).cursor);
    let original_next_poll = state.next_poll;

    assert!(state.ack_candidate(2).is_none());
    assert!(state.nack(2, now, Duration::from_secs(5)).is_none());
    assert_eq!(state.revision, 2);
    assert_eq!(
        state
            .committed
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        10
    );
    assert_eq!(state.next_poll, original_next_poll);
    assert_eq!(state.pending_id(), Some(1));
}

/// Scenario: successive pages are emitted after each ACK commits.
/// Guarantees: batch IDs increase monotonically, so feedback for an earlier page can always be
/// distinguished from feedback for the current one.
#[test]
fn batch_ids_increase_monotonically() {
    let now = Instant::now();
    let mut state = ReceiverState::new(checkpoint(0, 0), now, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 1).cursor);
    let first = state.pending_id();
    state.commit(checkpoint(1, 1));
    state.send_test_page(checkpoint(0, 2).cursor);
    let second = state.pending_id();

    assert_eq!(first, Some(1));
    assert_eq!(second, Some(2));
}

/// Scenario: a batch ID is stamped into ACK/NACK call data and read back on feedback.
/// Guarantees: the correlation identity round-trips exactly, so feedback is matched to the page
/// that produced it rather than to an arbitrary in-flight page.
#[test]
fn batch_id_round_trips_through_call_data() {
    let mut call_data = CallData::new();
    call_data.push(Context8u8::from(7_u64));
    call_data.push(Context8u8::from(42_u64));
    assert_eq!(batch_id_from_call_data(&call_data, 42), Some(7));
    assert_eq!(batch_id_from_call_data(&call_data, 43), None);
    assert_eq!(batch_id_from_call_data(&CallData::new(), 42), None);
}

/// Scenario: A query returns a candidate equal to the last durably committed cursor.
/// Guarantees: The receiver fails fast instead of ACKing and checkpointing the same page forever.
#[test]
fn equal_candidate_is_rejected_as_non_advancing() {
    let committed = Cursor::composite("2026-01-01 00:00:00".to_owned(), 7);

    assert!(matches!(
        ensure_cursor_advanced(&committed, &committed),
        Err(ProgressError::NonAdvancingCursor)
    ));
    assert!(matches!(
        ensure_cursor_advanced(
            &committed,
            &Cursor::composite("2026-01-01 00:00:00".to_owned(), 6)
        ),
        Err(ProgressError::NonAdvancingCursor)
    ));
}

/// Scenario: Factories bind stores with the same source ID but different checkpoint locations.
/// Guarantees: Each binding locks its own store's key, preserves the full source ID, rejects competing ownership,
/// and releases the lease if the binding is dropped before receiver startup.
#[test]
fn source_binding_owns_the_exact_store_identity() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let source_id = "orders-source-".repeat(8);
    let make_store = |pipeline| {
        CheckpointStore::new(
            directory.path(),
            "group",
            pipeline,
            "receiver",
            &source_id,
            "fingerprint".to_owned(),
        )
    };
    let store_a = make_store("pipeline-a");
    let store_b = make_store("pipeline-b");
    let lease_a = SourceLease::acquire(store_a.lease_key()).expect("independent lease A");
    assert!(matches!(
        SourceBinding::acquire(store_a.clone()),
        Err(LeaseError::AlreadyOwned)
    ));
    let binding_b = SourceBinding::acquire(store_b.clone()).expect("store B binding");
    assert_eq!(binding_b.checkpoint.source_id(), source_id);
    assert_eq!(binding_b.checkpoint.lease_key(), store_b.lease_key());
    assert!(matches!(
        SourceLease::acquire(store_b.lease_key()),
        Err(LeaseError::AlreadyOwned)
    ));
    assert!(matches!(
        SourceBinding::acquire(store_b.clone()),
        Err(LeaseError::AlreadyOwned)
    ));
    let generation = binding_b.lease.generation();
    drop(binding_b);
    let replacement = SourceBinding::acquire(store_b).expect("binding B can be reacquired");
    assert!(replacement.lease.generation() > generation);
    assert!(matches!(
        SourceLease::acquire(store_a.lease_key()),
        Err(LeaseError::AlreadyOwned)
    ));
    drop(lease_a);
}

/// Scenario: Lease acquisition encounters a file where the checkpoint directory must be.
/// Guarantees: Factory binding returns the filesystem error rather than an unprotected source,
/// and acquisition can succeed after the path is repaired.
#[test]
fn source_binding_propagates_acquisition_failure() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let root = directory.path().join("state");
    std::fs::write(&root, b"not a directory").expect("block checkpoint directory");
    let store = CheckpointStore::new(
        &root,
        "group",
        "pipeline",
        "receiver",
        "source",
        "fingerprint".to_owned(),
    );
    assert!(matches!(
        SourceBinding::acquire(store.clone()),
        Err(LeaseError::Io { .. })
    ));
    std::fs::remove_file(&root).expect("repair checkpoint directory");
    let binding = SourceBinding::acquire(store.clone()).expect("binding after repair");
    assert!(matches!(
        SourceLease::acquire(store.lease_key()),
        Err(LeaseError::AlreadyOwned)
    ));
    drop(binding);
    drop(SourceLease::acquire(store.lease_key()).expect("lease released"));
}

/// Scenario: Successive receiver pages use a store-derived source identity and matching ACKs.
/// Guarantees: OTLP identity matches the checkpoint store, both pages commit in order,
/// cached encoding state survives the handoff, and cleanup precedes lease release.
#[test]
fn matching_acks_reuse_encoder_and_commit_pages_through_the_receiver_loop() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint test directory");
    let checkpoint = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(10),
        max_consecutive_failures: 3,
    };
    let store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "fake",
        "fake-source",
        "fingerprint".to_owned(),
    );
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let shutdown_joined = Rc::new(Cell::new(false));
    let receiver = DatabaseReceiver::new(
        FakeAdapter {
            shutdown_joined: Rc::clone(&shutdown_joined),
            lease_key: store.lease_key().to_path_buf(),
        },
        fake_query(&checkpoint),
        source,
        checkpoint.nack_backoff,
        checkpoint.max_consecutive_failures,
        normal_admission(),
        None,
    );
    let test_runtime = TestRuntime::<OtapPdata>::new();
    let node_config = Arc::new(NodeUserConfig::new_receiver_config(
        "urn:otel:receiver:database_test",
    ));
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(test_runtime.config().name.clone()),
        node_config,
        test_runtime.config(),
    );

    test_runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(|mut ctx| async move {
            for _ in 0..2 {
                let pdata = ctx
                    .recv()
                    .await
                    .expect("receiver should emit the next page");
                let payload = pdata.payload_ref();
                assert_eq!(payload.encoding(), Some(&PdataEncoding::OTLP));
                assert_eq!(
                    payload.signal_type(),
                    otel_arrow_dfe_config::SignalType::Logs
                );
                let bytes = payload.encoded_bytes().expect("OTLP bytes");
                let logs = LogsData::decode(bytes.as_ref()).expect("valid OTLP logs");
                let resource = logs.resource_logs[0].resource.as_ref().expect("resource");
                let source_id = resource
                    .attributes
                    .iter()
                    .find(|attribute| attribute.key == "receiver.database.source_id")
                    .and_then(|attribute| attribute.value.as_ref())
                    .and_then(|value| value.value.as_ref());
                assert_eq!(
                    source_id,
                    Some(&any_value::Value::StringValue("fake-source".to_owned()))
                );
                let (_, ack) = next_ack(AckMsg::new(pdata)).expect("ACK subscription frame");
                ctx.send_control_msg(NodeControlMsg::Ack(ack))
                    .await
                    .expect("ACK should enqueue");
            }
            ctx.send_control_msg(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "checkpoint committed".to_owned(),
            })
            .await
            .expect("shutdown should enqueue");
        });

    let committed = store
        .read()
        .expect("checkpoint should be readable")
        .expect("ACK should install a checkpoint");
    assert_eq!(committed.revision, 2);
    assert_eq!(
        committed
            .cursor
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        2
    );
    assert!(shutdown_joined.get());
    drop(SourceLease::acquire(store.lease_key()).expect("lease released after receiver shutdown"));
}

struct StartupFailureProbe<A: DriverAdapter>(DatabaseReceiver<A>);

fn snapshot_counter(snapshot: &MetricSetSnapshot, name: &str) -> u64 {
    let index = snapshot
        .descriptor()
        .metrics
        .iter()
        .position(|field| field.name == name)
        .expect("counter descriptor");
    match snapshot.get_metrics()[index] {
        MetricValue::U64(value) => value,
        _ => panic!("expected unsigned counter"),
    }
}

fn attributed_counter(
    snapshots: &[MetricSetSnapshot],
    set: &str,
    name: &str,
    key: &str,
    value: &str,
) -> u64 {
    snapshots
        .iter()
        .filter(|snapshot| {
            snapshot.descriptor().name == set
                && snapshot.measurement_attribute_value(key) == Some(value)
        })
        .map(|snapshot| snapshot_counter(snapshot, name))
        .sum()
}

fn feedback_count(metrics: &mut DatabaseReceiverMetrics, outcome: Outcome) -> u64 {
    metrics
        .feedback
        .with(OutcomeAttributes { outcome })
        .responses
        .get()
}

fn checkpoint_count(metrics: &mut DatabaseReceiverMetrics, outcome: Outcome) -> u64 {
    metrics
        .checkpoints
        .with(OutcomeAttributes { outcome })
        .writes
        .get()
}

fn lifecycle_count(metrics: &mut DatabaseReceiverMetrics, transition: DatabaseLifecycle) -> u64 {
    metrics
        .lifecycle
        .with(crate::telemetry::DatabaseLifecycleAttributes { transition })
        .transitions
        .get()
}

/// Scenario: Drain, shutdown, or channel closure cancels a collection whose late result is joined.
/// Guarantees: Failure is recorded before cleanup, the late result cannot succeed, and terminal
/// snapshots contain exactly one attempt with duration excluding the join.
#[tokio::test(start_paused = true)]
async fn collection_cancellation_precedes_join_and_terminal_snapshots() {
    for stop in [Some(false), Some(true), None] {
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
        _ = metrics.as_mut().expect("metrics").begin_collection();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut controls = match stop {
            Some(false) => control_channel(NodeControlMsg::DrainIngress {
                deadline,
                reason: "cancel collection".into(),
            }),
            Some(true) => control_channel(NodeControlMsg::Shutdown {
                deadline,
                reason: "cancel collection".into(),
            }),
            None => closed_control_channel(),
        };
        let cancelled = Rc::new(Cell::new(false));
        let result = await_database_operation_or_stop(
            async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                42
            },
            TestCancellation {
                cancelled: Rc::clone(&cancelled),
            },
            &mut controls,
            &mut metrics,
            &Cell::new(false),
            &poll_admission(),
            &StopState::default(),
        )
        .await;
        if stop.is_some() {
            assert!(matches!(result, Ok(OperationOutcome::Stopped(_))));
        } else {
            assert!(matches!(result, Err(Error::ChannelRecvError(_))));
        }
        assert!(cancelled.get());
        let terminal = stopped_state(StopRequest::Shutdown(deadline), &mut metrics);
        let snapshots = terminal.metrics();
        assert_eq!(
            attributed_counter(
                snapshots,
                "receiver.pulled",
                "attempts",
                "outcome",
                "failure"
            ),
            1
        );
        assert_eq!(
            attributed_counter(
                snapshots,
                "receiver.pulled",
                "attempts",
                "outcome",
                "success"
            ),
            0
        );
        let duration = snapshots
            .iter()
            .find(|snapshot| snapshot.descriptor().name == "receiver.processing")
            .expect("processing duration");
        let MetricValue::Distribution(value) = &duration.get_metrics()[0] else {
            panic!("duration distribution");
        };
        assert_eq!(value.summary(), (1, 2.0, 2.0, 2.0));
    }
}

fn feedback_message(ack: bool, calldata: CallData) -> NodeControlMsg<OtapPdata> {
    let pdata =
        OtapPdata::new_todo_context(OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into());
    if ack {
        let mut ack = AckMsg::new(pdata);
        ack.unwind.route.calldata = calldata;
        NodeControlMsg::Ack(ack)
    } else {
        let mut nack = NackMsg::new_permanent("discarded feedback", pdata);
        nack.unwind.route.calldata = calldata;
        NodeControlMsg::Nack(nack)
    }
}

/// Scenario: Query/encoding work receives ACK and permanent NACK controls before completing.
/// Guarantees: Both controls count as discarded feedback without cancellation or delivery counters.
#[tokio::test]
async fn inactive_operation_counts_discarded_feedback() {
    let pipeline = create_test_pipeline_context();
    let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
    let (sender, receiver) = Channel::new(2);
    sender
        .send(feedback_message(true, CallData::new()))
        .expect("ACK");
    sender
        .send(feedback_message(false, CallData::new()))
        .expect("NACK");
    let mut controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
    let cancelled = Rc::new(Cell::new(false));
    let result = await_database_operation_or_stop(
        async { 42 },
        TestCancellation {
            cancelled: Rc::clone(&cancelled),
        },
        &mut controls,
        &mut metrics,
        &Cell::new(false),
        &poll_admission(),
        &StopState::default(),
    )
    .await
    .expect("operation finishes");
    assert!(matches!(result, OperationOutcome::Completed(42)));
    let mut metrics = metrics.expect("metrics");
    assert_eq!(metrics.operational.stale_feedback.get(), 2);
    assert_eq!(feedback_count(&mut metrics, Outcome::Success), 0);
    assert_eq!(feedback_count(&mut metrics, Outcome::Failure), 0);
    assert_eq!(feedback_count(&mut metrics, Outcome::Refused), 0);
    assert!(!cancelled.get());
}

struct DeferredFeedbackProbe {
    admission: Rc<PollAdmission>,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for DeferredFeedbackProbe {
    async fn start(
        self: Box<Self>,
        _controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let pdata = OtapPdata::new_todo_context(
            OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into(),
        );
        effects.send_message(pdata.clone()).await?;
        let pipeline = create_test_pipeline_context();
        let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
        let mut state =
            ReceiverState::new(checkpoint(0, 0), Instant::now(), CatchUpConfig::default());
        let valid: CallData = [Context8u8::from(1_u64), Context8u8::from(7_u64)]
            .into_iter()
            .collect();
        let (sender, receiver) = Channel::new(6);
        for control in [
            feedback_message(true, CallData::new()),
            feedback_message(
                false,
                [Context8u8::from(1_u64), Context8u8::from(6_u64)]
                    .into_iter()
                    .collect(),
            ),
            feedback_message(
                false,
                [Context8u8::from(2_u64), Context8u8::from(7_u64)]
                    .into_iter()
                    .collect(),
            ),
            feedback_message(false, valid.clone()),
            feedback_message(true, valid),
            pressure(1, MemoryPressureLevel::Hard),
        ] {
            sender.send(control).expect("queued control");
        }
        let mut controls =
            local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
        let mut deferred = None;
        let outcome = send_or_stop(
            pdata,
            &mut controls,
            &effects,
            &mut state,
            &mut metrics,
            &StopState::default(),
            &mut deferred,
            7,
            &self.admission,
        )
        .await?;
        assert!(matches!(outcome, SendOutcome::Sent));
        assert!(matches!(deferred, Some(NodeControlMsg::Nack(nack)) if nack.permanent));
        let mut metrics = metrics.expect("metrics");
        assert_eq!(
            metrics.operational.stale_feedback.get(),
            4,
            "retain first valid feedback without counting it"
        );
        assert_eq!(feedback_count(&mut metrics, Outcome::Success), 0);
        assert_eq!(feedback_count(&mut metrics, Outcome::Failure), 0);
        assert_eq!(
            feedback_count(&mut metrics, Outcome::Refused),
            0,
            "deferred NACK is not handled twice"
        );
        assert!(
            state.pending_id().is_none(),
            "send helper must not change delivery state"
        );
        Ok(TerminalState::default())
    }
}

/// Scenario: A blocked send receives invalid feedback, a matching permanent NACK, and a duplicate ACK.
/// Guarantees: Only the first matching feedback is deferred, its permanent flag survives, and every
/// discarded message counts exactly once without prematurely marking the page ACKed or NACKed.
#[test]
fn blocked_send_counts_stale_feedback_and_preserves_permanent_nack() {
    let admission = Rc::new(poll_admission());
    let runtime = TestRuntime::<OtapPdata>::new();
    let mut config = runtime.config().clone();
    config.output_pdata_channel.capacity = 1;
    let wrapper = ReceiverWrapper::local(
        DeferredFeedbackProbe {
            admission: Rc::clone(&admission),
        },
        test_node(config.name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:deferred_feedback_test",
        )),
        &config,
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            tokio::time::timeout(Duration::from_secs(3), async {
                while !admission.state.should_shed_ingress() {
                    tokio::task::yield_now().await;
                }
                let _ = ctx.recv().await.expect("queue filler");
                let _ = ctx.recv().await.expect("blocked page");
            })
            .await
            .expect("feedback processed before output is released");
        });
}

struct CheckpointFeedbackProbe {
    store: CheckpointStore,
    write: Arc<WriteControl>,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for CheckpointFeedbackProbe {
    async fn start(
        self: Box<Self>,
        _controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let worker = ScraperWorker::new().expect("worker");
        let pipeline = create_test_pipeline_context();
        let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
        let (sender, receiver) = Channel::new(6);
        sender
            .send(feedback_message(true, CallData::new()))
            .expect("write ACK");
        sender
            .send(feedback_message(false, CallData::new()))
            .expect("write NACK");
        let mut controls =
            local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
        let mut failures = 0;
        let deadline = Instant::now() + Duration::from_secs(3);
        let candidate = checkpoint(0, 1).cursor;
        let abandoned = Cell::new(false);
        let admission = poll_admission();
        let stopping = StopState::default();
        let (result, ()) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(
                commit_checkpoint(
                    &worker,
                    &self.store,
                    0,
                    &candidate,
                    3,
                    Duration::from_secs(60),
                    &mut failures,
                    "source",
                    1,
                    &effects,
                    &mut metrics,
                    &abandoned,
                    &mut controls,
                    &stopping,
                    &admission,
                ),
                async {
                    while self.write.completed.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                    // The worker publishes the write result before running this FIFO barrier.
                    worker
                        .run(|| ())
                        .expect("write barrier")
                        .await
                        .expect("write result published");
                    sender
                        .send(feedback_message(true, CallData::new()))
                        .expect("retry ACK");
                    sender
                        .send(feedback_message(false, CallData::new()))
                        .expect("retry NACK");
                    sender
                        .send(NodeControlMsg::Shutdown {
                            deadline,
                            reason: "finish retry test".to_owned(),
                        })
                        .expect("shutdown");
                }
            )
        })
        .await
        .expect("checkpoint feedback remains responsive");
        assert!(
            matches!(result?, CommitOutcome::Stopped(StopRequest::Shutdown(value)) if value == deadline)
        );
        let mut metrics = metrics.expect("metrics");
        assert_eq!(metrics.operational.stale_feedback.get(), 4);
        assert_eq!(feedback_count(&mut metrics, Outcome::Success), 0);
        assert_eq!(feedback_count(&mut metrics, Outcome::Failure), 0);
        assert_eq!(feedback_count(&mut metrics, Outcome::Refused), 0);
        assert_eq!(checkpoint_count(&mut metrics, Outcome::Failure), 1);
        assert_eq!(self.write.attempts.load(Ordering::SeqCst), 1);
        worker
            .stop(Instant::now() + Duration::from_secs(1))
            .await
            .expect("worker stopped");
        assert!(self.store.read().expect("checkpoint").is_none());
        Ok(TerminalState::default())
    }
}

/// Scenario: Duplicate ACK/permanent NACK controls arrive during a failed checkpoint write and retry.
/// Guarantees: All four discarded messages are counted, none advances delivery, and shutdown interrupts backoff.
#[test]
fn checkpoint_write_and_retry_count_discarded_feedback() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let mut store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "feedback",
        "source",
        "fingerprint".to_owned(),
    );
    let _lease = SourceLease::acquire(store.lease_key()).expect("lease");
    let write = Arc::new(WriteControl {
        delay: Duration::from_millis(100),
        attempts: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        ..Default::default()
    });
    store.write_control = Some(Arc::clone(&write));
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        CheckpointFeedbackProbe { store, write },
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:checkpoint_feedback_test",
        )),
        runtime.config(),
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation(|_| async {});
}

/// Scenario: A matching permanent NACK arrives on a fresh or resumed source.
/// Guarantees: Collection pauses without another page or checkpoint advancement,
/// and explicit stop joins workers before releasing the lease for an in-process restart.
#[test]
fn permanent_nack_preserves_checkpoint_and_releases_lease() {
    for saved in [false, true] {
        let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
        let config = CheckpointConfig {
            directory: directory.path().to_string_lossy().into_owned(),
            on_nack: OnNack::Rewind,
            on_permanent_nack: OnPermanentNack::Pause,
            nack_backoff: Duration::from_millis(1),
            max_consecutive_failures: 3,
        };
        let store = CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "nack",
            "source",
            "fingerprint".to_owned(),
        );
        let source = SourceBinding::acquire(store.clone()).expect("source binding");
        let previous = saved.then(|| {
            store
                .write(0, &checkpoint(0, 41).cursor)
                .expect("saved progress")
                .0
        });
        let joined = Rc::new(Cell::new(false));
        let receiver = DatabaseReceiver::new(
            FakeAdapter {
                shutdown_joined: Rc::clone(&joined),
                lease_key: store.lease_key().to_path_buf(),
            },
            fake_query(&config),
            source,
            config.nack_backoff,
            config.max_consecutive_failures,
            normal_admission(),
            None,
        );
        let runtime = TestRuntime::<OtapPdata>::new();
        let wrapper = ReceiverWrapper::local(
            receiver,
            test_node(runtime.config().name.clone()),
            Arc::new(NodeUserConfig::new_receiver_config(
                "urn:otel:receiver:permanent_nack_test",
            )),
            runtime.config(),
        );
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation_concurrent(move |mut ctx| async move {
                let pdata = ctx.recv().await.expect("first page");
                let (_, nack) =
                    next_nack(NackMsg::new_permanent("private-rejection-detail", pdata))
                        .expect("NACK subscription");
                ctx.send_control_msg(NodeControlMsg::Nack(nack))
                    .await
                    .expect("permanent NACK");
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), ctx.recv())
                        .await
                        .is_err(),
                    "paused receiver stays alive without sending another page"
                );
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "stop paused source".to_owned(),
                })
                .await
                .expect("shutdown");
                assert!(
                    tokio::time::timeout(Duration::from_secs(5), ctx.recv())
                        .await
                        .expect("receiver stops")
                        .is_err(),
                    "permanent NACK must not produce a replay"
                );
            });
        assert!(joined.get());
        assert_eq!(store.read().expect("checkpoint"), previous);
        drop(SourceLease::acquire(store.lease_key()).expect("source can restart"));
    }
}

/// Scenario: A pending page receives malformed, wrong-generation, and wrong-batch feedback,
/// followed by a retryable NACK, an ACK, and a permanent rejection of the next page.
/// Guarantees: Stale permanent NACKs cannot stop collection, rejected feedback counts exactly once,
/// retryable NACKs replay retained bytes without another collection, only the ACKed page is
/// checkpointed, and collection success is recorded before feedback without NACKs counting as failures.
#[test]
fn stale_feedback_is_counted_and_retryable_nack_still_replays() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let config = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(1),
        max_consecutive_failures: 3,
    };
    let store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "feedback",
        "source",
        "fingerprint".to_owned(),
    );
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let joined = Rc::new(Cell::new(false));
    let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
    let receiver = DatabaseReceiver::new(
        FakeAdapter {
            shutdown_joined: Rc::clone(&joined),
            lease_key: store.lease_key().to_path_buf(),
        },
        fake_query(&config),
        source,
        config.nack_backoff,
        config.max_consecutive_failures,
        normal_admission(),
        Some(DatabaseReceiverMetrics::register(&pipeline)),
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:feedback_test",
        )),
        runtime.config(),
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(|mut ctx| async move {
            let pdata = ctx.recv().await.expect("first page");
            assert_page_id(&pdata, 1);
            let (_, ack) = next_ack(AckMsg::new(pdata.clone())).expect("ACK subscription");
            let (_, nack) = next_nack(NackMsg::new_permanent("stale", pdata.clone()))
                .expect("NACK subscription");
            let original = nack.unwind.route.calldata.clone();
            for calldata in [
                CallData::new(),
                [original[0]].into_iter().collect(),
                [original[0], Context8u8::from(u64::from(original[1]) + 1)]
                    .into_iter()
                    .collect(),
                [Context8u8::from(u64::from(original[0]) + 1), original[1]]
                    .into_iter()
                    .collect(),
            ] {
                let mut stale_ack = ack.clone();
                stale_ack.unwind.route.calldata = calldata.clone();
                ctx.send_control_msg(NodeControlMsg::Ack(stale_ack))
                    .await
                    .expect("stale ACK");
                let mut stale_nack = nack.clone();
                stale_nack.unwind.route.calldata = calldata;
                ctx.send_control_msg(NodeControlMsg::Nack(stale_nack))
                    .await
                    .expect("stale permanent NACK");
            }
            let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
            ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            })
            .await
            .expect("metrics barrier");
            let mut snapshots = Vec::new();
            while let Ok(snapshot) = reports.recv_async().await {
                snapshots.push(snapshot);
            }
            let snapshot = snapshots
                .iter()
                .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                .expect("operational snapshot");
            assert_eq!(snapshot_counter(snapshot, "stale.feedback"), 8);
            assert_eq!(snapshot_counter(snapshot, "replays"), 0);
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "success"
                ),
                1
            );
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "failure"
                ),
                0
            );
            assert!(
                !snapshots
                    .iter()
                    .any(|snapshot| snapshot.descriptor().name == "receiver.database.feedback")
            );
            let (_, retry) = next_nack(NackMsg::new("temporary", pdata)).expect("retryable NACK");
            ctx.send_control_msg(NodeControlMsg::Nack(retry))
                .await
                .expect("retry");
            let replay = ctx.recv().await.expect("replayed page");
            assert_page_id(&replay, 1);
            let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
            ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            })
            .await
            .expect("replay metrics");
            let mut snapshots = Vec::new();
            while let Ok(snapshot) = reports.recv_async().await {
                snapshots.push(snapshot);
            }
            let snapshot = snapshots
                .iter()
                .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                .expect("operational snapshot");
            assert_eq!(snapshot_counter(snapshot, "replays"), 1);
            assert_eq!(snapshot_counter(snapshot, "stale.feedback"), 0);
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.database.feedback",
                    "responses",
                    "outcome",
                    "failure"
                ),
                1
            );
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "success"
                ),
                0,
                "retained replay does not collect from the database again"
            );
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "failure"
                ),
                0
            );
            let (_, ack) = next_ack(AckMsg::new(replay)).expect("ACK replay");
            ctx.send_control_msg(NodeControlMsg::Ack(ack))
                .await
                .expect("ACK");
            let next = ctx.recv().await.expect("next committed page");
            assert_page_id(&next, 2);
            let (_, nack) =
                next_nack(NackMsg::new_permanent("terminal", next)).expect("permanent NACK");
            ctx.send_control_msg(NodeControlMsg::Nack(nack))
                .await
                .expect("pause");
            assert!(
                tokio::time::timeout(Duration::from_millis(30), ctx.recv())
                    .await
                    .is_err(),
                "permanent rejection pauses rather than failing the receiver"
            );
            ctx.send_control_msg(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "stop paused source".to_owned(),
            })
            .await
            .expect("stop");
            assert!(
                ctx.recv().await.is_err(),
                "no page after terminal rejection"
            );
        });
    let committed = store.read().expect("checkpoint").expect("ACKed first page");
    assert_eq!(committed.revision, 1);
    assert_eq!(
        committed
            .cursor
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        1
    );
    assert!(joined.get());
    drop(SourceLease::acquire(store.lease_key()).expect("lease released"));
}

struct ClosedControlCleanupProbe {
    receiver: DatabaseReceiver<FakeAdapter>,
    write: Arc<WriteControl>,
}

#[derive(Clone, Copy, Debug)]
enum CleanupWaitCase {
    Ack,
    Send,
    Operation,
    Checkpoint,
    CheckpointRetry,
}

struct CleanupBudgetAdapter {
    inner: FakeAdapter,
    case: CleanupWaitCase,
    executing: Rc<Cell<bool>>,
    cleanup_started: Rc<Cell<Option<Instant>>>,
    cleanup_gate: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

#[async_trait(?Send)]
impl DriverAdapter for CleanupBudgetAdapter {
    type Error = TestCancellationError;
    type Cancellation = TestCancellation;

    fn system(&self) -> DatabaseSystem {
        self.inner.system()
    }

    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error> {
        self.inner.begin_operation()
    }

    fn is_retryable(error: &Self::Error) -> bool {
        FakeAdapter::is_retryable(error)
    }

    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<(), Self::Error> {
        self.inner.reconnect(query).await
    }

    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        self.inner.validate_query(query).await
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        self.executing.set(true);
        if matches!(self.case, CleanupWaitCase::Operation) {
            // Simulate an operation whose dropped wait is confirmed stopped by shutdown.
            std::future::pending::<()>().await;
        }
        self.inner.execute(query, cursor, on_failure).await
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.cleanup_started.set(Some(Instant::now()));
        if let Some((started, release)) = self.cleanup_gate.take() {
            self.inner.shutdown().await?;
            started.send(()).expect("cleanup observer");
            release.await.expect("release cleanup");
            return Ok(());
        }
        // Healthy cleanup must have time to await, not merely succeed on its first poll.
        tokio::time::sleep(Duration::from_millis(40)).await;
        self.inner.shutdown().await
    }
}

struct CleanupBudgetProbe {
    receiver: DatabaseReceiver<CleanupBudgetAdapter>,
    case: CleanupWaitCase,
    deadline: Rc<Cell<Option<Instant>>>,
    finished: Rc<Cell<bool>>,
    reported: Rc<RefCell<Vec<MetricSetSnapshot>>>,
}

struct OrderedDrainProbe {
    receiver: DatabaseReceiver<CleanupBudgetAdapter>,
    feedback_before_drain: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrainFeedback {
    Ack,
    RetryableNack,
    PermanentNack,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for OrderedDrainProbe {
    async fn start(
        self: Box<Self>,
        mut controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let Self {
            receiver,
            feedback_before_drain,
        } = *self;
        let (sender, channel) = Channel::new(3);
        let (finished, completion) = oneshot::channel();
        let replacement = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(channel)));
        let (result, ()) = tokio::join!(
            async {
                let result = local::Receiver::start(Box::new(receiver), replacement, effects).await;
                finished.send(()).expect("completion observer");
                result
            },
            async {
                let drain = loop {
                    let control = controls.recv().await.expect("drain");
                    if matches!(control, NodeControlMsg::DrainIngress { .. }) {
                        break control;
                    }
                    sender.send_async(control).await.expect("forward control");
                };
                let feedback = if feedback_before_drain.is_some() {
                    Some(loop {
                        let control = controls.recv().await.expect("feedback");
                        if matches!(control, NodeControlMsg::Ack(_) | NodeControlMsg::Nack(_)) {
                            break control;
                        }
                        sender.send_async(control).await.expect("forward control");
                    })
                } else {
                    None
                };
                // Preserve both sides of the feedback/drain race explicitly,
                // without relying on scheduling of the external control sender.
                if feedback_before_drain == Some(true) {
                    sender
                        .send_async(feedback.expect("feedback"))
                        .await
                        .expect("queue feedback");
                    sender.send_async(drain).await.expect("queue drain");
                } else {
                    sender.send_async(drain).await.expect("queue drain");
                    if let Some(feedback) = feedback {
                        // Cleanup may already have closed the control receiver.
                        // Either way, late feedback cannot commit or replay.
                        if let Err(error) = sender.send_async(feedback).await {
                            assert!(matches!(error, SendError::Closed(_)));
                        }
                    }
                }
                // Keep controls open until the receiver finishes, as the real
                // engine does; channel closure must not decide the outcome.
                completion.await.expect("receiver completed");
                drop(sender);
            }
        );
        result
    }
}

/// Scenario: Drain races no feedback, an ACK, or either NACK kind on a fresh or resumed source.
/// Guarantees: Cleanup begins without waiting for late feedback, only a pre-drain ACK commits,
/// no new page is emitted, and joined cleanup releases the lease without a process restart.
#[test]
fn pending_page_drain_preserves_progress_across_feedback_races() {
    use DrainFeedback::{Ack, PermanentNack, RetryableNack};

    for saved in [false, true] {
        for (feedback_before_drain, feedback_kind) in [
            (None, Ack),
            (Some(false), Ack),
            (Some(true), Ack),
            (Some(false), RetryableNack),
            (Some(true), RetryableNack),
            (Some(false), PermanentNack),
            (Some(true), PermanentNack),
        ] {
            let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
            let config = CheckpointConfig {
                directory: directory.path().to_string_lossy().into_owned(),
                on_nack: OnNack::Rewind,
                on_permanent_nack: OnPermanentNack::Pause,
                nack_backoff: Duration::from_secs(60),
                max_consecutive_failures: 3,
            };
            let store = CheckpointStore::new(
                directory.path(),
                "group",
                "pipeline",
                "pending-drain",
                "source",
                "fingerprint".into(),
            );
            let previous = saved.then(|| store.write(0, &checkpoint(0, 41).cursor).unwrap().0);
            let source = SourceBinding::acquire(store.clone()).expect("source binding");
            let joined = Rc::new(Cell::new(false));
            let (started, cleanup_started) = oneshot::channel();
            let (release_cleanup, release) = oneshot::channel();
            let receiver = DatabaseReceiver::new(
                CleanupBudgetAdapter {
                    inner: FakeAdapter {
                        shutdown_joined: Rc::clone(&joined),
                        lease_key: store.lease_key().to_path_buf(),
                    },
                    case: CleanupWaitCase::Ack,
                    executing: Rc::new(Cell::new(false)),
                    cleanup_started: Rc::new(Cell::new(None)),
                    cleanup_gate: Some((started, release)),
                },
                fake_query(&config),
                source,
                config.nack_backoff,
                config.max_consecutive_failures,
                normal_admission(),
                None,
            );
            let runtime = TestRuntime::<OtapPdata>::new();
            let wrapper = ReceiverWrapper::local(
                OrderedDrainProbe {
                    receiver,
                    feedback_before_drain,
                },
                test_node(runtime.config().name.clone()),
                Arc::new(NodeUserConfig::new_receiver_config(
                    "urn:otel:receiver:pending_drain",
                )),
                runtime.config(),
            );
            runtime
                .set_receiver(wrapper)
                .run_test(|_| async {})
                .run_validation_concurrent(move |mut ctx| async move {
                    tokio::time::timeout(Duration::from_secs(10), async {
                        let pdata = ctx.recv().await.expect("pending page");
                        ctx.send_control_msg(NodeControlMsg::DrainIngress {
                            deadline: Instant::now() + Duration::from_secs(60),
                            reason: "stop without downstream flush".into(),
                        })
                        .await
                        .expect("drain");
                        if feedback_before_drain.is_some() {
                            let feedback = match feedback_kind {
                                Ack => NodeControlMsg::Ack(next_ack(AckMsg::new(pdata)).unwrap().1),
                                RetryableNack => NodeControlMsg::Nack(
                                    next_nack(NackMsg::new("retry", pdata)).unwrap().1,
                                ),
                                PermanentNack => NodeControlMsg::Nack(
                                    next_nack(NackMsg::new_permanent("reject", pdata))
                                        .unwrap()
                                        .1,
                                ),
                            };
                            ctx.send_control_msg(feedback).await.expect("feedback");
                        }
                        cleanup_started
                            .await
                            .expect("cleanup starts without awaiting feedback");
                        release_cleanup.send(()).expect("finish cleanup");
                        assert!(ctx.recv().await.is_err(), "drain emits no further page");
                    })
                    .await
                    .expect("drain and cleanup complete");
                });
            let expected = if feedback_before_drain == Some(true) && feedback_kind == Ack {
                Some(CheckpointState {
                    revision: previous.as_ref().map_or(1, |state| state.revision + 1),
                    cursor: checkpoint(0, if saved { 42 } else { 1 }).cursor,
                })
            } else {
                previous
            };
            assert_eq!(store.read().expect("checkpoint"), expected);
            assert!(joined.get(), "adapter cleanup confirmed while lease held");
            drop(SourceLease::acquire(store.lease_key()).expect("lease released after cleanup"));
        }
    }
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for CleanupBudgetProbe {
    async fn start(
        self: Box<Self>,
        controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let Self {
            receiver,
            case,
            deadline,
            finished,
            reported,
        } = *self;
        if matches!(case, CleanupWaitCase::Send) {
            // Fill the capacity-one output before starting the real controller.
            effects
                .send_message(OtapPdata::new_todo_context(
                    OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into(),
                ))
                .await?;
        }
        let terminal = tokio::time::timeout(
            Duration::from_secs(4),
            local::Receiver::start(Box::new(receiver), controls, effects),
        )
        .await
        .expect("receiver stop remains bounded")?;
        let deadline = deadline.get().expect("stop sent");
        assert_eq!(
            terminal.deadline(),
            deadline,
            "{case:?}: preserve final deadline"
        );
        assert!(
            Instant::now() < deadline,
            "{case:?}: cleanup finishes before deadline"
        );
        let reported = reported.borrow();
        let collection_count = |outcome| {
            [reported.as_slice(), terminal.metrics()]
                .into_iter()
                .map(|snapshots| {
                    attributed_counter(snapshots, "receiver.pulled", "attempts", "outcome", outcome)
                })
                .sum::<u64>()
        };
        assert_eq!(
            collection_count("success"),
            u64::from(!matches!(case, CleanupWaitCase::Operation)),
            "{case:?}: completed collection stays successful during delivery and checkpoint waits"
        );
        assert_eq!(
            collection_count("failure"),
            u64::from(matches!(case, CleanupWaitCase::Operation)),
            "{case:?}: cancellation is captured before terminal snapshots"
        );
        finished.set(true);
        Ok(terminal)
    }
}

/// Scenario: A pending ACK stops immediately, while full-output, operation, checkpoint-write,
/// or retry waits exhaust their stop allowance.
/// Guarantees: Healthy adapter and scraper cleanup finish within the original deadline, retain ownership during cleanup,
/// checkpoint only acknowledged progress, retain collection outcomes across scrapes and terminal metrics,
/// and allow reacquisition without a process restart.
#[test]
fn stop_wait_timeouts_reserve_cleanup_and_release_lease() {
    for (case, shutdown) in [
        (CleanupWaitCase::Ack, false),
        (CleanupWaitCase::Send, false),
        (CleanupWaitCase::Operation, false),
        (CleanupWaitCase::Checkpoint, false),
        (CleanupWaitCase::CheckpointRetry, false),
        (CleanupWaitCase::Operation, true),
        (CleanupWaitCase::Checkpoint, true),
    ] {
        let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
        let config = CheckpointConfig {
            directory: directory.path().to_string_lossy().into_owned(),
            on_nack: OnNack::Rewind,
            on_permanent_nack: OnPermanentNack::Pause,
            nack_backoff: Duration::from_secs(60),
            max_consecutive_failures: 3,
        };
        let mut store = CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "cleanup-budget",
            "source",
            "fingerprint".to_owned(),
        );
        let (previous, _) = store
            .write(0, &checkpoint(0, 41).cursor)
            .expect("previous progress");
        // Existing fault injection runs on the real scraper worker and does not install a checkpoint.
        let write = Arc::new(WriteControl {
            delay: if matches!(case, CleanupWaitCase::Checkpoint) {
                Duration::from_millis(700)
            } else {
                Duration::ZERO
            },
            attempts: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            ..Default::default()
        });
        if matches!(
            case,
            CleanupWaitCase::Checkpoint | CleanupWaitCase::CheckpointRetry
        ) {
            store.write_control = Some(Arc::clone(&write));
        }
        let source = SourceBinding::acquire(store.clone()).expect("source binding");
        let generation = source.lease.generation();
        let executing = Rc::new(Cell::new(false));
        let cleanup_started = Rc::new(Cell::new(None));
        let joined = Rc::new(Cell::new(false));
        let deadline = Rc::new(Cell::new(None));
        let finished = Rc::new(Cell::new(false));
        let reported = Rc::new(RefCell::new(Vec::new()));
        let (pipeline, _registry) =
            test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
        let metrics = DatabaseReceiverMetrics::register(&pipeline);
        let receiver = DatabaseReceiver::new(
            CleanupBudgetAdapter {
                inner: FakeAdapter {
                    shutdown_joined: Rc::clone(&joined),
                    lease_key: store.lease_key().to_path_buf(),
                },
                case,
                executing: Rc::clone(&executing),
                cleanup_started: Rc::clone(&cleanup_started),
                cleanup_gate: None,
            },
            fake_query(&config),
            source,
            config.nack_backoff,
            config.max_consecutive_failures,
            normal_admission(),
            Some(metrics),
        );
        let runtime = TestRuntime::<OtapPdata>::new();
        let mut runtime_config = runtime.config().clone();
        runtime_config.output_pdata_channel.capacity = 1;
        let wrapper = ReceiverWrapper::local(
            CleanupBudgetProbe {
                receiver,
                case,
                deadline: Rc::clone(&deadline),
                finished: Rc::clone(&finished),
                reported: Rc::clone(&reported),
            },
            test_node(runtime_config.name.clone()),
            Arc::new(NodeUserConfig::new_receiver_config(
                "urn:otel:receiver:cleanup_budget",
            )),
            &runtime_config,
        );
        let observed_cleanup = Rc::clone(&cleanup_started);
        let completion = Arc::clone(&write);
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation_concurrent(move |mut ctx| async move {
                tokio::time::timeout(Duration::from_secs(4), async {
                    match case {
                        CleanupWaitCase::Ack
                        | CleanupWaitCase::Checkpoint
                        | CleanupWaitCase::CheckpointRetry => {
                            let pdata = ctx.recv().await.expect("pending page");
                            if !matches!(case, CleanupWaitCase::Ack) {
                                let (_, ack) =
                                    next_ack(AckMsg::new(pdata)).expect("ACK subscription");
                                ctx.send_control_msg(NodeControlMsg::Ack(ack))
                                    .await
                                    .expect("ACK");
                                while if matches!(case, CleanupWaitCase::Checkpoint) {
                                    write.attempts.load(Ordering::SeqCst) == 0
                                } else {
                                    write.completed.load(Ordering::SeqCst) == 0
                                } {
                                    tokio::task::yield_now().await;
                                }
                            }
                        }
                        CleanupWaitCase::Operation => {
                            while !executing.get() {
                                tokio::task::yield_now().await;
                            }
                        }
                        CleanupWaitCase::Send => {
                            // Only the blocked send defers matching feedback; earlier operation
                            // waits count it as stale. Use NACK: an observed ACK now authorizes
                            // checkpointing before drain instead of exhausting the send allowance.
                            loop {
                                let calldata =
                                    [Context8u8::from(1_u64), Context8u8::from(generation)]
                                        .into_iter()
                                        .collect();
                                ctx.send_control_msg(feedback_message(false, calldata))
                                    .await
                                    .expect("probe feedback");
                                // A malformed control forces a snapshot even when matching feedback
                                // was deferred and made no counters dirty.
                                ctx.send_control_msg(feedback_message(true, CallData::new()))
                                    .await
                                    .expect("stale feedback");
                                let (reports, reporter) =
                                    MetricsReporter::create_new_and_receiver(16);
                                ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                                    metrics_reporter: reporter,
                                })
                                .await
                                .expect("collect telemetry");
                                let mut snapshots = Vec::new();
                                while let Ok(snapshot) = reports.recv_async().await {
                                    snapshots.push(snapshot);
                                }
                                let snapshot = snapshots
                                    .iter()
                                    .find(|snapshot| {
                                        snapshot.descriptor().name == "receiver.database"
                                    })
                                    .expect("operational snapshot");
                                let observed = snapshot_counter(snapshot, "stale.feedback");
                                reported.borrow_mut().extend(snapshots);
                                if observed == 1 {
                                    break;
                                }
                                assert_eq!(observed, 2, "operation discarded both controls");
                            }
                        }
                    }
                    let started = Instant::now();
                    let stop_deadline = started + Duration::from_secs(1);
                    deadline.set(Some(stop_deadline));
                    let reason = "reserve healthy cleanup".to_owned();
                    let message = if shutdown {
                        NodeControlMsg::Shutdown {
                            deadline: stop_deadline,
                            reason,
                        }
                    } else {
                        NodeControlMsg::DrainIngress {
                            deadline: stop_deadline,
                            reason,
                        }
                    };
                    ctx.send_control_msg(message).await.expect("stop");
                    while !finished.get() {
                        tokio::task::yield_now().await;
                    }
                    let cleanup = observed_cleanup.get().expect("cleanup attempted");
                    if !matches!(case, CleanupWaitCase::Ack) {
                        assert!(
                            cleanup >= started + Duration::from_millis(450),
                            "{case:?}: wait allowance exhausted"
                        );
                    }
                    assert!(
                        cleanup < stop_deadline,
                        "{case:?}: cleanup gets reserved time"
                    );
                    if matches!(case, CleanupWaitCase::Send) {
                        let _ = ctx.recv().await.expect("only the queue filler was sent");
                    }
                    assert!(ctx.recv().await.is_err(), "{case:?}: no further pages");
                })
                .await
                .expect("stop and validation complete");
            });
        assert!(
            joined.get(),
            "{case:?}: cleanup confirmed with lease still held"
        );
        assert_eq!(store.read().expect("checkpoint"), Some(previous));
        if matches!(
            case,
            CleanupWaitCase::Checkpoint | CleanupWaitCase::CheckpointRetry
        ) {
            assert_eq!(completion.completed.load(Ordering::SeqCst), 1);
        }
        drop(
            SourceLease::acquire(store.lease_key()).expect("healthy source can restart in-process"),
        );
    }
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for ClosedControlCleanupProbe {
    async fn start(
        self: Box<Self>,
        mut controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let Self { receiver, write } = *self;
        let (sender, channel) = Channel::new(1);
        let replacement = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(channel)));
        let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                local::Receiver::start(Box::new(receiver), replacement, effects),
                async {
                    let ack = controls.recv().await.expect("matching ACK");
                    assert!(matches!(&ack, NodeControlMsg::Ack(_)));
                    sender.send(ack).expect("forward ACK");
                    while write.attempts.load(Ordering::SeqCst) == 0 {
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(write.completed.load(Ordering::SeqCst), 0);
                    // Close while the write is unjoined, setting provisional abandonment.
                    drop(sender);
                }
            )
        })
        .await
        .expect("channel closure and worker cleanup complete");
        assert!(
            matches!(result, Err(Error::ChannelRecvError(_))),
            "successful cleanup must preserve the original channel error"
        );
        assert_eq!(write.completed.load(Ordering::SeqCst), 1);
        Ok(TerminalState::default())
    }
}

/// Scenario: The control channel closes during a checkpoint write, then both workers finish cleanup successfully.
/// Guarantees: The original channel error is preserved, failed progress is not committed, and the same lease can be reacquired without restarting.
#[test]
fn closed_control_channel_releases_lease_after_confirmed_cleanup() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let config = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(10),
        max_consecutive_failures: 3,
    };
    let mut store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "closed-control",
        "source",
        "fingerprint".to_owned(),
    );
    let (previous, _) = store
        .write(0, &checkpoint(0, 41).cursor)
        .expect("previous acknowledged progress");
    // Coordinates the receiver core with a delayed, failing filesystem worker.
    let write = Arc::new(WriteControl {
        delay: Duration::from_millis(300),
        attempts: AtomicUsize::new(0),
        completed: AtomicUsize::new(0),
        ..Default::default()
    });
    store.write_control = Some(Arc::clone(&write));
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let shutdown_joined = Rc::new(Cell::new(false));
    let receiver = DatabaseReceiver::new(
        FakeAdapter {
            shutdown_joined: Rc::clone(&shutdown_joined),
            lease_key: store.lease_key().to_path_buf(),
        },
        fake_query(&config),
        source,
        config.nack_backoff,
        config.max_consecutive_failures,
        normal_admission(),
        None,
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        ClosedControlCleanupProbe { receiver, write },
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:closed_control_probe",
        )),
        runtime.config(),
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(|mut ctx| async move {
            let pdata = ctx.recv().await.expect("next page");
            let (_, ack) = next_ack(AckMsg::new(pdata)).expect("ACK subscription");
            ctx.send_control_msg(NodeControlMsg::Ack(ack))
                .await
                .expect("ACK");
            assert!(
                tokio::time::timeout(Duration::from_secs(3), ctx.recv())
                    .await
                    .expect("receiver exits after cleanup")
                    .is_err(),
                "no additional page after channel closure"
            );
        });
    assert!(shutdown_joined.get(), "adapter cleanup was confirmed");
    assert_eq!(store.read().expect("checkpoint read"), Some(previous));
    drop(SourceLease::acquire(store.lease_key()).expect("same source can restart in-process"));
}

#[async_trait(?Send)]
impl<A: DriverAdapter + 'static> local::Receiver<OtapPdata> for StartupFailureProbe<A> {
    async fn start(
        self: Box<Self>,
        controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            local::Receiver::start(Box::new(self.0), controls, effects),
        )
        .await
        .expect("configuration failure must terminate the receiver");
        assert!(matches!(
            result,
            Err(Error::ReceiverError {
                kind: ReceiverErrorKind::Configuration,
                ..
            })
        ));
        Ok(TerminalState::default())
    }
}

/// Scenario: Startup checkpoint reading rejects a stored configuration fingerprint before any query runs.
/// Guarantees: The original read error survives cleanup, adapter shutdown still runs, and both cleanup paths permit lease release.
#[test]
fn checkpoint_read_failure_still_cleans_up_adapter_and_worker() {
    let directory = tempfile::tempdir_in(".").expect("startup checkpoint directory");
    let config = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(10),
        max_consecutive_failures: 3,
    };
    let make_store = |fingerprint: &str| {
        CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "startup",
            "source",
            fingerprint.to_owned(),
        )
    };
    _ = make_store("old")
        .write(0, &checkpoint(0, 1).cursor)
        .expect("prior configuration checkpoint");
    let store = make_store("new");
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let shutdown_joined = Rc::new(Cell::new(false));
    let receiver = StartupFailureProbe(DatabaseReceiver::new(
        FakeAdapter {
            shutdown_joined: Rc::clone(&shutdown_joined),
            lease_key: store.lease_key().to_path_buf(),
        },
        fake_query(&config),
        source,
        config.nack_backoff,
        config.max_consecutive_failures,
        normal_admission(),
        None,
    ));
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:startup_probe",
        )),
        runtime.config(),
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation(|_| async {});
    assert!(
        shutdown_joined.get(),
        "read failure must still attempt adapter cleanup"
    );
    drop(SourceLease::acquire(store.lease_key()).expect("startup cleanup releases lease"));
}

struct EmptyMetadataAdapter {
    inner: FakeAdapter,
    columns: Vec<ColumnMetadata>,
    executions: Rc<Cell<usize>>,
}

#[async_trait(?Send)]
impl DriverAdapter for EmptyMetadataAdapter {
    type Error = TestCancellationError;
    type Cancellation = TestCancellation;

    fn system(&self) -> DatabaseSystem {
        self.inner.system()
    }

    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error> {
        self.inner.begin_operation()
    }

    fn is_retryable(error: &Self::Error) -> bool {
        FakeAdapter::is_retryable(error)
    }

    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<(), Self::Error> {
        self.inner.reconnect(query).await
    }

    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        self.inner.validate_query(query).await
    }

    async fn execute(
        &mut self,
        _query: &CompiledQuery,
        _committed: &Cursor,
        _on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        self.executions.set(self.executions.get() + 1);
        Ok(QueryPage {
            completion: crate::database::QueryCompletion::Complete,
            columns: self.columns.clone(),
            rows: vec![],
        })
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.inner.shutdown().await
    }
}

/// Scenario: Execution metadata fails before periodic collection, with an available or closed reporter.
/// Guarantees: Fatal failure exports one failed attempt and duration when possible; reporting failure
/// preserves the configuration error, joined cleanup, unchanged checkpoint, and released lease.
#[test]
fn fatal_collection_failure_hands_off_terminal_metrics() {
    for closed in [false, true] {
        let directory = tempfile::tempdir_in(".").expect("fatal metrics directory");
        let config = CheckpointConfig {
            directory: directory.path().to_string_lossy().into_owned(),
            on_nack: OnNack::Rewind,
            on_permanent_nack: OnPermanentNack::Pause,
            nack_backoff: Duration::from_millis(10),
            max_consecutive_failures: 3,
        };
        let store = CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "fatal-metrics",
            "source",
            "fingerprint".to_owned(),
        );
        let source = SourceBinding::acquire(store.clone()).expect("source binding");
        let shutdown_joined = Rc::new(Cell::new(false));
        let executions = Rc::new(Cell::new(0));
        let (pipeline, _registry) = test_pipeline_ctx_with_interests(
            Interests::NODE_OUTPUT_METRICS | Interests::NODE_LOCAL_DURATION,
        );
        let mut columns = fake_columns();
        columns.retain(|column| column.name != "EVENT_TS");
        let receiver = StartupFailureProbe(DatabaseReceiver::new(
            EmptyMetadataAdapter {
                inner: FakeAdapter {
                    shutdown_joined: Rc::clone(&shutdown_joined),
                    lease_key: store.lease_key().to_path_buf(),
                },
                columns,
                executions: Rc::clone(&executions),
            },
            fake_query(&config),
            source,
            config.nack_backoff,
            config.max_consecutive_failures,
            normal_admission(),
            Some(DatabaseReceiverMetrics::register(&pipeline)),
        ));
        let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
        let reports = (!closed).then_some(reports);
        let runtime = TestRuntime::<OtapPdata>::new().with_metrics_reporter(reporter);
        let wrapper = ReceiverWrapper::local(
            receiver,
            test_node(runtime.config().name.clone()),
            Arc::new(NodeUserConfig::new_receiver_config(
                "urn:otel:receiver:fatal_metrics_probe",
            )),
            runtime.config(),
        );
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation(|mut ctx| async move {
                assert!(ctx.recv().await.is_err(), "fatal page must not emit data");
            });
        assert_eq!(executions.get(), 1);
        assert!(
            shutdown_joined.get(),
            "fatal exit must join adapter cleanup"
        );
        assert!(store.read().expect("checkpoint readable").is_none());
        drop(SourceLease::acquire(store.lease_key()).expect("fatal cleanup releases lease"));
        if let Some(reports) = reports {
            let snapshots = reports.try_iter().collect::<Vec<_>>();
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "failure"
                ),
                1
            );
            assert_eq!(
                attributed_counter(
                    &snapshots,
                    "receiver.pulled",
                    "attempts",
                    "outcome",
                    "success"
                ),
                0
            );
            let durations = snapshots
                .iter()
                .filter(|snapshot| snapshot.descriptor().name == "receiver.processing")
                .map(|snapshot| {
                    let MetricValue::Distribution(value) = &snapshot.get_metrics()[0] else {
                        panic!("duration distribution");
                    };
                    value.summary().0
                })
                .sum::<u64>();
            assert_eq!(durations, 1, "fatal attempt duration must be exported once");
        }
    }
}

/// Scenario: Valid startup metadata changes to invalid execution metadata on a zero-row page.
/// Guarantees: Missing, ambiguous, or unsupported columns fail as Configuration without data or progress, and cleanup releases the lease.
#[test]
fn invalid_empty_execution_metadata_fails_and_releases_lease() {
    for case in [
        "missing_timestamp",
        "missing_validation",
        "duplicate",
        "number",
    ] {
        let mut columns = fake_columns();
        match case {
            "missing_timestamp" => columns.retain(|column| column.name != "EVENT_TS"),
            "missing_validation" => columns.retain(|column| column.name != "EVENT_ID"),
            "duplicate" => {
                let mut duplicate = columns[1].clone();
                duplicate.name = "event_ts".to_owned();
                columns.push(duplicate);
            }
            "number" => columns[1].source_type = "NUMBER".to_owned(),
            _ => unreachable!(),
        }
        let directory = tempfile::tempdir_in(".").expect("empty metadata directory");
        let config = CheckpointConfig {
            directory: directory.path().to_string_lossy().into_owned(),
            on_nack: OnNack::Rewind,
            on_permanent_nack: OnPermanentNack::Pause,
            nack_backoff: Duration::from_millis(10),
            max_consecutive_failures: 3,
        };
        let store = CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "empty",
            case,
            "fingerprint".to_owned(),
        );
        let source = SourceBinding::acquire(store.clone()).expect("source binding");
        let shutdown_joined = Rc::new(Cell::new(false));
        let executions = Rc::new(Cell::new(0));
        let receiver = StartupFailureProbe(DatabaseReceiver::new(
            EmptyMetadataAdapter {
                inner: FakeAdapter {
                    shutdown_joined: Rc::clone(&shutdown_joined),
                    lease_key: store.lease_key().to_path_buf(),
                },
                columns,
                executions: Rc::clone(&executions),
            },
            fake_query(&config),
            source,
            config.nack_backoff,
            config.max_consecutive_failures,
            normal_admission(),
            None,
        ));
        let runtime = TestRuntime::<OtapPdata>::new();
        let wrapper = ReceiverWrapper::local(
            receiver,
            test_node(runtime.config().name.clone()),
            Arc::new(NodeUserConfig::new_receiver_config(
                "urn:otel:receiver:empty_metadata_probe",
            )),
            runtime.config(),
        );
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation(|mut ctx| async move {
                assert!(
                    tokio::time::timeout(Duration::from_secs(1), ctx.recv())
                        .await
                        .expect("receiver output closes after failure")
                        .is_err(),
                    "invalid empty page emitted data"
                );
            });
        assert_eq!(
            executions.get(),
            1,
            "{case}: startup succeeds before execution fails"
        );
        assert!(
            store.read().expect("checkpoint readable").is_none(),
            "{case}"
        );
        assert!(shutdown_joined.get(), "{case}: adapter cleanup must join");
        drop(SourceLease::acquire(store.lease_key()).expect("cleanup releases real lease"));
    }
}

/// Scenario: A worker ignores cancellation past an already-expired stop deadline.
/// Guarantees: The controller returns promptly and marks ownership for process-lifetime quarantine.
#[tokio::test]
async fn stuck_worker_quarantines_ownership_at_deadline() {
    let mut control = control_channel(NodeControlMsg::Shutdown {
        deadline: Instant::now(),
        reason: "stuck worker".to_owned(),
    });
    let abandoned = Cell::new(false);
    let outcome = await_database_operation_or_stop(
        std::future::pending::<()>(),
        NonInterruptible,
        &mut control,
        &mut None,
        &abandoned,
        &poll_admission(),
        &StopState::default(),
    )
    .await
    .expect("bounded shutdown");
    assert!(matches!(outcome, OperationOutcome::Stopped(_)));
    assert!(abandoned.get());
}

/// Scenario: A real OS job never returns while shutdown and Tokio runtime drop run in a child process.
/// Guarantees: Both deadlines return without joining the job, and the real storage lease stays quarantined until process exit.
#[test]
fn scraper_worker_deadline_does_not_hold_runtime_or_release_lease() {
    const CHILD: &str = "OTEL_SCRAPER_WORKER_RUNTIME_CHILD";
    if let Some(directory) = std::env::var_os(CHILD) {
        let key = std::path::PathBuf::from(directory).join("blocked-source");
        let ownership = HeldOwnership {
            lease: Some(SourceLease::acquire(&key).expect("source lease")),
            abandoned: Cell::new(false),
            cleanup_joined: Cell::new(false),
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let worker = ScraperWorker::new().expect("scraper worker");
        // The subprocess watchdog bounds this deliberately nonreturning OS job.
        let (started, ready) = oneshot::channel();
        let operation = worker
            .run::<()>(move || {
                let _ = started.send(());
                loop {
                    std::thread::park();
                }
            })
            .expect("job accepted");
        let started_at = Instant::now();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(1), ready)
                .await
                .expect("worker started promptly")
                .expect("worker started");
            let deadline = Instant::now() + Duration::from_millis(20);
            let mut control = control_channel(NodeControlMsg::Shutdown {
                deadline,
                reason: "nonreturning filesystem operation".to_owned(),
            });
            let outcome = await_database_operation_or_stop(
                operation,
                NonInterruptible,
                &mut control,
                &mut None,
                &ownership.abandoned,
                &poll_admission(),
                &StopState::default(),
            )
            .await
            .expect("operation stop returns");
            assert!(matches!(outcome, OperationOutcome::Stopped(_)));
            assert!(ownership.abandoned.get());
            assert!(matches!(
                worker.stop(deadline).await,
                Err(ScraperWorkerError::Deadline)
            ));
        });
        drop(runtime);
        assert!(started_at.elapsed() < Duration::from_secs(2));
        drop(ownership);
        assert!(
            SourceLease::acquire(&key).is_err(),
            "a live job must keep the real lease"
        );
        return;
    }

    let directory = tempfile::tempdir_in(".").expect("subprocess lease directory");
    let mut child = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args([
            "--exact",
            "controller::tests::scraper_worker_deadline_does_not_hold_runtime_or_release_lease",
            "--nocapture",
        ])
        .env(
            CHILD,
            directory
                .path()
                .canonicalize()
                .expect("absolute lease directory"),
        )
        .spawn()
        .expect("runtime regression subprocess");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().expect("subprocess status") {
            assert!(status.success(), "runtime regression subprocess failed");
            break;
        }
        if Instant::now() >= deadline {
            child
                .kill()
                .expect("kill hung runtime regression subprocess");
            let _ = child.wait();
            panic!("Tokio runtime drop waited for the scraper OS job");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let key = directory.path().join("blocked-source");
    drop(SourceLease::acquire(&key).expect("process exit releases quarantine"));
}

/// Scenario: One dedicated worker job is blocked and a second job fills its only queue slot.
/// Guarantees: A third submission fails fast with Busy; accepted jobs and explicit worker exit complete after release.
#[tokio::test]
async fn scraper_worker_bounds_active_and_queued_jobs() {
    let worker = ScraperWorker::new().expect("scraper worker");
    // The gate synchronizes this local test with its one real blocking worker.
    let (release, gate) = sync_channel(1);
    let (started, ready) = oneshot::channel();
    let first = worker
        .run(move || {
            let _ = started.send(());
            gate.recv_timeout(Duration::from_secs(2))
                .expect("release active job");
            1
        })
        .expect("first job accepted");
    ready.await.expect("active job started");
    let second = worker.run(|| 2).expect("one queued job accepted");
    assert!(matches!(worker.run(|| 3), Err(ScraperWorkerError::Busy)));
    release.send(()).expect("release worker");
    assert_eq!(first.await.expect("first job completed"), 1);
    assert_eq!(second.await.expect("queued job completed"), 2);
    worker
        .stop(Instant::now() + Duration::from_secs(1))
        .await
        .expect("worker exit confirmed");
}

/// Scenario: A submitted job panics on the dedicated OS thread.
/// Guarantees: Both the job result and worker-exit acknowledgement fail instead of reporting successful cleanup.
#[tokio::test]
async fn scraper_worker_panic_is_not_successful_cleanup() {
    let worker = ScraperWorker::new().expect("scraper worker");
    let result = worker
        .run::<()>(|| panic!("injected scraper worker panic"))
        .expect("job accepted");
    assert!(result.await.is_err());
    assert!(matches!(
        worker.stop(Instant::now() + Duration::from_secs(1)).await,
        Err(ScraperWorkerError::Stopped)
    ));
}

/// Scenario: A worker's receiving endpoint has already disconnected before submission.
/// Guarantees: Submission fails explicitly with Stopped and cannot create hidden queued work.
#[test]
fn scraper_worker_disconnected_submission_fails() {
    let (jobs, requests) = sync_channel::<ScraperJob>(1);
    let (exit, exited) = oneshot::channel();
    drop(requests);
    drop(exit);
    let worker = ScraperWorker {
        jobs: Some(jobs),
        exited,
    };
    assert!(matches!(
        worker.run(|| ()),
        Err(ScraperWorkerError::Stopped)
    ));
}

/// Scenario: A real storage operation completes and the worker confirms that its job loop exited.
/// Guarantees: Ownership is held during work and released only after confirmed successful cleanup.
#[test]
fn scraper_worker_confirmed_cleanup_releases_real_lease() {
    let directory = tempfile::tempdir_in(".").expect("worker lease directory");
    let key = directory.path().join("completed-source");
    let ownership = HeldOwnership {
        lease: Some(SourceLease::acquire(&key).expect("source lease")),
        abandoned: Cell::new(false),
        cleanup_joined: Cell::new(false),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    runtime.block_on(async {
        let worker = ScraperWorker::new().expect("scraper worker");
        let probe = key.clone();
        assert!(
            worker
                .run(move || SourceLease::acquire(&probe))
                .expect("lease probe accepted")
                .await
                .expect("lease probe completed")
                .is_err()
        );
        worker
            .stop(Instant::now() + Duration::from_secs(1))
            .await
            .expect("worker exited");
        ownership.cleanup_joined.set(true);
    });
    drop(runtime);
    drop(ownership);
    drop(SourceLease::acquire(&key).expect("confirmed cleanup releases source"));
}

/// Scenario: A gated real encoding job runs off-core while hard and stale Normal pressure controls arrive.
/// Guarantees: Controls update admission before encoding completes, stale recovery stays rejected, and the encoded page is retained.
#[tokio::test]
async fn scraper_encoding_job_keeps_pressure_controls_responsive() {
    let worker = ScraperWorker::new().expect("scraper worker");
    let mut encoder = OtlpPageEncoder::new(
        DatabaseSystem::Oracle,
        "encoding-probe".to_owned(),
        OutputConfig {
            timestamp_column: Some("EVENT_TS".to_owned()),
            validation_columns: vec!["EVENT_ID".to_owned()],
        },
        fake_columns(),
    )
    .expect("encoder");
    let page = QueryPage {
        completion: crate::database::QueryCompletion::Complete,
        columns: fake_columns(),
        rows: vec![CursorRow {
            row: Row {
                values: vec![
                    CellValue::Decimal("1".to_owned()),
                    CellValue::Timestamp("2026-01-01T00:00:00".to_owned()),
                ],
            },
            cursor: checkpoint(0, 1).cursor,
        }],
    };
    // Keep the real encoding job active until the local core processes controls.
    let (release, gate) = sync_channel(1);
    let (started, ready) = oneshot::channel();
    let encoding = worker
        .run(move || {
            let _ = started.send(());
            gate.recv_timeout(Duration::from_secs(2))
                .expect("encoding release");
            let encoded = encoder.encode_page(page, 1, 1024 * 1024);
            (encoder, encoded)
        })
        .expect("encoding accepted");
    ready.await.expect("encoding worker active");
    let (sender, receiver) = Channel::new(2);
    sender
        .send(pressure(2, MemoryPressureLevel::Hard))
        .expect("hard pressure");
    sender
        .send(pressure(1, MemoryPressureLevel::Normal))
        .expect("stale recovery");
    let mut control = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
    let admission = poll_admission();
    let abandoned = Cell::new(false);
    let mut metrics = None;
    let stopping = StopState::default();
    let (outcome, ()) = tokio::join!(
        await_database_operation_or_stop(
            encoding,
            NonInterruptible,
            &mut control,
            &mut metrics,
            &abandoned,
            &admission,
            &stopping,
        ),
        async {
            tokio::time::timeout(Duration::from_secs(1), async {
                while !admission.state.should_shed_ingress() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("core processes controls while OS job blocks");
            assert!(admission.cycle_interrupted.get());
            release.send(()).expect("release encoding");
        }
    );
    let OperationOutcome::Completed(result) = outcome.expect("encoding wait") else {
        panic!("pressure must not discard encoding");
    };
    let (_, encoded) = result.expect("encoding result");
    assert_eq!(
        encoded
            .expect("valid encoding")
            .expect("one page")
            .row_count,
        1
    );
    assert!(admission.state.should_shed_ingress());
    assert!(!abandoned.get());
    worker
        .stop(Instant::now() + Duration::from_secs(1))
        .await
        .expect("encoder worker stopped");
    drop(sender);
}

struct DropProbe(Rc<Cell<bool>>);

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.0.set(true);
    }
}

/// Scenario: A receiver exits with unjoined work after its deadline.
/// Guarantees: Its ownership guard is not released for an overlapping replacement.
#[test]
fn quarantined_ownership_is_retained() {
    let dropped = Rc::new(Cell::new(false));
    drop(HeldOwnership {
        lease: Some(DropProbe(Rc::clone(&dropped))),
        abandoned: Cell::new(true),
        cleanup_joined: Cell::new(true),
    });
    assert!(!dropped.get());
}

/// Scenario: A sibling node failure drops the receiver future without a stop message.
/// Guarantees: Abnormal cancellation cannot release ownership before worker cleanup joins.
#[tokio::test]
async fn dropped_receiver_future_quarantines_ownership() {
    let dropped = Rc::new(Cell::new(false));
    let lease = DropProbe(Rc::clone(&dropped));
    let mut receiver = Box::pin(async move {
        let _ownership = HeldOwnership {
            lease: Some(lease),
            abandoned: Cell::new(false),
            cleanup_joined: Cell::new(false),
        };
        std::future::pending::<()>().await;
    });
    tokio::select! {
        biased;
        () = &mut receiver => unreachable!(),
        () = tokio::task::yield_now() => {}
    }
    drop(receiver);
    assert!(!dropped.get());
}

/// Scenario: Equivalent UTC instants use different separators and fractional precision.
/// Guarantees: Advancement follows time and tie-breaker order, never string spelling.
#[test]
fn cursor_ordering_uses_utc_instants() {
    assert!(
        ensure_cursor_advanced(
            &Cursor::composite("2026-01-02 10:00:00".into(), 1),
            &Cursor::composite("2026-01-01T11:00:00Z".into(), 2),
        )
        .is_err()
    );
    assert!(
        ensure_cursor_advanced(
            &Cursor::composite("2026-01-01 10:00:00.0".into(), 1),
            &Cursor::composite("2026-01-01T10:00:00Z".into(), 1),
        )
        .is_err()
    );
    assert!(
        ensure_cursor_advanced(
            &Cursor::composite("2026-01-01T10:00:00.0Z".into(), 1),
            &Cursor::composite("2026-01-01 10:00:00".into(), 2),
        )
        .is_ok()
    );
}

/// Scenario: Either the committed or candidate timestamp cannot be parsed.
/// Guarantees: Invalid timestamp text fails closed rather than advancing by lexical order.
#[test]
fn invalid_cursor_timestamp_is_rejected() {
    let valid = Cursor::composite("2026-01-01 00:00:00".into(), 1);
    let invalid = Cursor::composite("not a timestamp".into(), 2);
    assert!(matches!(
        ensure_cursor_advanced(&valid, &invalid),
        Err(ProgressError::InvalidCursor(
            crate::database::CursorError::InvalidTimestamp
        ))
    ));
    assert!(matches!(
        ensure_cursor_advanced(&invalid, &valid),
        Err(ProgressError::InvalidCursor(
            crate::database::CursorError::InvalidTimestamp
        ))
    ));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointStopCase {
    WriteDrain,
    WriteShutdown,
    RetryDrain,
    RetryShutdown,
    InheritedDrain,
}

struct CheckpointProbe {
    store: CheckpointStore,
    control: Arc<WriteControl>,
    case: CheckpointStopCase,
    stop_deadline: Rc<Cell<Option<Instant>>>,
    release_reply: SyncSender<()>,
    retry_ready: oneshot::Sender<()>,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for CheckpointProbe {
    async fn start(
        self: Box<Self>,
        mut controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let worker = ScraperWorker::new().expect("checkpoint worker");
        let abandoned = Cell::new(false);
        let already_draining = self.case == CheckpointStopCase::InheritedDrain;
        let during_write = matches!(
            self.case,
            CheckpointStopCase::WriteDrain | CheckpointStopCase::WriteShutdown
        );
        let shutdown = matches!(
            self.case,
            CheckpointStopCase::WriteShutdown | CheckpointStopCase::RetryShutdown
        );
        let pipeline = create_test_pipeline_context();
        let mut metrics = Some(DatabaseReceiverMetrics::register(&pipeline));
        if already_draining {
            // Lifecycle counters count observed messages, not successful cleanup.
            metrics
                .as_mut()
                .expect("registered metrics")
                .record_lifecycle(DatabaseLifecycle::Drain);
            self.stop_deadline
                .set(Some(Instant::now() + Duration::from_secs(60)));
        }
        let stopping = StopState::default();
        if let Some(deadline) = self.stop_deadline.get() {
            _ = stopping.record(StopRequest::Drain(deadline), Instant::now());
        }
        let admission = poll_admission();
        let mut failures = 0;
        let candidate = checkpoint(0, 1).cursor;
        let mut retry_ready = Some(self.retry_ready);
        let outcome = {
            let commit = commit_checkpoint(
                &worker,
                &self.store,
                0,
                &candidate,
                1000,
                if already_draining {
                    Duration::ZERO
                } else {
                    Duration::from_secs(60)
                },
                &mut failures,
                "test",
                1,
                &effects,
                &mut metrics,
                &abandoned,
                &mut controls,
                &stopping,
                &admission,
            );
            tokio::pin!(commit);
            let commit = std::future::poll_fn(|cx| {
                let result = commit.as_mut().poll(cx);
                // A failed reply interrupts admission before arming the retry.
                // Pending proves this poll reached the backoff, not just the writer.
                if !during_write
                    && !already_draining
                    && result.is_pending()
                    && admission.cycle_interrupted.get()
                    && let Some(ready) = retry_ready.take()
                {
                    ready.send(()).expect("retry observer");
                }
                result
            });
            tokio::pin!(commit);
            if already_draining {
                tokio::select! {
                    biased;
                    result = &mut commit => panic!("checkpoint stopped before the third reply was gated: {}", result.is_ok()),
                    () = self.control.reply_ready.notified() => {}
                    () = tokio::time::sleep(Duration::from_secs(10)) => panic!("third checkpoint reply did not reach its gate"),
                }
                // Native work is now held at a known boundary. Advance only the
                // controller's timer; the original std::Instant deadline is unchanged.
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(60)).await;
                let outcome = tokio::time::timeout(Duration::from_secs(1), &mut commit)
                    .await
                    .expect("checkpoint stop timer must fire");
                tokio::time::resume();
                outcome
            } else {
                tokio::time::timeout(Duration::from_secs(5), &mut commit)
                    .await
                    .expect("checkpoint stop must be bounded")
            }
        };
        if during_write || already_draining {
            self.release_reply
                .send(())
                .expect("release final reply after stop");
        }
        let attempts = self.control.attempts.load(Ordering::SeqCst);
        let completed = self.control.completed.load(Ordering::SeqCst);
        let retained = read_checkpoint(&worker, &self.store, &effects).await;
        // Tokio time may be ahead of std::Instant after the controlled deadline.
        // Close and join the native worker with a relative cleanup failure guard.
        let ScraperWorker { jobs, exited } = worker;
        drop(jobs);
        tokio::time::timeout(Duration::from_secs(10), exited)
            .await
            .expect("checkpoint worker stopped")
            .expect("checkpoint worker confirmed cleanup");
        let outcome = outcome?;
        let expected_deadline = self.stop_deadline.get().expect("stop was sent");
        assert!(
            match outcome {
                CommitOutcome::Stopped(StopRequest::Shutdown(deadline)) => {
                    shutdown && deadline == expected_deadline
                }
                CommitOutcome::Stopped(StopRequest::Drain(deadline)) => {
                    !shutdown && deadline == expected_deadline
                }
                CommitOutcome::Committed(_) => false,
            },
            "stop kind and deadline must survive checkpoint handling"
        );
        let metrics = metrics.as_mut().expect("registered metrics");
        assert_eq!(
            lifecycle_count(metrics, DatabaseLifecycle::Drain),
            u64::from(!shutdown)
        );
        assert_eq!(
            lifecycle_count(metrics, DatabaseLifecycle::Shutdown),
            u64::from(shutdown)
        );
        assert_eq!(checkpoint_count(metrics, Outcome::Success), 0);
        assert_eq!(
            checkpoint_count(metrics, Outcome::Failure),
            if during_write {
                0
            } else if already_draining {
                2
            } else {
                1
            },
            "only replies observed before the stop deadline count as write failures"
        );
        if during_write {
            assert!(abandoned.get());
            assert_eq!(
                completed, 1,
                "completed write's reply was held past the deadline"
            );
            assert_eq!(failures, 0);
        } else if already_draining {
            assert!(abandoned.get());
            assert_eq!(
                failures, 2,
                "two replies were observed before the gated reply"
            );
            assert_eq!(attempts, 3);
            assert_eq!(completed, 3, "the third reply was held past the deadline");
        } else {
            assert!(!abandoned.get());
            assert_eq!(failures, 1, "stop must arrive in the first retry backoff");
            assert_eq!(attempts, 1);
            assert_eq!(completed, 1);
        }
        assert!(retained.expect("read retained checkpoint").is_none());
        Ok(TerminalState::default())
    }
}

fn run_checkpoint_probe(case: CheckpointStopCase) {
    let directory = tempfile::tempdir_in(".").expect("checkpoint test directory");
    let during_write = matches!(
        case,
        CheckpointStopCase::WriteDrain | CheckpointStopCase::WriteShutdown
    );
    let (release_reply, reply_gate) = sync_channel(1);
    let (retry_ready, retry_started) = oneshot::channel();
    // Coordinates the local test driver with the actual blocking store writer.
    let control = Arc::new(WriteControl {
        gate_reply_at: if during_write {
            1
        } else if case == CheckpointStopCase::InheritedDrain {
            3
        } else {
            0
        },
        reply_gate: std::sync::Mutex::new(Some(reply_gate)),
        ..Default::default()
    });
    let mut store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "probe",
        "source",
        "fingerprint".to_owned(),
    );
    let lease = SourceLease::acquire(store.lease_key()).expect("source lease");
    let lease_key = store.lease_key().to_path_buf();
    store.write_control = Some(Arc::clone(&control));
    let started = Arc::clone(&control);
    let stop_deadline = Rc::new(Cell::new(None));
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        CheckpointProbe {
            store,
            control,
            case,
            stop_deadline: Rc::clone(&stop_deadline),
            release_reply,
            retry_ready,
        },
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:checkpoint_test",
        )),
        runtime.config(),
    );
    runtime
        .set_receiver(wrapper)
        .run_test(move |ctx| async move {
            if case != CheckpointStopCase::InheritedDrain {
                tokio::time::timeout(Duration::from_secs(5), async {
                    if during_write {
                        started.reply_ready.notified().await;
                    } else {
                        retry_started
                            .await
                            .expect("controller entered retry backoff");
                    }
                })
                .await
                .expect("checkpoint reached requested phase");
                assert_eq!(started.attempts.load(Ordering::SeqCst), 1);
                assert_eq!(started.completed.load(Ordering::SeqCst), 1);
                let deadline = Instant::now() + Duration::from_millis(10);
                stop_deadline.set(Some(deadline));
                let reason = "checkpoint lifecycle probe".to_owned();
                let message = if matches!(
                    case,
                    CheckpointStopCase::WriteShutdown | CheckpointStopCase::RetryShutdown
                ) {
                    NodeControlMsg::Shutdown { deadline, reason }
                } else {
                    NodeControlMsg::DrainIngress { deadline, reason }
                };
                ctx.send_control_msg(message).await.expect("stop");
            }
        })
        .run_validation(|_| async {});
    // The probe explicitly confirmed its dedicated worker exited.
    drop(lease);
    drop(SourceLease::acquire(&lease_key).expect("joined checkpoint worker releases lease"));
}

/// Scenario: Drain arrives while a completed checkpoint write's reply is held.
/// Guarantees: Control stays responsive, unobserved failures do not count, and the worker is joined before lease release.
#[test]
fn slow_checkpoint_write_remains_drainable() {
    run_checkpoint_probe(CheckpointStopCase::WriteDrain);
}

/// Scenario: Two checkpoint failures are observed after an earlier drain, then the third reply is held past the deadline.
/// Guarantees: Only observed failures count, retries retain the original deadline, and the inherited drain counts once.
#[test]
fn checkpoint_retries_honor_existing_drain_deadline() {
    run_checkpoint_probe(CheckpointStopCase::InheritedDrain);
}

/// Scenario: Drain and Shutdown arrive during a gated write or after the controller observes its first failed reply and enters backoff.
/// Guarantees: Each message counts once, preserves its stop kind/deadline, leaves no checkpoint, and joins the worker before lease release.
#[test]
fn checkpoint_write_and_retry_count_lifecycle_messages_once() {
    for case in [
        CheckpointStopCase::WriteDrain,
        CheckpointStopCase::WriteShutdown,
        CheckpointStopCase::RetryDrain,
        CheckpointStopCase::RetryShutdown,
    ] {
        run_checkpoint_probe(case);
    }
}

/// Scenario: Catch-up budgets allow one or two pages, each awaiting its matching ACK.
/// Guarantees: Only durable commits permit immediate continuation, and the last allowed page ends the cycle.
#[test]
fn catch_up_page_budget_is_ack_gated_and_exact() {
    let now = Instant::now();
    let interval = Duration::from_secs(60);
    for max_pages in [1, 2] {
        let mut state = ReceiverState::new(
            checkpoint(0, 0),
            now,
            CatchUpConfig {
                max_pages,
                max_duration: interval,
            },
        );
        for page in 1..=max_pages {
            state.begin_poll(now);
            state.send_test_page(checkpoint(0, page as i64).cursor);
            assert!(!state.can_poll(), "no fetch before ACK");
            assert_eq!(
                state
                    .committed
                    .as_composite()
                    .expect("composite fixture")
                    .tie_breaker,
                (page - 1) as i64
            );
            assert_eq!(
                state.next_poll, now,
                "sending alone does not start an interval"
            );
            assert!(state.ack_candidate(page as u64).is_some());
            assert!(
                !state.can_poll(),
                "matching ACK still needs a durable write"
            );
            state.commit(checkpoint(page as u64, page as i64));
            state.schedule_after_commit(interval, now, false, false);
            assert_eq!(
                state.next_poll,
                if page < max_pages {
                    now
                } else {
                    now + interval
                }
            );
        }
        assert!(state.cycle.is_none());
    }
}

/// Scenario: An ACK completes immediately before or exactly at the elapsed catch-up budget.
/// Guarantees: ACK wait counts toward elapsed time and the exact boundary disallows another fetch.
#[test]
fn catch_up_elapsed_budget_includes_ack_wait() {
    let now = Instant::now();
    let budget = Duration::from_secs(1);
    let interval = Duration::from_secs(60);
    for elapsed in [budget - Duration::from_nanos(1), budget, budget * 2] {
        let mut state = ReceiverState::new(
            checkpoint(0, 0),
            now,
            CatchUpConfig {
                max_pages: 10,
                max_duration: budget,
            },
        );
        state.begin_poll(now);
        state.send_test_page(checkpoint(0, 1).cursor);
        assert!(!state.can_poll());
        assert_eq!(state.can_continue_cycle(now + elapsed), elapsed < budget);
        state.commit(checkpoint(1, 1));
        state.schedule_after_commit(interval, now + elapsed, false, false);
        assert_eq!(
            state.next_poll,
            now + elapsed
                + if elapsed < budget {
                    Duration::ZERO
                } else {
                    interval
                }
        );
        assert_eq!(
            state
                .committed
                .as_composite()
                .expect("composite fixture")
                .tie_breaker,
            1
        );
    }
}

/// Scenario: An empty page, hard interruption, or NACK terminates a partly used catch-up cycle.
/// Guarantees: Normal delay or NACK backoff replaces immediate continuation and the next cycle gets a fresh budget.
#[test]
fn catch_up_empty_interruption_and_nack_reset_cycle() {
    let now = Instant::now();
    let interval = Duration::from_secs(60);
    for ending in ["empty", "interrupted", "nack"] {
        let mut state = ReceiverState::new(
            checkpoint(0, 0),
            now,
            CatchUpConfig {
                max_pages: 2,
                max_duration: Duration::from_secs(1),
            },
        );
        state.begin_poll(now);
        let delay = if ending == "nack" {
            Duration::from_millis(30)
        } else {
            interval
        };
        match ending {
            "empty" => state.finish_cycle(interval, now),
            "interrupted" => {
                state.send_test_page(checkpoint(0, 1).cursor);
                state.commit(checkpoint(1, 1));
                state.schedule_after_commit(interval, now, true, false);
            }
            _ => {
                state.send_test_page(checkpoint(0, 1).cursor);
                state.retained.as_mut().unwrap().backoff.next = delay;
                assert_eq!(state.nack(1, now, delay), Some(delay));
            }
        }
        assert!(state.cycle.is_none());
        assert_eq!(state.next_poll, now + delay);
        assert_eq!(
            state
                .committed
                .as_composite()
                .expect("composite fixture")
                .tie_breaker,
            i64::from(ending == "interrupted")
        );
        state.begin_poll(now + delay);
        let cycle = state.cycle.as_ref().expect("fresh cycle");
        assert_eq!(cycle.started, now + delay);
        assert_eq!(cycle.pages_started, 1);
        assert!(state.can_continue_cycle(now + delay));
    }
}

/// Scenario: A single-page cycle receives its ACK after a long wait, with or without an output stall.
/// Guarantees: The next cycle's interval starts after the durable commit, not after page send.
#[test]
fn single_page_cycle_waits_interval_after_commit() {
    let now = Instant::now();
    let interval = Duration::from_secs(60);
    for output_stalled in [false, true] {
        let mut state = ReceiverState::new(
            checkpoint(0, 0),
            now,
            CatchUpConfig {
                max_pages: 1,
                ..CatchUpConfig::default()
            },
        );
        state.begin_poll(now);
        state.send_test_page(checkpoint(0, 1).cursor);
        state.commit(checkpoint(1, 1));
        state.schedule_after_commit(interval, now + interval * 2, false, output_stalled);
        assert_eq!(state.next_poll, now + interval * 3);
        assert!(state.cycle.is_none());
    }
}

/// Scenario: A brief output stall resolves within a five-minute polling interval.
/// Guarantees: Send and ACK alone cannot admit a query; durable completion resumes after one second with the original page budget.
#[tokio::test(start_paused = true)]
async fn output_stall_recovers_after_commit_without_resetting_cycle() {
    let start = tokio::time::Instant::now().into_std();
    let interval = Duration::from_secs(300);
    let mut state = ReceiverState::new(
        checkpoint(0, 0),
        start,
        CatchUpConfig {
            max_pages: 2,
            max_duration: Duration::from_secs(10),
        },
    );
    assert!(state.try_begin_poll(interval, start, false));
    state.send_test_page(checkpoint(0, 1).cursor);
    tokio::time::advance(Duration::from_millis(100)).await;
    let committed_at = tokio::time::Instant::now().into_std();
    assert!(
        !state.try_begin_poll(interval, committed_at, false),
        "pending send/ACK"
    );
    assert!(state.ack_candidate(1).is_some());
    assert!(
        !state.try_begin_poll(interval, committed_at, false),
        "pending checkpoint"
    );
    assert_eq!(state.revision, 0);
    state.commit(checkpoint(1, 1));
    state.schedule_after_commit(interval, committed_at, false, true);
    poll_due(state.next_poll, state.can_poll()).await;
    let resumed_at = tokio::time::Instant::now().into_std();
    assert_eq!(resumed_at.duration_since(committed_at), RETRY_INITIAL);
    assert!(state.try_begin_poll(interval, resumed_at, false));
    let cycle = state.cycle.as_ref().expect("same cycle");
    assert_eq!(cycle.started, start);
    assert_eq!(cycle.pages_started, 2);
    state.send_test_page(checkpoint(0, 2).cursor);
    state.commit(checkpoint(2, 2));
    state.schedule_after_commit(interval, resumed_at, false, true);
    assert_eq!(state.next_poll, resumed_at + interval, "page budget wins");
    assert!(state.cycle.is_none());
}

/// Scenario: The elapsed cycle budget expires exactly during a temporary output cooldown.
/// Guarantees: Timer readiness does not admit a query or reset budgets; expiration starts the full interval.
#[tokio::test(start_paused = true)]
async fn output_stall_cooldown_rechecks_elapsed_budget() {
    let start = tokio::time::Instant::now().into_std();
    let interval = Duration::from_secs(300);
    let mut state = ReceiverState::new(
        checkpoint(0, 0),
        start,
        CatchUpConfig {
            max_pages: 32,
            max_duration: Duration::from_millis(1500),
        },
    );
    assert!(state.try_begin_poll(interval, start, false));
    state.send_test_page(checkpoint(0, 1).cursor);
    tokio::time::advance(Duration::from_millis(500)).await;
    let committed_at = tokio::time::Instant::now().into_std();
    state.commit(checkpoint(1, 1));
    state.schedule_after_commit(interval, committed_at, false, true);
    assert!(state.can_continue_cycle(committed_at));
    poll_due(state.next_poll, state.can_poll()).await;
    let expired_at = tokio::time::Instant::now().into_std();
    assert_eq!(expired_at, start + Duration::from_millis(1500));
    assert!(!state.try_begin_poll(interval, expired_at, false));
    assert!(state.cycle.is_none());
    assert_eq!(state.revision, 1);
    assert_eq!(state.next_poll, expired_at + interval);
}

/// Scenario: Sustained send or ACK waits exhaust a cycle, or hard pressure/checkpoint/database failure interrupts a stalled cycle.
/// Guarantees: Non-capacity interruptions and exhausted durations take precedence over the short output cooldown.
#[tokio::test(start_paused = true)]
async fn output_stall_does_not_shorten_interrupted_or_exhausted_cycles() {
    let interval = Duration::from_secs(300);
    for (wait, interrupted) in [
        (Duration::from_secs(10), false),
        (Duration::from_millis(100), true),
    ] {
        let start = tokio::time::Instant::now().into_std();
        let mut state = ReceiverState::new(checkpoint(0, 0), start, CatchUpConfig::default());
        state.begin_poll(start);
        state.send_test_page(checkpoint(0, 1).cursor);
        tokio::time::advance(wait).await;
        let completed_at = tokio::time::Instant::now().into_std();
        assert!(!state.can_poll(), "sustained pending work cannot fetch");
        state.commit(checkpoint(1, 1));
        state.schedule_after_commit(interval, completed_at, interrupted, true);
        assert_eq!(state.next_poll, completed_at + interval);
        assert!(state.cycle.is_none());
    }
}

/// Scenario: Short polling intervals and drain/pause gates coincide with output recovery.
/// Guarantees: Cooldown never exceeds the configured interval and cannot admit work after drain or source pause.
#[tokio::test(start_paused = true)]
async fn output_stall_cooldown_is_interval_capped_and_stop_gated() {
    let interval = Duration::from_millis(20);
    for pause in [false, true] {
        let start = tokio::time::Instant::now().into_std();
        let mut state = ReceiverState::new(checkpoint(0, 0), start, CatchUpConfig::default());
        state.begin_poll(start);
        state.send_test_page(checkpoint(0, 1).cursor);
        state.commit(checkpoint(1, 1));
        state.schedule_after_commit(interval, start, false, true);
        poll_due(state.next_poll, state.can_poll()).await;
        let due = tokio::time::Instant::now().into_std();
        assert_eq!(due, start + interval);
        if pause {
            state.pause_source();
        } else {
            state.begin_drain();
        }
        assert!(!state.try_begin_poll(interval, due, false));
        assert_eq!(state.revision, 1);
    }
}

/// Scenario: Retryable or permanent feedback rejects a stalled page, or database recovery is already backing off.
/// Guarantees: Output-capacity recovery cannot shorten rejection/replay/database delays, reopen a permanent pause, or commit rejected progress.
#[tokio::test(start_paused = true)]
async fn output_stall_preserves_rejection_and_database_backoff() {
    let admission = poll_admission();
    admission.output_stalled.set(true);
    for policy in [
        None,
        Some(OnPermanentNack::Retry),
        Some(OnPermanentNack::Pause),
    ] {
        let start = tokio::time::Instant::now().into_std();
        let mut state = ReceiverState::new(checkpoint(0, 0), start, CatchUpConfig::default());
        state.begin_poll(start);
        state.send_test_page(checkpoint(0, 1).cursor);
        let delay = match policy {
            None => {
                let delay = Duration::from_secs(5);
                state.retained.as_mut().expect("retained page").backoff.next = delay;
                assert_eq!(state.nack(1, start, delay), Some(delay));
                Some(delay)
            }
            Some(policy) => state.reject(policy, start),
        };
        assert_eq!(state.revision, 0);
        assert_eq!(state.committed, checkpoint(0, 0).cursor);
        assert!(state.cycle.is_none());
        if let Some(delay) = delay {
            poll_due(state.next_poll, state.can_attempt()).await;
            assert_eq!(tokio::time::Instant::now().into_std(), start + delay);
        } else {
            assert!(
                !state.can_attempt(),
                "permanent pause cannot recover on capacity"
            );
        }
    }

    let start = tokio::time::Instant::now().into_std();
    let mut retry = DatabaseRetry::default();
    for seconds in [1, 2, 4] {
        assert_eq!(retry.schedule(start), Duration::from_secs(seconds));
    }
    let (_sender, receiver) = Channel::new(1);
    let mut controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
    assert!(
        wait_database_retry(
            retry.retry_at.expect("database retry"),
            &mut controls,
            &mut None,
            &admission,
            &StopState::default(),
        )
        .await
        .expect("database recovery wait")
        .is_none()
    );
    assert_eq!(
        tokio::time::Instant::now().into_std(),
        start + Duration::from_secs(4)
    );
    assert_eq!(retry.failures, 3);
}

/// Scenario: Hard pressure arrives during the idle interval and clears at its deadline.
/// Guarantees: Pressure pauses admission without postponing an already-scheduled next cycle.
#[test]
fn pressure_pause_preserves_idle_cycle_deadline() {
    let start = Instant::now();
    let interval = Duration::from_secs(60 * 60);
    let mut state = ReceiverState::new(checkpoint(0, 0), start, CatchUpConfig::default());
    state.send_test_page(checkpoint(0, 1).cursor);
    state.commit(checkpoint(1, 1));
    state.finish_cycle(interval, start);
    let original_deadline = state.next_poll;
    let admission = poll_admission();
    let mut encoder = OtlpPageEncoder::new(
        DatabaseSystem::Oracle,
        "source".to_owned(),
        OutputConfig::default(),
        fake_columns(),
    )
    .expect("encoder");
    admission.apply(MemoryPressureChanged {
        generation: 1,
        level: MemoryPressureLevel::Hard,
        retry_after_secs: 1,
        usage_bytes: 0,
    });
    assert!(pause_for_pressure(
        &admission,
        &mut state,
        &mut encoder,
        interval,
        start + Duration::from_secs(59 * 60),
    ));
    assert_eq!(state.next_poll, original_deadline);
    admission.apply(MemoryPressureChanged {
        generation: 2,
        level: MemoryPressureLevel::Normal,
        retry_after_secs: 1,
        usage_bytes: 0,
    });
    assert!(!pause_for_pressure(
        &admission,
        &mut state,
        &mut encoder,
        interval,
        original_deadline,
    ));
    assert!(state.can_poll());
    assert_eq!(state.next_poll, original_deadline);
}

/// Scenario: A warmed encoder is idle while a query consumes Hard pressure and returns no rows.
/// Guarantees: The main-loop pressure gate releases scratch storage despite the empty-query early return.
#[tokio::test]
async fn pressure_during_empty_query_releases_encoder_scratch() {
    let mut encoder = OtlpPageEncoder::new(
        DatabaseSystem::Oracle,
        "source".to_owned(),
        OutputConfig::default(),
        fake_columns(),
    )
    .expect("encoder");
    _ = encoder
        .encode_page(
            QueryPage {
                completion: crate::database::QueryCompletion::Complete,
                columns: fake_columns(),
                rows: vec![CursorRow {
                    row: Row {
                        values: vec![
                            CellValue::Int64(1),
                            CellValue::Timestamp("2026-01-01T00:00:00Z".to_owned()),
                        ],
                    },
                    cursor: checkpoint(0, 1).cursor,
                }],
            },
            1,
            4096,
        )
        .expect("warm encoder");
    assert!(encoder.retained_record_bytes() > 0);
    let (sender, receiver) = Channel::new(1);
    sender
        .send(pressure(1, MemoryPressureLevel::Hard))
        .expect("queued pressure");
    let mut controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
    let admission = poll_admission();
    let result = await_database_operation_or_stop(
        async {
            QueryPage {
                completion: crate::database::QueryCompletion::Complete,
                columns: fake_columns(),
                rows: Vec::new(),
            }
        },
        TestCancellation {
            cancelled: Rc::new(Cell::new(false)),
        },
        &mut controls,
        &mut None,
        &Cell::new(false),
        &admission,
        &StopState::default(),
    )
    .await
    .expect("empty query completes");
    assert!(matches!(result, OperationOutcome::Completed(page) if page.is_empty()));
    assert!(admission.state.should_shed_ingress());
    let now = Instant::now();
    let interval = Duration::from_secs(60);
    let mut state = ReceiverState::new(
        checkpoint(1, 1),
        now,
        CatchUpConfig {
            max_pages: 3,
            max_duration: Duration::from_secs(5),
        },
    );
    state.finish_cycle(interval, now);
    assert!(pause_for_pressure(
        &admission,
        &mut state,
        &mut encoder,
        interval,
        now,
    ));
    assert_eq!(encoder.retained_record_bytes(), 0);
    drop(sender);
}

/// Scenario: Pressure changes arrive while a database, checkpoint-read, or encoding operation is waiting.
/// Guarantees: Waiters apply updates without cancelling work; stale recovery cannot reopen admission and hard interruption is sticky.
#[tokio::test]
async fn operation_wait_applies_pressure_and_retains_interruption() {
    for levels in [
        vec![
            (2, MemoryPressureLevel::Hard),
            (1, MemoryPressureLevel::Normal),
        ],
        vec![
            (2, MemoryPressureLevel::Hard),
            (3, MemoryPressureLevel::Normal),
        ],
        vec![(1, MemoryPressureLevel::Soft)],
    ] {
        let (sender, receiver) = Channel::new(4);
        for &(generation, level) in &levels {
            sender
                .send(pressure(generation, level))
                .expect("queued update");
        }
        let mut control =
            local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
        let admission = poll_admission();
        let cancelled = Rc::new(Cell::new(false));
        let outcome = await_database_operation_or_stop(
            tokio::time::sleep(Duration::from_millis(10)),
            TestCancellation {
                cancelled: Rc::clone(&cancelled),
            },
            &mut control,
            &mut None,
            &Cell::new(false),
            &admission,
            &StopState::default(),
        )
        .await
        .expect("operation completes");
        assert!(matches!(outcome, OperationOutcome::Completed(())));
        assert!(!cancelled.get());
        assert_eq!(admission.cycle_interrupted.get(), levels.len() == 2);
        assert_eq!(
            admission.state.should_shed_ingress(),
            levels[levels.len() - 1].0 == 1 && levels.len() == 2
        );
        drop(sender);
    }
}

struct BacklogAdapter {
    inner: FakeAdapter,
    fetched: Rc<RefCell<Vec<i64>>>,
    delay: Duration,
    max_id: i64,
    release_query: Option<Rc<Cell<bool>>>,
}

#[async_trait(?Send)]
impl DriverAdapter for BacklogAdapter {
    type Error = TestCancellationError;
    type Cancellation = TestCancellation;

    fn system(&self) -> DatabaseSystem {
        self.inner.system()
    }

    fn begin_operation(&mut self) -> Result<Self::Cancellation, Self::Error> {
        self.inner.begin_operation()
    }

    fn is_retryable(error: &Self::Error) -> bool {
        FakeAdapter::is_retryable(error)
    }

    async fn reconnect(&mut self, query: &CompiledQuery) -> Result<(), Self::Error> {
        self.inner.reconnect(query).await
    }

    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        self.inner.validate_query(query).await
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        committed: &Cursor,
        on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        self.fetched.borrow_mut().push(
            committed
                .as_composite()
                .expect("composite fixture")
                .tie_breaker,
        );
        if let Some(release) = &self.release_query {
            while !release.get() {
                tokio::task::yield_now().await;
            }
        }
        tokio::time::sleep(self.delay).await;
        if committed
            .as_composite()
            .expect("composite fixture")
            .tie_breaker
            >= self.max_id
        {
            Ok(QueryPage {
                completion: crate::database::QueryCompletion::Complete,
                columns: fake_columns(),
                rows: Vec::new(),
            })
        } else {
            self.inner.execute(query, committed, on_failure).await
        }
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.inner.shutdown().await
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LoopCase {
    DefaultBudgets,
    OnePage,
    EmptyTail,
    PageLimit,
    SlowPage,
    NackReplay,
    InitialHard,
    DefaultInitialHard,
    ObserveOnly,
    HardPending,
    HardDuringQuery,
}

async fn stored_checkpoint(
    worker: &ScraperWorker,
    store: &CheckpointStore,
) -> Option<CheckpointState> {
    let store = store.clone();
    worker
        .run(move || store.read())
        .expect("checkpoint read accepted")
        .await
        .expect("checkpoint read joins")
        .expect("checkpoint read succeeds")
}

fn assert_page_id(pdata: &OtapPdata, expected: u64) {
    let payload = pdata.payload_ref();
    assert_eq!(payload.encoding(), Some(&PdataEncoding::OTLP));
    assert_eq!(
        payload.signal_type(),
        otel_arrow_dfe_config::SignalType::Logs
    );
    let bytes = payload.encoded_bytes().expect("OTLP bytes");
    let logs = LogsData::decode(bytes.as_ref()).expect("valid OTLP logs");
    let records: Vec<_> = logs
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .flat_map(|scope| &scope.log_records)
        .collect();
    assert_eq!(records.len(), 1, "short page remains one OTLP record");
    let Some(any_value::Value::KvlistValue(body)) = records[0]
        .body
        .as_ref()
        .and_then(|value| value.value.as_ref())
    else {
        panic!("structured database body");
    };
    let id = body
        .values
        .iter()
        .find(|value| value.key == "EVENT_ID")
        .and_then(|value| value.value.as_ref())
        .and_then(|value| value.value.as_ref());
    assert_eq!(
        id,
        Some(&any_value::Value::StringValue(expected.to_string()))
    );
}

fn run_catch_up_loop(case: LoopCase) {
    let directory = tempfile::tempdir_in(".").expect("checkpoint test directory");
    let config = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(50),
        max_consecutive_failures: 3,
    };
    let store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "catch-up",
        "source",
        "fingerprint".to_owned(),
    );
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let fetched = Rc::new(RefCell::new(Vec::new()));
    let shutdown_joined = Rc::new(Cell::new(false));
    let process = MemoryPressureState::default();
    if case == LoopCase::ObserveOnly {
        process.configure(MemoryPressureBehaviorConfig {
            retry_after_secs: 1,
            fail_readiness_on_hard: false,
            mode: MemoryLimiterMode::ObserveOnly,
        });
    }
    if matches!(
        case,
        LoopCase::InitialHard | LoopCase::DefaultInitialHard | LoopCase::ObserveOnly
    ) {
        process.set_level_for_tests(MemoryPressureLevel::Hard);
    }
    let admission = LocalReceiverAdmissionState::from_process_state(&process);
    let release_query = Rc::new(Cell::new(false));
    let receiver = DatabaseReceiver::new(
        BacklogAdapter {
            inner: FakeAdapter {
                shutdown_joined: Rc::clone(&shutdown_joined),
                lease_key: store.lease_key().to_path_buf(),
            },
            fetched: Rc::clone(&fetched),
            delay: if case == LoopCase::SlowPage {
                Duration::from_millis(60)
            } else {
                Duration::ZERO
            },
            max_id: 3,
            release_query: (case == LoopCase::HardDuringQuery).then(|| Rc::clone(&release_query)),
        },
        query_with_polling(
            &config,
            Duration::from_secs(60),
            (!matches!(
                case,
                LoopCase::DefaultInitialHard | LoopCase::DefaultBudgets
            ))
            .then_some(CatchUpConfig {
                max_pages: match case {
                    LoopCase::PageLimit => 2,
                    LoopCase::OnePage => 1,
                    _ => 8,
                },
                max_duration: if case == LoopCase::SlowPage {
                    Duration::from_millis(20)
                } else {
                    Duration::from_secs(5)
                },
            }),
        ),
        source,
        config.nack_backoff,
        config.max_consecutive_failures,
        admission.clone(),
        None,
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:catch_up_test",
        )),
        runtime.config(),
    );
    let expected_pages = match case {
        LoopCase::PageLimit => 2,
        LoopCase::SlowPage
        | LoopCase::HardPending
        | LoopCase::HardDuringQuery
        | LoopCase::OnePage => 1,
        _ => 3,
    };
    let validation_store = store.clone();
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            let reader = ScraperWorker::new().expect("validation reader");
            tokio::time::timeout(Duration::from_secs(2), async {
                if matches!(case, LoopCase::InitialHard | LoopCase::DefaultInitialHard) {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(30), ctx.recv())
                            .await
                            .is_err()
                    );
                    assert!(
                        fetched.borrow().is_empty(),
                        "startup hard pressure must prevent execute"
                    );
                    ctx.send_control_msg(pressure(1, MemoryPressureLevel::Normal))
                        .await
                        .expect("resume");
                }
                if case == LoopCase::HardDuringQuery {
                    while fetched.borrow().is_empty() {
                        tokio::task::yield_now().await;
                    }
                    ctx.send_control_msg(pressure(2, MemoryPressureLevel::Hard))
                        .await
                        .expect("hard");
                    while !admission.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                    ctx.send_control_msg(pressure(3, MemoryPressureLevel::Normal))
                        .await
                        .expect("recovery");
                    while admission.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                    release_query.set(true);
                }
                for page in 1..=expected_pages {
                    let mut pdata = ctx.recv().await.expect("next catch-up page");
                    assert_page_id(&pdata, page);
                    if page == 1 {
                        assert!(
                            stored_checkpoint(&reader, &validation_store)
                                .await
                                .is_none()
                        );
                        assert!(
                            tokio::time::timeout(Duration::from_millis(20), ctx.recv())
                                .await
                                .is_err()
                        );
                        assert_eq!(&*fetched.borrow(), &[0], "no fetch before matching ACK");
                        if case == LoopCase::NackReplay {
                            let (_, nack) = next_nack(NackMsg::new("replay", pdata))
                                .expect("NACK subscription");
                            ctx.send_control_msg(NodeControlMsg::Nack(nack))
                                .await
                                .expect("NACK");
                            assert!(
                                tokio::time::timeout(Duration::from_millis(20), ctx.recv())
                                    .await
                                    .is_err()
                            );
                            assert!(
                                stored_checkpoint(&reader, &validation_store)
                                    .await
                                    .is_none()
                            );
                            pdata = ctx.recv().await.expect("replayed page");
                            assert_page_id(&pdata, page);
                            assert_eq!(&*fetched.borrow(), &[0], "NACK reuses encoded bytes");
                        }
                        if case == LoopCase::HardPending {
                            ctx.send_control_msg(pressure(2, MemoryPressureLevel::Hard))
                                .await
                                .expect("hard");
                            ctx.send_control_msg(pressure(1, MemoryPressureLevel::Normal))
                                .await
                                .expect("stale recovery");
                        }
                    }
                    let (_, ack) = next_ack(AckMsg::new(pdata)).expect("ACK subscription");
                    ctx.send_control_msg(NodeControlMsg::Ack(ack))
                        .await
                        .expect("ACK");
                }
                loop {
                    if stored_checkpoint(&reader, &validation_store)
                        .await
                        .is_some_and(|value| value.revision == expected_pages)
                    {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                if case == LoopCase::HardPending {
                    assert!(
                        tokio::time::timeout(Duration::from_millis(20), ctx.recv())
                            .await
                            .is_err()
                    );
                    assert_eq!(
                        &*fetched.borrow(),
                        &[0],
                        "stale Normal cannot reopen admission"
                    );
                    ctx.send_control_msg(pressure(3, MemoryPressureLevel::Normal))
                        .await
                        .expect("recovery");
                }
                let expected_fetches = match case {
                    LoopCase::PageLimit => vec![0, 1],
                    LoopCase::SlowPage
                    | LoopCase::HardPending
                    | LoopCase::HardDuringQuery
                    | LoopCase::OnePage => {
                        vec![0]
                    }
                    _ => vec![0, 1, 2, 3],
                };
                while fetched.borrow().len() < expected_fetches.len() {
                    tokio::task::yield_now().await;
                }
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), ctx.recv())
                        .await
                        .is_err()
                );
                assert_eq!(
                    *fetched.borrow(),
                    expected_fetches,
                    "no extra fetch after cycle ends: {case:?}"
                );
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(1),
                    reason: "catch-up validated".to_owned(),
                })
                .await
                .expect("shutdown");
            })
            .await
            .expect("catch-up completes without waiting for the 60-second interval");
            reader
                .stop(Instant::now() + Duration::from_secs(1))
                .await
                .expect("validation reader stopped");
        });
    let committed = store.read().expect("checkpoint read").expect("durable ACK");
    assert_eq!(committed.revision, expected_pages, "{case:?}");
    assert_eq!(
        committed
            .cursor
            .as_composite()
            .expect("composite fixture")
            .tie_breaker,
        expected_pages as i64,
        "{case:?}"
    );
    assert!(shutdown_joined.get());
    drop(SourceLease::acquire(store.lease_key()).expect("lease released after cleanup"));
}

/// Scenario: Bounded catch-up drains short pages, exhausts budgets, replays NACKs, and encounters memory pressure.
/// Guarantees: Real ACK checkpoints advance in order, empty tails are fetched once, interrupted cycles do not restart early, and cleanup holds the lease.
#[test]
fn catch_up_loop_enforces_budgets_feedback_and_memory_admission() {
    for case in [
        LoopCase::DefaultBudgets,
        LoopCase::OnePage,
        LoopCase::EmptyTail,
        LoopCase::PageLimit,
        LoopCase::SlowPage,
        LoopCase::NackReplay,
        LoopCase::InitialHard,
        LoopCase::DefaultInitialHard,
        LoopCase::ObserveOnly,
        LoopCase::HardPending,
        LoopCase::HardDuringQuery,
    ] {
        run_catch_up_loop(case);
    }
}

struct BlockedSendProbe {
    admission: Rc<PollAdmission>,
    started: Rc<Cell<bool>>,
    hard_pressure: bool,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for BlockedSendProbe {
    async fn start(
        self: Box<Self>,
        mut controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let pdata = OtapPdata::new_todo_context(
            OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into(),
        );
        effects.send_message(pdata.clone()).await?;
        let now = Instant::now();
        let interval = Duration::from_secs(60);
        let mut state = ReceiverState::new(
            checkpoint(0, 0),
            now,
            CatchUpConfig {
                max_pages: 3,
                max_duration: interval,
            },
        );
        state.begin_poll(now);
        state.send_test_page(checkpoint(0, 1).cursor);
        self.started.set(true);
        let outcome = send_or_stop(
            pdata,
            &mut controls,
            &effects,
            &mut state,
            &mut None,
            &StopState::default(),
            &mut None,
            1,
            &self.admission,
        )
        .await?;
        assert!(matches!(outcome, SendOutcome::Sent));
        assert!(self.admission.output_stalled.get());
        assert_eq!(self.admission.cycle_interrupted.get(), self.hard_pressure);
        assert!(!self.admission.state.should_shed_ingress());
        state.commit(checkpoint(1, 1));
        state.schedule_after_commit(
            interval,
            now,
            self.admission.cycle_interrupted.get(),
            self.admission.output_stalled.replace(false),
        );
        assert!(!self.admission.output_stalled.get(), "stall consumed once");
        assert_eq!(
            state.next_poll,
            now + if self.hard_pressure {
                interval
            } else {
                RETRY_INITIAL
            },
        );
        assert_eq!(state.cycle.is_none(), self.hard_pressure);
        if !self.hard_pressure {
            let resumed_at = now + RETRY_INITIAL;
            assert!(state.try_begin_poll(interval, resumed_at, false));
            state.send_test_page(checkpoint(0, 2).cursor);
            state.commit(checkpoint(2, 2));
            state.schedule_after_commit(
                interval,
                resumed_at,
                false,
                self.admission.output_stalled.replace(false),
            );
            assert_eq!(
                state.next_poll, resumed_at,
                "old stall cannot delay the next page"
            );
        }
        Ok(TerminalState::default())
    }
}

/// Scenario: A capacity-one output queue blocks a page while hard pressure rises and recovers.
/// Guarantees: The send finishes without dropping pdata, applies both controls, and backpressure ends immediate catch-up.
#[test]
fn blocked_send_applies_pressure_and_ends_catch_up() {
    run_blocked_send_probe(true);
}

/// Scenario: A capacity-one output queue fills briefly without memory pressure.
/// Guarantees: Only actual queue saturation marks a stall; successful delivery retains the cycle and consumes the cooldown marker once.
#[test]
fn blocked_send_marks_temporary_output_stall_without_interrupting_cycle() {
    run_blocked_send_probe(false);
}

fn run_blocked_send_probe(hard_pressure: bool) {
    let admission = Rc::new(poll_admission());
    let started = Rc::new(Cell::new(false));
    let runtime = TestRuntime::<OtapPdata>::new();
    let mut config = runtime.config().clone();
    config.output_pdata_channel.capacity = 1;
    let wrapper = ReceiverWrapper::local(
        BlockedSendProbe {
            admission: Rc::clone(&admission),
            started: Rc::clone(&started),
            hard_pressure,
        },
        test_node(config.name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:send_probe",
        )),
        &config,
    );
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !started.get() || !admission.output_stalled.get() {
                    tokio::task::yield_now().await;
                }
                if hard_pressure {
                    ctx.send_control_msg(pressure(2, MemoryPressureLevel::Hard))
                        .await
                        .expect("hard");
                    while !admission.state.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                    ctx.send_control_msg(pressure(3, MemoryPressureLevel::Normal))
                        .await
                        .expect("normal");
                    while admission.state.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                }
                let _ = ctx.recv().await.expect("queued page");
                let _ = ctx.recv().await.expect("blocked page is retained");
            })
            .await
            .expect("blocked sender processes controls");
        });
}

struct PressureCheckpointProbe {
    store: CheckpointStore,
    admission: Rc<PollAdmission>,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for PressureCheckpointProbe {
    async fn start(
        self: Box<Self>,
        mut controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let worker = ScraperWorker::new().expect("checkpoint worker");
        let abandoned = Cell::new(false);
        let outcome = commit_checkpoint(
            &worker,
            &self.store,
            0,
            &checkpoint(0, 1).cursor,
            1000,
            Duration::from_millis(100),
            &mut 0,
            "pressure-probe",
            1,
            &effects,
            &mut None,
            &abandoned,
            &mut controls,
            &StopState::default(),
            &self.admission,
        )
        .await?;
        assert!(matches!(
            outcome,
            CommitOutcome::Stopped(StopRequest::Shutdown(_))
        ));
        assert!(self.admission.cycle_interrupted.get());
        assert!(!self.admission.state.should_shed_ingress());
        assert!(!abandoned.get(), "checkpoint worker must join");
        assert!(stored_checkpoint(&worker, &self.store).await.is_none());
        worker
            .stop(Instant::now() + Duration::from_secs(1))
            .await
            .expect("checkpoint worker stopped");
        Ok(TerminalState::default())
    }
}

/// Scenario: Hard pressure and recovery arrive during a delayed checkpoint write or its retry backoff.
/// Guarantees: Both wait phases apply admission updates, retain sticky interruption, and never checkpoint a failed write.
#[test]
fn checkpoint_write_and_retry_wait_apply_pressure() {
    for during_write in [true, false] {
        let directory = tempfile::tempdir_in(".").expect("checkpoint test directory");
        // The blocking store worker shares only its existing atomic fault-injection counters.
        let write = Arc::new(WriteControl {
            delay: if during_write {
                Duration::from_millis(100)
            } else {
                Duration::ZERO
            },
            attempts: AtomicUsize::new(0),
            completed: AtomicUsize::new(0),
            ..Default::default()
        });
        let mut store = CheckpointStore::new(
            directory.path(),
            "group",
            "pipeline",
            "pressure-probe",
            "source",
            "fingerprint".to_owned(),
        );
        let lease = SourceLease::acquire(store.lease_key()).expect("source lease");
        store.write_control = Some(Arc::clone(&write));
        let admission = Rc::new(poll_admission());
        let runtime = TestRuntime::<OtapPdata>::new();
        let wrapper = ReceiverWrapper::local(
            PressureCheckpointProbe {
                store,
                admission: Rc::clone(&admission),
            },
            test_node(runtime.config().name.clone()),
            Arc::new(NodeUserConfig::new_receiver_config(
                "urn:otel:receiver:pressure_probe",
            )),
            runtime.config(),
        );
        runtime
            .set_receiver(wrapper)
            .run_test(|_| async {})
            .run_validation_concurrent(move |ctx| async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while if during_write {
                        write.attempts.load(Ordering::SeqCst) == 0
                    } else {
                        write.completed.load(Ordering::SeqCst) == 0
                    } {
                        tokio::task::yield_now().await;
                    }
                    ctx.send_control_msg(pressure(2, MemoryPressureLevel::Hard))
                        .await
                        .expect("hard");
                    while !admission.state.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                    if during_write {
                        assert_eq!(write.completed.load(Ordering::SeqCst), 0);
                    } else {
                        assert_eq!(write.attempts.load(Ordering::SeqCst), 1);
                    }
                    ctx.send_control_msg(pressure(3, MemoryPressureLevel::Normal))
                        .await
                        .expect("normal");
                    while admission.state.should_shed_ingress() {
                        tokio::task::yield_now().await;
                    }
                    assert!(admission.cycle_interrupted.get());
                    ctx.send_control_msg(NodeControlMsg::Shutdown {
                        deadline: Instant::now() + Duration::from_secs(1),
                        reason: "pressure wait verified".to_owned(),
                    })
                    .await
                    .expect("shutdown");
                })
                .await
                .expect("checkpoint wait processes pressure");
            });
        drop(lease);
    }
}

#[path = "controller_scalar_tests.rs"]
mod scalar_tests;

#[path = "controller_snapshot_tests.rs"]
mod snapshot_tests;
