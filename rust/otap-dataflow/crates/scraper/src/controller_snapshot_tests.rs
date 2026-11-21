// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

fn snapshot_state(now: Instant) -> ReceiverState {
    ReceiverState::new(
        CheckpointState {
            revision: 0,
            cursor: Cursor::Snapshot,
        },
        now,
        CatchUpConfig::default(),
    )
}

/// Scenario: A snapshot is acknowledged with ample catch-up budget, with or without an output stall.
/// Guarantees: A full polling interval follows commit instead of immediately repeating the full query.
#[test]
fn snapshot_commit_always_ends_the_cycle() {
    let now = Instant::now();
    let interval = Duration::from_secs(60);
    for output_stalled in [false, true] {
        let mut state = snapshot_state(now);
        state.begin_poll(now);
        assert!(!state.can_continue_cycle(now));
        state.send_test_page(Cursor::Snapshot);
        assert!(!state.can_poll());
        state.commit(CheckpointState {
            revision: 1,
            cursor: Cursor::Snapshot,
        });
        state.schedule_after_commit(interval, now, false, output_stalled);
        assert_eq!(state.next_poll, now + interval);
        assert!(state.cycle.is_none());
        assert!(state.can_poll());
    }
}

/// Scenario: A snapshot receives stale feedback, a retryable NACK, then a permanent rejection.
/// Guarantees: No feedback advances its revision before durable commit and permanent rejection pauses the source.
#[test]
fn snapshot_feedback_preserves_uncommitted_state() {
    let now = Instant::now();
    let mut state = snapshot_state(now);
    state.send_test_page(Cursor::Snapshot);
    assert!(state.ack_candidate(2).is_none());
    assert!(state.nack(2, now, Duration::from_secs(1)).is_none());
    assert_eq!(state.revision, 0);
    let retry_at = now + Duration::from_secs(1);
    state.retained.as_mut().unwrap().backoff.next = Duration::from_secs(1);
    assert_eq!(
        state.nack(1, now, Duration::from_secs(1)),
        Some(Duration::from_secs(1))
    );
    assert_eq!(state.next_poll, retry_at);
    state.send_test_page(Cursor::Snapshot);
    assert!(state.ack_candidate(1).is_none());
    assert_eq!(state.pending_id(), Some(2));
    assert_eq!(state.revision, 0);
    assert_eq!(state.reject(OnPermanentNack::Pause, now), None);
    assert!(!state.can_poll());
    assert_eq!(state.revision, 0);
}

/// Scenario: A snapshot adapter reports a deterministic source-local failure.
/// Guarantees: Polling pauses without pending work or checkpoint advancement.
#[test]
fn snapshot_source_pause_preserves_committed_state() {
    let now = Instant::now();
    let mut state = snapshot_state(now);
    state.begin_poll(now);
    state.pause_source();
    assert!(!state.can_poll());
    assert!(state.pending_id().is_none());
    assert!(state.cycle.is_none());
    assert_eq!(state.revision, 0);
    assert_eq!(state.committed, Cursor::Snapshot);
    assert!(should_pause_encoding_error(
        &crate::database::OtlpMappingError::SnapshotByteLimit { limit: 4096 }
    ));
}

/// Scenario: A snapshot page repeats its no-position marker or an adapter returns a keyset cursor.
/// Guarantees: No artificial row ordering is required, but mixing checkpoint modes fails closed.
#[test]
fn snapshot_progress_requires_only_matching_mode() {
    let page = |cursor| QueryPage {
        completion: crate::database::QueryCompletion::Complete,
        columns: vec![],
        rows: vec![CursorRow {
            row: Row { values: vec![] },
            cursor,
        }],
    };
    assert!(ensure_page_advanced(&Cursor::Snapshot, &page(Cursor::Snapshot)).is_ok());
    let key = Cursor::Scalar(crate::database::ScalarValue::Int64(1));
    assert!(ensure_page_advanced(&Cursor::Snapshot, &page(key.clone())).is_err());
    assert!(ensure_page_advanced(&key, &page(Cursor::Snapshot)).is_err());
}

/// Scenario: An adapter reports complete or incomplete snapshots, with zero or multiple rows.
/// Guarantees: Only proven-complete snapshots reach encoding, even when an incomplete page is empty.
#[test]
fn snapshot_progress_requires_explicit_completion() {
    use crate::database::QueryCompletion;

    for completion in [QueryCompletion::Complete, QueryCompletion::Incomplete] {
        for count in [0, 2] {
            let page = QueryPage {
                completion,
                columns: vec![],
                rows: (0..count)
                    .map(|_| CursorRow {
                        row: Row { values: vec![] },
                        cursor: Cursor::Snapshot,
                    })
                    .collect(),
            };
            let result = ensure_page_advanced(&Cursor::Snapshot, &page);
            match completion {
                QueryCompletion::Complete => assert!(result.is_ok()),
                QueryCompletion::Incomplete => {
                    assert!(matches!(result, Err(ProgressError::IncompleteSnapshot)));
                }
            }
        }
    }
}

/// Scenario: An incremental query defers rows at a row or byte boundary.
/// Guarantees: Incomplete keyset pages remain deliverable and retain strict cursor validation.
#[test]
fn incomplete_keyset_pages_preserve_progress_checks() {
    use crate::database::{QueryCompletion, ScalarValue};

    let committed = Cursor::Scalar(ScalarValue::Int64(1));
    let mut page = QueryPage {
        completion: QueryCompletion::Incomplete,
        columns: vec![],
        rows: vec![CursorRow {
            row: Row { values: vec![] },
            cursor: Cursor::Scalar(ScalarValue::Int64(2)),
        }],
    };
    assert!(ensure_page_advanced(&committed, &page).is_ok());
    page.rows[0].cursor = committed.clone();
    assert!(matches!(
        ensure_page_advanced(&committed, &page),
        Err(ProgressError::NonAdvancingCursor)
    ));
}

/// Scenario: A scalar or composite query returns no rows while declaring the page incomplete.
/// Guarantees: Zero progress is rejected instead of being scheduled as successful exhaustion.
#[test]
fn empty_incomplete_keysets_cannot_signal_exhaustion() {
    let cursors = [
        Cursor::Scalar(crate::database::ScalarValue::Int64(1)),
        Cursor::composite("2026-01-01T00:00:00Z".into(), 1),
    ];
    let mut page = QueryPage {
        completion: crate::database::QueryCompletion::Incomplete,
        columns: vec![],
        rows: vec![],
    };
    let results = cursors
        .iter()
        .map(|cursor| ensure_page_advanced(cursor, &page))
        .collect::<Vec<_>>();
    assert!(
        results
            .iter()
            .all(|result| matches!(result, Err(ProgressError::NonAdvancingCursor))),
        "empty incomplete keysets must not signal exhaustion: {results:?}"
    );
    page.completion = crate::database::QueryCompletion::Complete;
    for cursor in cursors {
        assert!(ensure_page_advanced(&cursor, &page).is_ok());
    }
}

struct SnapshotAdapter {
    observed: Rc<RefCell<Vec<Cursor>>>,
}

#[async_trait(?Send)]
impl DriverAdapter for SnapshotAdapter {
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
        Ok(())
    }

    async fn validate_query(
        &mut self,
        query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        assert!(matches!(
            query.watermark(),
            crate::database::CompiledWatermark::Snapshot
        ));
        Ok(vec![ColumnMetadata {
            name: "BODY".into(),
            source_type: "VARCHAR2".into(),
            nullable: true,
        }])
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        cursor: &Cursor,
        _on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        assert_eq!(cursor, &Cursor::Snapshot);
        self.observed.borrow_mut().push(cursor.clone());
        Ok(QueryPage {
            completion: crate::database::QueryCompletion::Complete,
            columns: self.validate_query(query).await?,
            rows: [
                CellValue::Null,
                CellValue::String("same".into()),
                CellValue::String("same".into()),
            ]
            .into_iter()
            .map(|value| CursorRow {
                row: Row {
                    values: vec![value],
                },
                cursor: Cursor::Snapshot,
            })
            .collect(),
        })
    }
}

struct PausingSnapshotAdapter {
    executions: Rc<Cell<usize>>,
    shutdown: Rc<Cell<bool>>,
    result: SnapshotCollection,
}

#[derive(Clone, Copy)]
enum SnapshotCollection {
    QueryFailure,
    EncodingFailure,
    Empty,
}

#[async_trait(?Send)]
impl DriverAdapter for PausingSnapshotAdapter {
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

    fn should_pause_source(_error: &Self::Error) -> bool {
        true
    }

    async fn reconnect(&mut self, _query: &CompiledQuery) -> Result<(), Self::Error> {
        panic!("source-pausing errors must not reconnect");
    }

    async fn validate_query(
        &mut self,
        _query: &CompiledQuery,
    ) -> Result<Vec<ColumnMetadata>, Self::Error> {
        Ok(vec![ColumnMetadata {
            name: "BODY".into(),
            source_type: "VARCHAR2".into(),
            nullable: true,
        }])
    }

    async fn execute(
        &mut self,
        query: &CompiledQuery,
        _cursor: &Cursor,
        _on_failure: &dyn Fn(),
    ) -> Result<QueryPage, Self::Error> {
        self.executions.set(self.executions.get() + 1);
        match self.result {
            SnapshotCollection::QueryFailure => Err(TestCancellationError),
            SnapshotCollection::EncodingFailure | SnapshotCollection::Empty => Ok(QueryPage {
                completion: crate::database::QueryCompletion::Complete,
                columns: self.validate_query(query).await?,
                rows: if matches!(self.result, SnapshotCollection::Empty) {
                    Vec::new()
                } else {
                    vec![CursorRow {
                        row: Row {
                            values: vec![CellValue::String("x".repeat(8192))],
                        },
                        cursor: Cursor::Snapshot,
                    }]
                },
            }),
        }
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.shutdown.set(true);
        Ok(())
    }
}

/// Scenario: Snapshot collection fails during execution or encoding, or returns a valid empty page.
/// Guarantees: Each accepted collection records one terminal outcome before shutdown without output
/// or checkpoint changes; source-local failures pause while empty results succeed.
#[test]
fn snapshot_collection_counts_empty_and_preparation_failures() {
    for result in [
        SnapshotCollection::QueryFailure,
        SnapshotCollection::EncodingFailure,
        SnapshotCollection::Empty,
    ] {
        run_snapshot_collection(result);
    }
}

fn run_snapshot_collection(result: SnapshotCollection) {
    let directory = tempfile::tempdir_in(".").expect("state directory");
    let store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "snapshot-pause",
        "source",
        "snapshot-config".into(),
    );
    let policy = CheckpointConfig {
        directory: directory.path().to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(1),
        max_consecutive_failures: 2,
    };
    let query = CompiledQuery::compile(
        "SELECT BODY FROM EVENTS".into(),
        PollingConfig {
            interval: if matches!(result, SnapshotCollection::Empty) {
                Duration::from_secs(60)
            } else {
                Duration::from_millis(10)
            },
            timeout: Duration::from_secs(1),
            max_rows_per_poll: 10,
            fetch_size_rows: 10,
            max_batch_bytes: 4096,
            catch_up: CatchUpConfig::default(),
        },
        &WatermarkConfig::Snapshot {},
        &policy,
        OutputConfig::default(),
    )
    .expect("snapshot query");
    let executions = Rc::new(Cell::new(0));
    let shutdown = Rc::new(Cell::new(false));
    let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
    let receiver = DatabaseReceiver::new(
        PausingSnapshotAdapter {
            executions: Rc::clone(&executions),
            shutdown: Rc::clone(&shutdown),
            result,
        },
        query,
        SourceBinding::acquire(store.clone()).expect("source lease"),
        policy.nack_backoff,
        policy.max_consecutive_failures,
        normal_admission(),
        Some(DatabaseReceiverMetrics::register(&pipeline)),
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:snapshot_pause_test",
        )),
        runtime.config(),
    );
    let observed_executions = Rc::clone(&executions);
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                    ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                        metrics_reporter: reporter,
                    })
                    .await
                    .expect("collection metrics");
                    let mut snapshots = Vec::new();
                    while let Ok(snapshot) = reports.recv_async().await {
                        snapshots.push(snapshot);
                    }
                    let success = attributed_counter(
                        &snapshots,
                        "receiver.pulled",
                        "attempts",
                        "outcome",
                        "success",
                    );
                    let failure = attributed_counter(
                        &snapshots,
                        "receiver.pulled",
                        "attempts",
                        "outcome",
                        "failure",
                    );
                    if success + failure > 0 {
                        assert_eq!(
                            success,
                            u64::from(matches!(result, SnapshotCollection::Empty))
                        );
                        assert_eq!(
                            failure,
                            u64::from(!matches!(result, SnapshotCollection::Empty))
                        );
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("completed snapshot attempt");
            assert_eq!(observed_executions.get(), 1);
            assert!(
                tokio::time::timeout(Duration::from_millis(30), ctx.recv())
                    .await
                    .is_err(),
                "paused source stays alive without emitting a partial snapshot"
            );
            assert_eq!(observed_executions.get(), 1, "paused source does not retry");
            ctx.send_control_msg(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(1),
                reason: "stop paused snapshot source".into(),
            })
            .await
            .expect("shutdown");
            assert!(
                tokio::time::timeout(Duration::from_secs(5), ctx.recv())
                    .await
                    .expect("receiver stops")
                    .is_err(),
                "shutdown closes the paused receiver"
            );
        });
    assert!(shutdown.get());
    assert_eq!(store.read().expect("checkpoint"), None);
    drop(SourceLease::acquire(store.lease_key()).expect("source can restart"));
}

fn snapshot_session(store: &CheckpointStore, nack_first: bool, ack_count: usize) -> usize {
    let policy = CheckpointConfig {
        directory: "./state".into(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(1),
        max_consecutive_failures: 2,
    };
    let query = CompiledQuery::compile(
        "SELECT BODY FROM EVENTS".into(),
        PollingConfig {
            interval: Duration::from_millis(10),
            timeout: Duration::from_secs(1),
            max_rows_per_poll: 10,
            fetch_size_rows: 10,
            max_batch_bytes: 4096,
            catch_up: CatchUpConfig::default(),
        },
        &WatermarkConfig::Snapshot {},
        &policy,
        OutputConfig::default(),
    )
    .expect("snapshot query");
    let observed = Rc::new(RefCell::new(Vec::new()));
    let receiver = DatabaseReceiver::new(
        SnapshotAdapter {
            observed: Rc::clone(&observed),
        },
        query,
        SourceBinding::acquire(store.clone()).expect("source lease"),
        policy.nack_backoff,
        policy.max_consecutive_failures,
        normal_admission(),
        None,
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:database_test",
        )),
        runtime.config(),
    );
    let before = store
        .read()
        .expect("read")
        .map_or(0, |state| state.revision);
    let feedback_store = store.clone();
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            let mut original = None;
            if nack_first {
                let pdata = ctx.recv().await.expect("initial snapshot");
                original = pdata.payload_ref().encoded_bytes().cloned();
                assert_eq!(
                    feedback_store
                        .read()
                        .expect("no speculative commit")
                        .map_or(0, |s| s.revision),
                    before
                );
                let (_, nack) =
                    next_nack(NackMsg::new("retry snapshot", pdata)).expect("NACK route");
                ctx.send_control_msg(NodeControlMsg::Nack(nack))
                    .await
                    .expect("NACK");
            }
            for page in 0..ack_count {
                let pdata = ctx.recv().await.expect("full snapshot");
                if page == 0
                    && let Some(original) = original.as_ref()
                {
                    let bytes = pdata.payload_ref().encoded_bytes().expect("OTLP replay");
                    assert_eq!(bytes.as_ref(), original.as_ref());
                    assert_eq!(bytes.as_ptr(), original.as_ptr(), "reuse snapshot encoding");
                }
                let (_, ack) = next_ack(AckMsg::new(pdata)).expect("ACK route");
                ctx.send_control_msg(NodeControlMsg::Ack(ack))
                    .await
                    .expect("ACK");
            }
            ctx.send_control_msg(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(2),
                reason: "snapshot verification complete".into(),
            })
            .await
            .expect("shutdown");
        });
    Rc::try_unwrap(observed)
        .expect("adapter released")
        .into_inner()
        .len()
}

/// Scenario: Full snapshots are NACKed, retried, acknowledged twice, and polled again after restart.
/// Guarantees: NACK replay reuses the full encoded observation without querying again, and durable revisions count accepted snapshots.
#[test]
fn snapshot_runtime_retries_and_restarts_without_column_tracking() {
    let directory = tempfile::tempdir_in(".").expect("state directory");
    let store = CheckpointStore::new(
        directory.path(),
        "group",
        "pipeline",
        "snapshot",
        "source",
        "snapshot-config".into(),
    );
    assert_eq!(snapshot_session(&store, true, 2), 2);
    let saved = store.read().expect("read").expect("committed snapshot");
    assert_eq!(saved.revision, 2);
    assert_eq!(saved.cursor, Cursor::Snapshot);
    assert_eq!(snapshot_session(&store, false, 1), 1);
    let saved = store.read().expect("restart read").expect("next snapshot");
    assert_eq!(saved.revision, 3);
    assert_eq!(saved.cursor, Cursor::Snapshot);
}
