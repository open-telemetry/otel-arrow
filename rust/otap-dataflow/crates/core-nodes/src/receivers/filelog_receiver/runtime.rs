// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::{CompiledConfig, Config},
    delivery::{AttemptOutput, Correlation, SendOutcome, send_attempt},
    metrics::{Metrics, WorkerSamples, WorkerTelemetry},
    runtime_worker::{self, Command},
    startup::{StartupError, WorkerInputs},
    workers::{self, WorkerOutcome, Workers},
};
use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_engine::{
    ReceiverFactory,
    control::NodeControlMsg,
    error::{Error, ReceiverErrorKind},
    local::receiver as local,
    memory_limiter::LocalReceiverAdmissionState,
    receiver::ReceiverWrapper,
    state_dir::StateDirectory,
    terminal_state::TerminalState,
    wiring_contract::{OutputFanoutRule, TopicRequirements, WiringContract},
};
use otel_arrow_dfe_filelog_checkpoint::store::StateRoot;
use otel_arrow_dfe_otap::{OTAP_RECEIVER_FACTORIES, pdata::OtapPdata};
use std::{
    collections::{HashSet, VecDeque},
    num::NonZeroUsize,
    os::fd::AsFd,
    path::Path,
    sync::Arc,
    time::Instant,
};
use tokio::sync::oneshot;

struct Receiver {
    config: CompiledConfig,
    root: StateDirectory,
    pressure: LocalReceiverAdmissionState,
    metrics: Metrics,
}

fn invalid(message: impl ToString) -> ConfigError {
    ConfigError::InvalidUserConfig {
        error: message.to_string(),
    }
}

fn compile(
    value: &serde_json::Value,
    group: &str,
    pipeline: &str,
    node: &str,
) -> Result<CompiledConfig, ConfigError> {
    let config = Config::from_json(value.clone()).map_err(invalid)?;
    if config.rotation.on_truncate == super::config::TruncatePolicy::ReadNew {
        return Err(invalid(
            "experimental filelog supports only rotation.on_truncate: fail; restarting a truncated file at a new epoch is unsupported",
        ));
    }
    let compiled = config
        .compile(group, pipeline, node, Path::new(""))
        .map_err(invalid)?;
    let config = compiled.inputs().settings();
    if config.follow_symlinks {
        return Err(invalid(
            "experimental filelog requires follow_symlinks: false",
        ));
    }
    Ok(compiled)
}

#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(category = Receiver)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
static FILELOG_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: "urn:otel:receiver:filelog",
    create: |pipeline, node, user, receiver, _| {
        if pipeline.num_cores() != 1 || user.outputs.len() > 1 {
            return Err(invalid("filelog requires one core and one direct output"));
        }
        let root = pipeline
            .state_directory()
            .cloned()
            .ok_or_else(|| invalid("filelog requires a durable state directory"))?;
        let config = compile(
            &user.config,
            pipeline.pipeline_group_id().as_ref(),
            pipeline.pipeline_id().as_ref(),
            receiver.name.as_ref(),
        )?;
        let pressure =
            LocalReceiverAdmissionState::from_process_state(&pipeline.memory_pressure_state());
        Ok(ReceiverWrapper::local(
            Receiver {
                config,
                root,
                pressure,
                metrics: Metrics::register(&pipeline),
            },
            node,
            user,
            receiver,
        )
        .with_startup_readiness())
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract {
        topic_requirements: TopicRequirements::SUBSCRIBER_ACK
            .union(TopicRequirements::SINGLE_SUBSCRIBER),
        output_fanout: OutputFanoutRule::ExactlyOneDestination,
    },
    validate_config: |value| compile(value, "group", "pipeline", "filelog").map(drop),
};

#[async_trait(?Send)]
impl local::Receiver<OtapPdata> for Receiver {
    async fn start(
        self: Box<Self>,
        mut control: local::ControlChannel<OtapPdata>,
        effects: local::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        let error = |error: String| Error::ReceiverError {
            receiver: effects.receiver_id(),
            kind: ReceiverErrorKind::Other,
            error,
            source_detail: String::new(),
        };
        let Receiver {
            root,
            config,
            pressure,
            mut metrics,
        } = *self;
        let drain_timeout = config.inputs().settings().drain_timeout;
        let max_in_flight = config.inputs().settings().batch.max_in_flight as usize;
        let mut workers = Workers::new(config.inputs().settings().worker_shutdown_timeout)
            .map_err(|e| error(e.to_string()))?;
        let cancel = workers.cancellation();
        let batch_capacity =
            NonZeroUsize::new(max_in_flight).expect("validated batch.max_in_flight >= 1");
        let command_capacity = NonZeroUsize::new(if max_in_flight == 1 {
            1
        } else {
            max_in_flight * 2
        })
        .expect("nonzero command capacity");
        let (observations, input, mut output) = workers::channels(
            NonZeroUsize::MIN,
            batch_capacity,
            command_capacity,
            cancel.clone(),
            cancel.clone(),
        );
        let (scanner_tx, scanner_rx) = oneshot::channel::<runtime_worker::ScannerSetup>();
        let (ready_tx, mut ready) = oneshot::channel();
        let (done_tx, mut done) = oneshot::channel();
        let samples = Arc::new(WorkerSamples::default());
        let worker_samples = Arc::clone(&samples);
        let (pause_tx, paused) = tokio::sync::watch::channel(pressure.should_shed_ingress());
        let intake = runtime_worker::Intake {
            budget: Arc::default(),
            paused,
        };
        let discovery_intake = intake.clone();
        workers
            .start_discovery(move |cancel| {
                // The read worker reports initialization failures through done_tx.
                if let Ok(setup) = observations.receive_setup(scanner_rx)
                    && let Err(error) =
                        runtime_worker::discover(setup, observations, discovery_intake, cancel)
                {
                    // The worker group propagates termination to the receiver.
                    // Preserve the concrete discovery failure in its join report.
                    panic!("filelog discovery stopped: {error}");
                }
            })
            .map_err(|e| error(e.to_string()))?;
        let commands = output.command_sender();
        #[cfg(test)]
        let probe = super::runtime_tests::probe();
        #[cfg(test)]
        if let Some(p) = &probe {
            p.register(commands.clone());
        }
        workers
            .start_read_checkpoint(move |cancel| {
                let mut telemetry = WorkerTelemetry::new(worker_samples, max_in_flight);
                let result = (|| {
                    let root = StateRoot::from_borrowed_fd(root.as_fd())?;
                    let startup = WorkerInputs::open(config, &root, &cancel)?;
                    runtime_worker::run(
                        startup,
                        input,
                        scanner_tx,
                        ready_tx,
                        intake,
                        cancel,
                        &mut telemetry,
                        #[cfg(test)]
                        probe,
                    )
                })();
                let _ = done_tx.send((result, telemetry.final_snapshot));
            })
            .map_err(|e| error(e.to_string()))?;
        let mut starting = true;
        let mut draining = false;
        let mut send = std::pin::pin!(None);
        let mut sending: Option<(Correlation, AttemptOutput)> = None;
        // Track up to `max_in_flight` correlations awaiting Ack/Nack. Every `Sent`
        // outcome is forwarded strictly before its matching `Completion`.
        let mut in_flight: HashSet<Correlation> = HashSet::with_capacity(max_in_flight);
        let mut pending_sent: VecDeque<Command> = VecDeque::with_capacity(max_in_flight);
        let mut pending_replies: VecDeque<(Correlation, Command)> =
            VecDeque::with_capacity(max_in_flight);
        let mut pending_drain = false;
        let mut terminal_deadline = None;
        let mut last_reporter = None;
        let (deadline_tx, deadline_rx) = oneshot::channel();
        let mut deadline_tx = Some(deadline_tx);
        let reactor = async {
            loop {
                // Only forward a completion once all queued `Sent` outcomes have drained
                // and its own `send_attempt` is no longer in progress.
                let ready_reply = pending_sent
                    .is_empty()
                    .then(|| {
                        pending_replies
                            .iter()
                            .position(|(id, _)| sending.is_none_or(|(sending, _)| sending != *id))
                    })
                    .flatten();
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        if draining { break; }
                        return Err(error("filelog worker stopped".to_owned()));
                    }
                    message = control.recv() => {
                        let (data, ack) = match message? {
                            NodeControlMsg::Shutdown { deadline, .. } => {
                                terminal_deadline = Some(deadline);
                                draining = false;
                                break;
                            },
                            NodeControlMsg::DrainIngress { deadline, .. } => {
                                if let Some(tx) = deadline_tx.take() {
                                    draining = true;
                                    let local = Instant::now().checked_add(drain_timeout).unwrap_or(deadline);
                                    let deadline = deadline.min(local);
                                    terminal_deadline = Some(deadline);
                                    let _ = tx.send(deadline);
                                    pending_drain = true;
                                    #[cfg(test)]
                                    if let Some(p) = super::runtime_tests::probe() {
                                        p.drain_event(super::runtime_tests::DrainEvent::Armed);
                                    }
                                }
                                continue;
                            }
                            NodeControlMsg::Ack(ack) => (ack.unwind.route.calldata, true),
                            NodeControlMsg::Nack(nack) => (nack.unwind.route.calldata, false),
                            NodeControlMsg::CollectTelemetry { mut metrics_reporter } => {
                                if let Some(snapshot) = samples.collect() {
                                    metrics.observe(snapshot);
                                }
                                metrics.report(&mut metrics_reporter);
                                last_reporter = Some(metrics_reporter);
                                continue;
                            }
                            NodeControlMsg::MemoryPressureChanged { update } => {
                                pressure.apply(update);
                                let _ = pause_tx.send_if_modified(|paused| {
                                    let next = pressure.should_shed_ingress();
                                    let changed = next != *paused;
                                    *paused = next;
                                    changed
                                });
                                continue;
                            }
                            _ => continue,
                        };
                        if let Some(id) = Correlation::from_calldata(&data)
                            && in_flight.remove(&id)
                        {
                            pending_replies.push_back((id, Command::Completion(data, ack)));
                            metrics.completion(true, ack);
                        } else {
                            metrics.completion(false, ack);
                        }
                    }
                    permit = commands.reserve(), if pending_drain || !pending_sent.is_empty()
                        || ready_reply.is_some() => {
                        let permit = permit.map_err(|_| error(workers::ChannelError::CommandsClosed.to_string()))?;
                        if pending_drain {
                            permit.send(Command::Drain);
                            pending_drain = false;
                            #[cfg(test)]
                            if let Some(p) = super::runtime_tests::probe() {
                                p.drain_event(super::runtime_tests::DrainEvent::Queued);
                            }
                        } else if let Some(sent) = pending_sent.pop_front() {
                            permit.send(sent);
                        } else {
                            let idx = ready_reply.expect("ready completion");
                            permit.send(
                                pending_replies
                                    .remove(idx)
                                    .expect("ready completion")
                                    .1,
                            );
                        }
                    }
                    ready_result = &mut ready, if starting => {
                        ready_result.map_err(|_| error("read worker failed during startup".to_owned()))?;
                        starting = false;
                        effects.signal_ready();
                    }
                    outcome = async {
                        send.as_mut().as_pin_mut().expect("pending publication").await
                    }, if sending.is_some() => {
                        let (id, output) = sending.take().expect("pending publication");
                        send.set(None);
                        let outcome = outcome?;
                        metrics.sent(output, outcome);
                        if outcome != SendOutcome::Accepted {
                            let _ = in_flight.remove(&id);
                        }
                        pending_sent.push_back(Command::Sent(id, outcome));
                        #[cfg(test)]
                        if commands.capacity() == 0 && let Some(p) = super::runtime_tests::probe() {
                            p.drain_event(super::runtime_tests::DrainEvent::PublicationBlocked);
                        }
                    }
                    batch = output.batch(), if !starting && sending.is_none() && !pending_drain => {
                        let attempt = match batch {
                            Ok(attempt) => attempt,
                            Err(_) if draining => break,
                            Err(e) => return Err(error(e.to_string())),
                        };
                        let id = attempt.correlation;
                        sending = Some((id, attempt.output));
                        let _ = in_flight.insert(id);
                        send.set(Some(send_attempt(&effects, attempt, cancel.cancelled())));
                    }
                }
            }
            Ok(())
        };
        // Bound the whole drain, including a blocked worker command or downstream send.
        let result = {
            tokio::pin!(reactor);
            tokio::select! {
                result = &mut reactor => result,
                Ok(deadline) = deadline_rx => {
                    tokio::time::timeout_at(deadline.into(), reactor).await
                        .unwrap_or_else(|_| Err(error("filelog delivery drain timed out".to_owned())))
                }
            }
        };
        let _ = cancel.cancel();
        let report = workers.join().await;
        if [&report.read_checkpoint, &report.discovery]
            .into_iter()
            .any(|r| {
                !matches!(
                    r,
                    Some(WorkerOutcome::Joined {
                        deadline_missed: false
                    })
                )
            })
        {
            return Err(error(format!("filelog worker shutdown: {report:?}")));
        }
        // Once joined the result is available even if worker exit and channel closure raced.
        let (worker_result, snapshot) = done.try_recv().map_err(|e| error(e.to_string()))?;
        if let Some(snapshot) = snapshot {
            metrics.observe(snapshot);
        }
        let completed_drain = matches!(worker_result, Ok(runtime_worker::WorkerExit::Drained));
        if let Err(e) = worker_result {
            let expected_shutdown = e.downcast_ref::<workers::ChannelError>()
                == Some(&workers::ChannelError::Cancelled)
                || matches!(
                    e.downcast_ref::<StartupError>(),
                    Some(StartupError::Worker(workers::ChannelError::Cancelled))
                );
            if !expected_shutdown {
                if let Some(reporter) = &mut last_reporter {
                    metrics.report(reporter);
                }
                return Err(error(e.to_string()));
            }
        }
        result?;
        if draining {
            if !completed_drain {
                return Err(error(
                    "filelog worker stopped before completing drain".to_owned(),
                ));
            }
            effects.notify_receiver_drained().await?;
        }
        Ok(TerminalState::new(
            terminal_deadline.unwrap_or_else(Instant::now),
            metrics.terminal_snapshots(),
        ))
    }
}

/// Scenario: the experimental factory validates idle-flush and truncate settings for a literal file.
/// Guarantees: default, explicit zero, and valid nonzero idle flush are accepted, while invalid idle flush or unsupported truncate names the offending setting.
#[cfg(test)]
#[test]
fn experimental_config_rejects_unsupported_behavior() {
    let mut value = serde_json::json!({"include":["/logs/app.log"]});
    let validate = FILELOG_RECEIVER.validate_config;
    validate(&value).unwrap();
    value["framing"] = serde_json::json!({"force_flush_period":"0s"});
    validate(&value).unwrap();
    value["framing"]["force_flush_period"] = "100ms".into();
    validate(&value).unwrap();
    value["framing"]["force_flush_period"] = "5s".into();
    assert!(
        validate(&value)
            .unwrap_err()
            .to_string()
            .contains("framing.force_flush_period")
    );
    value["framing"]["force_flush_period"] = "0s".into();
    value["rotation"] = serde_json::json!({"on_truncate":"read_new"});
    assert!(
        validate(&value)
            .unwrap_err()
            .to_string()
            .contains("rotation.on_truncate: fail")
    );
}
