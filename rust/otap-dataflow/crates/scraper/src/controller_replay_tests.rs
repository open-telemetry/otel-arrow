// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_engine::message::Sender;
use otel_arrow_dfe_engine::shared::message::SharedSender;
use std::task::Poll;

fn replay_source(directory: &std::path::Path, source: &str) -> (CheckpointConfig, CheckpointStore) {
    (
        CheckpointConfig {
            directory: directory.to_string_lossy().into_owned(),
            on_nack: OnNack::Rewind,
            on_permanent_nack: OnPermanentNack::Pause,
            nack_backoff: Duration::from_millis(10),
            max_consecutive_failures: 3,
        },
        CheckpointStore::new(
            directory,
            "group",
            "pipeline",
            "replay",
            source,
            "fingerprint".into(),
        ),
    )
}

fn shared_output_effects() -> (
    local::EffectHandler<OtapPdata>,
    flume::Receiver<OtapPdata>,
    otel_arrow_dfe_engine::control::RuntimeCtrlMsgReceiver<OtapPdata>,
) {
    // A rendezvous MPMC channel cannot complete try_send or deliver until the
    // test explicitly receives. No extra thread or scheduler timing is needed.
    let (sender, receiver) = flume::bounded(0);
    let (runtime, requests) = otel_arrow_dfe_engine::control::runtime_ctrl_msg_channel(4);
    let (_reports, reporter) = MetricsReporter::create_new_and_receiver(16);
    (
        local::EffectHandler::new(
            test_node("shared_replay"),
            [("".into(), Sender::Shared(SharedSender::mpmc(sender)))]
                .into_iter()
                .collect(),
            None,
            runtime,
            reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        ),
        receiver,
        requests,
    )
}

/// Polls through real startup I/O, then receives the shared page without polling
/// the sender again, preserving the receive-before-send-completion boundary.
async fn receive_before_send_completion<F: Future<Output = Result<TerminalState, Error>>>(
    mut run: Pin<&mut F>,
    output: &flume::Receiver<OtapPdata>,
) -> OtapPdata {
    std::future::poll_fn(|cx| {
        match run.as_mut().poll(cx) {
            Poll::Pending => {}
            Poll::Ready(Err(error)) => panic!("receiver stopped before delivery: {error}"),
            Poll::Ready(Ok(_)) => panic!("receiver must stay alive"),
        }
        match output.try_recv() {
            Ok(page) => Poll::Ready(page),
            Err(flume::TryRecvError::Empty) => Poll::Pending,
            Err(error) => panic!("shared output closed: {error}"),
        }
    })
    .await
}

/// Scenario: Shared MPMC delivery yields an ACK before the blocked sender observes success,
/// with DrainIngress queued immediately before or after that ACK.
/// Guarantees: Only the pre-drain ACK is checkpointed, the original deadline is retained,
/// no further query runs, and bounded cleanup releases source ownership.
#[tokio::test]
async fn shared_blocked_send_checkpoints_only_pre_drain_ack() {
    for ack_first in [true, false] {
        let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
        let (config, store) = replay_source(directory.path(), "shared_drain");
        let joined = Rc::new(Cell::new(false));
        let fetched = Rc::new(RefCell::new(Vec::new()));
        let receiver = DatabaseReceiver::new(
            BacklogAdapter {
                inner: FakeAdapter {
                    shutdown_joined: Rc::clone(&joined),
                    lease_key: store.lease_key().to_path_buf(),
                },
                fetched: Rc::clone(&fetched),
                delay: Duration::ZERO,
                max_id: 3,
                release_query: None,
            },
            fake_query(&config),
            SourceBinding::acquire(store.clone()).expect("source binding"),
            config.nack_backoff,
            config.max_consecutive_failures,
            normal_admission(),
            None,
        );
        let (sender, controls) = Channel::new(4);
        let controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls)));
        let (effects, output, _requests) = shared_output_effects();
        let run = local::Receiver::start(Box::new(receiver), controls, effects);
        tokio::pin!(run);
        tokio::time::timeout(Duration::from_secs(30), async {
            let page = receive_before_send_completion(run.as_mut(), &output).await;
            let ack = NodeControlMsg::Ack(next_ack(AckMsg::new(page)).expect("ACK route").1);
            let deadline = Instant::now() + Duration::from_secs(5);
            let drain = NodeControlMsg::DrainIngress {
                deadline,
                reason: "shared send ordering".into(),
            };
            for control in if ack_first {
                [ack, drain]
            } else {
                [drain, ack]
            } {
                sender.send(control).expect("ordered feedback and drain");
            }
            let terminal = run.await.expect("drain completes");
            assert_eq!(terminal.deadline(), deadline);
        })
        .await
        .expect("shared drain and cleanup complete");
        assert_eq!(&*fetched.borrow(), &[0]);
        assert_eq!(
            store.read().expect("checkpoint"),
            ack_first.then(|| checkpoint(1, 1))
        );
        assert!(joined.get());
        drop(SourceLease::acquire(store.lease_key()).expect("lease released"));
    }
}

/// Scenario: Shared output is consumed before its sender resumes, with retryable or permanent
/// NACKs and duplicate feedback queued on either side of drain or immediate shutdown.
/// Guarantees: Only the first validated pre-drain NACK records its failure/refused outcome,
/// exactly once, without checkpoint writes, replay scheduling, further delivery, or lost cleanup.
#[tokio::test]
async fn shared_blocked_send_accounts_only_pre_drain_nack() {
    for permanent in [false, true] {
        for nack_first in [true, false] {
            for shutdown in [false, true] {
                let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
                let (mut config, store) = replay_source(directory.path(), "shared_nack_drain");
                config.on_permanent_nack = OnPermanentNack::Retry;
                let joined = Rc::new(Cell::new(false));
                let fetched = Rc::new(RefCell::new(Vec::new()));
                let pipeline = create_test_pipeline_context();
                let receiver = DatabaseReceiver::new(
                    BacklogAdapter {
                        inner: FakeAdapter {
                            shutdown_joined: Rc::clone(&joined),
                            lease_key: store.lease_key().to_path_buf(),
                        },
                        fetched: Rc::clone(&fetched),
                        delay: Duration::ZERO,
                        max_id: 3,
                        release_query: None,
                    },
                    fake_query(&config),
                    SourceBinding::acquire(store.clone()).expect("source binding"),
                    config.nack_backoff,
                    config.max_consecutive_failures,
                    normal_admission(),
                    Some(DatabaseReceiverMetrics::register(&pipeline)),
                );
                let (sender, controls) = Channel::new(8);
                let controls =
                    local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls)));
                let (effects, output, _requests) = shared_output_effects();
                let run = local::Receiver::start(Box::new(receiver), controls, effects);
                tokio::pin!(run);
                let terminal = tokio::time::timeout(Duration::from_secs(30), async {
                    let page = receive_before_send_completion(run.as_mut(), &output).await;
                    let nack = |permanent| {
                        let nack = if permanent {
                            NackMsg::new_permanent("refused", page.clone())
                        } else {
                            NackMsg::new("retryable", page.clone())
                        };
                        NodeControlMsg::Nack(next_nack(nack).expect("NACK route").1)
                    };
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let stop = if shutdown {
                        NodeControlMsg::Shutdown {
                            deadline,
                            reason: "shared NACK ordering".into(),
                        }
                    } else {
                        NodeControlMsg::DrainIngress {
                            deadline,
                            reason: "shared NACK ordering".into(),
                        }
                    };
                    let first = nack(permanent);
                    let duplicate = nack(!permanent);
                    for control in if nack_first {
                        [first, duplicate, stop]
                    } else {
                        [stop, first, duplicate]
                    } {
                        sender.send(control).expect("ordered feedback and stop");
                    }
                    let terminal = run.await.expect("stop completes");
                    assert_eq!(terminal.deadline(), deadline);
                    terminal
                })
                .await
                .expect("shared NACK stop and cleanup complete");
                let count = u64::from(nack_first && !shutdown);
                for (outcome, expected) in [
                    ("success", 0),
                    ("failure", if permanent { 0 } else { count }),
                    ("refused", if permanent { count } else { 0 }),
                ] {
                    assert_eq!(
                        attributed_counter(
                            terminal.metrics(),
                            "receiver.database.feedback",
                            "responses",
                            "outcome",
                            outcome,
                        ),
                        expected,
                        "permanent={permanent}, nack_first={nack_first}, shutdown={shutdown}, outcome={outcome}",
                    );
                }
                for outcome in ["success", "failure"] {
                    assert_eq!(
                        attributed_counter(
                            terminal.metrics(),
                            "receiver.database.checkpoints",
                            "writes",
                            "outcome",
                            outcome,
                        ),
                        0,
                    );
                }
                let operational = terminal
                    .metrics()
                    .iter()
                    .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                    .expect("operational snapshot");
                assert_eq!(snapshot_counter(operational, "replays"), 0);
                assert_eq!(snapshot_counter(operational, "retained.bytes"), 0);
                assert_eq!(&*fetched.borrow(), &[0], "no query after NACK");
                assert!(output.try_recv().is_err(), "no replay after stop");
                assert!(store.read().expect("checkpoint").is_none());
                assert!(joined.get());
                drop(SourceLease::acquire(store.lease_key()).expect("lease released"));
            }
        }
    }
}

/// Scenario: Instrumented shared output is consumed before ACK/NACK and drain are polled,
/// while its sender has not resumed bookkeeping, including an already-expired drain deadline.
/// Guarantees: Pre-drain feedback completes ready send accounting even at the cutoff;
/// a subsequent queued item exposes any negative depth hidden by gauge clamping.
#[tokio::test]
async fn pre_drain_feedback_completes_shared_send_accounting() {
    for (ack, expired) in [(true, false), (true, true), (false, false), (false, true)] {
        let (output_sender, mut output, snapshots) =
            otel_arrow_dfe_engine::testing::instrumented_shared_mpmc(1);
        let probe = output_sender.clone();
        let page = || {
            OtapPdata::new_todo_context(OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into())
        };
        probe.try_send(page()).expect("fill output");
        let (runtime, _requests) = otel_arrow_dfe_engine::control::runtime_ctrl_msg_channel(4);
        let (_reports, reporter) = MetricsReporter::create_new_and_receiver(16);
        let effects = local::EffectHandler::new(
            test_node("shared_accounting"),
            [("".into(), Sender::Shared(output_sender))]
                .into_iter()
                .collect(),
            None,
            runtime,
            reporter,
            otel_arrow_dfe_engine::testing::test_pipeline_runtime_services(),
        );
        let (sender, controls) = Channel::new(4);
        let mut controls =
            local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls)));
        let mut state =
            ReceiverState::new(checkpoint(0, 0), Instant::now(), CatchUpConfig::default());
        let calldata = [
            Context8u8::from(state.next_batch_id),
            Context8u8::from(7_u64),
        ]
        .into_iter()
        .collect();
        let mut metrics = None;
        let mut deferred = None;
        let stopping = StopState::default();
        let admission = poll_admission();
        let send = send_or_stop(
            page(),
            &mut controls,
            &effects,
            &mut state,
            &mut metrics,
            &stopping,
            &mut deferred,
            7,
            &admission,
        );
        tokio::pin!(send);
        std::future::poll_fn(|cx| {
            assert!(send.as_mut().poll(cx).is_pending(), "output is full");
            Poll::Ready(())
        })
        .await;
        drop(output.try_recv().expect("remove filler"));
        let delivered = output
            .try_recv()
            .expect("receive blocked send without polling sender");
        let feedback = if ack {
            let mut ack = AckMsg::new(delivered);
            ack.unwind.route.calldata = calldata;
            NodeControlMsg::Ack(ack)
        } else {
            let mut nack = NackMsg::new("temporary", delivered);
            nack.unwind.route.calldata = calldata;
            NodeControlMsg::Nack(nack)
        };
        sender.send(feedback).expect("pre-drain feedback");
        let now = Instant::now();
        let deadline = if expired {
            now - Duration::from_secs(1)
        } else {
            now + Duration::from_secs(5)
        };
        sender
            .send(NodeControlMsg::DrainIngress {
                deadline,
                reason: "shared accounting".into(),
            })
            .expect("drain after feedback");
        assert!(matches!(
            send.await.expect("send completes"),
            SendOutcome::Sent
        ));
        assert!(
            matches!(stopping.request.get(), Some(StopRequest::Drain(recorded)) if recorded == deadline)
        );
        probe.try_send(page()).expect("queue subsequent item");
        let snapshots = snapshots();
        let depth = snapshots
            .iter()
            .find(|snapshot| {
                snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .any(|metric| metric.name == "queue.depth")
            })
            .expect("receiver depth");
        assert_eq!(
            (
                snapshot_counter(depth, "queue.depth"),
                attributed_counter(
                    &snapshots,
                    "channel.sender",
                    "messages",
                    "outcome",
                    "success"
                )
            ),
            (1, 3),
            "subsequent queue depth and successful sends must include completed delivery",
        );
    }
}

/// Scenario: Synthetic matching ACK/NACK feedback precedes drain while a shared rendezvous send
/// is unresolved, either still connected or disconnected before the drain is polled.
/// Guarantees: Feedback alone never reports send success; closure propagates an error and
/// pending output stops at the inherited cutoff without extending the drain budget.
#[tokio::test(start_paused = true)]
async fn pre_drain_feedback_does_not_hide_unresolved_or_failed_send() {
    for (ack, disconnect) in [(true, false), (true, true), (false, false), (false, true)] {
        let (effects, output, _requests) = shared_output_effects();
        let (sender, controls) = Channel::new(4);
        let mut controls =
            local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls)));
        let mut state =
            ReceiverState::new(checkpoint(0, 0), Instant::now(), CatchUpConfig::default());
        let calldata = [
            Context8u8::from(state.next_batch_id),
            Context8u8::from(7_u64),
        ]
        .into_iter()
        .collect();
        let mut metrics = None;
        let mut deferred = None;
        let stopping = StopState::default();
        let admission = poll_admission();
        let pdata = OtapPdata::new_todo_context(
            OtlpProtoBytes::ExportLogsRequest(Vec::new().into()).into(),
        );
        let send = send_or_stop(
            pdata,
            &mut controls,
            &effects,
            &mut state,
            &mut metrics,
            &stopping,
            &mut deferred,
            7,
            &admission,
        );
        tokio::pin!(send);
        std::future::poll_fn(|cx| {
            assert!(
                send.as_mut().poll(cx).is_pending(),
                "receiver has not consumed"
            );
            Poll::Ready(())
        })
        .await;
        let _output = if disconnect {
            drop(output);
            None
        } else {
            Some(output)
        };
        sender
            .send(feedback_message(ack, calldata))
            .expect("synthetic feedback");
        let now = tokio::time::Instant::now().into_std();
        let deadline = now + Duration::from_secs(30);
        // Model a cutoff inherited from an earlier stop phase, stricter than
        // the new drain request. Tokio's paused clock controls only the wait.
        let cutoff = now + Duration::from_secs(1);
        stopping.wait_deadline.set(Some(cutoff));
        sender
            .send(NodeControlMsg::DrainIngress {
                deadline,
                reason: "unresolved shared send".into(),
            })
            .expect("drain");
        if disconnect {
            assert!(send.await.is_err(), "closed output cannot become Sent");
        } else {
            std::future::poll_fn(|cx| {
                assert!(
                    send.as_mut().poll(cx).is_pending(),
                    "feedback cannot prove synthetic delivery"
                );
                Poll::Ready(())
            })
            .await;
            assert_eq!(stopping.wait_deadline.get(), Some(cutoff));
            let until_cutoff = tokio::time::Instant::from_std(cutoff)
                .saturating_duration_since(tokio::time::Instant::now());
            tokio::time::advance(until_cutoff).await;
            assert!(
                matches!(send.await.expect("bounded stop"), SendOutcome::Stopped(StopRequest::Drain(recorded)) if recorded == deadline)
            );
        }
        assert_eq!(stopping.wait_deadline.get(), Some(cutoff));
    }
}

/// Scenario: A matching ACK starts a gated failing checkpoint, then waits for retry.
/// Guarantees: Both replay and ACK payload ownership are released during storage I/O and
/// backoff, the gauge is zero, SQL stays gated, and duplicate feedback cannot restart delivery.
#[tokio::test]
async fn ack_releases_retained_bytes_before_checkpoint_retry() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    let (mut config, mut store) = replay_source(directory.path(), "release_before_checkpoint");
    config.nack_backoff = Duration::from_secs(60);
    let (release, gate) = sync_channel(1);
    let write = Arc::new(WriteControl {
        gate_reply_at: 1,
        reply_gate: std::sync::Mutex::new(Some(gate)),
        ..Default::default()
    });
    store.write_control = Some(Arc::clone(&write));
    let joined = Rc::new(Cell::new(false));
    let fetched = Rc::new(RefCell::new(Vec::new()));
    let pipeline = create_test_pipeline_context();
    let receiver = DatabaseReceiver::new(
        BacklogAdapter {
            inner: FakeAdapter {
                shutdown_joined: Rc::clone(&joined),
                lease_key: store.lease_key().to_path_buf(),
            },
            fetched: Rc::clone(&fetched),
            delay: Duration::ZERO,
            max_id: 3,
            release_query: None,
        },
        fake_query(&config),
        SourceBinding::acquire(store.clone()).expect("source binding"),
        config.nack_backoff,
        config.max_consecutive_failures,
        normal_admission(),
        Some(DatabaseReceiverMetrics::register(&pipeline)),
    );
    let (sender, controls) = Channel::new(8);
    let controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls)));
    let (effects, output, _requests) = shared_output_effects();
    let run = local::Receiver::start(Box::new(receiver), controls, effects);
    tokio::pin!(run);
    tokio::time::timeout(Duration::from_secs(30), async {
        let page = receive_before_send_completion(run.as_mut(), &output).await;
        let payload = page
            .payload_ref()
            .encoded_bytes()
            .expect("encoded page")
            .clone();
        let ack = next_ack(AckMsg::new(page)).expect("ACK route").1;
        let calldata = ack.unwind.route.calldata.clone();
        sender.send(NodeControlMsg::Ack(ack)).expect("ACK");
        let driver = async {
            write.reply_ready.notified().await;
            // Real worker I/O is coordinated at its gate. Telemetry replies are
            // control-processing barriers, not assumptions about elapsed time.
            let mut failed = false;
            for during_retry in [false, true] {
                while !during_retry || !failed {
                    sender
                        .send(feedback_message(true, calldata.clone()))
                        .expect("duplicate ACK");
                    sender
                        .send(feedback_message(false, CallData::new()))
                        .expect("stale NACK");
                    let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                    sender
                        .send(NodeControlMsg::CollectTelemetry {
                            metrics_reporter: reporter,
                        })
                        .expect("telemetry barrier");
                    let mut snapshots = Vec::new();
                    while let Ok(snapshot) = reports.recv_async().await {
                        snapshots.push(snapshot);
                    }
                    let operational = snapshots
                        .iter()
                        .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                        .expect("operational snapshot");
                    assert_eq!(snapshot_counter(operational, "retained.bytes"), 0);
                    assert!(
                        payload.is_unique(),
                        "drop replay and feedback payloads before checkpoint I/O"
                    );
                    assert_eq!(&*fetched.borrow(), &[0], "ACK cannot bypass checkpoint");
                    assert!(output.try_recv().is_err(), "no replay during checkpoint");
                    failed |= attributed_counter(
                        &snapshots,
                        "receiver.database.checkpoints",
                        "writes",
                        "outcome",
                        "failure",
                    ) == 1;
                    if !during_retry {
                        break;
                    }
                }
                if !during_retry {
                    release.send(()).expect("release failed write");
                }
            }
            assert!(failed, "observed the retry backoff after a failed write");
            sender
                .send(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(5),
                    reason: "stop checkpoint retry".into(),
                })
                .expect("shutdown");
        };
        let (terminal, ()) = tokio::join!(&mut run, driver);
        let _terminal = terminal.expect("checkpoint retry stops cleanly");
    })
    .await
    .expect("checkpoint release and cleanup complete");
    assert_eq!(write.attempts.load(Ordering::SeqCst), 1);
    assert!(store.read().expect("checkpoint").is_none());
    assert!(joined.get());
    drop(SourceLease::acquire(store.lease_key()).expect("lease released"));
}

/// Scenario: Repeated retryable NACKs arrive for the same retained page.
/// Guarantees: Backoff doubles up to its cap, honors longer configured delays,
/// and resets only after durable progress or a separate permanent-rejection policy.
#[tokio::test(start_paused = true)]
async fn retained_replay_backoff_caps_and_resets() {
    for initial in [Duration::from_secs(1), Duration::from_secs(60)] {
        let now = tokio::time::Instant::now().into_std();
        let mut state = ReceiverState::new(checkpoint(0, 0), now, CatchUpConfig::default());
        state.send_test_page(checkpoint(0, 1).cursor);
        state.retained.as_mut().unwrap().backoff.next = initial;
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            let delay = state
                .nack(state.pending_id().unwrap(), now, initial)
                .unwrap();
            assert_eq!(delay, Duration::from_secs(seconds).max(initial));
            let started = tokio::time::Instant::now();
            poll_due((started + delay).into_std(), true).await;
            assert_eq!(started.elapsed(), delay);
            state.record_sent();
        }
        state.commit(checkpoint(1, 1));
        state.send_test_page(checkpoint(0, 2).cursor);
        state.retained.as_mut().unwrap().backoff.next = initial;
        assert_eq!(
            state.nack(state.pending_id().unwrap(), now, initial),
            Some(initial)
        );
        state.record_sent();
        assert_eq!(
            state.nack(state.pending_id().unwrap(), now, initial),
            Some((initial * 2).min(RETRY_MAX.max(initial)))
        );
        assert_eq!(state.reject(OnPermanentNack::Pause, now), None);
        assert!(state.retained.is_none());
    }
}

fn run_retained_replay(shutdown_in_backoff: bool) {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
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
        "retained",
        "source",
        "fingerprint".into(),
    );
    let fetched = Rc::new(RefCell::new(Vec::new()));
    let joined = Rc::new(Cell::new(false));
    let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
    let admission = normal_admission();
    let receiver = DatabaseReceiver::new(
        BacklogAdapter {
            inner: FakeAdapter {
                shutdown_joined: Rc::clone(&joined),
                lease_key: store.lease_key().to_path_buf(),
            },
            fetched: Rc::clone(&fetched),
            delay: Duration::ZERO,
            max_id: 3,
            release_query: None,
        },
        query_with_polling(
            &config,
            Duration::from_secs(60),
            Some(CatchUpConfig {
                max_pages: 1,
                max_duration: Duration::from_secs(1),
            }),
        ),
        SourceBinding::acquire(store.clone()).expect("source binding"),
        config.nack_backoff,
        config.max_consecutive_failures,
        admission,
        Some(DatabaseReceiverMetrics::register(&pipeline)),
    );
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        receiver,
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:retained_test",
        )),
        runtime.config(),
    );
    let queries = Rc::clone(&fetched);
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                // Startup and first encoding use real worker I/O. Pause only the
                // timer-only replay phase, then resume before checkpoint/cleanup I/O.
                let mut pdata = ctx.recv().await.expect("first page");
                let original = pdata
                    .payload_ref()
                    .encoded_bytes()
                    .expect("OTLP bytes")
                    .clone();
                let (_, stale_ack) = next_ack(AckMsg::new(pdata.clone())).expect("original ACK");
                tokio::time::pause();
                for attempt in 0..3 {
                    let (_, nack) =
                        next_nack(NackMsg::new("temporary", pdata)).expect("NACK route");
                    assert_eq!(
                        batch_id_from_call_data(
                            &nack.unwind.route.calldata,
                            u64::from(nack.unwind.route.calldata[1])
                        ),
                        Some(attempt + 1),
                    );
                    let started = tokio::time::Instant::now();
                    ctx.send_control_msg(NodeControlMsg::Nack(nack.clone()))
                        .await
                        .expect("NACK");
                    // Duplicate NACKs must not add another schedule or extend backoff.
                    ctx.send_control_msg(NodeControlMsg::Nack(nack))
                        .await
                        .expect("duplicate NACK");
                    ctx.send_control_msg(NodeControlMsg::Ack(stale_ack.clone()))
                        .await
                        .expect("stale ACK");
                    let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                    ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                        metrics_reporter: reporter,
                    })
                    .await
                    .expect("feedback barrier");
                    let mut snapshots = Vec::new();
                    while let Ok(snapshot) = reports.recv_async().await {
                        snapshots.push(snapshot);
                    }
                    let snapshot = snapshots
                        .iter()
                        .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                        .expect("feedback processed");
                    assert_eq!(
                        snapshot_counter(snapshot, "retained.bytes"),
                        original.len() as u64
                    );
                    assert_eq!(snapshot_counter(snapshot, "stale.feedback"), 2);
                    assert_eq!(
                        attributed_counter(
                            &snapshots,
                            "receiver.database.feedback",
                            "responses",
                            "outcome",
                            "failure",
                        ),
                        1,
                    );
                    assert_eq!(
                        attributed_counter(
                            &snapshots,
                            "receiver.database.feedback",
                            "responses",
                            "outcome",
                            "success",
                        ),
                        0,
                    );
                    assert_eq!(
                        attributed_counter(
                            &snapshots,
                            "receiver.pulled",
                            "attempts",
                            "outcome",
                            "success",
                        ),
                        u64::from(attempt == 0),
                        "replay is not another database collection",
                    );
                    assert_eq!(&*queries.borrow(), &[0]);
                    if shutdown_in_backoff {
                        tokio::time::resume();
                        ctx.send_control_msg(NodeControlMsg::Shutdown {
                            deadline: Instant::now() + Duration::from_secs(5),
                            reason: "stop retained backoff".into(),
                        })
                        .await
                        .expect("shutdown");
                        assert!(ctx.recv().await.is_err(), "shutdown must not replay");
                        return;
                    }
                    if attempt == 0 {
                        ctx.send_control_msg(pressure(2, MemoryPressureLevel::Hard))
                            .await
                            .expect("hard");
                        ctx.send_control_msg(pressure(1, MemoryPressureLevel::Normal))
                            .await
                            .expect("stale normal");
                        let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                        ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                            metrics_reporter: reporter,
                        })
                        .await
                        .expect("pressure barrier");
                        while reports.recv_async().await.is_ok() {}
                        assert_eq!(&*queries.borrow(), &[0], "pressure must not re-query");
                    }
                    pdata = ctx.recv().await.expect("retained replay");
                    assert!(started.elapsed() >= Duration::from_millis(10 << attempt));
                    let replay = pdata.payload_ref().encoded_bytes().expect("replay bytes");
                    assert_eq!(replay.as_ref(), original.as_ref());
                    assert_eq!(
                        replay.as_ptr(),
                        original.as_ptr(),
                        "reuse the encoded allocation"
                    );
                    assert_page_id(&pdata, 1);
                    assert_eq!(&*queries.borrow(), &[0], "replay must not execute SQL");
                }
                // Old feedback remains invalid after a fresh attempt is sent.
                ctx.send_control_msg(NodeControlMsg::Ack(stale_ack))
                    .await
                    .expect("old ACK");
                let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter,
                })
                .await
                .expect("stale barrier");
                let mut snapshots = Vec::new();
                while let Ok(snapshot) = reports.recv_async().await {
                    snapshots.push(snapshot);
                }
                let snapshot = snapshots
                    .iter()
                    .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                    .expect("stale metrics");
                assert_eq!(snapshot_counter(snapshot, "stale.feedback"), 1);
                assert_eq!(
                    attributed_counter(
                        &snapshots,
                        "receiver.database.feedback",
                        "responses",
                        "outcome",
                        "success",
                    ),
                    0,
                );
                tokio::time::resume();
                let (_, ack) = next_ack(AckMsg::new(pdata)).expect("replay ACK");
                ctx.send_control_msg(NodeControlMsg::Ack(ack))
                    .await
                    .expect("commit candidate");
                let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                ctx.send_control_msg(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter,
                })
                .await
                .expect("ACK release barrier");
                let mut snapshots = Vec::new();
                while let Ok(snapshot) = reports.recv_async().await {
                    snapshots.push(snapshot);
                }
                let operational = snapshots
                    .iter()
                    .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                    .expect("ACK metrics");
                assert_eq!(snapshot_counter(operational, "retained.bytes"), 0);
                assert_eq!(
                    attributed_counter(
                        &snapshots,
                        "receiver.database.feedback",
                        "responses",
                        "outcome",
                        "success",
                    ),
                    1,
                );
                assert_eq!(&*queries.borrow(), &[0], "Hard still gates new SQL");
                ctx.send_control_msg(NodeControlMsg::Shutdown {
                    deadline: Instant::now() + Duration::from_secs(5),
                    reason: "accepted retained page".into(),
                })
                .await
                .expect("shutdown");
                assert!(ctx.recv().await.is_err(), "no extra query after final ACK");
            })
            .await
            .expect("retained replay and cleanup complete");
        });
    assert_eq!(&*fetched.borrow(), &[0]);
    let saved = store.read().expect("checkpoint");
    if shutdown_in_backoff {
        assert!(saved.is_none());
    } else {
        assert_eq!(
            saved,
            Some(checkpoint(1, 1)),
            "commit the original candidate"
        );
    }
    assert!(joined.get());
    drop(SourceLease::acquire(store.lease_key()).expect("lease released after cleanup"));
}

/// Scenario: Repeated NACKs and stale ACKs interleave with enforced memory pressure.
/// Guarantees: One encoded allocation and candidate survive, SQL runs once, attempts get
/// fresh IDs, replay does not add collection attempts, exponential delays apply,
/// and only the final matching ACK commits and releases the page while Hard stays active.
#[test]
fn retained_replay_survives_repeated_nacks_stale_acks_and_pressure() {
    run_retained_replay(false);
}

/// Scenario: Shutdown arrives while a retained page is waiting for its retry deadline.
/// Guarantees: No replay or checkpoint occurs and joined cleanup releases source ownership.
#[test]
fn retained_replay_shutdown_during_backoff() {
    run_retained_replay(true);
}
