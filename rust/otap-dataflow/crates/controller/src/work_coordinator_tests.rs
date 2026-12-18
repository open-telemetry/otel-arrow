// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_engine::work_coordinator::{
    AssignmentPhase, CoordinatorDeclaration, CoordinatorError, CoordinatorRuntime,
    ParticipantEvent, WorkCoordinator, WorkId, WorkParticipant, WorkProtocol, WorkSpec,
};
use std::{collections::BTreeSet, net::UdpSocket, rc::Rc};

#[derive(Debug)]
struct Scrapes;
impl WorkProtocol for Scrapes {
    type Work = String;
    type ParticipantRequest = ();
    type CoordinatorNotice = ();
}

// Both provider and node deliberately own !Send state. Only the configuration
// factory and typed metadata cross runtime threads.
struct Discovery {
    sink: String,
    fail_cleanup: bool,
    _local: Rc<()>,
}
impl Discovery {
    fn targets(&self, count: usize) -> Vec<WorkSpec<Scrapes>> {
        (0..count)
            .map(|index| WorkSpec {
                id: WorkId(format!("target-{index}")),
                work: self.sink.clone(),
            })
            .collect()
    }
}

#[async_trait(?Send)]
impl WorkCoordinator<Scrapes> for Discovery {
    async fn run(
        self: Box<Self>,
        mut runtime: CoordinatorRuntime<Scrapes>,
    ) -> Result<(), CoordinatorError> {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .map_err(|e| CoordinatorError::Failed(e.to_string()))?;
        let _ = socket
            .send_to(b"discovery", &self.sink)
            .await
            .map_err(|e| CoordinatorError::Failed(e.to_string()))?;
        runtime.replace_catalog(self.targets(4)).await?;
        runtime.ready()?;
        let mut command = [0; 4];
        loop {
            tokio::select! {
                _ = runtime.shutdown_requested() => return if self.fail_cleanup {
                    Err(CoordinatorError::Failed("fixture cleanup failed".into()))
                } else { Ok(()) },
                result = socket.recv(&mut command) => {
                    assert_eq!(result.expect("fixture command"), 4);
                    match &command {
                        b"more" => runtime.replace_catalog(self.targets(5)).await?,
                        b"fail" => return Err(CoordinatorError::Failed("fixture discovery failed".into())),
                        _ => panic!("unexpected discovery command"),
                    }
                }
            }
        }
    }
}

fn declarations(
    config: &NodeUserConfig,
) -> Result<Vec<CoordinatorDeclaration>, otel_arrow_dfe_config::error::Error> {
    let sink = config.config["sink"]
        .as_str()
        .expect("fixture sink")
        .to_owned();
    let fail_cleanup = config.config["fail_cleanup"].as_bool().unwrap_or(false);
    Ok(vec![CoordinatorDeclaration::new::<Scrapes, _>(
        "targets",
        move || {
            Box::new(Discovery {
                sink,
                fail_cleanup,
                _local: Rc::new(()),
            })
        },
    )])
}

struct Scraper {
    sink: String,
    participant: WorkParticipant<Scrapes>,
    _local: Rc<()>,
}
#[async_trait(?Send)]
impl receiver::Receiver<()> for Scraper {
    async fn start(
        self: Box<Self>,
        mut controls: receiver::ControlChannel<()>,
        effects: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        let Self {
            mut participant,
            sink,
            _local,
        } = *self;
        let failure = |error: String| EngineError::ReceiverError {
            receiver: effects.receiver_id(),
            kind: otel_arrow_dfe_engine::error::ReceiverErrorKind::Other,
            error,
            source_detail: String::new(),
        };
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0")
            .await
            .map_err(|e| failure(e.to_string()))?;
        participant
            .ready_for_assignments()
            .await
            .map_err(|e| failure(e.to_string()))?;
        effects.signal_ready();
        let mut installed = BTreeSet::new();
        loop {
            tokio::select! {
                message = controls.recv() => match message? {
                    NodeControlMsg::DrainIngress { deadline, .. } => {
                        effects.notify_receiver_drained().await?;
                        let _ = socket.send_to(format!("drained:{}", participant.session().core_id).as_bytes(), &sink).await.map_err(|e| failure(e.to_string()))?;
                        return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, []));
                    }
                    NodeControlMsg::Shutdown { deadline, .. } => return Ok(TerminalState::new::<[MetricSetSnapshot; 0]>(deadline, [])),
                    _ => {},
                },
                event = participant.recv() => {
                    let ParticipantEvent::Assignments(snapshot) = event.map_err(|e| failure(e.to_string()))? else { continue; };
                    for assignment in &snapshot.assignments {
                        match &assignment.phase {
                            AssignmentPhase::Offered(offer) => participant.accept(offer).await.map_err(|e| failure(e.to_string()))?,
                            AssignmentPhase::Active(grant) if installed.insert(grant.identity().term) => {
                                participant.activated(grant).await.map_err(|e| failure(e.to_string()))?;
                                let _ticket = grant.try_admit().map_err(|e| failure(e.to_string()))?;
                                let payload = format!("{}:{}", assignment.work.id.0, participant.session().core_id);
                                let _ = socket.send_to(payload.as_bytes(), &assignment.work.work).await.map_err(|e| failure(e.to_string()))?;
                            }
                            AssignmentPhase::Revoking(grant) => participant.released(grant).await.map_err(|e| failure(e.to_string()))?,
                            _ => {},
                        }
                    }
                }
            }
        }
    }
}

fn scraper_create(
    context: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    config: Arc<NodeUserConfig>,
    receiver: &ReceiverConfig,
    _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    let participant = context
        .work_coordinator::<Scrapes>("targets")
        .map_err(|e| otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: e.to_string(),
        })?;
    Ok(ReceiverWrapper::local(
        Scraper {
            sink: config.config["sink"].as_str().expect("sink").to_owned(),
            participant,
            _local: Rc::new(()),
        },
        node,
        config,
        receiver,
    ))
}

static RECEIVERS: &[ReceiverFactory<()>] = &[
    ReceiverFactory {
        name: "urn:test:receiver:coordinated",
        create: scraper_create,
        work_coordinators: Some(declarations),
        context_declarations: Some(ContextDeclarationProvider {
            declarations: |_| Ok(std::iter::once(ContextDeclaration::Arrival).collect()),
        }),
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
    ReceiverFactory {
        name: "urn:otel:receiver:internal_telemetry",
        create: test_receiver_create,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: WiringContract::UNRESTRICTED,
        validate_config: test_validate_config,
    },
];
static FACTORY: PipelineFactory<()> = PipelineFactory::new(
    RECEIVERS,
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[],
);

fn coordinated_config(sink: &str, cores: usize) -> OtelDataflowSpec {
    engine_config_with_pipeline(&format!(
        r#"
        policies:
          resources:
            core_allocation:
              type: core_count
              count: {cores}
        nodes:
          receiver:
            type: "urn:test:receiver:coordinated"
            config:
              sink: "{sink}"
          exporter:
            type: "urn:test:exporter:example"
            config: null
        connections:
          - from: receiver
            to: exporter
"#
    ))
}

// Each sender reports to the bound socket. Compare target IDs independently of
// sender/core, including during the restart and observability fixtures.
fn observe_initial_scrapes(sink: &UdpSocket, cores: usize) -> std::net::SocketAddr {
    sink.set_read_timeout(Some(Duration::from_secs(15)))
        .expect("fixture deadline");
    let mut seen = BTreeSet::new();
    let mut executing_cores = BTreeSet::new();
    let mut discovery = None;
    for _ in 0..5 {
        let mut buf = [0; 64];
        let (len, sender) = sink
            .recv_from(&mut buf)
            .expect("discovery and four executions");
        match std::str::from_utf8(&buf[..len]).expect("fixture event") {
            "discovery" => assert!(discovery.replace(sender).is_none(), "one discovery host"),
            event => {
                let (target, core) = event.split_once(':').expect("target:core");
                assert!(
                    seen.insert(target.to_owned()),
                    "duplicate execution of {target}"
                );
                let _ = executing_cores.insert(core.parse::<usize>().expect("core ID"));
            }
        }
    }
    assert_eq!(
        seen.into_iter().collect::<Vec<_>>(),
        ["target-0", "target-1", "target-2", "target-3"]
    );
    assert_eq!(executing_cores.len(), cores);
    discovery.expect("provider address")
}

/// Scenario: a real two-core pipeline declares one !Send discovery coordinator from its receiver factory.
/// Guarantees: the controller hosts discovery once, binds both !Send nodes, executes every target on one core, and joins shutdown.
#[test]
fn basic_receiver_executes_targets_across_pipeline_instances() {
    let sink = UdpSocket::bind("127.0.0.1:0").expect("isolated fixture socket");
    let config = coordinated_config(&sink.local_addr().expect("address").to_string(), 2);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let _observed = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let deployment = runtime
        .state
        .lock()
        .expect("state")
        .logical_pipelines
        .values()
        .next()
        .expect("deployment")
        .clone();
    for core in &deployment.placement.cores {
        let _ = runtime
            .launch_regular_pipeline_instance(&deployment, core.core_id.id, 0)
            .expect("launch real pipeline");
    }
    let _ = observe_initial_scrapes(&sink, 2);
    let mut buffer = [0; 64];
    runtime.request_shutdown_all(5).expect("drain fleet");
    for _ in 0..2 {
        let length = sink
            .recv(&mut buffer)
            .expect("both receivers drain before deadline");
        assert!(
            std::str::from_utf8(&buffer[..length])
                .expect("drain witness")
                .starts_with("drained:")
        );
    }
    assert!(
        runtime.wait_until_all_instances_exit_for(Duration::from_secs(15)),
        "all runtime instances exit"
    );
    assert!(
        runtime.take_runtime_error().is_none(),
        "normal drain does not trigger failure recovery"
    );
    runtime
        .shutdown_work_coordinators()
        .expect("provider joined");
}

/// Scenario: a coordinated pipeline attempts its first launch after global shutdown has closed admission.
/// Guarantees: the launch is rejected without initializing a provider host.
#[test]
fn coordinated_launch_after_shutdown_does_not_start_hosts() {
    let sink = UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
    let config = coordinated_config(&sink.local_addr().unwrap().to_string(), 1);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let deployment = runtime.state.lock().expect("state").logical_pipelines
        [&PipelineKey::new("g1".into(), "p1".into())]
        .clone();
    runtime.request_shutdown_all(5).expect("close admission");
    let result = runtime.launch_regular_pipeline_instance(
        &deployment,
        deployment.placement.cores[0].core_id.id,
        0,
    );
    runtime.shutdown_work_coordinators().expect("join any host");
    assert!(matches!(result, Err(Error::PipelineLaunchCancelled)));
    assert!(
        deployment.work_coordinators.hosts.get().is_none(),
        "rejected launch initialized coordinator hosts"
    );
}

/// Scenario: a coordinated pipeline panics building its receiver before its control sender is registered.
/// Guarantees: the deployment owns the early failure; registration does not restart the core or fail the engine.
#[test]
fn coordinated_launch_failure_before_registration_stays_scoped() {
    // Fail construction before a participant attaches, so a disconnect cannot be the first cause.
    static FAILING_RECEIVERS: [ReceiverFactory<()>; 2] = [
        ReceiverFactory {
            create: test_receiver_create,
            ..RECEIVERS[0]
        },
        ReceiverFactory { ..RECEIVERS[1] },
    ];
    static FAILING: PipelineFactory<()> = PipelineFactory::new(
        &FAILING_RECEIVERS,
        TEST_PROCESSOR_FACTORIES,
        RECOVERY_TEST_EXPORTER_FACTORIES,
        &[],
    );
    let sink = UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
    let config = coordinated_config(&sink.local_addr().unwrap().to_string(), 1);
    let runtime = test_runtime_with_factory(&config, &FAILING);
    register_existing_pipeline(&runtime, &config);
    let deployment = runtime.state.lock().expect("state").logical_pipelines
        [&PipelineKey::new("g1".into(), "p1".into())]
        .clone();
    let launched = runtime
        .launch_pipeline_thread(
            &deployment,
            deployment.placement.cores[0].core_id.id,
            0,
            runtime.engine_tracing_setup.clone(),
            PipelineLaunch::Regular,
        )
        .expect("launch participant");
    let exited = runtime.wait_until_all_instances_exit_for(Duration::from_secs(30));
    runtime.register_launched_instance(launched);
    let engine_failed =
        runtime.take_runtime_error().is_some() || runtime.global_shutdown_requested();
    runtime.request_shutdown_all(5).expect("shutdown");
    assert!(runtime.wait_for_global_shutdown_completion());
    runtime.shutdown_work_coordinators().expect("join host");
    assert!(exited, "participant should exit before registration");
    let cause = deployment
        .work_coordinators
        .failure
        .get()
        .expect("deployment failure");
    assert!(
        cause.contains("test receiver factory should not be constructed"),
        "unexpected failure: {cause}"
    );
    assert!(
        !engine_failed,
        "a participant panic must not fail the whole engine"
    );
}

/// Scenario: Basic has a committed deployment and receives a no-op, resize, or settings replacement.
/// Guarantees: no-op retains its host identity; unsupported changes fail before generation or rollout counters mutate.
#[test]
fn basic_reconciliation_rejects_changes_before_mutation() {
    let config = coordinated_config("127.0.0.1:1", 1);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _control =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let current = runtime
        .state
        .lock()
        .expect("state")
        .logical_pipelines
        .values()
        .next()
        .expect("deployment")
        .clone();
    let request = |pipeline| ReconfigureRequest {
        pipeline,
        step_timeout_secs: 10,
        drain_timeout_secs: 10,
    };
    let noop = runtime
        .prepare_rollout_plan("g1", "p1", &request(current.resolved.pipeline.clone()))
        .expect("no-op allowed");
    assert_eq!(noop.action, RolloutAction::NoOp);
    assert!(Arc::ptr_eq(
        &noop.target_deployment.work_coordinators,
        &current.work_coordinators
    ));
    let before = {
        let state = runtime.state.lock().expect("state");
        (state.next_rollout_id, state.generation_counters.clone())
    };
    for target in [
        coordinated_config("127.0.0.1:1", 2),
        coordinated_config("127.0.0.1:2", 1),
    ] {
        let candidate = target
            .resolve()
            .pipelines
            .into_iter()
            .find(|p| p.pipeline_id.as_ref() == "p1")
            .expect("candidate")
            .pipeline;
        let error = runtime
            .prepare_rollout_plan("g1", "p1", &request(candidate))
            .expect_err("Basic mutation rejected");
        assert!(matches!(error, ControlPlaneError::InvalidRequest { .. }));
    }
    let state = runtime.state.lock().expect("state");
    assert_eq!(
        (state.next_rollout_id, state.generation_counters.clone()),
        before
    );
}

/// Scenario: discovery fails on command after a committed receiver signals readiness.
/// Guarantees: delete joins the failed host and a fresh create can serve the same logical ID.
#[test]
fn provider_failure_allows_delete_and_recreate() {
    let sink = UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
    let config = coordinated_config(&sink.local_addr().unwrap().to_string(), 1);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let _observed = ObservedStateRunner::start(&runtime);
    register_existing_pipeline(&runtime, &config);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let deployment = runtime.state.lock().unwrap().logical_pipelines[&key].clone();
    let id = runtime
        .launch_regular_pipeline_instance(&deployment, deployment.placement.cores[0].core_id.id, 0)
        .expect("launch");
    runtime
        .wait_for_pipeline_ready(&id, Instant::now() + Duration::from_secs(15))
        .expect("receiver ready");
    let discovery = observe_initial_scrapes(&sink, 1);
    assert_eq!(sink.send_to(b"fail", discovery).expect("fail discovery"), 4);
    assert!(runtime.wait_until_all_instances_exit_for(Duration::from_secs(15)));
    assert!(
        deployment
            .work_coordinators
            .failure
            .get()
            .expect("recorded cause")
            .contains("fixture discovery failed")
    );
    assert_eq!(
        runtime
            .request_delete_pipeline("g1", "p1", 10)
            .expect("delete after join")
            .state,
        "succeeded"
    );

    let fresh_sink = UdpSocket::bind("127.0.0.1:0").expect("fresh fixture socket");
    let fresh_config = coordinated_config(&fresh_sink.local_addr().unwrap().to_string(), 1);
    let request = ReconfigureRequest {
        pipeline: fresh_config.groups[&PipelineGroupId::from("g1")].pipelines
            [&PipelineId::from("p1")]
            .clone(),
        step_timeout_secs: 10,
        drain_timeout_secs: 10,
    };
    let plan = runtime
        .prepare_rollout_plan("g1", "p1", &request)
        .expect("recreate");
    assert_eq!(plan.action, RolloutAction::Create);
    runtime
        .run_create_rollout(&plan)
        .expect("same identity serves again");
    let _ = observe_initial_scrapes(&fresh_sink, 1);
    assert_eq!(
        runtime
            .request_delete_pipeline("g1", "p1", 10)
            .expect("clean up fresh deployment")
            .state,
        "succeeded"
    );
}

/// Scenario: only an inherited composite context selected by a coordinated pipeline changes.
/// Guarantees: Basic rejects the replacement before allocating a generation or rollout ID.
#[test]
fn basic_rejects_selected_context_change_before_rollout() {
    let config = |environment: &str| {
        OtelDataflowSpec::from_yaml(&format!(
            r#"
version: otel_dataflow/v1
policies:
  context:
    entries:
      tenant:
        - type: transport_header
          name: workspace
          store_as: workspace_id
        - type: transport_header_match
          name: environment
          value: {environment}
groups:
  g1:
    pipelines:
      p1:
        policies:
          resources:
            core_allocation: {{type: core_count, count: 1}}
        nodes:
          input:
            type: urn:test:receiver:coordinated
            config: {{sink: "127.0.0.1:1"}}
          output:
            type: urn:test:exporter:example
            header_propagation:
              default:
                selector: {{type: named, named: ["tenant:workspace_id"]}}
                name: stored_name
            config: null
        connections:
          - from: input
            to: output
"#
        ))
        .expect("valid config")
    };
    let live = config("production");
    let target = config("staging");
    let runtime = test_runtime_with_factory(&live, &FACTORY);
    register_existing_pipeline(&runtime, &live);
    let _control =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let counters = || {
        let state = runtime.state.lock().unwrap();
        (state.next_rollout_id, state.generation_counters.clone())
    };
    let before = counters();
    let request = ReconfigureRequest {
        pipeline: runtime.state.lock().unwrap().logical_pipelines[&key]
            .resolved
            .pipeline
            .clone(),
        step_timeout_secs: 10,
        drain_timeout_secs: 10,
    };
    let error = runtime
        .prepare_rollout_plan_for_engine_operation(
            "g1",
            "p1",
            &request,
            Some(&target),
            None,
            None,
            None,
        )
        .expect_err("context replacement rejected");
    assert!(
        matches!(error, ControlPlaneError::InvalidRequest {message} if message.contains("Basic work coordination"))
    );
    assert_eq!(counters(), before);
}

/// Scenario: a coordinator in system/observability returns an error during final cleanup.
/// Guarantees: observability drains as an expected shutdown and the engine joins its host and reports the cleanup failure.
#[test]
fn observability_coordinator_is_drained_and_joined() {
    static OBS_FACTORY: PipelineFactory<()> = PipelineFactory::new(
        &[ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: scraper_create,
            work_coordinators: Some(declarations),
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        }],
        &[],
        RECOVERY_TEST_EXPORTER_FACTORIES,
        &[],
    );
    let sink = UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
    let config = OtelDataflowSpec::from_yaml(&format!(
        r#"
version: otel_dataflow/v1
engine:
  observability:
    pipeline:
      nodes:
        receiver:
          type: urn:otel:receiver:internal_telemetry
          config: {{sink: "{}", fail_cleanup: true}}
        output:
          type: urn:test:exporter:example
          config: null
      connections:
        - from: receiver
          to: output
groups: {{}}
"#,
        sink.local_addr().unwrap()
    ))
    .expect("valid observability pipeline");
    let runtime = test_runtime_with_factory(&config, &OBS_FACTORY);
    let _observed = ObservedStateRunner::start(&runtime);
    let resolved = config.resolve().into_parts().2.expect("system pipeline");
    let core = available_core_ids()[0];
    let placement = PipelinePlacement {
        pipeline_group_id: resolved.pipeline_group_id.clone(),
        pipeline_id: resolved.pipeline_id.clone(),
        cores: vec![CorePlacement::from_core_id(core, &NumaTopology::unknown())],
    };
    let deployment = LogicalPipelineDeployment::new(
        resolved,
        InheritedExtensionRegistrations::default(),
        runtime
            .state
            .lock()
            .unwrap()
            .latest_context_bindings
            .clone(),
        0,
        placement,
        Arc::new(ListenerGroupSnapshot::empty()),
    );
    let id = runtime
        .launch_regular_pipeline_instance(&deployment, core.id, 0)
        .expect("launch system pipeline");
    runtime
        .wait_for_pipeline_ready(&id, Instant::now() + Duration::from_secs(15))
        .expect("observability ready");
    let discovery = observe_initial_scrapes(&sink, 1);
    let telemetry = runtime.hold_controller_telemetry();
    runtime
        .request_shutdown_all(10)
        .expect("start phased shutdown");
    assert_eq!(
        sink.send_to(b"more", discovery)
            .expect("discover during telemetry handoff"),
        4
    );
    let mut buffer = [0; 64];
    let len = sink
        .recv(&mut buffer)
        .expect("observability still executes new work during handoff");
    assert_eq!(&buffer[..len], format!("target-4:{}", core.id).as_bytes());
    drop(telemetry);
    assert!(runtime.wait_until_all_instances_exit_for(Duration::from_secs(15)));
    let error = runtime
        .shutdown_work_coordinators()
        .expect_err("system host cleanup error reaches engine shutdown");
    assert!(
        error.to_string().contains("fixture cleanup failed"),
        "{error}"
    );
    assert!(
        deployment.work_coordinators.failure.get().is_none(),
        "participant exit was expected during observability drain"
    );
}

/// Scenario: a Basic participant fails under a policy that would ordinarily recover one core.
/// Guarantees: the controller stops only that fleet, retains the cause, and leaves the sibling serving.
#[test]
fn basic_participant_failure_suppresses_per_core_recovery() {
    let config = coordinated_config("127.0.0.1:1", 2);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let _failed_control =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let mut remaining_control =
        register_runtime_instance(&runtime, "g1", "p1", 1, 0, RuntimeInstanceLifecycle::Active);
    let mut sibling = register_runtime_instance(
        &runtime,
        "g1",
        "other",
        0,
        0,
        RuntimeInstanceLifecycle::Active,
    );
    let owner = {
        let mut state = runtime.state.lock().expect("state");
        let owner = Arc::clone(
            &state
                .logical_pipelines
                .values()
                .next()
                .expect("deployment")
                .work_coordinators,
        );
        for core in 0..2 {
            state
                .runtime_instances
                .get_mut(&deployed_key("g1", "p1", core, 0))
                .expect("registered")
                .coordinator_owner = Some(Arc::downgrade(&owner));
        }
        owner
    };
    runtime.note_instance_exit(
        deployed_key("g1", "p1", 0, 0),
        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime("participant failed".into())),
    );
    assert!(matches!(
        remaining_control.try_recv(),
        Ok(RuntimeControlMsg::Shutdown { .. })
    ));
    {
        let state = runtime.state.lock().expect("state");
        assert!(
            state
                .runtime_recoveries
                .values()
                .all(|recovery| recovery.worker_id.is_none())
        );
        assert!(!state.global_shutdown_requested);
    }
    runtime.note_instance_exit(deployed_key("g1", "p1", 1, 0), RuntimeInstanceExit::Success);
    assert!(
        sibling.try_recv().is_err(),
        "unrelated pipeline received no shutdown"
    );
    assert_eq!(
        owner.failure.get().map(String::as_str),
        Some("participant failed")
    );
    assert!(runtime.take_runtime_error().is_none());
    runtime.note_instance_exit(
        deployed_key("g1", "other", 0, 0),
        RuntimeInstanceExit::Success,
    );
}

/// Register a real capacity-one control channel on the committed test deployment.
fn register_coordinated_control(
    runtime: &Arc<ControllerRuntime<()>>,
    key: &PipelineKey,
    core: usize,
    full: bool,
) -> RuntimeCtrlMsgReceiver<()> {
    let (owner, bindings) = {
        let state = runtime.state.lock().expect("state");
        (
            Arc::downgrade(&state.logical_pipelines[key].work_coordinators),
            Arc::clone(&state.latest_context_bindings),
        )
    };
    let (tx, rx) = runtime_ctrl_msg_channel(1);
    if full {
        tx.try_send(RuntimeControlMsg::CancelTimer { node_id: 7 })
            .expect("fill sole slot");
    }
    runtime.register_launched_instance(LaunchedPipelineThread {
        coordinator_owner: Some(owner),
        pipeline_key: deployed_key(
            key.pipeline_group_id().as_ref(),
            key.pipeline_id().as_ref(),
            core,
            0,
        ),
        control_sender: Arc::new(tx),
        context_bindings: bindings,
        startup_ready: Arc::new(AtomicBool::new(true)),
        _marker: std::marker::PhantomData,
    });
    rx
}

/// Scenario: a peer fails while explicit shutdown owns the remaining core's control sender.
/// Guarantees: a rejected stop is redelivered with the peer failure, but an accepted stop is never duplicated.
#[tokio::test]
async fn peer_failure_during_explicit_shutdown_preserves_delivery() {
    struct FailPeer {
        runtime: std::sync::Weak<ControllerRuntime<()>>,
        sender: RuntimeCtrlMsgSender<()>,
    }

    impl PipelineAdminSender for FailPeer {
        fn try_send_shutdown(&self, deadline: Instant, reason: String) -> Result<(), EngineError> {
            if reason == "pipeline shutdown" {
                self.runtime
                    .upgrade()
                    .expect("live runtime")
                    .note_instance_exit(
                        deployed_key("g1", "p1", 1, 0),
                        RuntimeInstanceExit::Error(RuntimeInstanceError::runtime(
                            "peer failed".into(),
                        )),
                    );
            }
            self.sender.try_send_shutdown(deadline, reason)
        }
    }

    for full in [false, true] {
        let config = coordinated_config("127.0.0.1:1", 2);
        let runtime = test_runtime_with_factory(&config, &FACTORY);
        register_existing_pipeline(&runtime, &config);
        let key = PipelineKey::new("g1".into(), "p1".into());
        let owner = Arc::clone(
            &runtime.state.lock().expect("state").logical_pipelines[&key].work_coordinators,
        );
        let _peer = register_coordinated_control(&runtime, &key, 1, false);
        let (sender, mut queue) = runtime_ctrl_msg_channel(1);
        if full {
            sender
                .try_send(RuntimeControlMsg::CancelTimer { node_id: 7 })
                .expect("fill queue");
        }
        let mut launch = launched_runtime_instance(&runtime, "g1", "p1", 0, 0);
        let instance = launch.pipeline_key.clone();
        launch.coordinator_owner = Some(Arc::downgrade(&owner));
        launch.control_sender = Arc::new(FailPeer {
            runtime: Arc::downgrade(&runtime),
            sender,
        });
        runtime.register_launched_instance(launch);

        let result = runtime.request_instance_shutdown(&instance, 30, "pipeline shutdown");
        assert_eq!(result.is_err(), full);
        assert_eq!(owner.failure.get().map(String::as_str), Some("peer failed"));
        if full {
            assert!(matches!(
                queue.try_recv(),
                Ok(RuntimeControlMsg::CancelTimer { .. })
            ));
        }
        // The redelivery worker runs on a native thread, outside Tokio's clock.
        tokio::time::timeout(Duration::from_secs(15), async {
            let RuntimeControlMsg::Shutdown { reason, .. } = queue.recv().await.expect("stop")
            else {
                panic!("expected shutdown");
            };
            assert_eq!(
                reason,
                if full {
                    "peer failed"
                } else {
                    "pipeline shutdown"
                }
            );
            assert!(
                queue.recv().await.is_err(),
                "sender released after one stop"
            );
        })
        .await
        .expect("shutdown delivery and sender release");
        runtime.note_instance_exit(instance, RuntimeInstanceExit::Success);
    }
}

/// Scenario: a committed coordinator fails with a full control queue, and another full instance registers late.
/// Guarantees: each receives one shutdown with the original cause when space returns, while a ready peer stops immediately and a sibling keeps serving.
#[tokio::test]
async fn coordinator_failure_redelivers_shutdown_to_full_control_queues() {
    let config = coordinated_config("127.0.0.1:1", 3);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let owner =
        Arc::clone(&runtime.state.lock().expect("state").logical_pipelines[&key].work_coordinators);
    let mut full = register_coordinated_control(&runtime, &key, 0, true);
    let mut ready = register_coordinated_control(&runtime, &key, 1, false);
    let mut sibling = register_runtime_instance(
        &runtime,
        "g1",
        "other",
        0,
        0,
        RuntimeInstanceLifecycle::Active,
    );

    runtime.fail_coordinated_deployment(&key, 0, &owner, "discovery failed".into());
    let RuntimeControlMsg::Shutdown { deadline, reason } =
        ready.try_recv().expect("ready peer stopped immediately")
    else {
        panic!("expected shutdown");
    };
    assert_eq!(reason, "discovery failed");
    let mut late = register_coordinated_control(&runtime, &key, 2, true);
    runtime.fail_coordinated_deployment(&key, 0, &owner, "duplicate failure".into());
    // Neither queue has had a free slot since the first dispatch attempt.
    for (rx, expected_deadline) in [(&mut late, None), (&mut full, Some(deadline))] {
        assert!(matches!(
            rx.try_recv(),
            Ok(RuntimeControlMsg::CancelTimer { node_id: 7 })
        ));
        tokio::time::timeout(Duration::from_secs(15), async {
            let RuntimeControlMsg::Shutdown { deadline, reason } =
                rx.recv().await.expect("automatic redelivery")
            else {
                panic!("expected shutdown");
            };
            assert_eq!(reason, "discovery failed");
            if let Some(expected) = expected_deadline {
                assert_eq!(
                    deadline, expected,
                    "retry preserves original drain deadline"
                );
            }
            assert!(
                rx.recv().await.is_err(),
                "the sole sender was released after delivery"
            );
        })
        .await
        .expect("redelivery and sender release");
    }
    assert!(sibling.try_recv().is_err());
    assert!(
        !runtime
            .state
            .lock()
            .expect("state")
            .global_shutdown_requested
    );
}

/// Scenario: a failed deployment's late instance registers with a full queue at an expired global drain deadline.
/// Guarantees: redelivery stops at that deadline and releases the sender for a subsequent explicit shutdown.
#[test]
fn coordinator_failure_expires_redelivery_to_a_full_control_queue() {
    let config = coordinated_config("127.0.0.1:1", 1);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let key = PipelineKey::new("g1".into(), "p1".into());
    let instance = deployed_key("g1", "p1", 0, 0);
    let owner =
        Arc::clone(&runtime.state.lock().expect("state").logical_pipelines[&key].work_coordinators);
    runtime.fail_coordinated_deployment(&key, 0, &owner, "discovery failed".into());
    {
        let mut state = runtime.state.lock().expect("state");
        state.global_shutdown_requested = true;
        state.global_shutdown_deadline = Some(Instant::now());
    }
    let mut rx = register_coordinated_control(&runtime, &key, 0, true);
    // Free the slot after the deadline. Only an explicit request can now use it.
    assert!(matches!(
        rx.try_recv(),
        Ok(RuntimeControlMsg::CancelTimer { node_id: 7 })
    ));
    let (state, _) = runtime
        .state_changed
        .wait_timeout_while(
            runtime.state.lock().expect("state"),
            Duration::from_secs(15),
            |state| state.runtime_instances[&instance].control_sender.is_none(),
        )
        .expect("wait for retry to release the sender");
    assert!(
        state.runtime_instances[&instance].control_sender.is_some(),
        "expired redelivery still holds sender"
    );
    drop(state);
    runtime
        .request_instance_shutdown(&instance, 10, "explicit shutdown")
        .expect("sender restored");
    assert!(
        matches!(rx.try_recv(), Ok(RuntimeControlMsg::Shutdown { reason, .. }) if reason == "explicit shutdown")
    );
}

/// Scenario: discovery fails after candidate readiness but before a create rollout commits.
/// Guarantees: the candidate cannot commit or shut down a sibling, and rollback preserves the cause.
#[test]
fn candidate_failure_at_commit_rolls_back_only_candidate() {
    let config = coordinated_config("127.0.0.1:1", 1);
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let pipeline = config
        .resolve()
        .pipelines
        .into_iter()
        .find(|p| p.pipeline_id.as_ref() == "p1")
        .expect("source config")
        .pipeline;
    let request = ReconfigureRequest {
        pipeline,
        step_timeout_secs: 1,
        drain_timeout_secs: 1,
    };
    let plan = runtime
        .prepare_rollout_plan("g1", "candidate", &request)
        .expect("create");
    let mut sibling =
        register_runtime_instance(&runtime, "g1", "p1", 0, 0, RuntimeInstanceLifecycle::Active);
    let owner = &plan.target_deployment.work_coordinators;
    let generation = plan.target_deployment.baseline_generation;
    let id = deployed_key("g1", "candidate", plan.target_assigned_cores[0], generation);
    let _control = register_runtime_instance(
        &runtime,
        "g1",
        "candidate",
        id.core_id,
        generation,
        RuntimeInstanceLifecycle::Exited(RuntimeInstanceExit::Error(
            RuntimeInstanceError::runtime("reader exited".into()),
        )),
    );
    runtime
        .state
        .lock()
        .expect("state")
        .runtime_instances
        .get_mut(&id)
        .expect("recorded exit")
        .coordinator_owner = Some(Arc::downgrade(owner));
    assert_eq!(
        runtime
            .commit_pipeline_deployment(&plan)
            .expect_err("exit recorded before callback"),
        "reader exited"
    );
    runtime.fail_coordinated_deployment(
        &plan.pipeline_key,
        plan.target_deployment.baseline_generation,
        owner,
        "discovery failed".into(),
    );
    let reason = runtime
        .commit_pipeline_deployment(&plan)
        .expect_err("failed candidate");
    assert_eq!(reason, "discovery failed");
    assert!(matches!(
        runtime.rollback_create_rollout(&plan, &[], reason),
        Err(RolloutExecutionError::Failed(_))
    ));
    {
        let state = runtime.state.lock().expect("state");
        assert!(!state.logical_pipelines.contains_key(&plan.pipeline_key));
        assert!(!state.global_shutdown_requested && state.first_error.is_none());
    }
    assert!(sibling.try_recv().is_err());

    // Even a previously prepared create cannot reuse the key while old workers linger.
    let retry = runtime
        .prepare_rollout_plan("g1", "candidate", &request)
        .expect("prepare retry");
    let _control = register_runtime_instance(
        &runtime,
        "g1",
        "candidate",
        0,
        0,
        RuntimeInstanceLifecycle::Active,
    );
    let id = deployed_key("g1", "candidate", 0, 0);
    runtime
        .state
        .lock()
        .expect("state")
        .runtime_instances
        .get_mut(&id)
        .expect("candidate worker")
        .coordinator_owner = Some(Arc::downgrade(owner));
    assert!(matches!(
        runtime.insert_rollout_plan(&retry),
        Err(ControlPlaneError::RolloutConflict)
    ));
    runtime.note_instance_exit(id, RuntimeInstanceExit::Success);
    runtime
        .insert_rollout_plan(&retry)
        .expect("reservation cleared after confirmed exit");
}

/// Scenario: a live create rolls back after one coordinated receiver is ready.
/// Guarantees: the candidate quiesces before its participant exits, and its host joins without a spurious failure.
#[test]
fn create_rollback_quiesces_candidate_before_drain() {
    let sink = UdpSocket::bind("127.0.0.1:0").expect("fixture socket");
    let config = coordinated_config(&sink.local_addr().expect("address").to_string(), 2);
    let runtime = test_runtime_with_factory(&empty_pipeline_group_config(), &FACTORY);
    let _observed = ObservedStateRunner::start(&runtime);
    let pipeline = config
        .resolve()
        .pipelines
        .into_iter()
        .find(|p| p.pipeline_id.as_ref() == "p1")
        .expect("source config")
        .pipeline;
    let plan = prepare_rollback_test_plan(&runtime, pipeline, 10, 10);
    let deployment = &plan.target_deployment;
    let id = runtime
        .launch_regular_pipeline_instance(
            deployment,
            plan.target_assigned_cores[0],
            deployment.baseline_generation,
        )
        .expect("launch candidate");
    runtime
        .wait_for_pipeline_ready(&id, Instant::now() + Duration::from_secs(10))
        .expect("candidate ready");
    let result = runtime.rollback_create_rollout(&plan, &[id], "cancel create".to_owned());
    assert!(
        matches!(result, Err(RolloutExecutionError::Failed(reason)) if reason == "cancel create")
    );
    assert!(deployment.work_coordinators.failure.get().is_none());
    let hosts = deployment
        .work_coordinators
        .hosts
        .get()
        .expect("host initialized")
        .as_ref()
        .expect("host started");
    assert!(
        matches!(
            hosts.bindings.take::<Scrapes>(
                &plan.pipeline_group_id,
                &plan.pipeline_id,
                &"receiver".into(),
                "targets",
                plan.target_assigned_cores[1],
                deployment.baseline_generation
            ),
            Err(CoordinatorError::Unavailable)
        ),
        "the host stopped even though the second instance never bound"
    );

    assert!(runtime.take_runtime_error().is_none());
}

static PROCESSORS: &[ProcessorFactory<()>] = &[ProcessorFactory {
    name: "urn:test:processor:coordinated",
    create: test_processor_create,
    work_coordinators: Some(declarations),
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: test_validate_config,
}];
static EXPORTERS: &[ExporterFactory<()>] = &[ExporterFactory {
    name: "urn:test:exporter:coordinated",
    create: test_exporter_create,
    work_coordinators: Some(declarations),
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: test_validate_config,
}];

/// Scenario: receivers, processors and exporters declare the same protocol role under different node IDs.
/// Guarantees: declarations remain node-scoped and every node kind uses the same typed PipelineContext binding.
#[test]
fn coordinator_binding_is_available_to_every_node_kind() {
    use otel_arrow_dfe_engine::work_coordinator::{
        CoordinatorBindings, CoordinatorKey, ParticipantSession,
    };
    let factory = PipelineFactory::new(RECEIVERS, PROCESSORS, EXPORTERS, &[]);
    let config = PipelineConfig::from_yaml(
        "g".into(),
        "p".into(),
        r#"
nodes:
  input:
    type: urn:test:receiver:coordinated
    config: {sink: "127.0.0.1:1"}
  process:
    type: urn:test:processor:coordinated
    config: {sink: "127.0.0.1:1"}
  output:
    type: urn:test:exporter:coordinated
    config: {sink: "127.0.0.1:1"}
connections:
  - from: input
    to: process
  - from: process
    to: output
"#,
    )
    .expect("pipeline");
    let declarations = factory
        .work_coordinator_declarations(&config)
        .expect("declarations");
    assert_eq!(declarations.len(), 3);
    let mut bindings = CoordinatorBindings::default();
    let mut tasks = Vec::new();
    for (node, declaration) in declarations {
        let key = CoordinatorKey {
            group_id: "g".into(),
            pipeline_id: "p".into(),
            node_id: node.clone(),
            role: declaration.role.clone(),
        };
        let (binding, task) = declaration
            .prepare(
                key,
                vec![ParticipantSession {
                    core_id: 0,
                    generation: 7,
                    nonce: 1,
                }],
                Arc::new(|_| panic!("normal setup cleanup must not fail")),
            )
            .expect("prepare");
        bindings
            .insert(
                node.clone(),
                "targets".into(),
                config.nodes()[&node].kind(),
                binding,
            )
            .expect("unique node role");
        tasks.push(task);
    }
    let bindings = Arc::new(bindings);
    let mut context = ControllerContext::new(TelemetryRegistryHandle::new())
        .pipeline_context_with_generation("g".into(), "p".into(), 0, 1, 0, 7);
    context.set_work_coordinators(Arc::clone(&bindings));
    let mut participants = Vec::new();
    for (node, settings) in config.node_iter() {
        let node_context = context.with_node_context(
            node.clone(),
            settings.r#type.clone(),
            settings.kind(),
            HashMap::new(),
        );
        participants.push(
            node_context
                .work_coordinator::<Scrapes>("targets")
                .expect("typed node binding"),
        );
    }
    bindings.begin_shutdown();
    drop(participants);
    bindings.stop();
    drop(tasks);
}
