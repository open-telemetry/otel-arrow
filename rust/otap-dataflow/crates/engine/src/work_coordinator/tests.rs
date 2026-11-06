// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use futures::FutureExt;
use std::collections::BTreeSet;
use tokio::{
    sync::{mpsc, oneshot},
    task::LocalSet,
    time::{Duration, timeout},
};

#[cfg(target_os = "linux")]
mod persistent;
mod reconciliation;

#[derive(Debug)]
struct Targets;
impl WorkProtocol for Targets {
    type Work = String;
    type ParticipantRequest = String;
    type CoordinatorNotice = String;
}

enum Command {
    CatalogAt(
        u64,
        Vec<WorkSpec<Targets>>,
        oneshot::Sender<Result<(), CoordinatorError>>,
    ),
    Catalog(
        Vec<WorkSpec<Targets>>,
        oneshot::Sender<Result<(), CoordinatorError>>,
    ),
    Notice(
        ParticipantSession,
        String,
        oneshot::Sender<Result<(), CoordinatorError>>,
    ),
    Request(oneshot::Sender<(ParticipantSession, String)>),
    Registry(oneshot::Sender<Arc<ParticipantRegistry>>),
    Fail,
}
struct Discovery {
    commands: mpsc::Receiver<Command>,
    initialized: oneshot::Sender<()>,
    lifecycle: mpsc::Sender<CoordinatorLifecycleEvent>,
}
#[async_trait(?Send)]
impl WorkCoordinator<Targets> for Discovery {
    async fn run(
        self: Box<Self>,
        mut runtime: CoordinatorRuntime<Targets>,
    ) -> Result<(), CoordinatorError> {
        let Self {
            mut commands,
            initialized,
            lifecycle,
        } = *self;
        let mut events = runtime.lifecycle_events()?;
        runtime.ready()?;
        let _ = initialized.send(());
        let mut stopped = runtime.shutdown_signal();
        loop {
            tokio::select! {
                biased;
                _ = stopped.changed() => return Ok(()),
                Some(event) = events.recv() => { lifecycle.send(event).await.map_err(|_| CoordinatorError::Unavailable)?; }
                command = commands.recv() => match command.ok_or(CoordinatorError::Unavailable)? {
                    Command::CatalogAt(revision, works, tx) => { let _ = tx.send(runtime.replace_catalog_for(revision, works).await); }
                    Command::Catalog(works, tx) => { let _ = tx.send(runtime.replace_catalog(works).await); }
                    Command::Notice(session, notice, tx) => { let _ = tx.send(runtime.notice(session, notice)); }
                    Command::Request(tx) => { let _ = tx.send(runtime.recv().await?); }
                    Command::Registry(tx) => { let _ = tx.send(runtime.participants()); }
                    Command::Fail => return Err(CoordinatorError::Failed("discovery failed".into())),
                }
            }
        }
    }
}

struct Harness {
    binding: CoordinatorBinding,
    commands: mpsc::Sender<Command>,
    errors: mpsc::UnboundedReceiver<String>,
    host: tokio::task::JoinHandle<Result<(), CoordinatorTaskError>>,
    lifecycle: mpsc::Receiver<CoordinatorLifecycleEvent>,
}

impl Harness {
    async fn start(cores: usize, limits: CoordinatorLimits) -> Self {
        Self::start_profile(cores, limits, false).await
    }
    async fn start_profile(cores: usize, limits: CoordinatorLimits, cooperative: bool) -> Self {
        Self::start_authority(cores, limits, cooperative, None).await
    }
    async fn start_authority(
        cores: usize,
        limits: CoordinatorLimits,
        cooperative: bool,
        authority: Option<DurableOptions>,
    ) -> Self {
        let (commands, rx) = mpsc::channel(8);
        let (initialized, init_rx) = oneshot::channel();
        let (lifecycle, events) = mpsc::channel(2);
        let mut declaration = CoordinatorDeclaration::new::<Targets, _>("targets", move || {
            Box::new(Discovery {
                commands: rx,
                initialized,
                lifecycle,
            })
        });
        if cooperative {
            declaration = declaration.with_reconciliation(serde_json::Value::Null, |_, _| true);
        }
        if let Some(authority) = authority {
            declaration = declaration.with_durable_authority(authority);
        }
        declaration.limits = limits;
        let (errors_tx, errors) = mpsc::unbounded_channel();
        let (binding, task) = declaration
            .prepare(
                key(),
                (0..cores).map(session).collect(),
                Arc::new(move |error| {
                    let _ = errors_tx.send(error);
                }),
            )
            .expect("prepare host");
        let (ready, run) = task.into_parts();
        let host = tokio::task::spawn_local(run());
        init_rx.await.expect("provider initialized");
        ready
            .try_recv()
            .expect("explicit startup readiness")
            .expect("ready");
        Self {
            binding,
            commands,
            errors,
            host,
            lifecycle: events,
        }
    }
    fn participant(&self, core: usize) -> WorkParticipant<Targets> {
        self.binding
            .take::<Targets>(core, 7)
            .expect("bind participant")
    }
    async fn catalog(&self, ids: &[&str]) -> Result<(), CoordinatorError> {
        let (tx, rx) = oneshot::channel();
        self.commands
            .send(Command::Catalog(works(ids), tx))
            .await
            .expect("catalog command");
        rx.await.expect("catalog receipt")
    }
    async fn finish(self) {
        self.binding.stop();
        self.host
            .await
            .expect("host joined")
            .expect("provider cleanup");
    }
}

fn key() -> CoordinatorKey {
    CoordinatorKey {
        group_id: "group".into(),
        pipeline_id: "pipeline".into(),
        node_id: "source".into(),
        role: "targets".into(),
    }
}
fn session(core_id: usize) -> ParticipantSession {
    ParticipantSession {
        core_id,
        generation: 7,
        nonce: core_id as u64 + 1,
    }
}
fn works(ids: &[&str]) -> Vec<WorkSpec<Targets>> {
    ids.iter()
        .map(|id| WorkSpec {
            id: WorkId((*id).into()),
            work: (*id).into(),
        })
        .collect()
}

async fn bounded(future: impl Future<Output = ()>) {
    timeout(Duration::from_secs(30), LocalSet::new().run_until(future))
        .await
        .expect("coordinator test lifecycle deadline");
}

async fn snapshot(participant: &mut WorkParticipant<Targets>) -> Arc<AssignmentSnapshot<Targets>> {
    timeout(Duration::from_secs(10), async {
        loop {
            if let ParticipantEvent::Assignments(snapshot) =
                participant.recv().await.expect("assignment event")
            {
                return snapshot;
            }
        }
    })
    .await
    .expect("assignment transition deadline")
}

async fn accept_offer(participant: &mut WorkParticipant<Targets>) -> AssignmentGrant {
    let offered = snapshot(participant).await;
    let offer = match &offered.assignments[0].phase {
        AssignmentPhase::Offered(id) => id.clone(),
        _ => panic!("expected offer"),
    };
    participant.accept(&offer).await.expect("accept");
    let active = snapshot(participant).await;
    let grant = match &active.assignments[0].phase {
        AssignmentPhase::Active(grant) => grant.clone(),
        _ => panic!("expected active"),
    };
    assert!(
        grant.try_admit().is_err(),
        "installation acknowledgement precedes admission"
    );
    grant
}

async fn activate(participant: &mut WorkParticipant<Targets>) -> AssignmentGrant {
    let grant = accept_offer(participant).await;
    participant.activated(&grant).await.expect("install grant");
    grant
}

/// Scenario: queued input reaches an installed downstream grant after ingress closes, and one core drains before its peer.
/// Guarantees: ingress rejects new work, downstream tickets settle, and a departed session cannot admit work while its peer drains.
#[tokio::test]
async fn downstream_grants_remain_available_until_their_session_finishes() {
    use otel_arrow_dfe_config::node::NodeKind;
    bounded(async {
        for kind in [NodeKind::Receiver, NodeKind::Processor, NodeKind::Exporter] {
            let h = Harness::start(2, CoordinatorLimits::default()).await;
            let mut first = h.participant(0);
            let mut peer = h.participant(1);
            h.catalog(&["a", "b"]).await.expect("two targets");
            first.ready_for_assignments().await.expect("first ready");
            peer.ready_for_assignments().await.expect("peer ready");
            let grant = activate(&mut first).await;
            let peer_grant = activate(&mut peer).await;
            let mut bindings = CoordinatorBindings::default();
            bindings
                .insert(key().node_id, key().role, kind, h.binding.clone())
                .expect("register node role");
            let inflight = grant.try_admit().expect("work already admitted");
            bindings.begin_shutdown();
            if kind == NodeKind::Receiver {
                assert!(matches!(grant.try_admit(), Err(CoordinatorError::Stale)));
            } else {
                let queued_batch = grant.try_admit().expect("admit queued upstream batch");
                assert!(queued_batch.is_valid());
                drop(queued_batch);
            }
            assert!(inflight.is_valid());
            drop(inflight);
            drop(first);
            assert!(matches!(grant.try_admit(), Err(CoordinatorError::Stale)));
            if kind != NodeKind::Receiver {
                assert!(peer_grant.try_admit().is_ok(), "peer can still drain");
            }
            drop(peer);
            assert!(matches!(
                peer_grant.try_admit(),
                Err(CoordinatorError::Unavailable)
            ));
            h.finish().await;
        }
    })
    .await;
}

/// Scenario: a batch is queued in an exporter inbox when the controller starts ingress drain.
/// Guarantees: the exporter can admit that batch, return its Ack upstream, and settle its ticket before terminal shutdown.
#[tokio::test]
async fn exporter_can_ack_buffered_pdata_after_ingress_closes() {
    use crate::{
        Interests,
        control::{AckMsg, NodeControlMsg, PipelineCompletionMsg, pipeline_completion_msg_channel},
        local::message::LocalReceiver,
        message::{ExporterInbox, Message, Receiver},
        testing::create_not_send_channel,
    };
    use otel_arrow_dfe_config::node::NodeKind;
    bounded(async {
        let h = Harness::start(1, CoordinatorLimits::default()).await;
        let mut exporter = h.participant(0);
        h.catalog(&["output"]).await.expect("catalog");
        exporter.ready_for_assignments().await.expect("ready");
        let grant = activate(&mut exporter).await;
        let mut bindings = CoordinatorBindings::default();
        bindings.insert(key().node_id, key().role, NodeKind::Exporter, h.binding.clone()).expect("bind exporter");

        let (input, queued) = create_not_send_channel::<String>(1);
        let (control, signals) = create_not_send_channel(1);
        let (acks, mut upstream) = pipeline_completion_msg_channel(1);
        let mut inbox = ExporterInbox::new(
            Receiver::Local(LocalReceiver::mpsc(signals)), Receiver::Local(LocalReceiver::mpsc(queued)), 0, Interests::empty());
        input.send_async("queued batch".to_owned()).await.expect("enqueue while ingress is open");
        bindings.begin_shutdown();
        control.send_async(NodeControlMsg::Shutdown { deadline: std::time::Instant::now() + Duration::from_secs(30), reason: "drain".into() }).await.expect("start drain");
        drop(input);

        let Message::PData(batch) = inbox.recv().await.expect("drain buffered input") else { panic!("shutdown overtook buffered input") };
        let ticket = grant.try_admit().expect("export queued batch");
        acks.send(PipelineCompletionMsg::DeliverAck { ack: AckMsg::new(batch) }).await.expect("return completion upstream");
        assert!(matches!(upstream.recv().await, Ok(PipelineCompletionMsg::DeliverAck { ack }) if *ack.accepted == "queued batch"));
        assert!(ticket.is_valid());
        drop(ticket);
        assert!(matches!(inbox.recv().await, Ok(Message::Control(NodeControlMsg::Shutdown { .. }))));
        drop(exporter);
        h.finish().await;
    }).await;
}

/// Scenario: discovery supplies four targets to a fixed two-instance fleet.
/// Guarantees: readiness grants no ownership; each target executes once on one instance after backend activation.
#[tokio::test]
async fn fixed_fleet_distributes_executable_targets() {
    bounded(async {
        let h = Harness::start(2, CoordinatorLimits::default()).await;
        let mut a = h.participant(0);
        let mut b = h.participant(1);
        h.catalog(&["a", "b", "c", "d"])
            .await
            .expect("catalog accepted");
        a.ready_for_assignments().await.expect("first ready");
        let (tx, rx) = oneshot::channel();
        h.commands
            .send(Command::Registry(tx))
            .await
            .expect("registry command");
        let registry = rx.await.expect("registry response");
        assert_eq!(registry.participants[1].1, ParticipantState::Initializing);
        b.ready_for_assignments().await.expect("second ready");
        let mut executed = BTreeSet::new();
        for participant in [&mut a, &mut b] {
            let offers = snapshot(participant).await;
            assert_eq!(offers.assignments.len(), 2);
            for assignment in &offers.assignments {
                let AssignmentPhase::Offered(id) = &assignment.phase else {
                    panic!("offer required");
                };
                participant.accept(id).await.expect("accept offer");
            }
            let active = snapshot(participant).await;
            for assignment in &active.assignments {
                let AssignmentPhase::Active(grant) = &assignment.phase else {
                    panic!("active required");
                };
                participant.activated(grant).await.expect("activate");
                let ticket = grant.try_admit().expect("admit simulated scrape");
                assert!(ticket.is_valid());
                assert!(executed.insert(assignment.work.work.clone()));
            }
        }
        assert_eq!(
            executed,
            BTreeSet::from(["a".into(), "b".into(), "c".into(), "d".into()])
        );
        h.binding.begin_shutdown();
        drop((a, b));
        h.finish().await;
    })
    .await;
}

/// Scenario: a target disappears while an admitted scrape still awaits completion.
/// Guarantees: revocation stops new work, release waits for tickets, and re-addition uses a fresh term.
#[tokio::test]
async fn removal_waits_for_completion_and_rejects_stale_terms() {
    bounded(async {
        let h = Harness::start(1, CoordinatorLimits::default()).await;
        let mut p = h.participant(0);
        p.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = activate(&mut p).await;
        let ticket = grant.try_admit().expect("scrape admitted");
        h.catalog(&[]).await.expect("remove target");
        assert!(grant.try_admit().is_err());
        assert!(
            ticket.is_valid(),
            "completion path survives cooperative revocation"
        );
        assert!(matches!(
            p.released(&grant).await,
            Err(CoordinatorError::Invalid(_))
        ));
        drop(ticket);
        p.released(&grant).await.expect("settled and joined");
        h.catalog(&["a"]).await.expect("rediscover");
        assert!(matches!(
            p.accept(grant.identity()).await,
            Err(CoordinatorError::Stale)
        ));
        let next = activate(&mut p).await;
        assert!(next.identity().term > grant.identity().term);
        assert!(grant.try_admit().is_err());
        h.binding.begin_shutdown();
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: a full catalog replaces unassigned and offered targets before any grant activates.
/// Guarantees: each replacement reclaims capacity immediately and the withdrawn offer stays stale.
#[tokio::test]
async fn catalog_reclaims_withdrawn_offers() {
    bounded(async {
        let h = Harness::start(
            1,
            CoordinatorLimits {
                catalog_items: 1,
                ..Default::default()
            },
        )
        .await;
        let mut p = h.participant(0);
        h.catalog(&["a"]).await.expect("unassigned");
        h.catalog(&["b"]).await.expect("replace unassigned");
        p.ready_for_assignments().await.expect("ready");
        let offered = snapshot(&mut p).await;
        let AssignmentPhase::Offered(old) = &offered.assignments[0].phase else {
            panic!("expected offer")
        };
        h.catalog(&["c"]).await.expect("replace withdrawn offer");
        assert!(matches!(p.accept(old).await, Err(CoordinatorError::Stale)));
        assert_eq!(activate(&mut p).await.identity().work_id.0, "c");
        h.binding.begin_shutdown();
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: a participant holds a ticket past the release deadline while discovery keeps refreshing.
/// Guarantees: churn cannot extend the deadline or reuse the reservation, and expiry invalidates the whole domain.
#[tokio::test(start_paused = true)]
async fn release_timeout_keeps_work_reserved() {
    bounded(async {
        let mut h = Harness::start(
            1,
            CoordinatorLimits {
                catalog_items: 1,
                release_timeout: Duration::from_secs(10),
                ..Default::default()
            },
        )
        .await;
        let mut p = h.participant(0);
        p.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = activate(&mut p).await;
        let ticket = grant.try_admit().expect("admitted");
        h.catalog(&[]).await.expect("issue revoke");
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(matches!(
            h.catalog(&["a"]).await,
            Err(CoordinatorError::Invalid(_))
        ));
        assert!(matches!(
            h.catalog(&["b"]).await,
            Err(CoordinatorError::Capacity)
        ));
        h.catalog(&[]).await.expect("refresh");
        assert!(ticket.is_valid());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            h.errors
                .recv()
                .await
                .expect("failure")
                .contains("release deadline")
        );
        assert!(!ticket.is_valid());
        assert_eq!(h.binding.status().revoking_assignments, 1);
        assert!(p.released(&grant).await.is_err());
        assert!(h.host.await.expect("joined").is_err());
    })
    .await;
}

/// Scenario: one participant accepts and installs its offer while another holds its initial snapshot.
/// Guarantees: only the affected session gets a new snapshot, and installation does not republish assignments.
#[tokio::test]
async fn acknowledgements_notify_only_changed_assignments() {
    bounded(async {
        let h = Harness::start(2, CoordinatorLimits::default()).await;
        let mut a = h.participant(0);
        let mut b = h.participant(1);
        a.ready_for_assignments().await.expect("ready");
        b.ready_for_assignments().await.expect("ready");
        h.catalog(&["a", "b"]).await.expect("catalog");
        let first = snapshot(&mut a).await;
        let _ = snapshot(&mut b).await;
        let AssignmentPhase::Offered(offer) = &first.assignments[0].phase else {
            panic!("expected offer")
        };
        a.accept(offer).await.expect("accept");
        let active = snapshot(&mut a).await;
        let AssignmentPhase::Active(grant) = &active.assignments[0].phase else {
            panic!("expected grant")
        };
        a.activated(grant).await.expect("activate");
        assert!(a.recv().now_or_never().is_none());
        assert!(b.recv().now_or_never().is_none());
        assert!(matches!(
            first.assignments[0].phase,
            AssignmentPhase::Offered(_)
        ));
        h.binding.begin_shutdown();
        drop((a, b));
        h.finish().await;
    })
    .await;
}

/// Scenario: custom request/notice queues are saturated during catalog removal.
/// Guarantees: bounded messages fail explicitly while revocation, release and shutdown remain serviceable.
#[tokio::test]
async fn saturated_custom_queues_cannot_block_control() {
    bounded(async {
        let h = Harness::start(
            1,
            CoordinatorLimits {
                message_items: 1,
                message_bytes: 256,
                ..CoordinatorLimits::default()
            },
        )
        .await;
        let mut p = h.participant(0);
        p.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = activate(&mut p).await;
        p.request("first".into()).expect("request enqueued");
        assert!(matches!(
            p.request("second".into()),
            Err(CoordinatorError::Capacity)
        ));
        let (tx, rx) = oneshot::channel();
        h.commands
            .send(Command::Notice(p.session(), "notice".into(), tx))
            .await
            .expect("notice command");
        rx.await.expect("notice response").expect("notice queued");
        let (tx, rx) = oneshot::channel();
        h.commands
            .send(Command::Notice(p.session(), "full".into(), tx))
            .await
            .expect("notice command");
        assert!(matches!(
            rx.await.expect("notice response"),
            Err(CoordinatorError::Capacity)
        ));
        h.catalog(&[]).await.expect("removal is independent");
        p.released(&grant).await.expect("release independent");
        let (tx, rx) = oneshot::channel();
        h.commands
            .send(Command::Request(tx))
            .await
            .expect("drain request");
        assert_eq!(rx.await.expect("request"), (p.session(), "first".into()));
        assert!(matches!(
            p.request("x".repeat(1024)),
            Err(CoordinatorError::Capacity)
        ));
        h.binding.begin_shutdown();
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: a bound instance disappears while another instance holds authority.
/// Guarantees: the whole authority domain fails closed once and old tickets cannot remain valid.
#[tokio::test]
async fn unexpected_exit_invalidates_every_participant() {
    bounded(async {
        let mut h = Harness::start(2, CoordinatorLimits::default()).await;
        let mut a = h.participant(0);
        let b = h.participant(1);
        a.ready_for_assignments().await.expect("ready");
        b.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = activate(&mut a).await;
        let ticket = grant.try_admit().expect("admitted");
        drop(b);
        assert!(!ticket.is_valid());
        assert!(matches!(
            grant.try_admit(),
            Err(CoordinatorError::Unavailable)
        ));
        assert!(a.recv().await.is_err());
        assert!(
            h.errors
                .recv()
                .await
                .expect("fatal failure")
                .contains("participant")
        );
        drop(a);
        h.host
            .await
            .expect("host joined")
            .expect("provider shutdown");
        assert!(h.errors.try_recv().is_err(), "failure reported only once");
    })
    .await;
}

/// Scenario: discovery fails after signaling readiness.
/// Guarantees: host exit invalidates authority and reports a fatal failure rather than restarting discovery.
#[tokio::test]
async fn provider_failure_invalidates_authority() {
    bounded(async {
        let mut h = Harness::start(1, CoordinatorLimits::default()).await;
        let mut p = h.participant(0);
        h.commands
            .send(Command::Fail)
            .await
            .expect("fail discovery");
        assert!(h.host.await.expect("joined").is_err());
        assert!(p.recv().await.is_err());
        assert!(
            h.errors
                .recv()
                .await
                .expect("specific cause")
                .contains("discovery failed")
        );
        h.binding.begin_shutdown();
    })
    .await;
}

/// Scenario: empty discovery, duplicate initialization, and obsolete generation binding.
/// Guarantees: idle readiness succeeds and binding never substitutes a core ID for an exact session.
#[tokio::test]
async fn empty_catalog_and_binding_validation() {
    bounded(async {
        let h = Harness::start(1, CoordinatorLimits::default()).await;
        assert!(matches!(
            h.binding.take::<Targets>(0, 6),
            Err(CoordinatorError::Stale)
        ));
        let p = h.participant(0);
        assert!(h.binding.take::<Targets>(0, 7).is_err());
        p.ready_for_assignments()
            .await
            .expect("ready without ownership");
        h.catalog(&[]).await.expect("empty catalog");
        h.binding.begin_shutdown();
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: a churn update exceeds the retained union or changes live work metadata.
/// Guarantees: rejection leaves the previous catalog and its executable grant intact.
#[tokio::test]
async fn rejected_catalog_is_atomic() {
    bounded(async {
        let h = Harness::start(
            1,
            CoordinatorLimits {
                catalog_items: 1,
                ..CoordinatorLimits::default()
            },
        )
        .await;
        let mut p = h.participant(0);
        p.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = activate(&mut p).await;
        assert!(matches!(
            h.catalog(&["b"]).await,
            Err(CoordinatorError::Capacity)
        ));
        let (tx, rx) = oneshot::channel();
        h.commands
            .send(Command::Catalog(
                vec![WorkSpec {
                    id: WorkId("a".into()),
                    work: "changed".into(),
                }],
                tx,
            ))
            .await
            .expect("changed metadata");
        assert!(matches!(
            rx.await.expect("receipt"),
            Err(CoordinatorError::Invalid(_))
        ));
        assert!(grant.try_admit().is_ok());
        h.binding.begin_shutdown();
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: a node requests a lifecycle or progress capability unavailable in Basic.
/// Guarantees: admission fails before the provider factory can run or silently downgrade.
#[test]
fn missing_capabilities_fail_preparation() {
    let mut declaration = CoordinatorDeclaration::new::<Targets, _>("targets", || {
        panic!("must not construct provider")
    });
    declaration.profile = CapabilityProfile::Cooperative;
    assert!(declaration.validate().is_err());
    declaration.profile = CapabilityProfile::Basic;
    declaration.progress = ProgressRequirement::DurableFenced;
    assert!(declaration.validate().is_err());
}

/// Scenario: backend callers replay an operation, change its payload, or retire a different session's grant.
/// Guarantees: receipts are idempotent only for the exact command and conflicting ownership is never confirmed.
#[tokio::test]
async fn backend_receipts_and_ownership_are_exact() {
    let mut backend = InMemoryBackend::new(1);
    let grant = GrantIdentity {
        incarnation: uuid::Uuid::new_v4(),
        work_id: WorkId("target".into()),
        session: session(0),
        revision: 0,
        term: 1,
    };
    assert_eq!(
        backend
            .activate(OperationId(1), &grant)
            .await
            .expect("activate"),
        BackendOutcome::Confirmed
    );
    assert_eq!(
        backend
            .activate(OperationId(1), &grant)
            .await
            .expect("replay"),
        BackendOutcome::Confirmed
    );
    let mut other = grant.clone();
    other.session = session(1);
    other.term = 2;
    assert_eq!(
        backend
            .activate(OperationId(1), &other)
            .await
            .expect("changed replay"),
        BackendOutcome::Rejected
    );
    assert_eq!(
        backend
            .retire(OperationId(2), &other)
            .await
            .expect("stale retire"),
        BackendOutcome::Rejected
    );
    assert_eq!(
        backend
            .activate(OperationId(3), &other)
            .await
            .expect("overlap"),
        BackendOutcome::Rejected
    );
    assert_eq!(
        backend
            .retire(OperationId(4), &grant)
            .await
            .expect("retire"),
        BackendOutcome::Confirmed
    );
    assert_eq!(
        backend
            .retire(OperationId(4), &grant)
            .await
            .expect("retire replay"),
        BackendOutcome::Confirmed
    );
    assert_eq!(
        backend
            .activate(OperationId(5), &other)
            .await
            .expect("successor"),
        BackendOutcome::Confirmed
    );
    assert_eq!(
        backend.resolve(OperationId(5)).await.expect("last outcome"),
        BackendOutcome::Confirmed
    );
    assert_eq!(
        backend.resolve(OperationId(1)).await.expect("old receipt"),
        BackendOutcome::Unknown
    );
    assert_eq!(
        backend
            .activate(OperationId(1), &grant)
            .await
            .expect("obsolete operation"),
        BackendOutcome::Rejected
    );
}

/// Scenario: controller shutdown races with a late grant-installation acknowledgement.
/// Guarantees: installation cannot reopen admission after the logical pipeline begins draining.
#[tokio::test]
async fn shutdown_cannot_be_undone_by_late_activation() {
    bounded(async {
        let h = Harness::start(1, CoordinatorLimits::default()).await;
        let mut p = h.participant(0);
        p.ready_for_assignments().await.expect("ready");
        h.catalog(&["a"]).await.expect("catalog");
        let grant = accept_offer(&mut p).await;
        h.binding.begin_shutdown();
        assert!(matches!(
            p.activated(&grant).await,
            Err(CoordinatorError::Unavailable)
        ));
        assert!(matches!(grant.try_admit(), Err(CoordinatorError::Stale)));
        drop(p);
        h.finish().await;
    })
    .await;
}

/// Scenario: the final shutdown signal arrives while a provider's return branch is being polled.
/// Guarantees: acknowledged shutdown completion succeeds, while the same early return without shutdown still fails closed.
#[tokio::test]
async fn shutdown_during_provider_poll_is_classified_from_current_state() {
    struct ReturningProvider {
        polled: std::sync::mpsc::SyncSender<()>,
        released: std::sync::mpsc::Receiver<()>,
    }
    #[async_trait(?Send)]
    impl WorkCoordinator<Targets> for ReturningProvider {
        async fn run(
            self: Box<Self>,
            mut runtime: CoordinatorRuntime<Targets>,
        ) -> Result<(), CoordinatorError> {
            runtime.ready()?;
            self.polled
                .send(())
                .expect("controller observes provider poll");
            // This deliberately blocks one poll to let a real controller
            // thread signal shutdown after select's shutdown branch was pending.
            self.released
                .recv_timeout(Duration::from_secs(30))
                .expect("controller releases provider poll");
            Ok(())
        }
    }
    for stop in [true, false] {
        let (polled, observed) = std::sync::mpsc::sync_channel(1);
        let (release, released) = std::sync::mpsc::sync_channel(1);
        let declaration = CoordinatorDeclaration::new::<Targets, _>("targets", move || {
            Box::new(ReturningProvider { polled, released })
        });
        let (binding, task) = declaration
            .prepare(
                CoordinatorKey {
                    group_id: "g".into(),
                    pipeline_id: "p".into(),
                    node_id: "input".into(),
                    role: "targets".into(),
                },
                vec![ParticipantSession {
                    core_id: 0,
                    generation: 0,
                    nonce: 1,
                }],
                Arc::new(|_| {}),
            )
            .expect("prepare returning provider");
        let controller = std::thread::spawn(move || {
            observed
                .recv_timeout(Duration::from_secs(30))
                .expect("provider enters controlled poll");
            if stop {
                binding.stop();
            }
            release.send(()).expect("release provider");
        });
        let (_ready, run) = task.into_parts();
        let result = std::panic::AssertUnwindSafe(run()).catch_unwind().await;
        controller.join().expect("controller joined");
        let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        if stop {
            result.expect("shutdown observed during provider poll");
        } else {
            assert!(matches!(
                result,
                Err(CoordinatorTaskError::Operation(CoordinatorError::Failed(_)))
            ));
        }
    }
}

/// Scenario: shutdown occurs before a worker subscribes to authority loss.
/// Guarantees: late subscriptions still wake immediately, so provider cleanup cannot wait for a second shutdown signal.
#[tokio::test]
async fn late_subscribers_observe_authority_loss() {
    bounded(async {
        let h = Harness::start(1, CoordinatorLimits::default()).await;
        let p = h.participant(0);
        h.binding.stop();
        let mut host_loss = h.binding.authority_loss();
        let mut worker_loss = p.authority_loss();
        host_loss.changed().await.expect("host loss visible");
        worker_loss.changed().await.expect("worker loss visible");
        assert!(*host_loss.borrow());
        assert!(*worker_loss.borrow());
        h.finish().await;
    })
    .await;
}
