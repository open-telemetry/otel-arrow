// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::{
    config::{CompiledConfig, Config, literal_include_target},
    delivery::{Correlation, SendOutcome, send_attempt},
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
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::oneshot;

struct Receiver {
    config: CompiledConfig,
    root: StateDirectory,
    file: PathBuf,
    pressure: LocalReceiverAdmissionState,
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
) -> Result<(CompiledConfig, PathBuf), ConfigError> {
    let config = Config::from_json(value.clone()).map_err(invalid)?;
    if !config.framing.force_flush_period.is_zero() {
        return Err(invalid(
            "experimental filelog supports only framing.force_flush_period: 0s; idle partial records are retained until more bytes arrive",
        ));
    }
    if config.rotation.on_truncate == super::config::TruncatePolicy::ReadNew {
        return Err(invalid(
            "experimental filelog supports only rotation.on_truncate: fail; restarting a truncated file at a new epoch is unsupported",
        ));
    }
    let compiled = config
        .compile(group, pipeline, node, Path::new(""))
        .map_err(invalid)?;
    let config = compiled.inputs().settings();
    if config.follow_symlinks || config.include.len() != 1 {
        return Err(invalid(
            "experimental filelog requires one absolute literal file and follow_symlinks: false",
        ));
    }
    let file = literal_include_target(&compiled.paths().include_roots()[0], &config.include[0])
        .ok_or_else(|| invalid("experimental filelog requires a literal include path"))?;
    Ok((compiled, file))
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
        let (config, file) = compile(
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
                file,
                pressure,
            },
            node,
            user,
            receiver,
        )
        .with_startup_readiness())
    },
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
            file,
            pressure,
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
        let (pause_tx, paused) = tokio::sync::watch::channel(pressure.should_shed_ingress());
        let intake = runtime_worker::Intake {
            budget: Arc::default(),
            paused,
        };
        let discovery_intake = intake.clone();
        workers
            .start_discovery(move |cancel| {
                if let Ok((scanner, interval, jitter)) = scanner_rx.blocking_recv() {
                    runtime_worker::discover(
                        scanner,
                        observations,
                        discovery_intake,
                        cancel,
                        interval,
                        jitter,
                        &file,
                    );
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
                        #[cfg(test)]
                        probe,
                    )
                })();
                let _ = done_tx.send(result);
            })
            .map_err(|e| error(e.to_string()))?;
        let mut starting = true;
        let mut draining = false;
        let mut send = std::pin::pin!(None);
        let mut sending: Option<Correlation> = None;
        // Track up to `max_in_flight` correlations awaiting Ack/Nack. Every `Sent`
        // outcome is forwarded strictly before its matching `Completion`.
        let mut in_flight: HashSet<Correlation> = HashSet::with_capacity(max_in_flight);
        let mut pending_sent: VecDeque<Command> = VecDeque::with_capacity(max_in_flight);
        let mut pending_replies: VecDeque<(Correlation, Command)> =
            VecDeque::with_capacity(max_in_flight);
        let mut pending_drain = false;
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
                            .position(|(id, _)| sending != Some(*id))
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
                            NodeControlMsg::Shutdown { .. } => { draining = false; break; },
                            NodeControlMsg::DrainIngress { deadline, .. } => {
                                if let Some(tx) = deadline_tx.take() {
                                    draining = true;
                                    let local = std::time::Instant::now().checked_add(drain_timeout).unwrap_or(deadline);
                                    let _ = tx.send(deadline.min(local));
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
                        let id = sending.take().expect("pending publication");
                        send.set(None);
                        let outcome = outcome?;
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
                        sending = Some(id);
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
        let worker_result = done.try_recv().map_err(|e| error(e.to_string()))?;
        let completed_drain = matches!(worker_result, Ok(runtime_worker::WorkerExit::Drained));
        if let Err(e) = worker_result {
            let expected_shutdown = e.downcast_ref::<workers::ChannelError>()
                == Some(&workers::ChannelError::Cancelled)
                || matches!(
                    e.downcast_ref::<StartupError>(),
                    Some(StartupError::Worker(workers::ChannelError::Cancelled))
                );
            if !expected_shutdown {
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
        Ok(TerminalState::default())
    }
}

/// Scenario: the experimental factory validates idle-flush and truncate settings for a literal file.
/// Guarantees: default and explicit zero idle flush are accepted, while unsupported behavior names the required setting.
#[cfg(test)]
#[test]
fn experimental_config_rejects_unsupported_behavior() {
    let mut value = serde_json::json!({"include":["/logs/app.log"]});
    let validate = FILELOG_RECEIVER.validate_config;
    validate(&value).unwrap();
    value["framing"] = serde_json::json!({"force_flush_period":"0s"});
    validate(&value).unwrap();
    value["framing"]["force_flush_period"] = "100ms".into();
    assert!(
        validate(&value)
            .unwrap_err()
            .to_string()
            .contains("framing.force_flush_period: 0s")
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
