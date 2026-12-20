// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_config::extension::ExtensionUserConfig;
use otel_arrow_dfe_engine::capability::registry::Capabilities;
use otel_arrow_dfe_engine::config::ExtensionConfig;
use otel_arrow_dfe_engine::context::ExtensionContext;
use otel_arrow_dfe_engine::control::ExtensionControlMsg;
use otel_arrow_dfe_engine::extension::{EffectHandler, ExtensionBundle, ExtensionWrapper};
use otel_arrow_dfe_engine::shared::extension;
use otel_arrow_dfe_engine::testing::capability::no_op_stateless::{
    NoOpStateless, SharedNoOpStateless,
};
use otel_arrow_dfe_engine::work_coordinator::{
    CoordinatorDeclaration, CoordinatorError, CoordinatorRuntime, WorkCoordinator, WorkProtocol,
};
use otel_arrow_dfe_engine::{ExtensionFactory, ExtensionKind, extension_capabilities};
use std::cell::RefCell;

// Only the test's current-thread LocalSet runs host lifecycle callbacks. The
// pipeline threads see only the actual capability handles, not this capture.
thread_local! {
    static STARTED: RefCell<Vec<Provider>> = const { RefCell::new(Vec::new()) };
    static STOPPED: RefCell<Vec<ExtensionId>> = const { RefCell::new(Vec::new()) };
    // Only the launch thread can supply a gate to its coordinator factory.
    static LAUNCH_GATE: RefCell<Option<LaunchGate>> = const { RefCell::new(None) };
}

struct GateProtocol;

impl WorkProtocol for GateProtocol {
    type Work = ();
    type ParticipantRequest = ();
    type CoordinatorNotice = ();
}

struct LaunchGate {
    entered: std_mpsc::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
}

#[async_trait(?Send)]
impl WorkCoordinator<GateProtocol> for LaunchGate {
    async fn run(
        self: Box<Self>,
        mut runtime: CoordinatorRuntime<GateProtocol>,
    ) -> Result<(), CoordinatorError> {
        self.entered.send(()).expect("report coordinator startup");
        self.release.await.expect("release coordinator readiness");
        runtime.ready()?;
        runtime.shutdown_requested().await;
        Ok(())
    }
}

#[derive(Clone)]
struct Provider {
    id: ExtensionId,
    // Each factory invocation allocates its own history. Only handles cloned
    // from that provider can record bindings across pipeline threads.
    generations: Arc<Mutex<Vec<u64>>>,
    fail_receiver: Arc<tokio::sync::Notify>,
    fail_on_bind: Option<Arc<tokio::sync::Notify>>,
}

#[async_trait]
impl SharedNoOpStateless for Provider {
    fn name(&self) -> &str {
        self.id.as_ref()
    }

    fn echo(&self, value: u64) -> u64 {
        self.generations
            .lock()
            .expect("binding history")
            .push(value);
        if let Some(failure) = &self.fail_on_bind {
            failure.notify_one();
        }
        value
    }

    async fn ping(&self) -> u64 {
        self.fail_receiver.notified().await;
        0
    }

    async fn echo_async(&self, value: String) -> String {
        value
    }
}

#[async_trait]
impl extension::Extension for Provider {
    async fn start(
        self: Box<Self>,
        mut control: extension::ControlChannel,
        effects: EffectHandler,
    ) -> Result<TerminalState, EngineError> {
        STARTED.with_borrow_mut(|started| started.push((*self).clone()));
        effects.signal_ready();
        if let Some(failure) = &self.fail_on_bind {
            failure.notified().await;
            return Err(EngineError::InternalError {
                message: "injected provider failure".into(),
            });
        }
        while let Ok(message) = control.recv().await {
            if matches!(message, ExtensionControlMsg::Shutdown { .. }) {
                STOPPED.with_borrow_mut(|stopped| stopped.push(self.id.clone()));
                return Ok(TerminalState::default());
            }
        }
        Err(EngineError::InternalError {
            message: "provider control channel closed before shutdown".into(),
        })
    }
}

fn provider_create(
    _: &ExtensionContext,
    id: ExtensionId,
    config: Arc<ExtensionUserConfig>,
    runtime: &ExtensionConfig,
) -> Result<ExtensionBundle, otel_arrow_dfe_config::error::Error> {
    let fail_on_bind = (config.config["fail_on_bind"] == true).then(Arc::default);
    Ok(ExtensionWrapper::builder(id.clone(), config, runtime)
        .active()
        .with_readiness_probe()
        .shared(Provider {
            id,
            generations: Arc::default(),
            fail_receiver: Arc::default(),
            fail_on_bind,
        })
        .build()
        .expect("shared provider should build"))
}

struct Consumer(Box<dyn SharedNoOpStateless>);

#[async_trait(?Send)]
impl receiver::Receiver<()> for Consumer {
    async fn start(
        self: Box<Self>,
        control: receiver::ControlChannel<()>,
        effects: receiver::EffectHandler<()>,
    ) -> Result<TerminalState, EngineError> {
        tokio::select! {
            result = Box::new(RecoveryTestReceiver).start(control, effects) => result,
            _ = self.0.ping() => Err(EngineError::InternalError {
                message: "injected runtime failure".into(),
            }),
        }
    }
}

fn consumer_create(
    context: PipelineContext,
    node: otel_arrow_dfe_engine::node::NodeId,
    config: Arc<NodeUserConfig>,
    receiver: &ReceiverConfig,
    capabilities: &Capabilities,
) -> Result<ReceiverWrapper<()>, otel_arrow_dfe_config::error::Error> {
    if config.config["revision"] == "fail" && context.core_id() == 1 {
        return Err(otel_arrow_dfe_config::error::Error::InvalidUserConfig {
            error: "injected second-core failure".into(),
        });
    }
    let provider = capabilities
        .require_shared::<NoOpStateless>()
        .expect("inherited provider should resolve");
    let _ = provider.echo(context.deployment_generation());
    if context.core_id() == 0 {
        Ok(ReceiverWrapper::local(
            Consumer(provider),
            node,
            config,
            receiver,
        ))
    } else {
        Ok(ReceiverWrapper::local(
            RecoveryTestReceiver,
            node,
            config,
            receiver,
        ))
    }
}

static FACTORY: PipelineFactory<()> = PipelineFactory::new(
    &[
        ReceiverFactory {
            name: "urn:test:receiver:consumer",
            create: consumer_create,
            work_coordinators: Some(|_| {
                Ok(LAUNCH_GATE
                    .take()
                    .map(|gate| {
                        CoordinatorDeclaration::new::<GateProtocol, _>("gate", move || {
                            Box::new(gate)
                        })
                    })
                    .into_iter()
                    .collect())
            }),
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
        ReceiverFactory {
            name: "urn:otel:receiver:internal_telemetry",
            create: recovery_test_receiver_create,
            work_coordinators: None,
            context_declarations: None,
            wiring_contract: WiringContract::UNRESTRICTED,
            validate_config: test_validate_config,
        },
    ],
    TEST_PROCESSOR_FACTORIES,
    RECOVERY_TEST_EXPORTER_FACTORIES,
    &[ExtensionFactory {
        name: "urn:test:extension:provider",
        description: "Shared provider for live-control tests",
        documentation_url: "",
        kind: ExtensionKind::Provider(extension_capabilities!(shared: Provider => [NoOpStateless])),
        create: provider_create,
        validate_config: test_validate_config,
    }],
);

fn hosted_config() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
extensions:
  root: {type: "urn:test:extension:provider"}
groups:
  g1:
    extensions:
      scoped: {type: "urn:test:extension:provider"}
"#,
    )
    .expect("hosted configuration")
}

fn consumer_pipeline(id: &str, start: usize, end: usize, revision: &str) -> PipelineConfig {
    PipelineConfig::from_yaml_allowing_inherited_extensions(
        "g1".into(),
        id.to_owned().into(),
        &format!(
            r#"
policies:
  resources:
    core_allocation:
      type: core_set
      set: [{{start: {start}, end: {end}}}]
  runtime_recovery:
    max_restarts: 1
    initial_backoff: 1ms
    max_backoff: 1ms
    startup_timeout: 10s
nodes:
  engine_input:
    type: "urn:test:receiver:consumer"
    config: {{revision: {revision}}}
    capabilities: {{no_op_stateless: root}}
  group_input:
    type: "urn:test:receiver:consumer"
    config: {{revision: {revision}}}
    capabilities: {{no_op_stateless: scoped}}
  output:
    type: "urn:test:exporter:example"
connections:
  - {{from: engine_input, to: output}}
  - {{from: group_input, to: output}}
"#
        ),
    )
    .expect("consumer pipeline")
}

fn replace(runtime: &Arc<ControllerRuntime<()>>, revision: &str) -> RolloutStatus {
    let plan = prepare_rollback_test_plan(runtime, consumer_pipeline("p1", 0, 1, revision), 10, 10);
    assert_eq!(plan.action, RolloutAction::Replace);
    let id = plan.rollout.rollout_id.clone();
    Arc::clone(runtime).run_rollout(plan);
    runtime
        .rollout_status_snapshot(&id)
        .expect("finished rollout")
}

fn exercise_consumer_churn(runtime: &Arc<ControllerRuntime<()>>, providers: &[Provider]) {
    assert_eq!(
        providers.iter().map(Provider::name).collect::<Vec<_>>(),
        ["root", "scoped"]
    );
    let check_bindings = |expected: &[u64]| {
        for provider in providers {
            assert_eq!(
                provider.generations.lock().expect("bindings").as_slice(),
                expected,
                "bindings for {}",
                provider.name()
            );
        }
    };

    // Partial reconciliation must restore omitted declarations before
    // resolving either pipeline's capability bindings.
    let config = runtime.engine_config_snapshot();
    let mut desired = empty_pipeline_group_config();
    let group = desired.groups.get_mut("g1").expect("group");
    _ = group
        .pipelines
        .insert("p1".into(), consumer_pipeline("p1", 0, 1, "initial"));
    _ = group
        .pipelines
        .insert("p2".into(), consumer_pipeline("p2", 2, 2, "initial"));
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired, false))
        .expect("add consumers");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    let mut expected = vec![0, 0, 0];
    check_bindings(&expected);

    let deleted = runtime
        .request_delete_pipeline("g1", "p2", 10)
        .expect("delete consumer");
    assert_eq!(deleted.state, "succeeded");
    let replaced = replace(runtime, "replacement");
    assert_eq!(replaced.state, ApiPipelineRolloutState::Succeeded);
    let generation = replaced.target_generation;
    expected.extend([generation, generation]);
    check_bindings(&expected);
    let committed = runtime.engine_config_snapshot();
    assert_eq!(committed.extensions, config.extensions);
    assert_eq!(
        committed.groups["g1"].extensions,
        config.groups["g1"].extensions
    );
    assert!(!committed.groups["g1"].pipelines.contains_key("p2"));

    let failed = replace(runtime, "fail");
    assert_eq!(failed.state, ApiPipelineRolloutState::Failed);
    assert!(
        failed
            .failure_reason
            .as_deref()
            .is_some_and(|s| s.contains("injected second-core failure"))
    );
    let candidate = failed.target_generation;
    expected.extend([candidate, generation]);
    check_bindings(&expected);
    assert_eq!(runtime.engine_config_snapshot(), committed);

    // Only the restored core-zero engine consumer awaits this permit.
    providers[0].fail_receiver.notify_one();
    let recovered = candidate + 1;
    let key = PipelineKey::new("g1".into(), "p1".into());
    let _ = wait_for_observed_status(runtime, &key, |status| {
        status.serving_generations().get(&0) == Some(&recovered)
            && status
                .instance_status(1, generation)
                .is_some_and(|instance| matches!(instance.phase(), PipelinePhase::Running))
            && status.running_cores() == 2
            && status.readiness()
    });
    expected.push(recovered);
    check_bindings(&expected);
    assert_eq!(runtime.engine_config_snapshot(), committed);
}

/// Scenario: two pipelines share engine and group providers. One is deleted; the other
/// is replaced, rolled back after a partial cutover, then recovered after a runtime error.
/// Guarantees: every binding reaches the original hosts, which stop after producers and
/// before observability, in reverse declaration order.
#[tokio::test(flavor = "current_thread")]
async fn inherited_providers_survive_consumer_churn() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let config = hosted_config();
            let registry = ExtensionScopeRegistry::default();
            let (filter, handle) =
                RuntimeLogFilter::new(config.engine.telemetry.logs.level.as_ref());
            let (runtime, _, _) = test_runtime_with_supplied_log_filter_and_topology(
                &config,
                &FACTORY,
                NumaTopology::unknown(),
                filter,
                handle,
                registry.clone(),
            );
            let _runner = ObservedStateRunner::start(&runtime);
            let telemetry = InternalTelemetrySystem::default();
            let hosts = FACTORY
                .prepare_extension_scope_hosts(
                    &config,
                    &ControllerContext::new(telemetry.registry()),
                    telemetry.reporter(),
                    registry,
                )
                .expect("prepare providers")
                .start()
                .await
                .expect("start providers");
            let providers = STARTED.take();
            // An assertion during a rollout must not strand the pipeline threads.
            let result = catch_unwind(AssertUnwindSafe(|| {
                exercise_consumer_churn(&runtime, &providers);
            }));

            let guard = runtime.hold_controller_telemetry();
            let observability = deployed_key(
                SYSTEM_PIPELINE_GROUP_ID,
                SYSTEM_OBSERVABILITY_PIPELINE_ID,
                3,
                0,
            );
            let (sender, notices) = notifying_admin_sender();
            register_runtime_instance_with_sender(
                &runtime,
                observability.clone(),
                sender,
                RuntimeInstanceLifecycle::Active,
            );
            runtime.request_shutdown_all(10).expect("request shutdown");
            runtime.wait_until_all_producer_instances_exit();
            for worker in
                std::mem::take(&mut *runtime.recovery_workers.lock().expect("recovery workers"))
            {
                worker.join().expect("recovery should finish");
            }
            assert!(
                !runtime
                    .state
                    .lock()
                    .expect("state")
                    .has_pending_producer_work()
            );
            assert!(STARTED.take().is_empty());
            assert!(STOPPED.take().is_empty());
            hosts.shutdown().await.expect("stop providers");
            assert_eq!(
                STOPPED.take(),
                [ExtensionId::from("scoped"), ExtensionId::from("root")]
            );
            assert!(matches!(
                notices.try_recv(),
                Err(std_mpsc::TryRecvError::Empty)
            ));
            drop(guard);
            let _ = notices
                .recv_timeout(Duration::from_secs(10))
                .expect("observability shutdown");
            runtime.note_instance_exit(observability, RuntimeInstanceExit::Success);
            assert!(runtime.wait_for_global_shutdown_completion());
            if let Err(panic) = result {
                std::panic::resume_unwind(panic);
            }
        })
        .await;
}

/// Scenario: provider construction or a later bootstrap step fails after observability starts.
/// Guarantees: the controller preserves the factory error, publishes only ready providers,
/// and completes observability shutdown even when normal teardown is skipped.
#[test]
fn bootstrap_error_drains_extension_scopes_and_observability() {
    let config = hosted_config();
    for (factory, registered) in [(&TEST_PIPELINE_FACTORY, false), (&FACTORY, true)] {
        let runtime = test_runtime_with_factory(&config, factory);
        let guard = runtime.hold_controller_telemetry();
        let key = deployed_key(
            SYSTEM_PIPELINE_GROUP_ID,
            SYSTEM_OBSERVABILITY_PIPELINE_ID,
            0,
            0,
        );
        let (sender, notices) = notifying_admin_sender();
        register_runtime_instance_with_sender(
            &runtime,
            key.clone(),
            sender,
            RuntimeInstanceLifecycle::Active,
        );
        let observer = Arc::clone(&runtime);
        let exit = thread::spawn(move || {
            let _ = notices
                .recv_timeout(Duration::from_secs(30))
                .expect("observability shutdown");
            observer.note_instance_exit(key, RuntimeInstanceExit::Success);
        });
        let mut scopes = runtime.extension_scopes(guard);
        let startup = scopes.start(&config);
        let inherited = runtime.inherited_extensions_for_pipeline(
            &"g1".into(),
            &consumer_pipeline("p1", 0, 0, "initial"),
        );
        if registered {
            startup.expect("start shared providers");
            assert!(!inherited.is_empty());
        } else {
            let error = startup.expect_err("unregistered provider");
            assert!(
                error.to_string().contains("urn:test:extension:provider"),
                "{error}"
            );
            assert!(inherited.is_empty());
        }
        drop(scopes);
        exit.join().expect("observer exited");
        assert!(runtime.all_instances_exited());
        assert!(runtime.take_runtime_error().is_none());
    }
}

fn hosted_consumer_config() -> OtelDataflowSpec {
    let mut config = hosted_config();
    _ = config
        .groups
        .get_mut("g1")
        .expect("group")
        .pipelines
        .insert("p1".into(), consumer_pipeline("p1", 0, 0, "initial"));
    config
}

/// Scenario: coordinator startup outlasts producer drain and the shared providers stop.
/// Guarantees: a reserved launch unwinds without constructing consumers or leaking liveness.
#[tokio::test(flavor = "current_thread")]
async fn reserved_launch_cancels_after_provider_shutdown() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let config = hosted_consumer_config();
            let runtime = test_runtime_with_factory(&config, &FACTORY);
            let _runner = ObservedStateRunner::start(&runtime);
            let hosts = FACTORY
                .prepare_extension_scope_hosts(
                    &config,
                    &runtime.controller_context,
                    runtime.metrics_reporter.clone(),
                    runtime.extension_scope_registry.clone(),
                )
                .expect("prepare providers")
                .start()
                .await
                .expect("start providers");
            let providers = STARTED.take();
            register_existing_pipeline(&runtime, &config);
            let deployment = runtime.state.lock().expect("state").logical_pipelines
                [&PipelineKey::new("g1".into(), "p1".into())]
                .clone();
            let (entered, waiting) = std_mpsc::channel();
            let (release, gate) = tokio::sync::oneshot::channel();
            let launcher = Arc::clone(&runtime);
            let launch = thread::spawn(move || {
                LAUNCH_GATE.set(Some(LaunchGate {
                    entered,
                    release: gate,
                }));
                launcher.launch_regular_pipeline_instance(&deployment, 0, 0)
            });
            waiting
                .recv_timeout(Duration::from_secs(30))
                .expect("coordinator running before readiness");
            runtime
                .state
                .lock()
                .expect("state")
                .global_shutdown_deadline =
                Some(Instant::now() - PIPELINE_SHUTDOWN_COMPLETION_GRACE);
            runtime.request_shutdown_all(10).expect("shutdown");
            runtime.wait_until_all_producer_instances_exit();
            hosts.shutdown().await.expect("stop providers");
            release.send(()).expect("allow coordinator to start");
            let result = launch.join().expect("launch thread");
            assert!(runtime.wait_for_global_shutdown_completion());
            assert!(runtime.wait_until_all_instances_exit_for(Duration::from_secs(30)));
            runtime
                .shutdown_work_coordinators()
                .expect("join coordinator");
            assert_eq!(STOPPED.take().len(), 2);
            for provider in providers {
                assert!(
                    provider.generations.lock().expect("bindings").is_empty(),
                    "constructed a consumer of stopped provider {}",
                    provider.name()
                );
            }
            assert!(matches!(result, Err(Error::PipelineLaunchCancelled)));
        })
        .await;
}

/// Scenario: an engine or group provider fails on first use while bootstrap cannot drive teardown.
/// Guarantees: even a peer in another group receives the original shutdown deadline before bootstrap resumes.
#[test]
fn provider_failure_dispatches_without_bootstrap_progress() {
    for id in ["root", "scoped"] {
        let mut config = hosted_consumer_config();
        let extensions = if id == "root" {
            &mut config.extensions
        } else {
            &mut config.groups.get_mut("g1").expect("group").extensions
        };
        *extensions = serde_json::from_value(serde_json::json!({
            (id): {"type": "urn:test:extension:provider", "config": {"fail_on_bind": true}}
        }))
        .expect("failing provider");
        assert_provider_failure_dispatch(config);
    }
}

fn assert_provider_failure_dispatch(config: OtelDataflowSpec) {
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let _runner = ObservedStateRunner::start(&runtime);
    let mut scopes = runtime.extension_scopes(runtime.hold_controller_telemetry());
    scopes.start(&config).expect("start providers");
    register_existing_pipeline(&runtime, &config);
    let peer = deployed_key("other", "peer", 1, 0);
    let (sender, received) = deadline_notifying_admin_sender();
    register_runtime_instance_with_sender(
        &runtime,
        peer.clone(),
        sender,
        RuntimeInstanceLifecycle::Active,
    );
    let deployment = runtime.state.lock().expect("state").logical_pipelines
        [&PipelineKey::new("g1".into(), "p1".into())]
        .clone();
    let _ = runtime
        .launch_regular_pipeline_instance(&deployment, 0, 0)
        .expect("launch consumer");
    // No controller-side shutdown request until the supervisor has dispatched.
    let dispatch = received.recv_timeout(Duration::from_secs(30));
    let deadline = runtime
        .state
        .lock()
        .expect("state")
        .global_shutdown_deadline;
    runtime.note_instance_exit(peer, RuntimeInstanceExit::Success);
    scopes.drain_consumers();
    let error = scopes.shutdown().expect_err("provider failed");
    assert!(runtime.wait_for_global_shutdown_completion());
    assert!(
        error.to_string().contains("injected provider failure"),
        "{error}"
    );
    let (_, sent_deadline) = dispatch.expect("peer signaled independently of bootstrap");
    assert_eq!(deadline, Some(sent_deadline));
}

/// Scenario: a live replacement or reconcile binds to an incompatible inherited provider.
/// Guarantees: planning rejects the whole request before starting any rollout or committing sibling changes.
#[test]
fn incompatible_inherited_binding_rejected_before_rollout() {
    let config = hosted_consumer_config();
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    register_existing_pipeline(&runtime, &config);
    let mut desired = config.clone();
    let group = desired.groups.get_mut("g1").unwrap();
    let mut candidate = serde_json::to_value(&group.pipelines["p1"]).unwrap();
    candidate["nodes"]["group_input"]["capabilities"] =
        serde_json::json!({"api_key_provider": "scoped"});
    let pipeline: PipelineConfig = serde_json::from_value(candidate).unwrap();
    let request = ReconfigureRequest {
        pipeline: pipeline.clone(),
        step_timeout_secs: 10,
        drain_timeout_secs: 10,
    };
    assert!(matches!(
        runtime.prepare_rollout_plan("g1", "p1", &request),
        Err(ControlPlaneError::InvalidRequest { message }) if message.contains("api_key_provider")
    ));
    _ = group.pipelines.insert("p1".into(), pipeline);
    _ = group
        .pipelines
        .insert("another".into(), consumer_pipeline("another", 0, 0, "new"));
    for delete_missing in [true, false] {
        assert!(matches!(
            runtime.reconcile_engine_config(reconcile_request(desired.clone(), delete_missing)),
            Err(ControlPlaneError::InvalidRequest { message }) if message.contains("api_key_provider")
        ));
        assert_eq!(runtime.engine_config_snapshot(), config);
        assert!(runtime.state.lock().unwrap().rollouts.is_empty());
    }
}

/// Scenario: a full or partial reconcile edits an existing engine or group provider.
/// Guarantees: restart-required edits are rejected without publishing either declaration.
#[test]
fn reconcile_rejects_hosted_provider_edits() {
    let config = hosted_config();
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let mut engine = config.clone();
    engine.extensions = serde_json::from_value(serde_json::json!({
        "root": {"type": "urn:test:extension:provider", "config": {"version": 2}}
    }))
    .expect("engine provider");
    let mut group = config.clone();
    group.groups.get_mut("g1").expect("group").extensions =
        serde_json::from_value(serde_json::json!({
            "scoped": {"type": "urn:test:extension:provider", "config": {"version": 2}}
        }))
        .expect("group provider");

    for (desired, scope) in [(engine, "engine extension"), (group, "pipeline group `g1`")] {
        for delete_missing in [true, false] {
            let error = runtime
                .reconcile_engine_config(reconcile_request(desired.clone(), delete_missing))
                .expect_err("hosted provider edit requires a restart");
            assert!(matches!(
                error,
                ControlPlaneError::UnsupportedMutation { message } if message.contains(scope)
            ));
            assert_eq!(runtime.engine_config_snapshot(), config);
        }
    }
}

/// Scenario: a group owns extensions but no pipelines.
/// Guarantees: neither direct nor reconcile requests can add or remove its hosts,
/// while a partial request omitting the group preserves it.
#[test]
fn hosted_group_cannot_be_created_or_deleted_live() {
    let config = hosted_config();
    let mut without_group = config.clone();
    let group = without_group.groups.remove("g1").expect("group");
    let existing = test_runtime_with_factory(&config, &FACTORY);
    let absent = test_runtime_with_factory(&without_group, &FACTORY);
    assert!(matches!(
        absent.create_group("g1", group),
        Err(ControlPlaneError::InvalidRequest { message }) if message.contains("restart")
    ));
    assert!(matches!(
        existing.request_delete_group("g1", 10),
        Err(ControlPlaneError::InvalidRequest { message }) if message.contains("restart")
    ));
    assert!(matches!(
        absent.reconcile_engine_config(reconcile_request(config.clone(), true)),
        Err(ControlPlaneError::UnsupportedMutation { message }) if message.contains("creating pipeline group `g1`")
    ));
    assert!(matches!(
        existing.reconcile_engine_config(reconcile_request(without_group.clone(), true)),
        Err(ControlPlaneError::UnsupportedMutation { message }) if message.contains("deleting pipeline group `g1`")
    ));
    assert_eq!(absent.engine_config_snapshot(), without_group);
    assert_eq!(existing.engine_config_snapshot(), config);
    let status = existing
        .reconcile_engine_config(reconcile_request(without_group, false))
        .expect("partial reconcile retains omitted groups");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(existing.engine_config_snapshot(), config);
}

/// Scenario: a reconcile disables metrics for a running root provider without consumers.
/// Guarantees: the host's effective policy cannot diverge from the committed engine configuration.
#[test]
fn reconcile_rejects_engine_host_policy_change_without_consumers() {
    let config = hosted_config();
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let mut desired = config.clone();
    desired.policies =
        serde_json::from_value(serde_json::json!({"telemetry": {"pipeline_metrics": false}}))
            .unwrap();
    for delete_missing in [false, true] {
        let error = runtime
            .reconcile_engine_config(reconcile_request(desired.clone(), delete_missing))
            .expect_err("changing engine provider telemetry requires a restart");
        assert!(
            matches!(
                &error,
                ControlPlaneError::UnsupportedMutation { message }
                    if message.contains("hosted engine extensions")
            ),
            "{error:?}"
        );
        assert_eq!(runtime.engine_config_snapshot(), config);
    }
}

/// Scenario: reconciliation changes telemetry policies for an empty group hosting a provider.
/// Guarantees: changing host collection is rejected, but changing only Tokio metrics is allowed.
#[test]
fn reconcile_checks_effective_host_policy_without_consumers() {
    let config = hosted_config();
    let runtime = test_runtime_with_factory(&config, &FACTORY);
    let mut desired = config.clone();
    desired.groups.get_mut("g1").expect("group").policies = Some(
        serde_json::from_value(serde_json::json!({"telemetry": {"pipeline_metrics": false}}))
            .expect("provider telemetry policy"),
    );
    assert!(matches!(
        runtime.reconcile_engine_config(reconcile_request(desired.clone(), true)),
        Err(ControlPlaneError::UnsupportedMutation { message })
            if message.contains("hosted extensions in pipeline group `g1`")
    ));
    assert_eq!(runtime.engine_config_snapshot(), config);
    desired.groups.get_mut("g1").expect("group").policies = Some(
        serde_json::from_value(serde_json::json!({"telemetry": {"tokio_metrics": false}}))
            .expect("unrelated telemetry policy"),
    );
    let status = runtime
        .reconcile_engine_config(reconcile_request(desired.clone(), true))
        .expect("unrelated metrics policy");
    assert_eq!(status.state, EngineConfigReconcileState::Succeeded);
    assert_eq!(runtime.engine_config_snapshot(), desired);
}
