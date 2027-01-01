// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationStop {
    Drain,
    Shutdown,
    ClosedControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreparationCleanup {
    Confirmed,
    Failed,
    Deadline,
}

struct PreparationPauseProbe {
    receiver: DatabaseReceiver<RecoveryAdapter>,
    controls: local::ControlChannel<OtapPdata>,
    stop: PreparationStop,
    cleanup: PreparationCleanup,
    deadline: Rc<Cell<Option<Instant>>>,
    finished: Rc<Cell<bool>>,
}

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for PreparationPauseProbe {
    async fn start(
        self: Box<Self>,
        _controls: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let Self {
            receiver,
            controls,
            stop,
            cleanup,
            deadline,
            finished,
        } = *self;
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            local::Receiver::start(Box::new(receiver), controls, effects),
        )
        .await
        .expect("preparation pause and cleanup remain bounded");
        finished.set(true);
        match cleanup {
            PreparationCleanup::Failed => assert!(matches!(
                result,
                Err(Error::ReceiverError {
                    kind: ReceiverErrorKind::Configuration,
                    ref error,
                    ..
                }) if error.contains("adapter cleanup failed")
            )),
            PreparationCleanup::Deadline => assert!(matches!(
                result,
                Err(Error::ReceiverError {
                    kind: ReceiverErrorKind::Shutdown,
                    ..
                })
            )),
            PreparationCleanup::Confirmed if stop == PreparationStop::ClosedControl => {
                assert!(matches!(result, Err(Error::ChannelRecvError(_))));
            }
            PreparationCleanup::Confirmed => {
                let terminal = result.expect("source pause is not a receiver failure");
                assert_eq!(terminal.deadline(), deadline.get().expect("stop sent"));
                let snapshots = terminal.into_metrics();
                assert_eq!(
                    attributed_counter(
                        &snapshots,
                        "receiver.database.lifecycle",
                        "transitions",
                        "transition",
                        "drain",
                    ),
                    u64::from(stop == PreparationStop::Drain)
                );
                assert_eq!(
                    attributed_counter(
                        &snapshots,
                        "receiver.database.lifecycle",
                        "transitions",
                        "transition",
                        "shutdown",
                    ),
                    u64::from(stop == PreparationStop::Shutdown)
                );
            }
        }
        Ok(TerminalState::default())
    }
}

fn preparation_store(directory: &std::path::Path) -> CheckpointStore {
    CheckpointStore::new(
        directory,
        "group",
        "pipeline",
        "preparation-pause",
        "source",
        "fingerprint".to_owned(),
    )
}

async fn assert_preparation_lease_held(worker: &ScraperWorker, store: &CheckpointStore) {
    let key = store.lease_key().to_path_buf();
    assert!(
        worker
            .run(move || SourceLease::acquire(&key))
            .expect("lease probe accepted")
            .await
            .expect("lease probe joined")
            .is_err(),
        "paused and cleaning-up sources retain their actual lease"
    );
}

fn run_preparation_pause(
    directory: &std::path::Path,
    script: &[(Phase, Action)],
    stop: PreparationStop,
    cleanup: PreparationCleanup,
) {
    let store = preparation_store(directory);
    let config = CheckpointConfig {
        directory: directory.to_string_lossy().into_owned(),
        on_nack: OnNack::Rewind,
        on_permanent_nack: OnPermanentNack::Pause,
        nack_backoff: Duration::from_millis(1),
        max_consecutive_failures: 1,
    };
    let source = SourceBinding::acquire(store.clone()).expect("source binding");
    let generation = source.lease.generation();
    let (previous, _) = store
        .write(0, &checkpoint(0, 41).cursor)
        .expect("saved progress");
    let steps = Rc::new(RefCell::new(script.iter().copied().collect()));
    let calls = Rc::new(RefCell::new(Vec::new()));
    let cursors = Rc::new(RefCell::new(Vec::new()));
    let joined = Rc::new(Cell::new(false));
    let finished = Rc::new(Cell::new(false));
    let cancelled = Rc::new(Cell::new(false));
    let deadline = Rc::new(Cell::new(None));
    let (pause_reached, paused) = oneshot::channel();
    let (cleanup_started, mut cleaning_up) = oneshot::channel();
    let (complete_cleanup, cleanup_result) = oneshot::channel();
    let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_OUTPUT_METRICS);
    let receiver = DatabaseReceiver::new(
        RecoveryAdapter {
            inner: FakeAdapter {
                shutdown_joined: Rc::clone(&joined),
                lease_key: store.lease_key().to_path_buf(),
            },
            steps: Rc::clone(&steps),
            calls: Rc::clone(&calls),
            cursors: Rc::clone(&cursors),
            cancelled: Rc::clone(&cancelled),
            pause_reached: Some(pause_reached),
            cleanup_started: Some(cleanup_started),
            cleanup: Some(cleanup_result),
        },
        fake_query(&config),
        source,
        config.nack_backoff,
        config.max_consecutive_failures,
        normal_admission(),
        Some(DatabaseReceiverMetrics::register(&pipeline)),
    );
    let (sender, controls) = Channel::new(16);
    let runtime = TestRuntime::<OtapPdata>::new();
    let wrapper = ReceiverWrapper::local(
        PreparationPauseProbe {
            receiver,
            controls: local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(controls))),
            stop,
            cleanup,
            deadline: Rc::clone(&deadline),
            finished: Rc::clone(&finished),
        },
        test_node(runtime.config().name.clone()),
        Arc::new(NodeUserConfig::new_receiver_config(
            "urn:otel:receiver:preparation_pause_test",
        )),
        runtime.config(),
    );
    let observed = Rc::clone(&calls);
    let active = Rc::clone(&finished);
    let stored = store.clone();
    let saved = previous.clone();
    let expected_phases: Vec<_> = script.iter().map(|(phase, _)| *phase).collect();
    runtime
        .set_receiver(wrapper)
        .run_test(|_| async {})
        .run_validation_concurrent(move |mut ctx| async move {
            tokio::time::timeout(Duration::from_secs(30), async {
                paused.await.expect("adapter reached its designated pause");
                let mut calldata = CallData::new();
                calldata.push(Context8u8::from(1_u64));
                calldata.push(Context8u8::from(generation));
                sender
                    .send(feedback_message(true, calldata.clone()))
                    .expect("late ACK");
                sender
                    .send(feedback_message(false, calldata))
                    .expect("late NACK");
                for (generation, level) in [
                    (2, MemoryPressureLevel::Hard),
                    (1, MemoryPressureLevel::Normal),
                    (3, MemoryPressureLevel::Normal),
                ] {
                    sender.send(pressure(generation, level)).expect("pressure");
                }
                sender
                    .send(NodeControlMsg::TimerTick {})
                    .expect("timer tick cannot resume a source pause");
                for sample in 0..2 {
                    let (reports, reporter) = MetricsReporter::create_new_and_receiver(16);
                    sender
                        .send(NodeControlMsg::CollectTelemetry {
                            metrics_reporter: reporter,
                        })
                        .expect("telemetry barrier");
                    let snapshots = tokio::select! {
                        biased;
                        result = &mut cleaning_up => {
                            result.expect("cleanup signal");
                            panic!("source-local preparation error started cleanup before stop");
                        }
                        snapshots = async {
                            let mut snapshots = Vec::new();
                            while let Ok(snapshot) = reports.recv_async().await {
                                snapshots.push(snapshot);
                            }
                            snapshots
                        } => snapshots,
                    };
                    let snapshot = snapshots
                        .iter()
                        .find(|snapshot| snapshot.descriptor().name == "receiver.database")
                        .expect("paused operational telemetry");
                    assert!(!active.get(), "source pause must keep the receiver alive");
                    assert_eq!(snapshot_counter(snapshot, "batches.sent"), 0);
                    for checkpoint in snapshots.iter().filter(|snapshot| {
                        snapshot.descriptor().name == "receiver.database.checkpoints"
                    }) {
                        assert_eq!(snapshot_counter(checkpoint, "writes"), 0);
                    }
                    assert_eq!(snapshot_counter(snapshot, "rejection.paused"), 0);
                    assert_eq!(snapshot_counter(snapshot, "cancellations"), 0);
                    let count = |phase| {
                        if sample == 0 {
                            expected_phases
                                .iter()
                                .filter(|&&value| value == phase)
                                .count() as u64
                        } else {
                            0
                        }
                    };
                    assert_eq!(
                        attributed_counter(
                            &snapshots,
                            "receiver.pulled",
                            "attempts",
                            "outcome",
                            "failure",
                        ),
                        count(Phase::Execute)
                    );
                    assert_eq!(
                        attributed_counter(
                            &snapshots,
                            "receiver.pulled",
                            "attempts",
                            "outcome",
                            "success",
                        ),
                        0
                    );
                    assert_eq!(
                        snapshot_counter(snapshot, "query.failures"),
                        count(Phase::Execute)
                    );
                    assert_eq!(
                        snapshot_counter(snapshot, "reconnects"),
                        count(Phase::Reconnect)
                    );
                    assert_eq!(
                        snapshot_counter(snapshot, "stale.feedback"),
                        if sample == 0 { 2 } else { 0 }
                    );
                    assert_eq!(
                        observed
                            .borrow()
                            .iter()
                            .map(|(phase, _)| *phase)
                            .collect::<Vec<_>>(),
                        expected_phases,
                        "control updates cannot cause another database attempt"
                    );
                }
                let worker = ScraperWorker::new().expect("checkpoint and lease probe worker");
                assert_eq!(
                    stored_checkpoint(&worker, &stored).await,
                    Some(saved.clone())
                );
                assert_preparation_lease_held(&worker, &stored).await;
                let stop_deadline = if cleanup == PreparationCleanup::Deadline {
                    Instant::now()
                } else {
                    Instant::now() + Duration::from_secs(30)
                };
                deadline.set(Some(stop_deadline));
                let reason = "preparation pause test complete".to_owned();
                match stop {
                    PreparationStop::Drain => sender
                        .send(NodeControlMsg::DrainIngress {
                            deadline: stop_deadline,
                            reason,
                        })
                        .expect("drain"),
                    PreparationStop::Shutdown => sender
                        .send(NodeControlMsg::Shutdown {
                            deadline: stop_deadline,
                            reason,
                        })
                        .expect("shutdown"),
                    PreparationStop::ClosedControl => drop(sender),
                }
                cleaning_up.await.expect("stop enters bounded cleanup");
                assert_preparation_lease_held(&worker, &stored).await;
                assert_eq!(stored_checkpoint(&worker, &stored).await, Some(saved));
                worker
                    .stop(Instant::now() + Duration::from_secs(5))
                    .await
                    .expect("probe stopped");
                match cleanup {
                    PreparationCleanup::Confirmed => {
                        complete_cleanup.send(Ok(())).expect("confirm cleanup")
                    }
                    PreparationCleanup::Failed => complete_cleanup
                        .send(Err(RecoveryError::Permanent))
                        .expect("fail cleanup"),
                    PreparationCleanup::Deadline => {}
                }
                assert!(
                    ctx.recv().await.is_err(),
                    "no output before or after pausing"
                );
            })
            .await
            .expect("explicit pause/control/cleanup handshakes complete");
        });
    assert!(finished.get());
    assert!(
        steps.borrow().is_empty(),
        "no skipped or repeated operations"
    );
    assert!(!cancelled.get(), "no active operation remains to cancel");
    assert_eq!(
        *cursors.borrow(),
        vec![previous.cursor.clone(); cursors.borrow().len()],
        "failed execution uses only the committed cursor"
    );
    assert_eq!(store.read().expect("unchanged checkpoint"), Some(previous));
    if cleanup == PreparationCleanup::Confirmed {
        assert!(joined.get());
        drop(SourceBinding::acquire(store).expect("confirmed cleanup permits source restart"));
    } else {
        assert!(!joined.get());
        assert!(
            SourceBinding::acquire(store).is_err(),
            "unconfirmed cleanup quarantines source ownership until process exit"
        );
    }
}

fn check_preparation_pause(script: &[(Phase, Action)]) {
    for stop in [PreparationStop::Drain, PreparationStop::Shutdown] {
        let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
        run_preparation_pause(
            directory.path(),
            script,
            stop,
            PreparationCleanup::Confirmed,
        );
    }
}

/// Scenario: Poll/retry time and memory-pressure transitions pass while preparation is paused.
/// Guarantees: The wait stays pending without a timer or automatic resume, applies pressure, and returns only for lifecycle stop.
#[tokio::test(start_paused = true)]
async fn preparation_pause_wait_ignores_elapsed_time_and_pressure_recovery() {
    let (sender, receiver) = Channel::new(4);
    let mut controls = local::ControlChannel::new(Receiver::Local(LocalReceiver::mpsc(receiver)));
    let admission = poll_admission();
    let stopping = StopState::default();
    let mut metrics = None;
    let mut paused = Box::pin(wait_preparation_paused(
        "validate",
        "source",
        &mut controls,
        &mut metrics,
        &admission,
        &stopping,
    ));
    let mut task = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(paused.as_mut().poll(&mut task).is_pending());
    tokio::time::advance(Duration::from_secs(120)).await;
    assert!(paused.as_mut().poll(&mut task).is_pending());
    sender
        .send(pressure(2, MemoryPressureLevel::Hard))
        .expect("hard pressure");
    sender
        .send(pressure(1, MemoryPressureLevel::Normal))
        .expect("stale recovery");
    assert!(paused.as_mut().poll(&mut task).is_pending());
    assert!(admission.state.should_shed_ingress());
    sender
        .send(pressure(3, MemoryPressureLevel::Normal))
        .expect("pressure recovery");
    sender
        .send(NodeControlMsg::TimerTick {})
        .expect("timer tick");
    tokio::time::advance(Duration::from_secs(120)).await;
    assert!(paused.as_mut().poll(&mut task).is_pending());
    assert!(!admission.state.should_shed_ingress());
    assert!(admission.cycle_interrupted.get());
    let deadline = Instant::now() + Duration::from_secs(30);
    sender
        .send(NodeControlMsg::Shutdown {
            deadline,
            reason: "finish paused wait".to_owned(),
        })
        .expect("shutdown");
    assert!(matches!(
        paused.await.expect("stop response"),
        StopRequest::Shutdown(value) if value == deadline
    ));
    assert_eq!(
        stopping.request.get().expect("recorded stop").deadline(),
        deadline
    );
}

/// Scenario: Initial validation or its operation setup reports an adapter-designated source-local error.
/// Guarantees: No output, checkpoint changes, or repeated attempts occur; controls work and confirmed cleanup releases ownership.
#[test]
fn preparation_initial_validation_pauses_only_the_source() {
    for phase in [Phase::Validate, Phase::Begin] {
        check_preparation_pause(&[(phase, Action::Pause)]);
    }
}

/// Scenario: Startup or execution recovery encounters a source-local reconnect or reconnect-setup failure.
/// Guarantees: The source stays alive without more attempts or checkpoint changes, handles controls, and releases its lease after cleanup.
#[test]
fn preparation_reconnect_pauses_only_the_source() {
    for prefix in [
        vec![(Phase::Validate, Action::Transient)],
        vec![
            (Phase::Validate, Action::Success),
            (Phase::Execute, Action::Transient),
        ],
    ] {
        for phase in [Phase::Reconnect, Phase::Begin] {
            let mut script = prefix.clone();
            script.push((phase, Action::Pause));
            check_preparation_pause(&script);
        }
    }
}

/// Scenario: A successful startup or execution reconnect is followed by source-local validation or setup failure.
/// Guarantees: Revalidation cannot terminate the receiver or allow execution; progress and ownership remain held until confirmed stop.
#[test]
fn preparation_revalidation_pauses_only_the_source() {
    for prefix in [
        vec![(Phase::Validate, Action::Transient)],
        vec![
            (Phase::Validate, Action::Success),
            (Phase::Execute, Action::Transient),
        ],
    ] {
        for phase in [Phase::Validate, Phase::Begin] {
            let mut script = prefix.clone();
            script.extend([(Phase::Reconnect, Action::Success), (phase, Action::Pause)]);
            check_preparation_pause(&script);
        }
    }
}

/// Scenario: The control channel closes while initial preparation is source-paused.
/// Guarantees: The channel error survives confirmed cleanup, no progress is committed, and ownership can be reacquired.
#[test]
fn preparation_pause_control_closure_cleans_up() {
    let directory = tempfile::tempdir_in(".").expect("checkpoint directory");
    run_preparation_pause(
        directory.path(),
        &[(Phase::Validate, Action::Pause)],
        PreparationStop::ClosedControl,
        PreparationCleanup::Confirmed,
    );
}

/// Scenario: A paused source's shutdown fails or misses an expired deadline in a child process.
/// Guarantees: Cleanup returns an explicit error without output or progress, the lease stays quarantined, and process exit releases it.
#[test]
fn preparation_pause_unconfirmed_cleanup_quarantines_lease() {
    const CHILD: &str = "OTEL_SCRAPER_PREPARATION_PAUSE_CHILD";
    if let Some(directory) = std::env::var_os(CHILD) {
        for (name, cleanup) in [
            ("failed", PreparationCleanup::Failed),
            ("deadline", PreparationCleanup::Deadline),
        ] {
            run_preparation_pause(
                &std::path::PathBuf::from(&directory).join(name),
                &[(Phase::Validate, Action::Pause)],
                PreparationStop::Shutdown,
                cleanup,
            );
        }
        return;
    }

    let directory = tempfile::tempdir_in(".").expect("quarantine subprocess directory");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("subprocess watchdog runtime");
    runtime.block_on(async {
        let mut child = tokio::process::Command::new(std::env::current_exe().expect("test executable"))
            .args([
                "--exact",
                "controller::tests::recovery_tests::preparation_tests::preparation_pause_unconfirmed_cleanup_quarantines_lease",
                "--nocapture",
            ])
            .env(CHILD, directory.path().canonicalize().expect("absolute fixture path"))
            .kill_on_drop(true)
            .spawn()
            .expect("quarantine subprocess");
        match tokio::time::timeout(Duration::from_secs(60), child.wait()).await {
            Ok(status) => assert!(status.expect("subprocess exit").success()),
            Err(_) => {
                child.kill().await.expect("kill and reap stalled subprocess");
                panic!("preparation cleanup exceeded the subprocess watchdog");
            }
        }
    });
    for name in ["failed", "deadline"] {
        drop(
            SourceBinding::acquire(preparation_store(&directory.path().join(name)))
                .expect("process exit releases quarantined lease"),
        );
    }
}
