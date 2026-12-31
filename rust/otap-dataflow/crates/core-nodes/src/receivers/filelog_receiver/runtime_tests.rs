// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::config::Config;
use async_trait::async_trait;
use otel_arrow_dfe_config::{
    DeployedPipelineKey,
    observed_state::{ObservedStateSettings, SendPolicy},
    pipeline::{PipelineConfigBuilder, PipelineType},
    policy::ChannelCapacityPolicy,
};
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, ExporterFactory,
    context::ControllerContext,
    control::{
        AckMsg, NackMsg, NodeControlMsg, RuntimeControlMsg, pipeline_completion_msg_channel,
        runtime_ctrl_msg_channel,
    },
    entity_context::set_pipeline_entity_key,
    error::Error,
    exporter::ExporterWrapper,
    local::exporter::{EffectHandler, Exporter},
    memory_limiter::{MemoryPressureChanged, MemoryPressureLevel},
    message::{ExporterInbox, Message},
    state_dir::StateDirectory,
    terminal_state::TerminalState,
    testing::install_test_context_bindings,
    wiring_contract::WiringContract,
};
use otel_arrow_dfe_filelog_checkpoint::store::{CheckpointStore, StateRoot};
use otel_arrow_dfe_otap::{OTAP_RECEIVER_FACTORIES, pdata::OtapPdata};
use otel_arrow_dfe_pdata::{
    otlp::{ProtoBuffer, ProtoBytesEncoder, logs::LogsProtoBytesEncoder},
    proto::opentelemetry::{
        collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value,
    },
};
use otel_arrow_dfe_state::store::ObservedStateStore;
use otel_arrow_dfe_telemetry::InternalTelemetrySystem;
use prost::Message as _;
use std::{
    cell::RefCell,
    io::Write,
    os::{fd::AsFd, unix::fs::PermissionsExt},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const LIMIT: Duration = Duration::from_secs(60);
type AdmissionGate = flume::Sender<flume::Sender<()>>;
pub(super) type FilesSnapshot = (
    Vec<(
        std::path::PathBuf,
        otel_arrow_dfe_filelog_checkpoint::FileId,
        u64,
    )>,
    usize,
);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AdmissionStage {
    Advance,
    Finish,
    Commit,
}
#[derive(Debug, PartialEq, Eq)]
enum DiscoveryEvent {
    Pass,
    PassFinished,
    DeliveryPaused,
}

struct Received {
    body: String,
    rows: Vec<(String, String)>,
    raw_records: usize,
    route: Vec<u64>,
    reply: oneshot::Sender<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DrainEvent {
    Running,
    PublicationBlocked,
    Armed,
    Queued,
    IntakeStopped,
    RetryInterrupted {
        retry_at: Instant,
        checked_at: Instant,
    },
}

#[derive(Clone)]
enum RegistrationFault {
    Partial(flume::Sender<()>),
    CancelPending,
    AtPath(std::path::PathBuf, flume::Sender<()>),
    Sync,
}

#[derive(Clone)]
pub(super) struct SyncClock {
    pub(super) now: tokio::sync::watch::Receiver<Instant>,
    pub(super) synced: flume::Sender<u64>,
}

#[derive(Clone)]
pub(super) struct Probe {
    registration_fault: Option<RegistrationFault>,
    pub(super) sync_clock: Option<SyncClock>,
    eof: flume::Sender<()>,
    file_eof: flume::Sender<std::path::PathBuf>,
    probe_waiting: flume::Sender<()>,
    discovery: flume::Sender<DiscoveryEvent>,
    registration_waiting: tokio::sync::watch::Sender<usize>,
    saw_eof: Arc<AtomicBool>,
    commands: flume::Sender<tokio::sync::mpsc::Sender<super::runtime_worker::Command>>,
    applied: flume::Sender<u64>,
    checkpoint_generations: Option<flume::Sender<u64>>,
    stale_plans: Option<flume::Sender<AdmissionStage>>,
    completed: flume::Sender<(Vec<u64>, bool)>,
    downstream: flume::Sender<Received>,
    admission: Option<AdmissionGate>,
    open_gate: Option<(std::path::PathBuf, Arc<AtomicBool>, AdmissionGate)>,
    cutoff_gate: Option<(Arc<AtomicBool>, AdmissionGate)>,
    publication_gate: Option<AdmissionGate>,
    publication_drain: flume::Sender<()>,
    paused: tokio::sync::watch::Sender<bool>,
    rescan: flume::Sender<()>,
    retry: tokio::sync::watch::Sender<Option<Instant>>,
    drain: tokio::sync::watch::Sender<DrainEvent>,
    truncated_reset: flume::Sender<u32>,
    disappearance_confirmed: flume::Sender<otel_arrow_dfe_filelog_checkpoint::FileId>,
    finalized: flume::Sender<otel_arrow_dfe_filelog_checkpoint::FileId>,
}
impl Probe {
    pub(super) fn configure_store(&self, store: &mut CheckpointStore) {
        match self.registration_fault {
            Some(RegistrationFault::Partial(_) | RegistrationFault::CancelPending) => {
                store.inject_write_failure_after(12)
            }
            Some(RegistrationFault::Sync) => store.inject_sync_failure("append file sync"),
            Some(RegistrationFault::AtPath(..)) | None => {}
        }
    }
    pub(super) fn pending_registration(&self, cancel: &super::workers::Cancellation) {
        if matches!(
            self.registration_fault,
            Some(RegistrationFault::CancelPending)
        ) {
            let _ = cancel.cancel();
        }
        if let Some(RegistrationFault::Partial(observed) | RegistrationFault::AtPath(_, observed)) =
            &self.registration_fault
        {
            observed
                .try_send(())
                .expect("one injected registration failure");
        }
    }
    pub(super) fn before_registration(
        &self,
        owner: &mut super::identity::IdentityOwner,
        path: &std::path::Path,
    ) {
        if matches!(&self.registration_fault, Some(RegistrationFault::AtPath(target, _)) if target == path)
        {
            owner.inject_write_failure_after(12);
        }
    }
    pub(super) fn before_publication(&self, admission_ready: bool) {
        if admission_ready && let Some(gate) = &self.publication_gate {
            let (release, wait) = flume::bounded(1);
            gate.try_send(release)
                .expect("publication with ready admission");
            wait.recv_timeout(LIMIT).expect("allow publication");
        }
    }
    pub(super) fn publication_drain(&self) {
        let _ = self.publication_drain.try_send(());
    }
    pub(super) fn before_admission(&self) {
        if let Some(gate) = &self.admission {
            let (release, wait) = flume::bounded(1);
            gate.try_send(release).expect("publish observed candidate");
            wait.recv_timeout(LIMIT).expect("allow admission");
        }
    }
    pub(super) fn before_open(&self, path: &std::path::Path) {
        if let Some((target, fired, gate)) = &self.open_gate
            && path == target
            && !fired.swap(true, Ordering::SeqCst)
        {
            let (release, wait) = flume::bounded(1);
            gate.try_send(release).expect("publish pre-open gate");
            wait.recv_timeout(LIMIT).expect("allow first open");
        }
    }
    pub(super) fn before_finalization_cutoff(&self) {
        if let Some((fired, gate)) = &self.cutoff_gate
            && !fired.swap(true, Ordering::SeqCst)
        {
            let (release, wait) = flume::bounded(1);
            gate.try_send(release).expect("publish cutoff gate");
            wait.recv_timeout(LIMIT).expect("allow finalization cutoff");
        }
    }
    pub(super) fn rescan_requested(&self) {
        // A pending signal already establishes that an offer was returned.
        let _ = self.rescan.try_send(());
    }
    pub(super) fn drain_event(&self, event: DrainEvent) {
        // Queued and stopped can be reported by different threads. Preserve the latest phase
        // and the newest worker timestamp when a retry is inspected repeatedly.
        let _ = self.drain.send_if_modified(|prior| {
            if event > *prior {
                *prior = event;
                true
            } else {
                false
            }
        });
    }
    pub(super) fn observe_pause(&self, paused: bool) {
        let _ = self.paused.send_replace(paused);
    }
    pub(super) fn retry_deadline(&self, deadline: Option<Instant>) {
        let _ = self.retry.send_replace(deadline);
    }
    pub(super) fn eof(&self) {
        if !self.saw_eof.swap(true, Ordering::Relaxed) {
            self.eof.try_send(()).expect("first temporary EOF");
        }
    }
    pub(super) fn file_eof(&self, path: &std::path::Path) {
        let _ = self.file_eof.try_send(path.to_owned());
    }
    pub(super) fn probe_waiting(&self) {
        let _ = self.probe_waiting.try_send(());
    }
    pub(super) fn discovery_pass(&self) {
        let _ = self.discovery.try_send(DiscoveryEvent::Pass);
    }
    pub(super) fn discovery_pass_finished(&self) {
        let _ = self.discovery.try_send(DiscoveryEvent::PassFinished);
    }
    pub(super) fn discovery_paused(&self) {
        let _ = self.discovery.try_send(DiscoveryEvent::DeliveryPaused);
    }
    pub(super) fn registration_waiting(&self, plans: usize) {
        let _ = self.registration_waiting.send_replace(plans);
    }
    pub(super) fn register(
        &self,
        commands: tokio::sync::mpsc::Sender<super::runtime_worker::Command>,
    ) {
        self.commands
            .try_send(commands)
            .expect("register read worker");
    }
    pub(super) fn applied(&self, offset: u64, generation: u64) {
        self.applied
            .try_send(offset)
            .expect("publish committed offset");
        if let Some(generations) = &self.checkpoint_generations {
            generations
                .try_send(generation)
                .expect("publish checkpoint generation");
        }
    }
    pub(super) fn stale_plan(&self, stage: AdmissionStage) {
        if let Some(stale) = &self.stale_plans {
            stale
                .try_send(stage)
                .expect("publish stale admission stage");
        }
    }
    pub(super) fn completed(&self, data: &otel_arrow_dfe_engine::control::CallData, ack: bool) {
        let route = data.iter().copied().map(u64::from).collect();
        let _ = self.completed.try_send((route, ack));
    }
    pub(super) fn truncated_reset(&self, new_epoch: u32) {
        let _ = self.truncated_reset.try_send(new_epoch);
    }
    pub(super) fn disappearance_confirmed(
        &self,
        file_id: otel_arrow_dfe_filelog_checkpoint::FileId,
    ) {
        let _ = self.disappearance_confirmed.try_send(file_id);
    }
    pub(super) fn finalized(&self, file_id: otel_arrow_dfe_filelog_checkpoint::FileId) {
        let _ = self.finalized.try_send(file_id);
    }
}
thread_local! {static PROBE: RefCell<Option<Probe>> = const {RefCell::new(None)};}
pub(super) fn probe() -> Option<Probe> {
    PROBE.with_borrow(Clone::clone)
}

struct Controlled(Probe);
static CONTROLLED: ExporterFactory<OtapPdata> = ExporterFactory {
    name: "urn:otel:exporter:filelog_test",
    create: |_, id, user, cfg, _| {
        Ok(ExporterWrapper::local(
            Controlled(probe().expect("test driver installed")),
            id,
            user,
            cfg,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: |_| Ok(()),
};
#[async_trait(?Send)]
impl Exporter<OtapPdata> for Controlled {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effects: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, Error> {
        use futures::StreamExt;
        let mut pending = futures::stream::FuturesUnordered::new();
        loop {
            tokio::select! {
                biased;
                Some((ack, data)) = pending.next(), if !pending.is_empty() => {
                    if ack {
                        effects.notify_ack(AckMsg::new(data)).await?;
                    } else {
                        effects.notify_nack(NackMsg::new("retry", data)).await?;
                    }
                }
                message = inbox.recv() => match message? {
                    Message::Control(NodeControlMsg::Shutdown { .. }) => break,
                    Message::PData(data) => {
                        let mut records = data
                            .payload_ref()
                            .otap_ref()
                            .expect("Filelog publishes OTAP")
                            .clone();
                        let mut bytes = ProtoBuffer::default();
                        LogsProtoBytesEncoder::new()
                            .encode(&mut records, &mut bytes)
                            .expect("encode OTAP logs");
                        let logs =
                            ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode OTLP logs");
                        let mut raw_records = 0;
                        let rows: Vec<_> = logs
                            .resource_logs
                            .iter()
                            .flat_map(|resource| &resource.scope_logs)
                            .flat_map(|scope| &scope.log_records)
                            .map(|record| {
                                let body = match &record.body.as_ref().expect("record body").value {
                                    Some(Value::StringValue(body)) => body.clone(),
                                    Some(Value::BytesValue(body)) => {
                                        raw_records += 1;
                                        String::from_utf8(body.clone()).expect("UTF-8 raw fixture body")
                                    }
                                    _ => panic!("expected a string or byte log body"),
                                };
                                let path = record
                                    .attributes
                                    .iter()
                                    .find(|attribute| attribute.key == "log.file.path")
                                    .map(|attribute| {
                                        let Some(Value::StringValue(path)) =
                                            &attribute.value.as_ref().expect("file path value").value
                                        else {
                                            panic!("expected text file path")
                                        };
                                        path.clone()
                                    })
                                    .unwrap_or_default();
                                (body, path)
                            })
                            .collect();
                        let route = data
                            .source_route()
                            .expect("subscription has a return route")
                            .calldata
                            .into_iter()
                            .map(u64::from)
                            .collect();
                        let (reply, rx) = oneshot::channel();
                        self.0
                            .downstream
                            .try_send(Received {
                                body: rows[0].0.clone(),
                                rows,
                                raw_records,
                                route,
                                reply,
                            })
                            .expect("deliver batch to test driver");
                        pending.push(async move {
                            let ack = tokio::time::timeout(LIMIT, rx)
                                .await
                                .expect("destination reply deadline")
                                .expect("destination reply channel");
                            (ack, data)
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(TerminalState::default())
    }
}

struct Fixture {
    initial_pressure: MemoryPressureLevel,
    registration_fault: Option<RegistrationFault>,
    open_gate: Option<(std::path::PathBuf, Arc<AtomicBool>, AdmissionGate)>,
    cutoff_gate: Option<(Arc<AtomicBool>, AdmissionGate)>,
    publication_gate: Option<AdmissionGate>,
    sync_clock: Option<SyncClock>,
    checkpoint_generations: Option<flume::Sender<u64>>,
    stale_plans: Option<flume::Sender<AdmissionStage>>,
    temp: tempfile::TempDir,
    path: std::path::PathBuf,
    root: StateDirectory,
    config: serde_json::Value,
}
impl Fixture {
    fn new(initial: &[u8]) -> Self {
        let parent = std::env::var_os("OTAP_STATE_DIR_TEST_PARENT")
            .or_else(|| std::env::var_os("HOME"))
            .expect("trusted state directory parent");
        let temp = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)
            .expect("private fixture directory");
        let path = temp.path().join("app.log");
        std::fs::write(&path, initial).expect("write initial log");
        let root = StateDirectory::provision(&temp.path().join("state")).expect("provision state");
        let config = serde_json::json!({
            "include": [path],
            "start_at": "beginning",
            "discovery": {"reconcile_interval": "100ms"},
            "batch": {"max_records": 1},
            "checkpoint": {"id": "test-file"},
        });
        Self {
            initial_pressure: MemoryPressureLevel::Normal,
            registration_fault: None,
            open_gate: None,
            cutoff_gate: None,
            publication_gate: None,
            sync_clock: None,
            checkpoint_generations: None,
            stale_plans: None,
            temp,
            path,
            root,
            config,
        }
    }

    fn configure_exclusion_alias(&mut self) {
        let root = self.temp.path();
        std::fs::create_dir(root.join("other")).expect("create unrelated directory");
        std::os::unix::fs::symlink("other", root.join("skip")).expect("create exclusion alias");
        self.config["exclude"] = serde_json::json!([root.join("skip").join("*.log")]);
    }

    fn retarget_exclusion(&self, target: &str) {
        let root = self.temp.path();
        std::os::unix::fs::symlink(target, root.join("new-skip"))
            .expect("prepare replacement alias");
        std::fs::rename(root.join("new-skip"), root.join("skip"))
            .expect("atomically retarget exclusion");
    }

    fn append(&self, bytes: &[u8]) {
        std::fs::OpenOptions::new()
            .append(true)
            .open(&self.path)
            .expect("open source")
            .write_all(bytes)
            .expect("append log");
    }
    fn open_store(&self) -> CheckpointStore {
        let settings = Config::from_json(self.config.clone())
            .expect("config")
            .compile("group", "main", "logs", self.temp.path())
            .expect("compiled config");
        CheckpointStore::open(
            &StateRoot::from_borrowed_fd(self.root.as_fd()).expect("root"),
            settings.inputs().checkpoint_id(),
            settings.inputs().store_config().expect("store config"),
        )
        .expect("open checkpoint store")
    }
    fn saved_offset(&self) -> u64 {
        let store = self.open_store();
        let state = store.state().expect("recovered state");
        assert_eq!(state.records().len(), 1);
        state
            .records()
            .next()
            .expect("file registration")
            .committed_offset
    }

    fn saved_offsets(&self) -> std::collections::BTreeMap<String, u64> {
        self.open_store()
            .state()
            .expect("recovered checkpoint state")
            .records()
            .map(|record| {
                (
                    String::from_utf8(record.advisory_path.stored_path_bytes().to_vec())
                        .expect("UTF-8 fixture path"),
                    record.committed_offset,
                )
            })
            .collect()
    }

    fn multifile(&mut self) {
        self.config["include"] = serde_json::json!([self.temp.path().join("*.log")]);
        self.config["include_file_metadata"] = "path".into();
    }

    fn retain_unrelated(&self, count: usize) {
        self.retain_records(count, None);
    }

    fn retain_records(&self, count: usize, associated_path: Option<&std::path::Path>) {
        use otel_arrow_dfe_filelog_checkpoint as cp;
        let profile = Config::from_json(self.config.clone())
            .expect("fixture config")
            .compile("group", "main", "logs", self.temp.path())
            .expect("compiled fixture")
            .inputs()
            .profile()
            .digest()
            .expect("profile digest");
        let operations = (1..=count)
            .map(|i| {
                cp::Operation::RegisterFile(cp::RegisterFile {
                    file_id: cp::FileId::from_bytes((i as u128).to_be_bytes()),
                    file_epoch: 1,
                    committed_offset: 0,
                    committed_frontier_guard: cp::CommittedFrontierGuard::empty(),
                    fingerprint: vec![b'x'; 16],
                    ignored_header_bytes: 0,
                    locator: cp::Locator::PosixDevIno {
                        dev: 0,
                        ino: i as u64,
                    },
                    framing_profile_version: cp::FRAMING_PROFILE_VERSION,
                    framing_profile_digest: profile,
                    framing_resume: cp::FramingResume::Clean,
                    last_seen_time_unix_nano: 1,
                    advisory_path: cp::AdvisoryPath::from_unix_bytes(
                        if i == count
                            && let Some(path) = associated_path
                        {
                            path.as_os_str().as_encoded_bytes().to_vec()
                        } else {
                            format!("/retained/{i}").into_bytes()
                        }
                        .as_slice(),
                    )
                    .expect("retained path"),
                })
            })
            .collect::<Vec<_>>();
        let mut store = self.open_store();
        for chunk in operations.chunks(128) {
            let _ = store
                .append(chunk.to_vec(), cp::store::Durability::Sync)
                .expect("register retained identities");
        }
    }

    fn clock(&mut self) -> tokio::sync::watch::Sender<Instant> {
        let (clock, now) = tokio::sync::watch::channel(Instant::now());
        let (synced, _) = flume::bounded(8);
        self.sync_clock = Some(SyncClock { now, synced });
        clock
    }
}

struct Pipeline {
    pressure: tokio::sync::watch::Sender<MemoryPressureChanged>,
    paused: tokio::sync::watch::Receiver<bool>,
    stop: otel_arrow_dfe_engine::control::RuntimeCtrlMsgSender<OtapPdata>,
    thread: std::thread::JoinHandle<()>,
    finished: flume::Receiver<Result<(), String>>,
    eof: flume::Receiver<()>,
    file_eof: flume::Receiver<std::path::PathBuf>,
    probe_waiting: flume::Receiver<()>,
    discovery: flume::Receiver<DiscoveryEvent>,
    registration_waiting: tokio::sync::watch::Receiver<usize>,
    rescan: flume::Receiver<()>,
    retry: tokio::sync::watch::Receiver<Option<Instant>>,
    drain: tokio::sync::watch::Receiver<DrainEvent>,
    runtime: tokio::runtime::Handle,
    commands: tokio::sync::mpsc::Sender<super::runtime_worker::Command>,
    received: flume::Receiver<Received>,
    applied: flume::Receiver<u64>,
    publication_drain: flume::Receiver<()>,
    completed: flume::Receiver<(Vec<u64>, bool)>,
    truncated_reset: flume::Receiver<u32>,
    disappearance_confirmed: flume::Receiver<otel_arrow_dfe_filelog_checkpoint::FileId>,
    finalized: flume::Receiver<otel_arrow_dfe_filelog_checkpoint::FileId>,
}
impl Pipeline {
    fn start(fixture: &Fixture, admission: Option<AdmissionGate>) -> Self {
        Self::start_with_topic(fixture, admission, None)
    }

    fn start_with_topic(
        fixture: &Fixture,
        admission: Option<AdmissionGate>,
        topics: Option<otel_arrow_dfe_engine::topic::TopicSet<OtapPdata>>,
    ) -> Self {
        let config = fixture.config.clone();
        let initial_pressure = fixture.initial_pressure;
        let (pressure, pressure_rx) = tokio::sync::watch::channel(MemoryPressureChanged::initial());
        let (pause_tx, paused) = tokio::sync::watch::channel(false);
        let (drain, drain_rx) = tokio::sync::watch::channel(DrainEvent::Running);
        let (eof, eof_rx) = flume::bounded(1);
        let (file_eof, file_eof_rx) = flume::bounded(64);
        let (probe_waiting, probe_waiting_rx) = flume::bounded(1);
        let (discovery, discovery_rx) = flume::bounded(64);
        // A worker parked behind held Acks may report this only once.
        let (registration_waiting, registration_rx) = tokio::sync::watch::channel(0);
        let (rescan, rescan_rx) = flume::bounded(1);
        let (retry, retry_rx) = tokio::sync::watch::channel(None);
        let (commands, endpoints) = flume::bounded(1);
        let (downstream, received) = flume::bounded(64);
        let (applied, offset_rx) = flume::bounded(64);
        let (publication_drain, publication_drain_rx) = flume::bounded(1);
        let (completed, completed_rx) = flume::bounded(64);
        let (truncated_reset, truncated_reset_rx) = flume::bounded(16);
        let (disappearance_confirmed, disappearance_confirmed_rx) = flume::bounded(16);
        let (finalized, finalized_rx) = flume::bounded(16);
        let probe = Probe {
            registration_fault: fixture.registration_fault.clone(),
            sync_clock: fixture.sync_clock.clone(),
            eof,
            file_eof,
            probe_waiting,
            discovery,
            registration_waiting,
            saw_eof: Arc::default(),
            commands,
            applied,
            checkpoint_generations: fixture.checkpoint_generations.clone(),
            stale_plans: fixture.stale_plans.clone(),
            completed,
            admission,
            open_gate: fixture.open_gate.clone(),
            cutoff_gate: fixture.cutoff_gate.clone(),
            publication_gate: fixture.publication_gate.clone(),
            publication_drain,
            rescan,
            retry,
            drain,
            downstream,
            paused: pause_tx,
            truncated_reset,
            disappearance_confirmed,
            finalized,
        };
        let policy = ChannelCapacityPolicy::default();
        let (ctrl, ctrl_rx) = runtime_ctrl_msg_channel(policy.control.pipeline);
        let stop = ctrl.clone();
        let state = fixture.root.clone();
        let (ready, started) = flume::bounded(1);
        let (done, finished) = flume::bounded(1);
        let thread = std::thread::spawn(move || {
            PROBE.set(Some(probe));
            let telemetry = InternalTelemetrySystem::default();
            let registry = telemetry.registry();
            let controller = ControllerContext::new(registry.clone()).with_state_directory(state);
            let mut ctx = controller.pipeline_context_with("group".into(), "main".into(), 0, 1, 0);
            ctx.memory_pressure_state()
                .set_sample_for_tests(initial_pressure, 0, 0, 0);
            let (sink, sink_config, exporters) = if let Some(topics) = topics {
                ctx.set_topic_set(topics);
                (
                    "urn:otel:exporter:topic",
                    Some(serde_json::json!({"topic":"outgoing"})),
                    &otel_arrow_dfe_otap::OTAP_EXPORTER_FACTORIES[..],
                )
            } else {
                (CONTROLLED.name, None, std::slice::from_ref(&CONTROLLED))
            };
            let pipeline = PipelineConfigBuilder::new()
                .add_receiver("logs", "urn:otel:receiver:filelog", Some(config))
                .add_exporter("sink", sink, sink_config)
                .one_of("logs", ["sink"])
                .build(PipelineType::Otap, "group", "main")
                .expect("pipeline config");
            let factory = otel_arrow_dfe_engine::PipelineFactory::new(
                &OTAP_RECEIVER_FACTORIES,
                &[],
                exporters,
                &[],
            );
            install_test_context_bindings(&mut ctx, &factory, pipeline.clone())
                .expect("test bindings");
            let entity = ctx.register_pipeline_entity();
            let runtime = factory
                .build(
                    ctx.clone(),
                    pipeline,
                    policy.clone(),
                    Default::default(),
                    Default::default(),
                    Default::default(),
                    None,
                    None,
                )
                .expect("build runtime")
                .with_startup_callback(move || {
                    ready
                        .try_send(tokio::runtime::Handle::current())
                        .expect("pipeline startup")
                });
            let _guard = set_pipeline_entity_key(ctx.metrics_registry(), entity);
            let store =
                ObservedStateStore::new(&ObservedStateSettings::default(), registry.clone());
            let (tx, rx) = pipeline_completion_msg_channel(policy.control.completion);
            let key = DeployedPipelineKey {
                pipeline_group_id: "group".into(),
                pipeline_id: "main".into(),
                core_id: 0,
                deployment_generation: 0,
            };
            let (_metrics, reporter) =
                otel_arrow_dfe_telemetry::reporter::MetricsReporter::create_new_and_receiver(64);
            let result = runtime.run_forever(
                key,
                ctx,
                store.reporter(SendPolicy::default()),
                reporter,
                Duration::from_secs(1),
                pressure_rx,
                ctrl,
                ctrl_rx,
                tx,
                rx,
            );
            done.send(result.map(drop).map_err(|e| e.to_string()))
                .expect("send pipeline result");
        });
        let runtime = started.recv_timeout(LIMIT).expect("receiver Ready");
        let commands = endpoints.recv_timeout(LIMIT).expect("read worker");
        Self {
            pressure,
            paused,
            stop,
            thread,
            finished,
            eof: eof_rx,
            file_eof: file_eof_rx,
            probe_waiting: probe_waiting_rx,
            discovery: discovery_rx,
            registration_waiting: registration_rx,
            rescan: rescan_rx,
            retry: retry_rx,
            drain: drain_rx,
            runtime,
            commands,
            received,
            applied: offset_rx,
            publication_drain: publication_drain_rx,
            completed: completed_rx,
            truncated_reset: truncated_reset_rx,
            disappearance_confirmed: disappearance_confirmed_rx,
            finalized: finalized_rx,
        }
    }
    fn expect_completed(&self, expected_route: &[u64], expected_ack: bool) {
        let (route, ack) = self
            .completed
            .recv_timeout(LIMIT)
            .expect("worker processed completion");
        assert_eq!(route, expected_route);
        assert_eq!(ack, expected_ack);
    }
    fn wait_for_drain_event(&self, predicate: impl FnMut(&DrainEvent) -> bool) -> DrainEvent {
        let mut events = self.drain.clone();
        futures::executor::block_on(async {
            tokio::select! {
                state = events.wait_for(predicate) => *state.expect("worker drain event"),
                _ = futures_timer::Delay::new(LIMIT) => panic!("worker drain event deadline"),
            }
        })
    }
    fn wait_for_pause(&mut self, paused: bool) {
        futures::executor::block_on(async {
            tokio::select! {
                state = self.paused.wait_for(|value| *value == paused) => assert_eq!(*state.expect("worker pressure observation"), paused),
                _ = futures_timer::Delay::new(LIMIT) => panic!("worker pressure transition deadline"),
            }
        });
    }

    fn set_pressure(&self, level: MemoryPressureLevel) {
        self.pressure.send_modify(|update| {
            update.generation += 1;
            update.level = level;
        });
    }

    fn retry_observation(&self, after: Option<Instant>) -> (Instant, Instant) {
        let event = self.wait_for_drain_event(|event| match event {
            DrainEvent::RetryInterrupted { checked_at, .. } => {
                after.is_none_or(|at| *checked_at >= at)
            }
            _ => false,
        });
        let DrainEvent::RetryInterrupted {
            retry_at,
            checked_at,
        } = event
        else {
            unreachable!("predicate selects interrupted retries")
        };
        (retry_at, checked_at)
    }

    fn expect_drain_event(&self, expected: DrainEvent) {
        let _ = self.wait_for_drain_event(|event| *event >= expected);
    }
    fn shutdown(&self) {
        self.stop
            .try_send(RuntimeControlMsg::Shutdown {
                deadline: Instant::now() + LIMIT,
                reason: "test complete".into(),
            })
            .expect("request drain");
    }
    fn join(self) {
        self.join_result().expect("clean pipeline shutdown");
    }
    fn join_result(self) -> Result<(), String> {
        drop(self.stop);
        let result = self
            .finished
            .recv_timeout(LIMIT)
            .expect("pipeline shutdown deadline");
        self.thread.join().expect("pipeline thread");
        result
    }

    fn check_and_shutdown(self, check: impl FnOnce(&Self)) {
        let checked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(&self)));
        let _ = self.stop.try_send(RuntimeControlMsg::Shutdown {
            deadline: Instant::now() + LIMIT,
            reason: "containment test complete".into(),
        });
        let result = self.join_result();
        assert!(
            checked.is_ok(),
            "containment assertion failed; pipeline result during cleanup: {result:?}"
        );
        result.expect("file-level admission failure must not stop the receiver");
    }
    fn next(&self, expected: &str) -> Received {
        let data = self
            .received
            .recv_timeout(LIMIT)
            .expect("receive OTAP batch");
        assert_eq!(data.body, expected);
        assert_eq!(data.rows.len(), 1);
        assert_eq!(data.raw_records, 0);
        data
    }
    fn send_worker_command(&self, command: super::runtime_worker::Command) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("worker command runtime")
            .block_on(async {
                tokio::time::timeout(LIMIT, self.commands.send(command))
                    .await
                    .expect("worker command deadline")
                    .expect("send worker command");
            });
    }
    fn snapshot(&self) -> (u64, usize) {
        let (tx, rx) = flume::bounded(1);
        self.send_worker_command(super::runtime_worker::Command::Inspect(tx));
        rx.recv_timeout(LIMIT)
            .expect("worker checkpoint and frames")
    }
    fn retained_item_counts(&self) -> Vec<usize> {
        let (tx, rx) = flume::bounded(1);
        self.send_worker_command(super::runtime_worker::Command::InspectRetained(tx));
        rx.recv_timeout(LIMIT).expect("worker retained item counts")
    }

    fn registered_files(&self) -> FilesSnapshot {
        let (tx, rx) = flume::bounded(1);
        self.send_worker_command(super::runtime_worker::Command::InspectFiles(tx));
        rx.recv_timeout(LIMIT).expect("per-file worker progress")
    }

    fn files_snapshot(&self) -> (std::collections::BTreeMap<String, u64>, usize) {
        let (files, frames) = self.registered_files();
        (
            files
                .into_iter()
                .map(|(path, _, offset)| {
                    (
                        path.to_str().expect("UTF-8 fixture path").to_owned(),
                        offset,
                    )
                })
                .collect(),
            frames,
        )
    }

    fn wait_for_file_eofs(&self, count: usize) {
        let deadline = Instant::now() + LIMIT;
        let mut files = std::collections::HashSet::new();
        while files.len() < count {
            let _ = files.insert(
                self.file_eof
                    .recv_deadline(deadline)
                    .expect("each reader reached temporary EOF"),
            );
        }
    }

    fn wait_for_retry(&self) -> Instant {
        let mut retry = self.retry.clone();
        futures::executor::block_on(async {
            tokio::select! {
                deadline = retry.wait_for(Option::is_some) =>
                    deadline.expect("worker retry state").expect("pending retry"),
                _ = futures_timer::Delay::new(LIMIT) => panic!("worker Nack retry deadline"),
            }
        })
    }
}

fn append_file(path: &std::path::Path, bytes: &[u8]) {
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open fixture file for append")
        .write_all(bytes)
        .expect("append fixture bytes");
}

/// Scenario: Another receiver owns a singleton's locator until after the first offer.
/// Guarantees: The receiver defers without progress and reads the file exactly once after release.
#[test]
fn registration_lease_conflict_recovers_on_rescan() {
    let fixture = Fixture::new(b"later\n");
    let blocker = super::identity::lease::LeaseRegistry::process()
        .owner("other", 1)
        .unwrap();
    let held = blocker
        .acquire(super::source::FileLocator::from_metadata(
            &std::fs::metadata(&fixture.path).unwrap(),
        ))
        .unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline
        .rescan
        .recv_timeout(LIMIT)
        .expect("blocked locator deferred");
    assert!(pipeline.files_snapshot().0.is_empty());
    held.release().unwrap();
    pipeline.next("later").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);
    assert_eq!(fixture.open_store().synced_sequence(), 2);
}

/// Scenario: A persistently leased file consumes the only offer before a second file appears.
/// Guarantees: The second file is read before lease release, then the first resumes discovery without duplicate progress.
#[test]
fn registration_lease_conflict_one_of_one() {
    check_lease_fairness(1, 1);
}

/// Scenario: Eight external leases fill all eight offers, without overflowing the pending table.
/// Guarantees: An unrelated late file is collected while all leases remain held, then each released locator is collected once.
#[test]
fn registration_lease_conflict_all_offers() {
    check_lease_fairness(8, 8);
}

/// Scenario: Seven persistent lease conflicts leave one offer available for a later file.
/// Guarantees: The free offer still admits the healthy file and all seven peers retain their own progress after release.
#[test]
fn registration_lease_conflict_one_free_offer() {
    check_lease_fairness(7, 8);
}

fn check_lease_fairness(conflicts: usize, offers: usize) {
    use std::collections::BTreeMap;
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({
        "max_open_files": offers,
        "max_pending_candidates": offers + 2,
    });
    let blocker = super::identity::lease::LeaseRegistry::process()
        .owner("external", conflicts)
        .expect("external reader");
    let mut leases = Vec::new();
    let mut expected = BTreeMap::new();
    for i in 0..conflicts {
        let path = if i == 0 {
            fixture.path.clone()
        } else {
            fixture.temp.path().join(format!("held-{i}.log"))
        };
        let body = format!("held-{i}-{}", "x".repeat(i));
        std::fs::write(&path, format!("{body}\n")).expect("held source");
        let locator = super::source::FileLocator::from_metadata(
            &std::fs::metadata(&path).expect("held locator"),
        );
        leases.push(blocker.acquire(locator).expect("hold locator"));
        let _ = expected.insert(path.to_str().expect("fixture path").to_owned(), body);
    }
    let pipeline = Pipeline::start(&fixture, None);
    pipeline
        .rescan
        .recv_timeout(LIMIT)
        .expect("only leased files in first scan");
    let late = fixture.temp.path().join("late.log");
    std::fs::write(&late, b"healthy\n").expect("late source");
    let path = late.to_str().expect("late path").to_owned();
    let mut offsets = BTreeMap::from([(path.clone(), 8)]);
    pipeline.check_and_shutdown(|pipeline| {
        let healthy = pipeline.next("healthy");
        assert_eq!(healthy.rows[0].1, path);
        healthy.reply.send(true).expect("Ack healthy file");
        assert_eq!(
            pipeline
                .applied
                .recv_timeout(LIMIT)
                .expect("healthy progress"),
            8
        );
        assert_eq!(pipeline.files_snapshot().0, offsets);

        drop(leases);
        for _ in 0..conflicts {
            let batch = pipeline
                .received
                .recv_timeout(LIMIT)
                .expect("released peer");
            assert_eq!(batch.rows.len(), 1);
            let (body, path) = &batch.rows[0];
            assert_eq!(expected.remove(path).as_ref(), Some(body));
            let offset = body.len() as u64 + 1;
            let _ = offsets.insert(path.clone(), offset);
            batch.reply.send(true).expect("Ack released file");
            assert_eq!(
                pipeline.applied.recv_timeout(LIMIT).expect("peer progress"),
                offset
            );
        }
        assert!(expected.is_empty());
        assert_eq!(pipeline.files_snapshot().0, offsets);
    });
    assert_eq!(fixture.saved_offsets(), offsets);
    assert_eq!(
        fixture
            .open_store()
            .state()
            .expect("recovered state")
            .records()
            .len(),
        conflicts + 1
    );
}

/// Scenario: Startup is cancelled or either handoff receiver closes before the worker runs.
/// Guarantees: Cancellation skips setup and readiness, while unexpected closure identifies the failed peer.
#[test]
fn scanner_setup_and_readiness_handoff() {
    use super::{runtime_worker, startup::WorkerInputs, workers};
    use std::num::NonZeroUsize;

    for failure in [
        None,
        Some("discovery worker stopped"),
        Some("receiver stopped"),
    ] {
        let fixture = Fixture::new(b"");
        let workers = workers::Workers::new(LIMIT).unwrap();
        let cancel = workers.cancellation();
        let config = Config::from_json(fixture.config.clone())
            .unwrap()
            .compile("group", "main", "logs", fixture.temp.path())
            .unwrap();
        let root = StateRoot::from_borrowed_fd(fixture.root.as_fd()).unwrap();
        let startup = WorkerInputs::open(config, &root, &cancel).unwrap();
        let (_, input, _) = workers::channels(
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            NonZeroUsize::MIN,
            cancel.clone(),
            cancel.clone(),
        );
        let (scanner_tx, mut scanner_rx) = oneshot::channel();
        let (ready_tx, mut ready_rx) = oneshot::channel();
        let (_pause_tx, paused) = tokio::sync::watch::channel(false);
        let intake = runtime_worker::Intake {
            budget: Default::default(),
            paused,
        };
        match failure {
            None => {
                let _ = cancel.cancel();
            }
            Some("discovery worker stopped") => scanner_rx.close(),
            Some(_) => ready_rx.close(),
        }
        let result =
            runtime_worker::run(startup, input, scanner_tx, ready_tx, intake, cancel, None);
        if let Some(message) = failure {
            assert_eq!(result.err().expect("handoff failure").to_string(), message);
        } else {
            assert!(matches!(
                result.unwrap(),
                runtime_worker::WorkerExit::Stopped
            ));
            assert!(matches!(
                scanner_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            ));
        }
        assert_eq!(
            ready_rx.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }
}

/// Scenario: A full registration group and a short tail include a hardlink and overlapping globs.
/// Guarantees: Two durable transactions establish unique EOF anchors; restart keeps each ID and reads only its own tail.
#[test]
fn grouped_registration_reopens_exact_anchors() {
    use std::os::unix::fs::MetadataExt;
    let mut fixture = Fixture::new(b"first\n");
    fixture.multifile();
    fixture.config["start_at"] = "end".into();
    fixture.config["include"] =
        serde_json::json!([fixture.temp.path().join("*.log"), fixture.path]);
    std::fs::hard_link(&fixture.path, fixture.temp.path().join("zalias.log")).unwrap();
    let mut paths = vec![fixture.path.clone()];
    for index in 1..=super::runtime_worker::REGISTRATION_GROUP {
        let path = fixture.temp.path().join(format!("{index}.log"));
        std::fs::write(&path, format!("{index}:{}\n", "x".repeat(index))).unwrap();
        paths.push(path);
    }
    let first = Pipeline::start(&fixture, None);
    first.wait_for_file_eofs(paths.len());
    first.shutdown();
    first.join();
    let store = fixture.open_store();
    assert_eq!(store.synced_sequence(), 2);
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), paths.len());
    let mut ids = Vec::new();
    for path in &paths {
        let metadata = std::fs::metadata(path).unwrap();
        let record = state
            .get_by_locator(&otel_arrow_dfe_filelog_checkpoint::Locator::PosixDevIno {
                dev: metadata.dev(),
                ino: metadata.ino(),
            })
            .unwrap();
        assert_eq!(record.committed_offset, metadata.len());
        ids.push(record.file_id);
    }
    drop(store);
    for (index, path) in paths.iter().enumerate() {
        append_file(path, format!("tail-{index}\n").as_bytes());
    }
    let second = Pipeline::start(&fixture, None);
    let mut tails = Vec::new();
    for _ in &paths {
        let batch = second.received.recv_timeout(LIMIT).unwrap();
        tails.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = second.applied.recv_timeout(LIMIT).unwrap();
    }
    second.shutdown();
    second.join();
    tails.sort();
    let mut expected: Vec<_> = (0..paths.len()).map(|i| format!("tail-{i}")).collect();
    expected.sort();
    assert_eq!(tails, expected);
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), ids.len());
    for (id, path) in ids.iter().zip(paths) {
        assert_eq!(
            state.get(id).unwrap().committed_offset,
            std::fs::metadata(path).unwrap().len()
        );
    }
}

/// Scenario: Another lease temporarily excludes one candidate while two independent peers are eligible.
/// Guarantees: The peers share a transaction, fresh discovery retries the rejected offer, and every source is read and registered once.
#[test]
fn grouped_registration_reoffers_leased_peer() {
    let mut fixture = Fixture::new(b"later\n");
    fixture.multifile();
    for body in ["left", "right"] {
        std::fs::write(
            fixture.temp.path().join(format!("{body}.log")),
            format!("{body}\n"),
        )
        .unwrap();
    }
    let blocker = super::identity::lease::LeaseRegistry::process()
        .owner("other", 1)
        .unwrap();
    let held = blocker
        .acquire(super::source::FileLocator::from_metadata(
            &std::fs::metadata(&fixture.path).unwrap(),
        ))
        .unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline
        .rescan
        .recv_timeout(LIMIT)
        .expect("blocked locator deferred");
    let mut peers = Vec::new();
    for _ in 0..2 {
        let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
        peers.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    peers.sort();
    assert_eq!(peers, ["left", "right"]);
    assert_eq!(pipeline.files_snapshot().0.len(), 2);
    held.release().unwrap();
    pipeline.next("later").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    assert_eq!(store.synced_sequence(), 5); // Two registrations and three Acks.
    assert_eq!(store.state().unwrap().records().len(), 3);
    for record in store.state().unwrap().records() {
        let path = std::str::from_utf8(record.advisory_path.stored_path_bytes()).unwrap();
        assert_eq!(
            record.committed_offset,
            std::fs::metadata(path).unwrap().len()
        );
    }
}

/// Scenario: Either of two new files can be discovered first; one fingerprint is a prefix of the other.
/// Guarantees: Only the first uses start_at end. The second is freshly associated and reads from zero, regardless of order.
#[test]
fn grouped_registration_splits_common_prefix() {
    let mut fixture = Fixture::new(b"shared\n");
    fixture.multifile();
    fixture.config["start_at"] = "end".into();
    std::fs::write(fixture.temp.path().join("other.log"), b"shared\npartial").unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("shared").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 7);
    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    assert_eq!(store.synced_sequence(), 3);
    assert_eq!(store.state().unwrap().records().len(), 2);
}

/// Scenario: Comparing a third 65535-byte prefix with the first leaves one byte of budget before its match with the second.
/// Guarantees: Admission splits after two, re-prepares the third at offset zero like sequential admission, and reads its entire record despite start_at end.
#[test]
fn grouped_registration_splits_exhausted_comparison_budget() {
    use std::os::unix::fs::MetadataExt;
    const WIDTH: usize = 65535;
    for offers in [1, 3] {
        let mut fixture = Fixture::new(b"");
        fixture.multifile();
        fixture.config["start_at"] = "end".into();
        fixture.config["identity"]["fingerprint_bytes"] = WIDTH.into();
        fixture.config["limits"] = serde_json::json!({
            "max_open_files": offers, "max_tracked_files": 3, "max_pending_candidates": 3,
        });
        // Startup traverses distinct include roots in configured order. One
        // file per root makes the offer order independent of readdir order.
        let paths = ["first", "second", "third"].map(|name| {
            let dir = fixture.temp.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            let path = dir.join("source.log");
            std::fs::write(
                &path,
                vec![if name == "first" { b'a' } else { b'b' }; WIDTH],
            )
            .unwrap();
            path
        });
        fixture.config["include"] = serde_json::json!(paths);
        let pipeline = Pipeline::start(&fixture, None);
        pipeline.check_and_shutdown(|pipeline| {
            pipeline.wait_for_file_eofs(3);
            let initial = pipeline.files_snapshot().0;
            assert_eq!(initial.len(), 3);
            assert_eq!(initial[paths[0].to_str().unwrap()], WIDTH as u64);
            assert_eq!(initial[paths[1].to_str().unwrap()], WIDTH as u64);
            assert_eq!(
                initial[paths[2].to_str().unwrap()],
                0,
                "associated copy must start at zero"
            );
            append_file(&paths[2], b"\n");
            let row = pipeline.next(&"b".repeat(WIDTH));
            assert_eq!(row.rows[0].1, paths[2].to_str().unwrap());
            row.reply.send(true).unwrap();
            assert_eq!(
                pipeline.applied.recv_timeout(LIMIT).unwrap(),
                WIDTH as u64 + 1
            );
        });
        let store = fixture.open_store();
        // Three singleton registrations or two chunks, plus one Ack.
        assert_eq!(store.synced_sequence(), if offers == 1 { 4 } else { 3 });
        let state = store.state().unwrap();
        assert_eq!(state.records().len(), 3);
        for path in paths {
            let meta = std::fs::metadata(&path).unwrap();
            let record = state
                .get_by_locator(&otel_arrow_dfe_filelog_checkpoint::Locator::PosixDevIno {
                    dev: meta.dev(),
                    ino: meta.ino(),
                })
                .unwrap();
            assert_eq!(
                record.advisory_path.stored_path_bytes(),
                path.as_os_str().as_encoded_bytes()
            );
            assert_eq!(record.committed_offset, meta.len());
        }
    }
}

/// Scenario: Two fresh files compete for the one slot remaining beside a recovered record.
/// Guarantees: Only the fitting prefix is preflighted; the other file never publishes a reader or replaces history.
#[test]
fn grouped_registration_selects_before_preflight() {
    let mut fixture = Fixture::new(b"first\n");
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({"max_tracked_files":2, "max_open_files":2});
    fixture.retain_unrelated(1);
    std::fs::write(fixture.temp.path().join("peer.log"), b"second\n").unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
    let path = batch.rows[0].1.clone();
    assert_eq!(pipeline.files_snapshot().0.len(), 1);
    batch.reply.send(true).unwrap();
    let offset = pipeline.applied.recv_timeout(LIMIT).unwrap();
    pipeline.shutdown();
    pipeline.join();
    let saved = fixture.saved_offsets();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[&path], offset);
}

/// Scenario: Drain is queued while a second member is preparing and the first has a speculative lease.
/// Guarantees: Neither member reaches the WAL or the downstream, and both leases are available on restart.
#[test]
fn grouped_registration_drain_discards_preparation() {
    let mut fixture = Fixture::new(b"one\n");
    fixture.multifile();
    std::fs::write(fixture.temp.path().join("other.log"), b"two\n").unwrap();
    let (gate, steps) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    steps.recv_timeout(LIMIT).unwrap().send(()).unwrap();
    let second = steps.recv_timeout(LIMIT).unwrap();
    let received = pipeline.received.clone();
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Queued);
    second.send(()).unwrap();
    pipeline.join();
    assert!(received.is_empty());
    assert!(fixture.saved_offsets().is_empty());
    fixture.config["start_at"] = "end".into();
    let restart = Pipeline::start(&fixture, None);
    restart.wait_for_file_eofs(2);
    restart.shutdown();
    restart.join();
    assert_eq!(fixture.open_store().synced_sequence(), 1);
}

/// Scenario: new matching files appear after the first Ack, with overlapping includes and an excluded file.
/// Guarantees: discovery continues, aliases are not read twice, and restart restores each file's own source-byte offset.
#[test]
fn multi_file_late_discovery_and_restart() {
    let mut fixture = Fixture::new("\u{00e9}\n".as_bytes());
    fixture.multifile();
    fixture.config["include"] =
        serde_json::json!([fixture.temp.path().join("*.log"), fixture.path,]);
    let excluded = fixture.temp.path().join("skip.log");
    fixture.config["exclude"] = serde_json::json!([excluded]);
    std::fs::write(&excluded, b"excluded\n").unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("\u{00e9}").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 3);

    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"longer\n").unwrap();
    std::fs::hard_link(&fixture.path, fixture.temp.path().join("alias.log")).unwrap();
    let delivered = pipeline.next("longer");
    assert_eq!(
        delivered.rows,
        vec![("longer".into(), peer.to_str().unwrap().into())]
    );
    delivered.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 7);
    pipeline.shutdown();
    pipeline.join();
    let expected = std::collections::BTreeMap::from([
        (fixture.path.to_str().unwrap().to_owned(), 3),
        (peer.to_str().unwrap().to_owned(), 7),
    ]);
    assert_eq!(fixture.saved_offsets(), expected);

    // Both durable IDs win over start_at, and UTF-8 bytes are not character counts.
    fixture.config["start_at"] = "end".into();
    fixture.append(b"next-a\n");
    append_file(&peer, b"next-bb\n");
    let restarted = Pipeline::start(&fixture, None);
    let mut bodies = Vec::new();
    for _ in 0..2 {
        let received = restarted.received.recv_timeout(LIMIT).unwrap();
        bodies.push(received.body);
        received.reply.send(true).unwrap();
        let _ = restarted.applied.recv_timeout(LIMIT).unwrap();
    }
    bodies.sort();
    assert_eq!(bodies, ["next-a", "next-bb"]);
    restarted.shutdown();
    restarted.join();
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 10),
            (peer.to_str().unwrap().to_owned(), 15),
        ])
    );
}

/// Scenario: three partially read files share one resident descriptor and one pending candidate slot.
/// Guarantees: later passes admit overflow files and descriptor turnover preserves each partial frame without mixing sources.
#[test]
fn multi_file_partial_records_survive_descriptor_turnover() {
    let mut fixture = Fixture::new(b"first");
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({
        "max_open_files": 1, "max_pending_candidates": 1, "max_read_bytes_per_turn": 2,
    });
    let peer = fixture.temp.path().join("peer.log");
    let third = fixture.temp.path().join("third.log");
    std::fs::write(&peer, b"second").unwrap();
    std::fs::write(&third, b"third").unwrap();
    let clock = fixture.clock();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(3);
    assert_eq!(pipeline.files_snapshot().1, 0);
    for path in [&fixture.path, &peer, &third] {
        append_file(path, b"-done\n");
    }
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let mut rows = std::collections::BTreeMap::new();
    for _ in 0..3 {
        let received = pipeline.received.recv_timeout(LIMIT).unwrap();
        assert_eq!(received.rows.len(), 1);
        let (body, path) = &received.rows[0];
        assert!(rows.insert(path.clone(), body.clone()).is_none());
        received.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(
        rows,
        std::collections::BTreeMap::from([
            (
                fixture.path.to_str().unwrap().to_owned(),
                "first-done".to_owned()
            ),
            (peer.to_str().unwrap().to_owned(), "second-done".to_owned()),
            (third.to_str().unwrap().to_owned(), "third-done".to_owned()),
        ])
    );
    assert_eq!(
        fixture.saved_offsets(),
        rows.into_iter()
            .map(|(path, body)| (path, body.len() as u64 + 1))
            .collect()
    );
}

/// Scenario: two EOF readers become ready together, one with a backlog and the other with one short record.
/// Guarantees: bounded round-robin turns deliver the cold record before draining the hot backlog, preserving per-file order.
#[test]
fn multi_file_hot_and_cold_readers_share_turns() {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({"max_read_bytes_per_turn": 4});
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"").unwrap();
    let clock = fixture.clock();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);
    let backlog: String = (0..32).map(|index| format!("h{index:02}\n")).collect();
    fixture.append(backlog.as_bytes());
    append_file(&peer, b"ice\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let mut cold_at = None;
    let mut hot_count = 0;
    for index in 0..33 {
        let received = pipeline.received.recv_timeout(LIMIT).unwrap();
        match received.body.as_str() {
            "ice" => {
                assert!(cold_at.replace(index).is_none());
                assert_eq!(received.rows[0].1, peer.to_str().unwrap());
            }
            body => {
                assert_eq!(body, format!("h{hot_count:02}"));
                assert_eq!(received.rows[0].1, fixture.path.to_str().unwrap());
                hot_count += 1;
            }
        }
        received.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    assert!(
        cold_at.unwrap() < 3,
        "cold reader must get a recurring source turn"
    );
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 128),
            (peer.to_str().unwrap().to_owned(), 4),
        ])
    );
}

/// Scenario: one batch spans two files, is Nacked, then Acked; a later mixed batch remains unacknowledged at shutdown.
/// Guarantees: retry retains both records, only matching Ack advances both offsets, and restart replays each unacknowledged tail.
#[test]
fn multi_file_batch_ack_retry_and_unacknowledged_restart() {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    fixture.config["batch"]["max_records"] = 2.into();
    fixture.config["drain_timeout"] = "100ms".into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff": "10ms"});
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"").unwrap();
    let clock = fixture.clock();
    let mut pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);
    fixture.append(b"red\n");
    append_file(&peer, b"green\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let first = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(first.rows.len(), 2);
    let before = pipeline.files_snapshot();
    assert_eq!(before.1, 2);
    assert!(before.0.values().all(|offset| *offset == 0));
    first.reply.send(false).unwrap();
    let retry_at = pipeline.wait_for_retry();
    let _ = clock.send_replace(retry_at);
    let retry = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(retry.rows, first.rows);
    assert_eq!(retry.route, [first.route[0], first.route[1] + 1]);
    assert_eq!(pipeline.files_snapshot(), before);
    retry.reply.send(true).unwrap();
    let mut offsets = vec![
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
    ];
    offsets.sort();
    assert_eq!(offsets, [4, 6]);
    // Install both tails and advance time before either can start a new batch.
    // Otherwise the clock jump can expire a batch containing only the first tail.
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    fixture.append(b"tail-a\n");
    append_file(&peer, b"tail-bb\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    assert_eq!(pipeline.files_snapshot().1, 2, "paused tails remain unread");
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);
    let held = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(held.rows.len(), 2);
    pipeline.shutdown();
    assert!(
        pipeline
            .join_result()
            .unwrap_err()
            .contains("filelog delivery drain timed out")
    );
    let expected = std::collections::BTreeMap::from([
        (fixture.path.to_str().unwrap().to_owned(), 4),
        (peer.to_str().unwrap().to_owned(), 6),
    ]);
    assert_eq!(fixture.saved_offsets(), expected);
    fixture.config["start_at"] = "end".into();
    fixture.config["batch"]["max_records"] = 1.into();
    let restarted = Pipeline::start(&fixture, None);
    let mut replayed = Vec::new();
    while replayed.len() < 2 {
        let replay = restarted.received.recv_timeout(LIMIT).unwrap();
        let count = replay.rows.len();
        replayed.extend(replay.rows);
        replay.reply.send(true).unwrap();
        for _ in 0..count {
            let _ = restarted.applied.recv_timeout(LIMIT).unwrap();
        }
    }
    replayed.sort();
    let mut expected_rows = held.rows;
    expected_rows.sort();
    assert_eq!(replayed, expected_rows);
    restarted.shutdown();
    restarted.join();
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 11),
            (peer.to_str().unwrap().to_owned(), 14),
        ])
    );
}

/// Scenario: a reader needs to reopen while both transient probes are held outside the worker.
/// Guarantees: releasing probe capacity wakes the parked reader without a timer or new discovery event.
#[test]
fn multi_file_shared_probe_release_wakes_reader() {
    let mut fixture = Fixture::new(b"first\n");
    fixture.multifile();
    fixture.config["discovery"]["reconcile_interval"] = "24h".into();
    let _clock = fixture.clock();
    let mut pipeline = Pipeline::start(&fixture, None);
    let first = pipeline.next("first");
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    first.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.send_worker_command(super::runtime_worker::Command::Evict);
    let (tx, rx) = flume::bounded(1);
    pipeline.send_worker_command(super::runtime_worker::Command::InspectProbeBudget(tx));
    let budget = rx.recv_timeout(LIMIT).unwrap();
    let reservation = budget.try_reserve().unwrap();
    fixture.append(b"second\n");
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);
    pipeline
        .probe_waiting
        .recv_timeout(LIMIT)
        .expect("reader parked on shared probe capacity");
    drop(reservation);
    pipeline.next("second").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 13);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 13);
}

/// Scenario: multiple literal or recursive matches use varied decoding, framing, batching, and checkpoint settings.
/// Guarantees: each file preserves record order and exact source-byte progress under small turns, exclusions, compaction, and delayed sync.
#[test]
fn multi_file_configuration_matrix() {
    struct Case {
        name: &'static str,
        config: serde_json::Value,
        sources: [Vec<u8>; 2],
        bodies: [Vec<&'static str>; 2],
    }
    let utf16 = |text: &str, little_endian: bool| {
        std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(|unit| {
                if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                }
            })
            .collect::<Vec<_>>()
    };
    let cases = [
        Case {
            name: "ascii-literals",
            config: serde_json::json!({"encoding":"ascii", "recursive":false}),
            sources: [b"alpha\nagain\n".to_vec(), b"beta\n".to_vec()],
            bodies: [vec!["alpha", "again"], vec!["beta"]],
        },
        Case {
            name: "utf8-recursive",
            config: serde_json::json!({"encoding":"utf-8"}),
            sources: [
                "\u{96ea}\nnext\n".as_bytes().to_vec(),
                "\u{00e9}\n".as_bytes().to_vec(),
            ],
            bodies: [vec!["\u{96ea}", "next"], vec!["\u{00e9}"]],
        },
        Case {
            name: "utf16le",
            config: serde_json::json!({"encoding":"utf-16le"}),
            sources: [utf16("alpha\n\u{1f600}\n", true), utf16("beta\n", true)],
            bodies: [vec!["alpha", "\u{1f600}"], vec!["beta"]],
        },
        Case {
            name: "utf16be",
            config: serde_json::json!({"encoding":"utf-16be"}),
            sources: [utf16("alpha\n", false), utf16("beta\n\u{1f600}\n", false)],
            bodies: [vec!["alpha"], vec!["beta", "\u{1f600}"]],
        },
        Case {
            name: "decode-replace",
            config: serde_json::json!({"on_decode_error":"replace"}),
            sources: [b"a\xff\n".to_vec(), b"b\xff\n".to_vec()],
            bodies: [vec!["a\u{fffd}"], vec!["b\u{fffd}"]],
        },
        Case {
            name: "raw",
            config: serde_json::json!({"encoding":"raw"}),
            sources: [b"alpha\nagain\n".to_vec(), b"beta\n".to_vec()],
            bodies: [vec!["alpha", "again"], vec!["beta"]],
        },
        Case {
            name: "multiline",
            config: serde_json::json!({"framing":{"multiline":{"line_end_pattern":"^END$"}}}),
            sources: [b"alpha\nEND\n".to_vec(), b"beta\nmore\nEND\n".to_vec()],
            bodies: [vec!["alpha\nEND"], vec!["beta\nmore\nEND"]],
        },
        Case {
            name: "split",
            config: serde_json::json!({"framing":{"max_line_bytes":4,"max_record_bytes":4,"max_log_size_behavior":"split"}}),
            sources: [b"abcdefghij\n".to_vec(), b"klmnop\n".to_vec()],
            bodies: [vec!["abcd", "efgh", "ij"], vec!["klmn", "op"]],
        },
        Case {
            name: "truncate",
            config: serde_json::json!({"framing":{"max_line_bytes":4,"max_record_bytes":4,"max_log_size_behavior":"truncate"}}),
            sources: [b"abcdefghij\n".to_vec(), b"klmnop\n".to_vec()],
            bodies: [vec!["abcd"], vec!["klmn"]],
        },
    ];
    for (index, case) in cases.into_iter().enumerate() {
        let mut fixture = Fixture::new(&case.sources[0]);
        let nested = fixture.temp.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        let peer = nested.join("peer.log");
        std::fs::write(&peer, &case.sources[1]).unwrap();
        let excluded = nested.join("skip.log");
        std::fs::write(&excluded, b"excluded\n").unwrap();
        fixture
            .config
            .as_object_mut()
            .unwrap()
            .extend(case.config.as_object().unwrap().clone());
        fixture.config["include"] = if case.name == "ascii-literals" {
            serde_json::json!([fixture.path, peer, excluded])
        } else {
            serde_json::json!([fixture.temp.path().join("**/*.log")])
        };
        fixture.config["exclude"] = serde_json::json!([excluded]);
        fixture.config["include_file_metadata"] = "path".into();
        fixture.config["limits"] =
            serde_json::json!({"max_open_files":1, "max_read_bytes_per_turn":3});
        fixture.config["batch"] = serde_json::json!({"max_records":3, "max_flush_period":"10ms"});
        fixture.config["checkpoint"]["compact_after_transactions"] = 1.into();
        fixture.config["checkpoint"]["sync_interval"] =
            if index % 2 == 0 { "0s" } else { "100ms" }.into();
        let pipeline = Pipeline::start(&fixture, None);
        let expected = std::collections::BTreeMap::from([
            (
                fixture.path.to_str().unwrap().to_owned(),
                case.bodies[0].clone(),
            ),
            (peer.to_str().unwrap().to_owned(), case.bodies[1].clone()),
        ]);
        let expected_count = case.bodies.iter().map(Vec::len).sum::<usize>();
        let mut actual = std::collections::BTreeMap::<String, Vec<String>>::new();
        let mut count = 0;
        while count < expected_count {
            let batch = pipeline.received.recv_timeout(LIMIT).expect(case.name);
            assert_eq!(
                batch.raw_records,
                if matches!(case.name, "raw" | "split") {
                    batch.rows.len()
                } else {
                    0
                },
                "{}",
                case.name
            );
            let mut deltas = std::collections::HashSet::new();
            for (body, path) in batch.rows {
                assert!(
                    expected.contains_key(&path),
                    "{}: unexpected file {path}",
                    case.name
                );
                let _ = deltas.insert(path.clone());
                actual.entry(path).or_default().push(body);
                count += 1;
            }
            batch.reply.send(true).unwrap();
            for _ in deltas {
                let _ = pipeline.applied.recv_timeout(LIMIT).expect(case.name);
            }
        }
        pipeline.shutdown();
        pipeline.join();
        for (path, bodies) in expected {
            assert_eq!(actual[&path], bodies, "{}: {path}", case.name);
        }
        assert_eq!(
            fixture.saved_offsets(),
            std::collections::BTreeMap::from([
                (
                    fixture.path.to_str().unwrap().to_owned(),
                    case.sources[0].len() as u64
                ),
                (
                    peer.to_str().unwrap().to_owned(),
                    case.sources[1].len() as u64
                ),
            ]),
            "{}",
            case.name
        );
    }
}

/// Scenario: start_at=end sees existing files and a later new match, then the receiver restarts with beginning.
/// Guarantees: first admission skips existing bytes independently, but restart always honors each acknowledged offset.
#[test]
fn multi_file_start_at_end_and_changed_restart_policy() {
    let mut fixture = Fixture::new(b"old-app\n");
    fixture.multifile();
    fixture.config["start_at"] = "end".into();
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"old-peer\n").unwrap();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);
    let late = fixture.temp.path().join("late.log");
    std::fs::write(&late, b"old-late\n").unwrap();
    let deadline = Instant::now() + LIMIT;
    while pipeline.file_eof.recv_deadline(deadline).unwrap() != late {}
    let sources = [&fixture.path, &peer, &late];
    for (index, path) in sources.iter().enumerate() {
        append_file(path, format!("new-{index}\n").as_bytes());
    }
    let mut actual = Vec::new();
    for _ in 0..3 {
        let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
        actual.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    actual.sort();
    assert_eq!(actual, ["new-0", "new-1", "new-2"]);
    pipeline.shutdown();
    pipeline.join();
    fixture.config["start_at"] = "beginning".into();
    for (index, path) in sources.iter().enumerate() {
        append_file(path, format!("tail-{index}\n").as_bytes());
    }
    let restarted = Pipeline::start(&fixture, None);
    let mut actual = Vec::new();
    for _ in 0..3 {
        let batch = restarted.received.recv_timeout(LIMIT).unwrap();
        actual.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = restarted.applied.recv_timeout(LIMIT).unwrap();
    }
    actual.sort();
    assert_eq!(actual, ["tail-0", "tail-1", "tail-2"]);
    restarted.shutdown();
    restarted.join();
    let saved = fixture.saved_offsets();
    for path in sources {
        assert_eq!(
            saved[path.to_str().unwrap()],
            std::fs::metadata(path).unwrap().len()
        );
    }
}

/// Scenario: recovered history fills the durable table before a new candidate and a later reappearing known file are discovered.
/// Guarantees: the capacity-rejected oldest candidate cannot starve the known file's saved-offset recovery.
#[test]
fn multi_file_recovery_at_capacity_skips_new_candidate() {
    let mut fixture = Fixture::new(b"acked\n");
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({
        "max_tracked_files":1, "max_open_files":1, "max_pending_candidates":2,
    });
    let first = Pipeline::start(&fixture, None);
    first.next("acked").reply.send(true).unwrap();
    assert_eq!(first.applied.recv_timeout(LIMIT).unwrap(), 6);
    first.shutdown();
    first.join();
    let hidden = fixture.temp.path().join("hidden.bin");
    std::fs::rename(&fixture.path, &hidden).unwrap();
    std::fs::write(fixture.temp.path().join("new.log"), b"new\n").unwrap();
    let restarted = Pipeline::start(&fixture, None);
    restarted
        .rescan
        .recv_timeout(LIMIT)
        .expect("oldest candidate deferred at capacity");
    std::fs::rename(hidden, &fixture.path).unwrap();
    fixture.append(b"tail\n");
    restarted.next("tail").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 11);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 11);
}

/// Scenario: one include root is healthy while another is absent and is created later.
/// Guarantees: incomplete inventory does not veto positive admission from the healthy root; the later root is discovered without restarting.
#[test]
fn multi_file_missing_root_does_not_block_healthy_root() {
    let mut fixture = Fixture::new(b"healthy\n");
    let later = fixture.temp.path().join("later");
    fixture.config["include"] =
        serde_json::json!([fixture.temp.path().join("*.log"), later.join("*.log"),]);
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("healthy").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    std::fs::create_dir(&later).unwrap();
    std::fs::write(later.join("app.log"), b"later\n").unwrap();
    pipeline.next("later").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 8),
            (later.join("app.log").to_str().unwrap().to_owned(), 6),
        ])
    );
}

#[derive(Clone, Copy)]
enum AdmissionBlockCase {
    NewQuarantine,
    RecoveredQuarantine,
    Profile,
    PendingQuarantine,
}

/// Scenario: a changed saved source is quarantined while a healthy reader and a later new file remain eligible.
/// Guarantees: quarantine is durable at offset zero, releases discovery, and neither blocks healthy progress nor disappears on restart.
#[test]
fn admission_containment_new_quarantine() {
    admission_containment(AdmissionBlockCase::NewQuarantine);
}

/// Scenario: a checkpoint already contains a quarantined identity before healthy files are admitted.
/// Guarantees: rediscovery preserves the entire quarantined record and cannot monopolize the one-offer discovery budget.
#[test]
fn admission_containment_recovered_quarantine() {
    admission_containment(AdmissionBlockCase::RecoveredQuarantine);
}

/// Scenario: one saved identity has an incompatible framing profile while new identities use the current profile.
/// Guarantees: only the incompatible identity is blocked, without rekeying or advancing it, and healthy offsets survive restart.
#[test]
fn admission_containment_incompatible_profile() {
    admission_containment(AdmissionBlockCase::Profile);
}

/// Scenario: a partial quarantine WAL write must be resolved before normal collection can continue.
/// Guarantees: pending-write completion preserves quarantine, releases discovery, and allows healthy readers and later candidates to progress.
#[test]
fn admission_containment_pending_quarantine() {
    admission_containment(AdmissionBlockCase::PendingQuarantine);
}

fn admission_containment(case: AdmissionBlockCase) {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    let mut fixture = Fixture::new(b"old\n");
    fixture.config["identity"]["on_recovery_mismatch"] = "fail".into();
    let first = Pipeline::start(&fixture, None);
    first.next("old").reply.send(true).expect("initial Ack");
    assert_eq!(
        first.applied.recv_timeout(LIMIT).expect("initial offset"),
        4
    );
    first.shutdown();
    first.join();
    let original = fixture
        .open_store()
        .state()
        .expect("initial state")
        .records()
        .next()
        .expect("saved identity")
        .clone();
    if matches!(case, AdmissionBlockCase::RecoveredQuarantine) {
        let _ = fixture
            .open_store()
            .append(
                vec![cp::Operation::QuarantineFile(cp::QuarantineFile {
                    file_id: original.file_id,
                    expected_file_epoch: original.file_epoch,
                    reason_code: 3,
                    locator: original.locator,
                    observed_size: 4,
                    quarantine_epoch: original.file_epoch,
                    quarantine_time_unix_nano: original.last_seen_time_unix_nano + 1,
                })],
                cp::store::Durability::Sync,
            )
            .expect("persist existing quarantine");
    }
    let before = fixture
        .open_store()
        .state()
        .expect("saved state")
        .get(&original.file_id)
        .expect("saved blocked identity")
        .clone();
    if matches!(case, AdmissionBlockCase::Profile) {
        fixture.config["framing"]["max_line_bytes"] = 65536.into();
    }
    let hidden = fixture.temp.path().join("blocked.hidden");
    std::fs::rename(&fixture.path, &hidden).expect("temporarily hide blocked file");
    if matches!(
        case,
        AdmissionBlockCase::NewQuarantine | AdmissionBlockCase::PendingQuarantine
    ) {
        std::fs::write(&hidden, b"changed\n").expect("change source without changing its locator");
    }
    fixture.multifile();
    fixture.config["limits"] = serde_json::json!({
        "max_tracked_files": 3, "max_open_files": 1, "max_pending_candidates": 1,
    });
    let healthy = fixture.temp.path().join("healthy.log");
    let late = fixture.temp.path().join("late.log");
    std::fs::write(&healthy, b"healthy\n").expect("healthy file");
    let (fault, pending) = flume::bounded(1);
    if matches!(case, AdmissionBlockCase::PendingQuarantine) {
        fixture.registration_fault = Some(RegistrationFault::AtPath(fixture.path.clone(), fault));
        fixture.config["retry"] =
            serde_json::json!({"initial_backoff": "10ms", "max_backoff": "10ms"});
    }
    let admission = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(admission.0.clone()));
    admission
        .1
        .recv_timeout(LIMIT)
        .expect("healthy preparation")
        .send(())
        .expect("allow healthy admission");
    pipeline
        .next("healthy")
        .reply
        .send(true)
        .expect("healthy Ack");
    assert_eq!(
        pipeline
            .applied
            .recv_timeout(LIMIT)
            .expect("healthy offset"),
        8
    );
    std::fs::rename(&hidden, &fixture.path).expect("rediscover blocked source");
    let prepare = admission
        .1
        .recv_timeout(LIMIT)
        .expect("blocked preparation");
    append_file(&healthy, b"tail\n");
    std::thread::scope(|scope| {
        let _releases = scope.spawn(move || {
            drop(admission.0);
            loop {
                match admission.1.recv_timeout(LIMIT) {
                    Ok(step) => step.send(()).expect("continue bounded admission"),
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                    Err(flume::RecvTimeoutError::Timeout) => panic!("admission gate deadline"),
                }
            }
        });
        pipeline.check_and_shutdown(|pipeline| {
            prepare.send(()).expect("allow blocked admission");
            if matches!(case, AdmissionBlockCase::PendingQuarantine) {
                pending
                    .recv_timeout(LIMIT)
                    .expect("quarantine write pending");
            }
            pipeline
                .next("tail")
                .reply
                .send(true)
                .expect("healthy tail Ack");
            assert_eq!(
                pipeline
                    .applied
                    .recv_timeout(LIMIT)
                    .expect("healthy tail offset"),
                13
            );
            std::fs::write(&late, b"late\n").expect("new file after blocked admission");
            pipeline.next("late").reply.send(true).expect("late Ack");
            assert_eq!(
                pipeline.applied.recv_timeout(LIMIT).expect("late offset"),
                5
            );
            let (readers, _) = pipeline.files_snapshot();
            assert_eq!(readers.len(), 2);
            assert!(!readers.contains_key(fixture.path.to_str().expect("blocked path")));
        });
    });
    let blocked = {
        let store = fixture.open_store();
        let state = store.state().expect("reopened state");
        assert_eq!(
            state.records().len(),
            3,
            "blocked identity still consumes capacity"
        );
        let record = state
            .records()
            .find(|record| record.locator == original.locator)
            .expect("retained blocked identity")
            .clone();
        match case {
            AdmissionBlockCase::NewQuarantine | AdmissionBlockCase::PendingQuarantine => {
                assert_eq!(record.lifecycle_state, cp::LifecycleState::Quarantined);
                assert_eq!(record.committed_offset, 0);
                assert_ne!(record.file_id, original.file_id);
            }
            AdmissionBlockCase::RecoveredQuarantine => assert_eq!(record, before),
            AdmissionBlockCase::Profile => {
                assert_eq!(record, before);
                assert_eq!(state.profile_compatible(&record.file_id), Some(false));
            }
        }
        record
    };
    fixture.registration_fault = None;
    append_file(&healthy, b"resume-a\n");
    append_file(&late, b"resume-b\n");
    let restarted = Pipeline::start(&fixture, None);
    restarted.check_and_shutdown(|pipeline| {
        let mut bodies = Vec::new();
        for _ in 0..2 {
            let batch = pipeline
                .received
                .recv_timeout(LIMIT)
                .expect("healthy restart record");
            assert!(batch.rows[0].1 != fixture.path.to_str().expect("blocked path"));
            bodies.push(batch.body);
            batch.reply.send(true).expect("restart Ack");
            let _ = pipeline
                .applied
                .recv_timeout(LIMIT)
                .expect("restart offset");
        }
        bodies.sort();
        assert_eq!(bodies, ["resume-a", "resume-b"]);
    });
    let store = fixture.open_store();
    let state = store.state().expect("reopened restart state");
    assert_eq!(state.get(&blocked.file_id), Some(&blocked));
    drop(store);
    let offsets = fixture.saved_offsets();
    assert_eq!(offsets[healthy.to_str().expect("healthy path")], 22);
    assert_eq!(offsets[late.to_str().expect("late path")], 14);
}

/// Scenario: all files are tracked before a held Ack blocks delivery, with a new match created during that hold.
/// Guarantees: discovery parks before further filesystem work, memory-pressure recovery cannot unpause it, and Ack resumes discovery.
#[test]
fn multi_file_delivery_backpressure_parks_discovery() {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    std::fs::write(fixture.temp.path().join("peer.log"), b"").unwrap();
    let clock = fixture.clock();
    let mut pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);
    fixture.append(b"held\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let held = pipeline.next("held");
    let deadline = Instant::now() + LIMIT;
    while pipeline
        .discovery
        .recv_deadline(deadline)
        .expect("discovery backpressure boundary")
        != DiscoveryEvent::DeliveryPaused
    {}
    std::fs::write(fixture.temp.path().join("late.log"), b"late\n").unwrap();
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);
    assert!(matches!(
        pipeline.discovery.try_recv(),
        Err(flume::TryRecvError::Empty)
    ));
    let (offsets, frames) = pipeline.files_snapshot();
    assert_eq!(offsets.len(), 2);
    assert!(offsets.values().all(|offset| *offset == 0));
    assert_eq!(frames, 1);
    held.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 5);
    pipeline.next("late").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 5);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offsets().len(), 3);
}

/// Scenario: a new candidate needs several association steps while an admitted file receives more bytes and its Ack compacts the store.
/// Guarantees: the admitted reader progresses before association finishes, and the invalidated scan is refreshed rather than failing the receiver.
#[test]
fn multi_file_reads_interleave_with_association_and_compaction() {
    let mut fixture = Fixture::new(b"old\n");
    fixture.multifile();
    let first = Pipeline::start(&fixture, None);
    first.next("old").reply.send(true).unwrap();
    assert_eq!(first.applied.recv_timeout(LIMIT).unwrap(), 4);
    first.shutdown();
    first.join();
    fixture.retain_unrelated(1000);
    fixture.config["checkpoint"]["compact_after_transactions"] = 1.into();
    let clock = fixture.clock();
    let (gate, steps) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    steps
        .recv_timeout(LIMIT)
        .expect("known file admission")
        .send(())
        .unwrap();
    pipeline.wait_for_file_eofs(1);
    let peer = fixture.temp.path().join("new.log");
    std::fs::write(&peer, b"new\n").unwrap();
    let resume = steps
        .recv_timeout(LIMIT)
        .expect("new candidate preparation");
    fixture.append(b"tail\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let releases = std::thread::spawn(move || {
        loop {
            match steps.recv_timeout(LIMIT) {
                Ok(step) => step.send(()).expect("continue bounded association"),
                Err(flume::RecvTimeoutError::Disconnected) => break,
                Err(flume::RecvTimeoutError::Timeout) => {
                    panic!("association worker did not finish")
                }
            }
        }
    });
    resume.send(()).unwrap();
    let tail = pipeline.next("tail");
    let (offsets, frames) = pipeline.files_snapshot();
    assert_eq!(offsets.len(), 1);
    assert_eq!(offsets[fixture.path.to_str().unwrap()], 4);
    assert_eq!(frames, 1);
    tail.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.next("new").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    pipeline.shutdown();
    pipeline.join();
    releases.join().unwrap();
    let saved = fixture.saved_offsets();
    assert_eq!(saved[fixture.path.to_str().unwrap()], 9);
    assert_eq!(saved[peer.to_str().unwrap()], 4);
}

/// Scenario: a busy reader compacts after every Ack while a new file needs a multi-step identity scan.
/// Guarantees: the new file delivers before the busy backlog is exhausted, and both acknowledged offsets survive reopening.
#[test]
fn multi_file_admission_progress_under_repeated_compaction() {
    admission_progress_under_compaction(1000, 1, AdmissionStage::Advance, 2);
}

/// Scenario: the first association step completes just before an existing reader's Ack compacts the store.
/// Guarantees: invalidation at preparation completion contributes to admission priority and cannot starve the new file.
#[test]
fn multi_file_admission_progress_after_completed_scan_invalidation() {
    admission_progress_under_compaction(0, 1, AdmissionStage::Finish, 2);
}

/// Scenario: sealing an existing partial batch before registration repeatedly invalidates the prepared plan.
/// Guarantees: registration retries eventually admit and deliver the new file while preserving both acknowledged offsets.
#[test]
fn multi_file_admission_progress_after_registration_invalidation() {
    admission_progress_under_compaction(1000, 128, AdmissionStage::Commit, 2);
}

/// Scenario: a backlogged resident reader repeatedly pins the only descriptor while a newly admitted peer forces batch flushes.
/// Guarantees: the descriptor waiter delivers before the resident backlog is exhausted and both acknowledged offsets survive reopening.
#[test]
fn multi_file_admission_progress_with_one_descriptor() {
    admission_progress_under_compaction(1000, 128, AdmissionStage::Commit, 1);
}

fn admission_progress_under_compaction(
    retained: usize,
    batch_records: usize,
    expected_stale: AdmissionStage,
    max_open_files: usize,
) {
    const BACKLOG: usize = 4096;
    const ACK_LIMIT: usize = 32;
    let mut fixture = Fixture::new(b"old\n");
    fixture.multifile();
    let first = Pipeline::start(&fixture, None);
    first.next("old").reply.send(true).expect("initial Ack");
    assert_eq!(
        first
            .applied
            .recv_timeout(LIMIT)
            .expect("initial checkpoint"),
        4
    );
    first.shutdown();
    first.join();
    fixture.retain_unrelated(retained);
    fixture.config["batch"]["max_records"] = batch_records.into();
    fixture.config["checkpoint"]["compact_after_transactions"] = 1.into();
    fixture.config["limits"]["max_read_bytes_per_turn"] = 4.into();
    fixture.config["limits"]["max_open_files"] = max_open_files.into();
    let (generations, observed_generations) = flume::bounded(BACKLOG + 2);
    fixture.checkpoint_generations = Some(generations);
    let (stale_plans, observed_stale) = flume::bounded(ACK_LIMIT + 2);
    fixture.stale_plans = Some(stale_plans);
    let clock = fixture.clock();
    let (gate, steps) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    steps
        .recv_timeout(LIMIT)
        .expect("known file preparation")
        .send(())
        .expect("resume known file admission");
    pipeline.wait_for_file_eofs(1);
    let peer = fixture.temp.path().join("new.log");
    std::fs::write(&peer, b"new\n").expect("new file");
    let resume = steps.recv_timeout(LIMIT).expect("new file preparation");
    fixture.append(&b"hot\n".repeat(BACKLOG));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let (stop_releases, stopping) = flume::bounded::<()>(1);
    let releases = std::thread::spawn(move || {
        futures::executor::block_on(async {
            loop {
                tokio::select! {
                    step = steps.recv_async() => match step {
                        Ok(step) => step.send(()).expect("continue bounded admission"),
                        Err(_) => break,
                    },
                    _ = stopping.recv_async() => break,
                    _ = futures_timer::Delay::new(LIMIT) => panic!("admission gate deadline"),
                }
            }
        });
    });
    resume.send(()).expect("resume new file admission");
    let mut hot_acks = 0;
    let mut new_acks = 0;
    let applied = &pipeline.applied;
    let hot_path = fixture.path.to_str().expect("UTF-8 hot file path");
    let new_path = peer.to_str().expect("UTF-8 new file path");
    let acknowledge = |batch: Received, hot: &mut usize, new: &mut usize| {
        let mut hot_batch = false;
        let mut new_batch = false;
        for (body, path) in &batch.rows {
            match body.as_str() {
                "hot" => {
                    assert_eq!(path, hot_path);
                    *hot += 1;
                    hot_batch = true;
                }
                "new" => {
                    assert_eq!(path, new_path);
                    *new += 1;
                    new_batch = true;
                }
                other => panic!("unexpected record {other}"),
            }
        }
        batch.reply.send(true).expect("acknowledge delivered batch");
        for _ in 0..usize::from(hot_batch) + usize::from(new_batch) {
            let _ = applied
                .recv_timeout(LIMIT)
                .expect("acknowledged file offset");
        }
    };
    for _ in 0..ACK_LIMIT {
        acknowledge(
            pipeline
                .received
                .recv_timeout(LIMIT)
                .expect("next live batch"),
            &mut hot_acks,
            &mut new_acks,
        );
        clock.send_modify(|now| *now += Duration::from_secs(1));
        if new_acks != 0 {
            break;
        }
    }
    let admitted_before_cutoff = new_acks == 1;
    let hot_acks_before_drain = hot_acks;
    pipeline.shutdown();
    drop(pipeline.stop);
    // Finish any already-owned frame before asserting, including on the red path.
    loop {
        let next = futures::executor::block_on(async {
            tokio::select! {
                batch = pipeline.received.recv_async() => batch.map(Some),
                result = pipeline.finished.recv_async() => result.map(|result| {
                    result.expect("clean pipeline shutdown");
                    None
                }),
                _ = futures_timer::Delay::new(LIMIT) => panic!("drain response deadline"),
            }
        });
        let batch = match next {
            Ok(Some(batch)) => batch,
            Ok(None) => break,
            Err(_) => {
                pipeline
                    .finished
                    .recv_timeout(LIMIT)
                    .expect("pipeline shutdown deadline")
                    .expect("clean pipeline shutdown");
                break;
            }
        };
        acknowledge(batch, &mut hot_acks, &mut new_acks);
    }
    pipeline.thread.join().expect("pipeline thread");
    let _ = stop_releases.try_send(());
    releases.join().expect("admission gates");
    let mut generations: Vec<_> = observed_generations.try_iter().collect();
    generations.dedup();
    assert!(generations.len() >= 2, "multiple acknowledged transactions");
    assert!(
        generations.windows(2).all(|pair| pair[1] > pair[0]),
        "each Ack must compact: {generations:?}"
    );
    let saved = fixture.saved_offsets();
    assert_eq!(saved[hot_path], 4 + hot_acks as u64 * 4);
    let stale: Vec<_> = observed_stale.try_iter().collect();
    assert!(stale.contains(&expected_stale), "stale stages: {stale:?}");
    assert!(stale.len() >= 2, "exercise sustained invalidation");
    assert!(
        admitted_before_cutoff,
        "new file starved after {ACK_LIMIT} Acks/compactions with {} hot records still available",
        BACKLOG - hot_acks_before_drain
    );
    assert!(
        hot_acks < BACKLOG,
        "admission cannot require an idle reader"
    );
    assert_eq!(new_acks, 1);
    assert_eq!(saved[new_path], 4);
}

/// Scenario: a stable file reaches temporary EOF mid-line and the destination Nacks then Acks.
/// Guarantees: one frame is delivered twice through df_engine and only the Ack persists byte six.
#[test]
fn single_file_engine_return_path() {
    let fixture = Fixture::new(b"hel");
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.eof.recv_timeout(LIMIT).expect("temporary EOF");
    fixture.append(b"lo\n");
    let first = pipeline.next("hello");
    assert_eq!(pipeline.snapshot(), (0, 1));
    first.reply.send(false).unwrap();
    let retry = pipeline.next("hello");
    assert_eq!(pipeline.snapshot(), (0, 1));
    assert_eq!(retry.route, [first.route[0], first.route[1] + 1]);
    retry.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);
}

/// Scenario: Each acknowledged line needs a fresh WAL generation under a one-transaction cap.
/// Guarantees: Held Acks do not advance the checkpoint, rollover never resends a batch, and restart resumes at the last Ack.
#[test]
fn acked_progress_survives_checkpoint_compaction() {
    let mut fixture = Fixture::new(b"one\ntwo\n");
    fixture.config["checkpoint"]["compact_after_transactions"] = 1.into();
    let pipeline = Pipeline::start(&fixture, None);
    let one = pipeline.next("one");
    assert_eq!(pipeline.snapshot(), (0, 1));
    one.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    let two = pipeline.next("two");
    assert_eq!(pipeline.snapshot(), (4, 2));
    two.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 8);
    fixture.append(b"three\n");
    let restarted = Pipeline::start(&fixture, None);
    restarted.next("three").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 14);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 14);
}

/// Scenario: shutdown reaches the worker while the downstream node holds an accepted batch.
/// Guarantees: drain commits its Ack, and a new pipeline on the same file emits only subsequent bytes.
#[test]
fn held_ack_during_drain_and_resume() {
    let fixture = Fixture::new(b"hello\n");
    let pipeline = Pipeline::start(&fixture, None);
    let held = pipeline.next("hello");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    fixture.append(b"next\n");
    assert_eq!(pipeline.snapshot(), (0, 1));
    held.reply.send(true).unwrap();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);

    let restarted = Pipeline::start(&fixture, None);
    restarted.next("next").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 11);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 11);
}

/// Scenario: the stable file shrinks between the first verified observation and admission.
/// Guarantees: the receiver obtains fresh evidence and delivers the current bytes in the same pipeline.
#[test]
fn deferred_candidate_is_rediscovered() {
    let fixture = Fixture::new(b"older contents\n");
    let (gate, observed) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    let stale = observed.recv_timeout(LIMIT).expect("original observation");
    std::fs::write(&fixture.path, b"hello\n").unwrap();
    stale.send(()).unwrap();
    observed
        .recv_timeout(LIMIT)
        .expect("fresh observation after deferral")
        .send(())
        .unwrap();
    pipeline.next("hello").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);
}

/// Scenario: two lines are read together before the first batch is held during drain.
/// Guarantees: drain publishes the buffered second frame and commits both replies without reading later appends.
#[test]
fn drain_processes_buffered_frames() {
    let fixture = Fixture::new(b"one\ntwo\n");
    let pipeline = Pipeline::start(&fixture, None);
    let first = pipeline.next("one");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    fixture.append(b"three\n");
    first.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    pipeline.next("two").reply.send(true).unwrap();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 8);
}

type AdmissionControl = (AdmissionGate, flume::Receiver<flume::Sender<()>>);

fn utf16_bytes(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn buffered_drain_fixture(max_records: u64) -> Fixture {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    fixture.config["encoding"] = "utf-16le".into();
    fixture.config["batch"]["max_records"] = max_records.into();
    fixture
}

fn start_empty_drain_pair(
    fixture: &Fixture,
    admission: Option<&AdmissionControl>,
) -> (Pipeline, std::path::PathBuf) {
    assert!(
        fixture.sync_clock.is_some(),
        "freeze EOF deadlines during setup"
    );
    let pipeline = Pipeline::start(fixture, admission.map(|control| control.0.clone()));
    let wait_for_eof = || {
        let Some(control) = admission else {
            pipeline.wait_for_file_eofs(1);
            return;
        };
        let deadline = Instant::now() + LIMIT;
        loop {
            let eof = futures::executor::block_on(async {
                tokio::select! {
                    result = pipeline.file_eof.recv_async() => {
                        let _ = result.expect("empty reader EOF");
                        true
                    }
                    step = control.1.recv_async() => {
                        step.expect("admission step").send(()).expect("allow empty reader");
                        false
                    }
                    _ = futures_timer::Delay::new(deadline.saturating_duration_since(Instant::now())) =>
                        panic!("empty reader admission deadline"),
                }
            });
            if eof {
                break;
            }
        }
    };
    wait_for_eof();
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"").expect("empty peer");
    wait_for_eof();
    (pipeline, peer)
}

fn continue_admissions(control: AdmissionControl) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        drop(control.0);
        loop {
            match control.1.recv_timeout(LIMIT) {
                Ok(step) => step.send(()).expect("continue admission"),
                Err(flume::RecvTimeoutError::Disconnected) => break,
                Err(flume::RecvTimeoutError::Timeout) => panic!("admission worker did not finish"),
            }
        }
    })
}

fn collect_drained_rows(
    pipeline: Pipeline,
    mut rows: Vec<(String, String)>,
) -> Vec<(String, String)> {
    drop(pipeline.stop);
    loop {
        match pipeline.received.recv_timeout(LIMIT) {
            Ok(batch) => {
                rows.extend(batch.rows);
                batch.reply.send(true).expect("Ack buffered records");
            }
            Err(flume::RecvTimeoutError::Disconnected) => break,
            Err(flume::RecvTimeoutError::Timeout) => panic!("drain did not finish"),
        }
    }
    let result = pipeline
        .finished
        .recv_timeout(LIMIT)
        .expect("pipeline drain result");
    pipeline.thread.join().expect("pipeline thread");
    result.expect("clean pipeline drain");
    rows.sort();
    rows
}

fn assert_buffered_pair(
    fixture: &Fixture,
    peer: &std::path::Path,
    rows: Vec<(String, String)>,
    registered: Option<&std::path::Path>,
) {
    let mut expected = vec![
        (
            "a".repeat(4096),
            fixture.path.to_str().expect("fixture path").to_owned(),
        ),
        ("b".to_owned(), peer.to_str().expect("peer path").to_owned()),
    ];
    expected.sort();
    assert_eq!(rows, expected, "every complete buffered record must drain");
    let mut offsets = std::collections::BTreeMap::from([
        (
            fixture.path.to_str().expect("fixture path").to_owned(),
            8194,
        ),
        (peer.to_str().expect("peer path").to_owned(), 4),
    ]);
    if let Some(path) = registered {
        let _ = offsets.insert(path.to_str().expect("registered path").to_owned(), 0);
    }
    let mut saved = fixture.saved_offsets();
    saved.retain(|path, _| path.starts_with(fixture.temp.path().to_str().expect("fixture root")));
    assert_eq!(saved, offsets, "reopened acknowledged frontiers");
}

/// Scenario: the short reader exhausts its buffer after Ack while a peer still owns a complete long UTF-16 record.
/// Guarantees: per-reader idle cannot finish receiver drain; all buffered records are acknowledged, and later appends remain unread.
#[test]
fn drain_multi_file_idle_reader_preserves_buffered_peer() {
    let mut fixture = buffered_drain_fixture(1);
    let clock = fixture.clock();
    let (pipeline, peer, short) = held_short_batch(&fixture, &clock);
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    fixture.append(&utf16_bytes("after-drain\n"));
    append_file(&peer, &utf16_bytes("after-drain\n"));
    short.reply.send(true).unwrap();
    let rows = collect_drained_rows(pipeline, short.rows);
    assert_buffered_pair(&fixture, &peer, rows, None);
}

fn held_short_batch(
    fixture: &Fixture,
    clock: &tokio::sync::watch::Sender<Instant>,
) -> (Pipeline, std::path::PathBuf, Received) {
    let (pipeline, peer) = start_empty_drain_pair(fixture, None);
    fixture.append(&utf16_bytes(&format!("{}\n", "a".repeat(4096))));
    append_file(&peer, &utf16_bytes("b\n"));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let short = pipeline.next("b");
    (pipeline, peer, short)
}

fn locator(path: &std::path::Path) -> otel_arrow_dfe_filelog_checkpoint::Locator {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(path).expect("fixture source metadata");
    otel_arrow_dfe_filelog_checkpoint::Locator::PosixDevIno {
        dev: m.dev(),
        ino: m.ino(),
    }
}

/// Scenario: the short reader evicts a peer with a complete UTF-16 line buffered; its pathname is replaced before drain.
/// Guarantees: the old bytes are delivered and Acked for the original file without reopening or reading its replacement.
#[test]
fn drain_evicted_reader_after_path_replacement() {
    let mut fixture = buffered_drain_fixture(1);
    fixture.config["limits"]["max_open_files"] = 1.into();
    let clock = fixture.clock();
    let (pipeline, peer, short) = held_short_batch(&fixture, &clock);
    let original = locator(&fixture.path);
    let replacement = fixture.temp.path().join("replacement");
    std::fs::write(&replacement, utf16_bytes("new occupant\n")).unwrap();
    std::fs::rename(replacement, &fixture.path).unwrap();
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    short.reply.send(true).unwrap();
    let rows = collect_drained_rows(pipeline, short.rows);
    assert_buffered_pair(&fixture, &peer, rows, None);
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(
        state.get_by_locator(&original).unwrap().committed_offset,
        8194
    );
    assert!(state.get_by_locator(&locator(&fixture.path)).is_none());
}

/// Scenario: normal acquisition reopens the evicted reader and positively detects shrink, changed bytes, or a replacement.
/// Guarantees: shrink/change stop the worker under `on_truncate: error` before a buffered frame can be sent or committed; replacement parks the evicted reader for rotation handling and admits the replacement without publishing the old buffered frame.
#[test]
fn confirmed_reopen_transition_stops_before_buffered_delivery() {
    for transition in ["Shrunk", "Changed", "Replaced"] {
        let mut fixture = buffered_drain_fixture(1);
        fixture.config["limits"]["max_open_files"] = 1.into();
        let clock = fixture.clock();
        let (pipeline, _, short) = held_short_batch(&fixture, &clock);
        let original = locator(&fixture.path);
        match transition {
            "Shrunk" => std::fs::write(&fixture.path, []).unwrap(),
            "Changed" => std::fs::write(
                &fixture.path,
                utf16_bytes(&format!("{}\n", "z".repeat(4096))),
            )
            .unwrap(),
            _ => {
                let replacement = fixture.temp.path().join("replacement");
                std::fs::write(&replacement, utf16_bytes("new occupant\n")).unwrap();
                std::fs::rename(replacement, &fixture.path).unwrap();
            }
        }
        let received = pipeline.received.clone();
        short.reply.send(true).unwrap();
        if transition == "Replaced" {
            assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
            pipeline.next("new occupant").reply.send(true).unwrap();
            assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 26);
            pipeline.shutdown();
            pipeline.join();
        } else {
            let error = pipeline
                .join_result()
                .expect_err("confirmed transition must stop collection");
            assert!(
                error.contains(&format!("Transition({transition})")),
                "{error}"
            );
            assert!(received.is_empty(), "old buffered frame was published");
        }
        let store = fixture.open_store();
        assert_eq!(
            store
                .state()
                .unwrap()
                .get_by_locator(&original)
                .unwrap()
                .committed_offset,
            0
        );
    }
}

/// Scenario: publication is gated with a Ready admission while two admitted readers already own source bytes.
/// Guarantees: Drain handled inside publication discards the uncommitted candidate and drains the existing peer without reading post-drain appends.
#[test]
fn drain_multi_file_publication_discards_ready_admission() {
    let mut fixture = buffered_drain_fixture(2);
    fixture.retain_unrelated(130);
    let (publication, published) = flume::bounded(1);
    fixture.publication_gate = Some(publication);
    let clock = fixture.clock();
    let admission = flume::bounded(1);
    let (pipeline, peer) = start_empty_drain_pair(&fixture, Some(&admission));
    let candidate = fixture.temp.path().join("candidate.log");
    std::fs::write(&candidate, utf16_bytes("c\n")).unwrap();
    let prepare = admission
        .1
        .recv_timeout(LIMIT)
        .expect("candidate preparation");
    fixture.append(&utf16_bytes(&format!("{}\n", "a".repeat(4096))));
    append_file(&peer, &utf16_bytes("b\n"));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let admissions = continue_admissions(admission);
    prepare.send(()).unwrap();
    let publish = published
        .recv_timeout(LIMIT)
        .expect("Ready admission at publication");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Queued);
    publish.send(()).unwrap();
    pipeline
        .publication_drain
        .recv_timeout(LIMIT)
        .expect("Drain processed in publication");
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    for path in [&fixture.path, &peer, &candidate] {
        append_file(path, &utf16_bytes("after-drain\n"));
    }
    let rows = collect_drained_rows(pipeline, Vec::new());
    admissions.join().unwrap();
    assert_buffered_pair(&fixture, &peer, rows, None);
}

/// Scenario: a later candidate's partial registration write is pending while an admitted reader still owns a complete buffered record.
/// Guarantees: Drain settles registration at zero, then drains existing readers instead of returning early; no post-drain append is read.
#[test]
fn drain_multi_file_registration_repair_preserves_buffered_peer() {
    let mut fixture = buffered_drain_fixture(2);
    fixture.retain_unrelated(130);
    let candidate = fixture.temp.path().join("candidate.log");
    let (fault, pending) = flume::bounded(1);
    fixture.registration_fault = Some(RegistrationFault::AtPath(candidate.clone(), fault));
    fixture.config["retry"]["max_backoff"] = "1h".into();
    let clock = fixture.clock();
    let admission = flume::bounded(1);
    let (pipeline, peer) = start_empty_drain_pair(&fixture, Some(&admission));
    std::fs::write(&candidate, utf16_bytes("c\n")).unwrap();
    let prepare = admission
        .1
        .recv_timeout(LIMIT)
        .expect("candidate preparation");
    fixture.append(&utf16_bytes(&format!("{}\n", "a".repeat(4096))));
    append_file(&peer, &utf16_bytes("b\n"));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let admissions = continue_admissions(admission);
    prepare.send(()).unwrap();
    let short = pipeline.next("b");
    short.reply.send(true).unwrap();
    pending
        .recv_timeout(LIMIT)
        .expect("later registration write pending");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Queued);
    for path in [&fixture.path, &peer, &candidate] {
        append_file(path, &utf16_bytes("after-drain\n"));
    }
    let rows = collect_drained_rows(pipeline, short.rows);
    admissions.join().unwrap();
    assert_buffered_pair(&fixture, &peer, rows, Some(&candidate));
}

/// Scenario: drain interrupts a pending quarantine write while an admitted reader owns a complete buffered UTF-16 record.
/// Guarantees: quarantine settles without a reader, healthy buffered records drain, and post-drain source bytes remain unacknowledged.
#[test]
fn admission_containment_pending_quarantine_drain() {
    use otel_arrow_dfe_filelog_checkpoint::LifecycleState;
    let mut fixture = buffered_drain_fixture(2);
    fixture.config["identity"]["on_recovery_mismatch"] = "fail".into();
    let candidate = fixture.temp.path().join("candidate.log");
    fixture.retain_records(130, Some(&candidate));
    let (fault, pending) = flume::bounded(1);
    fixture.registration_fault = Some(RegistrationFault::AtPath(candidate.clone(), fault));
    fixture.config["retry"]["max_backoff"] = "1h".into();
    let clock = fixture.clock();
    let admission = flume::bounded(1);
    let (pipeline, peer) = start_empty_drain_pair(&fixture, Some(&admission));
    std::fs::write(&candidate, utf16_bytes("c\n")).unwrap();
    let prepare = admission
        .1
        .recv_timeout(LIMIT)
        .expect("quarantine preparation");
    fixture.append(&utf16_bytes(&format!("{}\n", "a".repeat(4096))));
    append_file(&peer, &utf16_bytes("b\n"));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let rows = std::thread::scope(|scope| {
        let _releases = scope.spawn(move || {
            drop(admission.0);
            loop {
                match admission.1.recv_timeout(LIMIT) {
                    Ok(step) => step.send(()).expect("continue bounded admission"),
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                    Err(flume::RecvTimeoutError::Timeout) => panic!("admission gate deadline"),
                }
            }
        });
        prepare.send(()).unwrap();
        let short = pipeline.next("b");
        short.reply.send(true).unwrap();
        pending
            .recv_timeout(LIMIT)
            .expect("quarantine write pending");
        pipeline.shutdown();
        pipeline.expect_drain_event(DrainEvent::Queued);
        for path in [&fixture.path, &peer, &candidate] {
            append_file(path, &utf16_bytes("after-drain\n"));
        }
        collect_drained_rows(pipeline, short.rows)
    });
    assert_buffered_pair(&fixture, &peer, rows, Some(&candidate));
    let store = fixture.open_store();
    let matching: Vec<_> = store
        .state()
        .unwrap()
        .records()
        .filter(|record| {
            record.advisory_path.stored_path_bytes() == candidate.as_os_str().as_encoded_bytes()
        })
        .collect();
    assert_eq!(
        matching.len(),
        2,
        "historical predecessor and quarantined candidate"
    );
    assert_eq!(
        matching
            .iter()
            .filter(|record| record.lifecycle_state == LifecycleState::Quarantined)
            .count(),
        1
    );
    assert!(matching.iter().all(|record| record.committed_offset == 0));
}

/// Scenario: enforced hard memory pressure is active when drain starts with already-read complete records.
/// Guarantees: bounded owned data still drains under closed source frontiers; pressure cannot be mistaken for successful completion.
#[test]
fn drain_multi_file_pressure_preserves_buffered_peer() {
    let mut fixture = buffered_drain_fixture(1);
    let clock = fixture.clock();
    let (mut pipeline, peer) = start_empty_drain_pair(&fixture, None);
    fixture.append(&utf16_bytes(&format!("{}\n", "a".repeat(4096))));
    append_file(&peer, &utf16_bytes("b\n"));
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let short = pipeline.next("b");
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    fixture.append(&utf16_bytes("after-drain\n"));
    append_file(&peer, &utf16_bytes("after-drain\n"));
    short.reply.send(true).unwrap();
    let rows = collect_drained_rows(pipeline, short.rows);
    assert_buffered_pair(&fixture, &peer, rows, None);
}

/// Scenario: the destination holds its reply through the local drain deadline.
/// Guarantees: shutdown reports a delivery timeout and recovery finds no progress for the held batch.
#[test]
fn drain_deadline_leaves_held_batch_uncommitted() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.config["drain_timeout"] = "100ms".into();
    let pipeline = Pipeline::start(&fixture, None);
    let held = pipeline.next("hello");
    pipeline.shutdown();
    let error = pipeline
        .join_result()
        .expect_err("unresolved delivery must time out");
    assert!(
        error.contains("filelog delivery drain timed out"),
        "{error}"
    );
    assert!(held.reply.is_closed());
    assert_eq!(fixture.saved_offset(), 0);
}

/// Scenario: the destination Nacks an accepted batch after the worker stops intake for drain.
/// Guarantees: the worker interrupts retry backoff, reports a drain timeout, and preserves offset zero for replay.
#[test]
fn nack_during_drain_times_out_without_committing() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.config["drain_timeout"] = "100ms".into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff": "10ms"});
    let pipeline = Pipeline::start(&fixture, None);
    let held = pipeline.next("hello");

    // A blocking task keeps Tokio's paused clock from auto-advancing while
    // the real worker and engine exchange the drain command and Nack.
    let runtime = pipeline.runtime.clone();
    let driver = runtime.spawn_blocking(move || {
        tokio::time::pause();
        pipeline.shutdown();
        pipeline.expect_drain_event(DrainEvent::IntakeStopped);
        held.reply.send(false).expect("send Nack through exporter");
        let (retry_at, _) = pipeline.retry_observation(None);

        // Delivery uses a native monotonic clock. Wait for its actual deadline,
        // then wake the parked worker for another turn before drain can expire.
        assert!(retry_at < Instant::now() + LIMIT);
        assert!(matches!(
            pipeline.received.recv_deadline(retry_at),
            Err(flume::RecvTimeoutError::Timeout)
        ));
        assert_eq!(pipeline.snapshot(), (0, 1));
        // Wake the worker again without consuming the previous probe value.
        assert_eq!(pipeline.snapshot(), (0, 1));
        let (pending, checked_at) = pipeline.retry_observation(Some(retry_at));
        assert_eq!(pending, retry_at);
        assert!(checked_at >= retry_at);
        tokio::time::resume();
        pipeline
    });

    let pipeline = futures::executor::block_on(driver).expect("drain driver");
    let received = pipeline.received.clone();
    let error = pipeline
        .join_result()
        .expect_err("Nacked batch requires replay");
    assert!(
        error.contains("filelog delivery drain timed out"),
        "{error}"
    );
    assert!(
        received.is_empty(),
        "destination received another attempt during drain"
    );
    assert_eq!(fixture.saved_offset(), 0);
}

/// Scenario: a Filelog receiver publishes directly to a topic with propagation disabled or automatic.
/// Guarantees: Filelog accepts only tracked single-group delivery; both broadcast subscribers and mixed routes are rejected before startup.
#[cfg(feature = "topic")]
#[test]
fn direct_topic_route_requires_ack_propagation() {
    use otel_arrow_dfe_config::topic::TopicAckPropagationMode::{Auto, Disabled};
    use otel_arrow_dfe_engine::topic::{
        PipelineTopicBinding, SubscriptionGroupName, SubscriptionMode, TopicBroker, TopicName,
        TopicOptions, TopicSet,
    };
    use otel_arrow_dfe_otap::OTAP_PIPELINE_FACTORY;

    let fixture = Fixture::new(b"hello\n");
    let balanced = TopicOptions::BalancedOnly { capacity: 1 };
    let broadcast = TopicOptions::BroadcastOnly {
        capacity: 2,
        on_lag: Default::default(),
        ack_mode: Default::default(),
    };
    let broadcast_all = TopicOptions::BroadcastOnly {
        capacity: 2,
        on_lag: Default::default(),
        ack_mode: otel_arrow_dfe_engine::topic::TopicBroadcastAckMode::All,
    };
    let mixed = TopicOptions::default();
    for (filelog, mode, options) in [
        (true, Disabled, balanced),
        (true, Auto, balanced),
        (false, Disabled, balanced),
        (true, Auto, broadcast),
        (true, Auto, broadcast_all),
        (true, Auto, mixed),
    ] {
        let broker = TopicBroker::<OtapPdata>::new();
        let topics = TopicSet::new("test");
        for name in ["incoming", "outgoing"] {
            let topic = TopicName::parse(name).unwrap();
            let handle = broker
                .create_in_memory_topic(
                    topic.clone(),
                    if name == "outgoing" {
                        options
                    } else {
                        balanced
                    },
                )
                .unwrap();
            let binding = PipelineTopicBinding::new(handle).with_default_ack_propagation_mode(mode);
            let _ = topics.insert(topic, binding);
        }

        let outgoing = topics.get_required("outgoing").unwrap();
        let balanced_only = matches!(options, TopicOptions::BalancedOnly { .. });
        let _subscribers = if balanced_only {
            vec![
                outgoing
                    .subscribe(
                        SubscriptionMode::Balanced {
                            group: SubscriptionGroupName::parse("destination").unwrap(),
                        },
                        Default::default(),
                    )
                    .unwrap(),
            ]
        } else {
            (0..2)
                .map(|_| {
                    outgoing
                        .subscribe(SubscriptionMode::Broadcast, Default::default())
                        .unwrap()
                })
                .collect()
        };
        let controller = ControllerContext::new(InternalTelemetrySystem::default().registry())
            .with_state_directory(fixture.root.clone());
        let mut ctx = controller.pipeline_context_with("group".into(), "main".into(), 0, 1, 0);
        ctx.set_topic_set(topics);
        let (source_type, source_config) = if filelog {
            ("urn:otel:receiver:filelog", fixture.config.clone())
        } else {
            (
                "urn:otel:receiver:topic",
                serde_json::json!({"topic":"incoming","subscription":{"mode":"balanced","group":"readers"}}),
            )
        };
        let config = PipelineConfigBuilder::new()
            .add_receiver("source", source_type, Some(source_config))
            .add_exporter(
                "sink",
                "urn:otel:exporter:topic",
                Some(serde_json::json!({"topic":"outgoing"})),
            )
            .one_of("source", ["sink"])
            .build(PipelineType::Otap, "group", "main")
            .unwrap();
        install_test_context_bindings(&mut ctx, &OTAP_PIPELINE_FACTORY, config.clone()).unwrap();
        let result = OTAP_PIPELINE_FACTORY.build(
            ctx,
            config,
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
            None,
            None,
        );
        if filelog && mode == Disabled {
            let Err(error) = result else {
                panic!("untracked Filelog route accepted")
            };
            let message = error.to_string();
            assert!(
                message.contains("policies.ack_propagation.mode")
                    && message.contains("outgoing")
                    && message.contains("sink"),
                "{message}"
            );
        } else if !balanced_only {
            let Err(error) = result else {
                panic!("broadcast-capable Filelog route accepted")
            };
            assert!(error.to_string().contains("balanced-only"), "{error}");
        } else {
            result.map(drop).expect("valid topic route");
        }
    }
}

/// Scenario: a checkpoint namespace has more active identities than one association step can inspect.
/// Guarantees: drain queued after the first incomplete step returns before the next step or candidate registration.
#[test]
fn drain_between_association_steps_prevents_admission() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    let fixture = Fixture::new(b"hello\n");
    let profile = Config::from_json(fixture.config.clone())
        .unwrap()
        .compile("group", "main", "logs", fixture.temp.path())
        .unwrap()
        .inputs()
        .profile()
        .digest()
        .unwrap();
    let count = 130;
    let operations = (1..=count)
        .map(|i| {
            cp::Operation::RegisterFile(cp::RegisterFile {
                file_id: cp::FileId::from_bytes((i as u128).to_be_bytes()),
                file_epoch: 1,
                committed_offset: 0,
                committed_frontier_guard: cp::CommittedFrontierGuard::empty(),
                fingerprint: vec![b'x'; 16],
                ignored_header_bytes: 0,
                locator: cp::Locator::PosixDevIno {
                    dev: 0,
                    ino: i as u64,
                },
                framing_profile_version: cp::FRAMING_PROFILE_VERSION,
                framing_profile_digest: profile,
                framing_resume: cp::FramingResume::Clean,
                last_seen_time_unix_nano: 1,
                advisory_path: cp::AdvisoryPath::from_unix_bytes(
                    format!("/retained/{i}").as_bytes(),
                )
                .unwrap(),
            })
        })
        .collect();
    let _ = fixture
        .open_store()
        .append(operations, cp::store::Durability::Sync)
        .unwrap();
    let (gate, steps) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    steps
        .recv_timeout(LIMIT)
        .expect("first candidate")
        .send(())
        .unwrap();
    let resume = steps
        .recv_timeout(LIMIT)
        .expect("first incomplete association step");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Queued);
    resume.send(()).unwrap();
    pipeline.join();
    use std::os::unix::fs::MetadataExt;
    let metadata = fixture.path.metadata().unwrap();
    let locator = cp::Locator::PosixDevIno {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), count);
    assert!(state.get_by_locator(&locator).is_none());
}

#[cfg(feature = "topic")]
fn tracked_topic(
    timeout: Duration,
) -> (
    otel_arrow_dfe_engine::topic::TopicSet<OtapPdata>,
    otel_arrow_dfe_engine::topic::TopicHandle<OtapPdata>,
) {
    use otel_arrow_dfe_engine::topic::{
        PipelineTopicBinding, TopicAckPropagationMode, TopicBroker, TopicName, TopicOptions,
        TopicPublishOutcomeConfig, TopicSet,
    };
    let name = TopicName::parse("outgoing").expect("topic name");
    let topic = TopicBroker::new()
        .create_in_memory_topic(name.clone(), TopicOptions::BalancedOnly { capacity: 1 })
        .expect("balanced topic")
        .with_default_publish_outcome_config(TopicPublishOutcomeConfig {
            timeout,
            ..Default::default()
        });
    let topics = TopicSet::new("test");
    let _ = topics.insert(
        name,
        PipelineTopicBinding::new(topic.clone())
            .with_default_ack_propagation_mode(TopicAckPropagationMode::Auto),
    );
    (topics, topic)
}

/// Scenario: a balanced topic subscriber holds a tracked Filelog publication and then acknowledges it.
/// Guarantees: the topic Ack reaches the real receiver and only that reply authorizes the saved offset of six.
#[cfg(feature = "topic")]
#[test]
fn balanced_subscriber_ack_advances_filelog_checkpoint() {
    use otel_arrow_dfe_engine::topic::{RecvItem, SubscriptionGroupName, SubscriptionMode};
    let fixture = Fixture::new(b"hello\n");
    let (topics, topic) = tracked_topic(LIMIT);
    let mut subscriber = topic
        .subscribe(
            SubscriptionMode::Balanced {
                group: SubscriptionGroupName::parse("reader").unwrap(),
            },
            Default::default(),
        )
        .unwrap();
    let pipeline = Pipeline::start_with_topic(&fixture, None, Some(topics));
    let item = futures::executor::block_on(async {
        tokio::select! { item=subscriber.recv()=>item.unwrap(), _=futures_timer::Delay::new(LIMIT)=>panic!("topic delivery deadline") }
    });
    let RecvItem::Message(envelope) = item else {
        panic!("expected topic message")
    };
    assert!(envelope.tracked);
    assert_eq!(pipeline.snapshot(), (0, 1));
    subscriber.ack(envelope.id).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);
}

/// Scenario: a tracked balanced topic accepts a Filelog publication before any subscriber joins.
/// Guarantees: the receipt expires and returns a Nack; the single allowed attempt leaves durable progress at zero.
#[cfg(feature = "topic")]
#[test]
fn balanced_topic_without_subscriber_leaves_offset_zero() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.config["retry"] = serde_json::json!({"max_attempts":1});
    fixture.config["on_retry_exhaustion"] = "fail".into();
    let (topics, _topic) = tracked_topic(Duration::from_millis(100));
    let pipeline = Pipeline::start_with_topic(&fixture, None, Some(topics));
    let error = pipeline
        .join_result()
        .expect_err("subscriberless topic must not acknowledge");
    assert!(
        error.contains("filelog delivery retry budget exhausted"),
        "{error}"
    );
    assert_eq!(fixture.saved_offset(), 0);
}

/// Scenario: the configured literal include root is a directory symlink and its leaf is a regular file.
/// Guarantees: the verified file is delivered through the engine, its Ack persists byte six, and checkpoint metadata keeps the configured alias.
#[test]
fn root_alias_delivers_regular_leaf_and_preserves_lexical_path() {
    use std::os::unix::{ffi::OsStrExt, fs::symlink};
    let mut fixture = Fixture::new(b"hello\n");
    let logs = fixture.temp.path().join("logs");
    let physical = logs.join("real");
    std::fs::create_dir_all(&physical).unwrap();
    std::fs::rename(&fixture.path, physical.join("app.log")).unwrap();
    let alias = logs.join("current");
    symlink("real", &alias).unwrap();
    fixture.path = alias.join("app.log");
    fixture.config["include"] = serde_json::json!([fixture.path]);
    let pipeline = Pipeline::start(&fixture, None);
    let batch = pipeline.next("hello");
    assert_eq!(pipeline.snapshot(), (0, 1));
    batch.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let mut records = store.state().unwrap().records();
    let record = records.next().expect("checkpointed file");
    assert_eq!(record.committed_offset, 6);
    assert_eq!(
        record.advisory_path,
        otel_arrow_dfe_filelog_checkpoint::AdvisoryPath::from_unix_bytes(
            fixture.path.as_os_str().as_bytes()
        )
        .unwrap()
    );
    assert!(records.next().is_none());
}

/// Scenario: after discovery offers an eligible file, only the exclusion-root alias changes to cover it.
/// Guarantees: admission returns the offer for rescan before shutdown, without publishing a batch or registering the file.
#[test]
fn exclusion_alias_retargeted_before_admission_prevents_registration() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.configure_exclusion_alias();
    let (gate, offered) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    let resume = offered
        .recv_timeout(LIMIT)
        .expect("eligible discovery offer");
    fixture.retarget_exclusion(".");
    resume.send(()).unwrap();
    pipeline
        .rescan
        .recv_timeout(LIMIT)
        .expect("offer returned to discovery");
    let downstream = pipeline.received.clone();
    pipeline.shutdown();
    pipeline.join();
    assert!(downstream.is_empty());
    assert_eq!(fixture.open_store().state().unwrap().records().len(), 0);
}

/// Scenario: an admitted reader's stable path becomes excluded after its first batch was acknowledged.
/// Guarantees: the scheduler's opener denies a new read handle and the previously acknowledged offset survives shutdown.
#[test]
fn exclusion_alias_retargeted_after_ack_denies_reopen() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.configure_exclusion_alias();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("hello").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let reopen = || {
        let (tx, rx) = flume::bounded(1);
        pipeline.send_worker_command(super::runtime_worker::Command::CheckReopen(tx));
        rx.recv_timeout(LIMIT).expect("checked reopen")
    };
    fixture.retarget_exclusion("missing-directory");
    assert!(matches!(
        reopen(),
        Err(super::source::FileAccessError::PolicyUnavailable(_))
    ));
    fixture.retarget_exclusion(".");
    assert!(matches!(
        reopen(),
        Err(super::source::FileAccessError::Excluded)
    ));
    assert_eq!(pipeline.snapshot(), (6, 1));
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 6);
}

/// Scenario: a partial WAL write interrupts the first file registration before any reader exists.
/// Guarantees: the pending registration resolves once, one reader emits the line, and only registration and its Ack reach the durable WAL.
#[test]
fn partial_first_registration_resolves_before_reading() {
    let mut fixture = Fixture::new(b"hello\n");
    let (tx, pending) = flume::bounded(1);
    fixture.registration_fault = Some(RegistrationFault::Partial(tx));
    fixture.config["retry"] = serde_json::json!({"initial_backoff":"10ms","max_backoff":"10ms"});
    let pipeline = Pipeline::start(&fixture, None);
    pending
        .recv_timeout(LIMIT)
        .expect("registration retained for resolution");
    let batch = pipeline.next("hello");
    assert_eq!(pipeline.snapshot(), (0, 1));
    batch.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let received = pipeline.received.clone();
    pipeline.shutdown();
    pipeline.join();
    assert!(received.is_empty());
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(store.synced_sequence(), 2);
    assert_eq!(state.records().len(), 1);
    assert_eq!(state.records().next().unwrap().committed_offset, 6);
}

/// Scenario: an acknowledged batch awaits its sync deadline while a later batch is Nacked during drain.
/// Guarantees: the worker's timer syncs only the earlier offset while drain is still live and no retry of the second batch is published.
#[test]
fn drain_syncs_earlier_ack_while_retry_is_suppressed() {
    let start = Instant::now();
    let (time, now) = tokio::sync::watch::channel(start);
    let (synced, barriers) = flume::bounded(1);
    let mut fixture = Fixture::new(b"A\nB\n");
    fixture.sync_clock = Some(SyncClock { now, synced });
    fixture.config["checkpoint"]["sync_interval"] = "1s".into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff":"10ms"});
    fixture.config["drain_timeout"] = "100ms".into();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("A").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 2);
    let second = pipeline.next("B");
    let runtime = pipeline.runtime.clone();
    let driver = runtime.spawn_blocking(move || {
        tokio::time::pause();
        pipeline.shutdown();
        pipeline.expect_drain_event(DrainEvent::IntakeStopped);
        second.reply.send(false).unwrap();
        let (retry_at, _) = pipeline.retry_observation(None);
        assert_eq!(retry_at, start + Duration::from_millis(10));
        assert!(barriers.is_empty());
        // Only advance the worker timer. No control message or extra source work wakes the worker.
        time.send(start + Duration::from_secs(1)).unwrap();
        assert_eq!(
            barriers
                .recv_timeout(LIMIT)
                .expect("live durability barrier for A"),
            2
        );
        assert_eq!(pipeline.snapshot(), (2, 2));
        assert!(pipeline.received.is_empty());
        tokio::time::resume();
        (pipeline, time)
    });
    let (pipeline, _time) = futures::executor::block_on(driver).unwrap();
    assert!(
        pipeline
            .join_result()
            .unwrap_err()
            .contains("filelog delivery drain timed out")
    );
    assert_eq!(fixture.saved_offset(), 2);
}

/// Scenario: an exclusion alias changes after admission and the resident handle is subsequently evicted.
/// Guarantees: resident reads remain valid, but a scheduler-driven excluded reopen stops the receiver at its last acknowledged offset.
#[test]
fn scheduler_excluded_reopen_stops_at_acknowledged_offset() {
    let mut fixture = Fixture::new(b"first\n");
    fixture.configure_exclusion_alias();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("first").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    fixture.retarget_exclusion(".");
    fixture.append(b"next\n");
    pipeline.next("next").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 11);
    pipeline.send_worker_command(super::runtime_worker::Command::Evict);
    let error = pipeline
        .join_result()
        .expect_err("excluded scheduler reopen stops receiver");
    assert!(error.contains("Transition(Ineligible)"), "{error}");
    assert_eq!(fixture.saved_offset(), 11);
}

/// Scenario: drain is requested during a long retry backoff for a partial first registration.
/// Guarantees: the pending write settles once, no reader publishes, and shutdown completes with a durable registration at offset zero.
#[test]
fn drain_settles_pending_registration_without_publishing() {
    let mut fixture = Fixture::new(b"hello\n");
    check_pending_drain(&mut fixture, 1);
}

/// Scenario: A partial group write is interrupted by drain during retry backoff.
/// Guarantees: Recovery settles exactly one complete transaction with both zero anchors and no reader publication.
#[test]
fn grouped_registration_drain_resolves_original_write() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.multifile();
    std::fs::write(fixture.temp.path().join("peer.log"), b"world\n").unwrap();
    check_pending_drain(&mut fixture, 2);
}

fn check_pending_drain(fixture: &mut Fixture, files: usize) {
    let (tx, pending) = flume::bounded(1);
    fixture.registration_fault = Some(RegistrationFault::Partial(tx));
    fixture.config["retry"]["max_backoff"] = "1h".into();
    let pipeline = Pipeline::start(fixture, None);
    pending.recv_timeout(LIMIT).expect("registration pending");
    let received = pipeline.received.clone();
    pipeline.shutdown();
    pipeline.join();
    assert!(received.is_empty());
    let store = fixture.open_store();
    assert_eq!(store.synced_sequence(), 1);
    let state = store.state().expect("recovered registration group");
    assert_eq!(state.records().len(), files);
    assert!(state.records().all(|r| r.committed_offset == 0));
}

/// Scenario: the required file sync fails during the first grouped registration.
/// Guarantees: the receiver reports the original sync error and cannot publish either member through a pending-write retry.
#[test]
fn registration_sync_failure_remains_terminal() {
    let mut fixture = Fixture::new(b"hello\n");
    fixture.multifile();
    std::fs::write(fixture.temp.path().join("peer.log"), b"world\n").unwrap();
    fixture.registration_fault = Some(RegistrationFault::Sync);
    let (gate, offers) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    let received = pipeline.received.clone();
    for _ in 0..2 {
        offers
            .recv_timeout(LIMIT)
            .expect("ready before injecting registration fault")
            .send(())
            .unwrap();
    }
    let error = pipeline
        .join_result()
        .expect_err("registration sync is terminal");
    assert!(error.contains("append file sync"), "{error}");
    assert!(received.is_empty());
}

/// Scenario: Out-of-band cancellation interrupts a partial grouped append before its retry deadline.
/// Guarantees: No reader is published, restart discards the incomplete frame, and both files can be registered and read exactly once.
#[test]
fn grouped_registration_cancel_pending_then_restart() {
    let mut fixture = Fixture::new(b"one\n");
    fixture.multifile();
    std::fs::write(fixture.temp.path().join("peer.log"), b"two\n").unwrap();
    fixture.registration_fault = Some(RegistrationFault::CancelPending);
    fixture.config["retry"]["max_backoff"] = "1h".into();
    let (gate, steps) = flume::bounded(1);
    let pipeline = Pipeline::start(&fixture, Some(gate));
    let received = pipeline.received.clone();
    for _ in 0..2 {
        steps.recv_timeout(LIMIT).unwrap().send(()).unwrap();
    }
    let error = pipeline
        .join_result()
        .expect_err("cancelled pending registration");
    assert!(error.contains("filelog worker stopped"), "{error}");
    assert!(received.is_empty());
    assert!(fixture.saved_offsets().is_empty());
    fixture.registration_fault = None;
    let restart = Pipeline::start(&fixture, None);
    let mut rows = Vec::new();
    for _ in 0..2 {
        let batch = restart.received.recv_timeout(LIMIT).unwrap();
        rows.push(batch.body);
        batch.reply.send(true).unwrap();
        assert_eq!(restart.applied.recv_timeout(LIMIT).unwrap(), 4);
    }
    restart.shutdown();
    restart.join();
    rows.sort();
    assert_eq!(rows, ["one", "two"]);
    assert_eq!(fixture.open_store().synced_sequence(), 3);
}

/// Scenario: the worker command queue has no free slot when publication completes and drain arrives.
/// Guarantees: the reactor arms and expires the drain deadline while Sent remains blocked, leaving the batch replayable.
#[test]
fn full_worker_queue_cannot_hide_drain_deadline() {
    let mut fixture = Fixture::new(b"seed\n");
    fixture.config["drain_timeout"] = "100ms".into();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("seed").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 5);
    let slot = pipeline
        .commands
        .clone()
        .try_reserve_owned()
        .expect("reserve sole worker slot");
    fixture.append(b"held\n");
    let held = pipeline.next("held");
    pipeline.expect_drain_event(DrainEvent::PublicationBlocked);
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Armed);
    let err = pipeline
        .join_result()
        .expect_err("blocked publication must time out");
    assert!(err.contains("filelog delivery drain timed out"), "{err}");
    assert!(held.reply.is_closed());
    drop(slot);
    assert_eq!(fixture.saved_offset(), 5);
}

/// Scenario: Filelog starts under hard pressure, resumes, then receives hard pressure while an Ack is outstanding.
/// Guarantees: intake pauses, the Ack checkpoints while paused, soft pressure resumes intake, and drain remains live.
#[test]
fn hard_pressure_pauses_reads_and_preserves_delivery() {
    let mut fixture = Fixture::new(b"first\n");
    fixture.initial_pressure = MemoryPressureLevel::Hard;
    let mut pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_pause(true);
    assert!(pipeline.received.is_empty());
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    let first = pipeline.next("first");
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    fixture.append(b"second\n");
    first.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    assert_eq!(pipeline.snapshot(), (6, 1));
    pipeline.set_pressure(MemoryPressureLevel::Soft);
    pipeline.next("second").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 13);
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 13);
}

/// Scenario: Two outstanding batches leave room in a four-slot window while two new files arrive.
/// Guarantees: Both plans prepare before the head Ack, but a tail Ack releases only its payload and cannot publish the group.
#[test]
fn grouped_registration_overlaps_partial_delivery_window() {
    check_registration_window(false, false);
}

/// Scenario: Four held batches fill the window before a directory of new files appears.
/// Guarantees: Discovery parks until capacity opens, then prepares the group and waits for the remaining ordered progress.
#[test]
fn grouped_registration_resumes_after_full_delivery_window() {
    check_registration_window(true, false);
}

/// Scenario: Applying the held Ack prefix compacts the checkpoint after two plans prepare but before registration.
/// Guarantees: The stale group is discarded and freshly admitted once; each recovered ID and offset matches its reader.
#[test]
fn grouped_registration_reprepares_after_window_compaction() {
    check_registration_window(false, true);
}

fn check_registration_window(full: bool, compact: bool) {
    let mut fixture = Fixture::new(if full { b"a\nb\nc\nd\n" } else { b"a\nb\n" });
    fixture.multifile();
    let incoming = fixture.temp.path().join("incoming");
    let staged = fixture.temp.path().join("staged");
    std::fs::create_dir(&staged).expect("staging directory");
    for body in ["left", "right"] {
        std::fs::write(staged.join(format!("{body}.log")), format!("{body}\n")).expect("new file");
    }
    fixture.config["include"] =
        serde_json::json!([fixture.temp.path().join("*.log"), incoming.join("*.log")]);
    fixture.config["batch"]["max_in_flight"] = 4.into();
    let (stale, invalidations) = flume::bounded(4);
    fixture.stale_plans = Some(stale);
    if compact {
        fixture.config["checkpoint"]["compact_after_transactions"] = 1.into();
    }
    let mut pipeline = Pipeline::start(&fixture, None);
    let mut head = pipeline.next("a");
    let mut tail = pipeline.next("b");
    let mut base_offset = 0;
    if full {
        let third = pipeline.next("c");
        let fourth = pipeline.next("d");
        let deadline = Instant::now() + LIMIT;
        while pipeline
            .discovery
            .recv_deadline(deadline)
            .expect("discovery boundary")
            != DiscoveryEvent::DeliveryPaused
        {}
        std::fs::rename(&staged, &incoming).expect("publish both files while full");
        assert_eq!(pipeline.retained_item_counts(), [1, 1, 1, 1]);
        assert_eq!(pipeline.files_snapshot().0.len(), 1);
        for (batch, offset) in [(head, 2), (tail, 4)] {
            batch.reply.send(true).expect("open window capacity");
            pipeline.expect_completed(&batch.route, true);
            assert_eq!(
                pipeline.applied.recv_timeout(LIMIT).expect("progress"),
                offset
            );
        }
        head = third;
        tail = fourth;
        base_offset = 4;
    } else {
        std::fs::rename(&staged, &incoming).expect("publish both files with spare capacity");
    }
    futures::executor::block_on(async {
        tokio::select! {
            plans = pipeline.registration_waiting.wait_for(|plans| *plans == 2) =>
                assert_eq!(*plans.expect("registration waiting on delivery"), 2),
            _ = futures_timer::Delay::new(LIMIT) => panic!("registration wait deadline"),
        }
    });
    assert_eq!(pipeline.retained_item_counts(), [1, 1]);
    tail.reply.send(true).expect("out-of-order tail Ack");
    pipeline.expect_completed(&tail.route, true);
    assert_eq!(pipeline.retained_item_counts(), [1, 0]);
    let (initial, _) = pipeline.registered_files();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].0, fixture.path);
    assert_eq!(initial[0].2, base_offset);
    assert!(pipeline.applied.is_empty());
    head.reply.send(true).expect("release head");
    pipeline.expect_completed(&head.route, true);
    for offset in [base_offset + 2, base_offset + 4] {
        assert_eq!(
            pipeline
                .applied
                .recv_timeout(LIMIT)
                .expect("ordered progress"),
            offset
        );
    }
    if compact {
        assert_eq!(
            invalidations.recv_timeout(LIMIT).expect("stale group"),
            AdmissionStage::Commit
        );
    }
    let mut peers = [
        pipeline.received.recv_timeout(LIMIT).expect("first peer"),
        pipeline.received.recv_timeout(LIMIT).expect("second peer"),
    ];
    peers.sort_by(|a, b| a.body.cmp(&b.body));
    let (registered, _) = pipeline.registered_files();
    assert_eq!(registered.len(), 3);
    for (path, id, offset) in &registered {
        if path == &fixture.path {
            assert_eq!(*id, initial[0].1);
            assert_eq!(*offset, base_offset + 4);
        } else {
            assert_eq!(*offset, 0);
        }
    }
    for (batch, body) in peers.into_iter().zip(["left", "right"]) {
        assert_eq!(
            batch.rows,
            [(
                body.to_owned(),
                incoming
                    .join(format!("{body}.log"))
                    .to_str()
                    .expect("peer path")
                    .to_owned()
            )]
        );
        batch.reply.send(true).expect("peer Ack");
    }
    let mut offsets = [
        pipeline.applied.recv_timeout(LIMIT).expect("peer progress"),
        pipeline.applied.recv_timeout(LIMIT).expect("peer progress"),
    ];
    offsets.sort();
    assert_eq!(offsets, [5, 6]);
    pipeline.shutdown();
    pipeline.join();
    assert!(invalidations.is_empty());
    let store = fixture.open_store();
    let state = store.state().expect("recovered state");
    assert_eq!(state.records().len(), 3);
    // One initial registration, one group and one transaction per Ack.
    let transactions = if full { 8 } else { 6 };
    if compact {
        assert_eq!(state.generation(), transactions - 1);
        assert_eq!(store.synced_sequence(), 1);
    } else {
        assert_eq!(store.synced_sequence(), transactions);
    }
    for (path, id, _) in registered {
        let record = state.get(&id).expect("same durable identity");
        assert_eq!(
            record.advisory_path.stored_path_bytes(),
            path.as_os_str().as_encoded_bytes()
        );
        assert_eq!(
            record.committed_offset,
            std::fs::metadata(path).expect("source").len()
        );
    }
}

/// Scenario: Four records are available with `batch.max_in_flight: 3` and `batch.max_records: 1`.
/// Guarantees: Three batches are published concurrently before the first Ack, the fourth stays bounded until batch 1 commits, and all four commit cleanly.
#[test]
fn multi_in_flight_publishes_concurrent_batches_before_first_ack() {
    let mut fixture = Fixture::new(b"one\ntwo\nthree\nfour\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    let pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");
    let b3 = pipeline.next("three");
    assert_eq!(pipeline.snapshot(), (0, 3));
    // Window is full (3 in flight), so the fourth batch must wait for batch 1 to commit.
    assert!(pipeline.received.is_empty());

    b1.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    let b4 = pipeline.next("four");

    b2.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    b3.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 14);
    b4.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 19);

    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 19);
}

/// Scenario: Two concurrent batches are Acked out of order (batch 2 before batch 1).
/// Guarantees: The checkpoint stays at zero until batch 1 Acks, then commits both in order.
#[test]
fn multi_in_flight_out_of_order_ack_commits_strictly_in_order() {
    let mut fixture = Fixture::new(b"one\ntwo\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    let pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");

    // Ack batch 2 while batch 1 is still pending; checkpoint must not advance.
    b2.reply.send(true).unwrap();
    pipeline.expect_completed(&b2.route, true);
    assert_eq!(pipeline.snapshot(), (0, 2));
    assert!(pipeline.applied.is_empty());

    // Ack batch 1; contiguous Acked prefix commits batch 1 then batch 2.
    b1.reply.send(true).unwrap();
    pipeline.expect_completed(&b1.route, true);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);

    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 8);
}

/// Scenario: Batch 2 Acks while batch 1 is Nacked and subsequently retried and Acked.
/// Guarantees: Batch 1 retries without resending batch 2, checkpoint never skips past batch 1, and both commit once batch 1 succeeds.
#[test]
fn multi_in_flight_nack_head_retries_while_tail_acked() {
    let mut fixture = Fixture::new(b"one\ntwo\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff": "10ms"});
    let pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");

    b2.reply.send(true).unwrap();
    pipeline.expect_completed(&b2.route, true);
    b1.reply.send(false).unwrap();
    pipeline.expect_completed(&b1.route, false);
    let retry = pipeline.next("one");
    assert_eq!(retry.route, [b1.route[0], b1.route[1] + 1]);
    assert_eq!(pipeline.snapshot(), (0, 2));
    assert!(pipeline.applied.is_empty());

    retry.reply.send(true).unwrap();
    pipeline.expect_completed(&retry.route, true);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);

    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 8);
}

/// Scenario: Batch 0 commits, then batch 2 Acks out of order (releasing its payload) while batch 1 remains unresolved across shutdown and restart.
/// Guarantees: Recovery resumes from the last contiguous committed offset (batch 0) and replays both the unresolved head (batch 1) and the already-Acked tail (batch 2).
#[test]
fn multi_in_flight_restart_replays_acked_tail_behind_unresolved_head() {
    let mut fixture = Fixture::new(b"zero\none\ntwo\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    fixture.config["drain_timeout"] = "150ms".into();
    let pipeline = Pipeline::start(&fixture, None);
    let b0 = pipeline.next("zero");
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");

    // Commit batch 0 so the durable checkpoint advances to a non-zero offset (5).
    b0.reply.send(true).unwrap();
    pipeline.expect_completed(&b0.route, true);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 5);

    // Ack batch 2 out of order while batch 1 stays unresolved; batch 2's payload is released
    // immediately while the checkpoint remains at offset 5.
    b2.reply.send(true).unwrap();
    pipeline.expect_completed(&b2.route, true);
    assert_eq!(pipeline.snapshot(), (5, 3));
    assert_eq!(pipeline.retained_item_counts(), vec![1, 0]);
    assert!(pipeline.applied.is_empty());

    // Shut down without Acking batch 1 so drain times out with batch 1 unresolved.
    pipeline.shutdown();
    let err = pipeline
        .join_result()
        .expect_err("unresolved head must cause drain timeout");
    assert!(err.contains("filelog delivery drain timed out"), "{err}");
    assert!(b1.reply.is_closed());
    assert_eq!(fixture.saved_offset(), 5);

    // Restart must recover from offset 5 (skipping batch 0) and replay both batch 1 and the
    // already-Acked batch 2 whose payload had been released.
    let restarted = Pipeline::start(&fixture, None);
    let r1 = restarted.next("one");
    let r2 = restarted.next("two");
    r1.reply.send(true).unwrap();
    r2.reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 9);
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 13);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 13);
}

/// Scenario: Shutdown arrives while multiple batches are in flight and new bytes are appended during drain.
/// Guarantees: Drain stops further reads, commits all in-flight batches when Acked out of order, and restart emits only subsequent bytes.
#[test]
fn multi_in_flight_drain_commits_all_in_flight_batches() {
    let mut fixture = Fixture::new(b"one\ntwo\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    let pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");

    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::IntakeStopped);
    fixture.append(b"three\n");

    b2.reply.send(true).unwrap();
    pipeline.expect_completed(&b2.route, true);
    assert_eq!(pipeline.snapshot(), (0, 2));
    b1.reply.send(true).unwrap();
    pipeline.expect_completed(&b1.route, true);
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 8);

    let restarted = Pipeline::start(&fixture, None);
    restarted.next("three").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 14);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 14);
}

/// Scenario: Shutdown arrives while two batches are in flight; batch 1 Acks while batch 2 Nacks during drain.
/// Guarantees: Batch 1's Acked prefix persists durably, batch 2 is not retried during drain, drain times out cleanly, and restart replays batch 2.
#[test]
fn multi_in_flight_drain_mixed_ack_and_nack_commits_prefix_and_suppresses_retry() {
    let mut fixture = Fixture::new(b"one\ntwo\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    fixture.config["drain_timeout"] = "150ms".into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff": "10ms"});
    let pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");
    let b2 = pipeline.next("two");

    // A blocking task keeps Tokio's paused clock from auto-advancing while
    // the real worker and engine process drain, head Ack/checkpoint, and tail Nack.
    let runtime = pipeline.runtime.clone();
    let driver = runtime.spawn_blocking(move || {
        tokio::time::pause();
        pipeline.shutdown();
        pipeline.expect_drain_event(DrainEvent::IntakeStopped);

        b1.reply.send(true).unwrap();
        pipeline.expect_completed(&b1.route, true);
        assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);

        b2.reply.send(false).unwrap();
        pipeline.expect_completed(&b2.route, false);
        let (retry_at, _) = pipeline.retry_observation(None);

        // Delivery uses a native monotonic clock. Wait past b2's retry deadline,
        // then wake the parked worker for another turn before drain can expire.
        assert!(retry_at < Instant::now() + LIMIT);
        assert!(matches!(
            pipeline.received.recv_deadline(retry_at),
            Err(flume::RecvTimeoutError::Timeout)
        ));
        assert_eq!(pipeline.snapshot(), (4, 2));
        // Wake the worker again without consuming the previous probe value.
        assert_eq!(pipeline.snapshot(), (4, 2));
        let (pending, checked_at) = pipeline.retry_observation(Some(retry_at));
        assert_eq!(pending, retry_at);
        assert!(checked_at >= retry_at);
        tokio::time::resume();
        pipeline
    });

    let pipeline = futures::executor::block_on(driver).expect("drain driver");
    let received = pipeline.received.clone();
    let err = pipeline
        .join_result()
        .expect_err("nacked batch during drain must time out without resending");
    assert!(err.contains("filelog delivery drain timed out"), "{err}");
    assert!(received.is_empty());
    assert_eq!(fixture.saved_offset(), 4);

    let restarted = Pipeline::start(&fixture, None);
    restarted.next("two").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 8);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 8);
}

/// Scenario: Hard memory pressure activates while a multi-in-flight window is partially full and more records are appended.
/// Guarantees: Source reads stay paused even though window capacity remains, the in-flight batch still commits on Ack, and lifting pressure resumes concurrent pipelining.
#[test]
fn multi_in_flight_hard_pressure_pauses_reads_with_partial_window() {
    let mut fixture = Fixture::new(b"one\n");
    fixture.config["batch"]["max_in_flight"] = 3.into();
    let mut pipeline = Pipeline::start(&fixture, None);
    let b1 = pipeline.next("one");

    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    fixture.append(b"two\nthree\n");

    b1.reply.send(true).unwrap();
    pipeline.expect_completed(&b1.route, true);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    assert_eq!(pipeline.snapshot(), (4, 1));
    assert!(pipeline.received.is_empty());

    pipeline.set_pressure(MemoryPressureLevel::Soft);
    let b2 = pipeline.next("two");
    let b3 = pipeline.next("three");
    b2.reply.send(true).unwrap();
    b3.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 14);

    pipeline.shutdown();
    pipeline.join();
    assert_eq!(fixture.saved_offset(), 14);
}

/// Scenario: Two files emit concurrent pipelined batches (`max_in_flight: 3`, `max_records: 2`) that experience out-of-order Ack, head Nack/retry, and a later shutdown with an Acked tail behind an unresolved head.
/// Guarantees: Out-of-order Acks release tail payloads without advancing either file's checkpoint, head Nack retries only the head batch, contiguous Acks commit per-file offsets together, and restart recovers each file from its last contiguous checkpoint and replays both unresolved head and Acked tail batches.
#[test]
fn multi_file_multi_in_flight_out_of_order_ack_nack_and_restart_recovery() {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    fixture.config["batch"]["max_records"] = 2.into();
    fixture.config["batch"]["max_in_flight"] = 3.into();
    fixture.config["drain_timeout"] = "150ms".into();
    fixture.config["retry"] = serde_json::json!({"initial_backoff": "10ms"});
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"").unwrap();
    let app_path = fixture.path.to_str().unwrap().to_owned();
    let peer_path = peer.to_str().unwrap().to_owned();
    let clock = fixture.clock();
    let mut pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);

    // Pause intake before writing both files so both readers wake together and fill
    // two concurrent 2-record batches without a flush-period split.
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    fixture.append(b"a1\na2\n");
    append_file(&peer, b"b1\nb2\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);

    let b0 = pipeline.received.recv_timeout(LIMIT).unwrap();
    let b1 = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(b0.rows.len(), 2);
    assert_eq!(b1.rows.len(), 2);
    let mut phase1_rows = b0.rows.clone();
    phase1_rows.extend(b1.rows.iter().cloned());
    phase1_rows.sort();
    let mut expected_phase1 = vec![
        ("a1".to_owned(), app_path.clone()),
        ("a2".to_owned(), app_path.clone()),
        ("b1".to_owned(), peer_path.clone()),
        ("b2".to_owned(), peer_path.clone()),
    ];
    expected_phase1.sort();
    assert_eq!(phase1_rows, expected_phase1);
    let zero_offsets =
        std::collections::BTreeMap::from([(app_path.clone(), 0), (peer_path.clone(), 0)]);
    assert_eq!(pipeline.files_snapshot(), (zero_offsets.clone(), 4));

    // Ack the tail batch out of order: payload releases immediately, checkpoints stay at 0.
    b1.reply.send(true).unwrap();
    pipeline.expect_completed(&b1.route, true);
    assert_eq!(pipeline.files_snapshot(), (zero_offsets.clone(), 4));
    assert_eq!(pipeline.retained_item_counts(), vec![2, 0]);
    assert!(pipeline.applied.is_empty());

    // Nack the head batch: only b0 retries and neither file's checkpoint advances.
    b0.reply.send(false).unwrap();
    pipeline.expect_completed(&b0.route, false);
    let retry_at = pipeline.wait_for_retry();
    let _ = clock.send_replace(retry_at);
    let retry0 = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(retry0.rows, b0.rows);
    assert_eq!(retry0.route, [b0.route[0], b0.route[1] + 1]);
    assert_eq!(pipeline.files_snapshot(), (zero_offsets, 4));
    assert!(pipeline.applied.is_empty());

    // Acking the retried head commits both b0 and b1 in order and updates both per-file offsets.
    retry0.reply.send(true).unwrap();
    pipeline.expect_completed(&retry0.route, true);
    let phase1_offsets =
        std::collections::BTreeMap::from([(app_path.clone(), 6), (peer_path.clone(), 6)]);
    assert_eq!(pipeline.files_snapshot(), (phase1_offsets.clone(), 4));
    while pipeline.applied.try_recv().is_ok() {}

    // Stage a second pair of concurrent batches across both files.
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    fixture.append(b"a3\na4\n");
    append_file(&peer, b"b3\nb4\n");
    clock.send_modify(|now| *now += Duration::from_secs(1));
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);

    let b2 = pipeline.received.recv_timeout(LIMIT).unwrap();
    let b3 = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(b2.rows.len(), 2);
    assert_eq!(b3.rows.len(), 2);

    // Ack b3 out of order (releasing its payload) while leaving b2 unresolved across drain timeout.
    b3.reply.send(true).unwrap();
    pipeline.expect_completed(&b3.route, true);
    assert_eq!(pipeline.files_snapshot(), (phase1_offsets.clone(), 8));
    assert_eq!(pipeline.retained_item_counts(), vec![2, 0]);
    assert!(pipeline.applied.is_empty());

    pipeline.shutdown();
    let err = pipeline
        .join_result()
        .expect_err("unresolved head across multiple files must cause drain timeout");
    assert!(err.contains("filelog delivery drain timed out"), "{err}");
    assert!(b2.reply.is_closed());
    assert_eq!(fixture.saved_offsets(), phase1_offsets);

    // Restart with start_at=end: each file must recover from its saved offset (6)
    // and replay both the unresolved head (b2) and already-Acked tail (b3).
    fixture.sync_clock = None;
    fixture.config["start_at"] = "end".into();
    fixture.config["drain_timeout"] = "10s".into();
    let restarted = Pipeline::start(&fixture, None);
    let mut replayed = Vec::new();
    while replayed.len() < 4 {
        let batch = restarted.received.recv_timeout(LIMIT).unwrap();
        replayed.extend(batch.rows);
        batch.reply.send(true).unwrap();
        restarted.expect_completed(&batch.route, true);
    }
    replayed.sort();
    let mut expected_phase2 = b2.rows;
    expected_phase2.extend(b3.rows);
    expected_phase2.sort();
    assert_eq!(replayed, expected_phase2);
    let final_offsets = std::collections::BTreeMap::from([(app_path, 12), (peer_path, 12)]);
    assert_eq!(restarted.files_snapshot().0, final_offsets);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offsets(), final_offsets);
}

/// Scenario: a multiline record reaches EOF with nonzero force_flush_period driven by SyncClock.
/// Guarantees: the record stays buffered before the virtual deadline, flushes on expiry, and advances the checkpoint only after Ack.
#[test]
fn force_flush_period_flushes_multiline_after_idle_deadline() {
    let initial = b"START alpha\n  detail line\n";
    let start = Instant::now();
    let (time, now) = tokio::sync::watch::channel(start);
    let (synced, _barriers) = flume::bounded(16);
    let mut fixture = Fixture::new(initial);
    fixture.sync_clock = Some(SyncClock { now, synced });
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "200ms"});
    fixture.config["framing"] = serde_json::json!({
        "force_flush_period": "50ms",
        "multiline": {"line_start_pattern": "^START "},
    });
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.eof.recv_timeout(LIMIT).expect("observed EOF");
    assert_eq!(pipeline.snapshot(), (0, 0));
    time.send(start + Duration::from_millis(49)).unwrap();
    assert_eq!(pipeline.snapshot(), (0, 0));
    time.send(start + Duration::from_millis(50)).unwrap();
    let rec = pipeline.next("START alpha\n  detail line");
    assert_eq!(pipeline.snapshot(), (0, 1));
    rec.reply.send(true).unwrap();
    assert_eq!(
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
        initial.len() as u64
    );
    pipeline.shutdown();
    pipeline.join();
    drop(time);
    assert_eq!(fixture.saved_offset(), initial.len() as u64);
}

/// Scenario: two files hold buffered multiline records at EOF with nonzero force_flush_period, and only one grows before expiry.
/// Guarantees: per-file idle deadlines stay isolated, growth refreshes only the growing file's timer, and each file checkpoints only after Ack.
#[test]
fn multi_file_idle_flush_isolates_deadlines_and_growth() {
    let first_initial = b"START a1\n  detail-a\n";
    let peer_initial = b"START b1\n  detail-b\n";
    let peer_growth = b"  more-b\n";
    let mut fixture = Fixture::new(first_initial);
    fixture.multifile();
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, peer_initial).unwrap();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["framing"] = serde_json::json!({
        "force_flush_period": "50ms",
        "multiline": {"line_start_pattern": "^START "},
    });
    let clock = fixture.clock();
    let start = *clock.borrow();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);
    assert_eq!(pipeline.files_snapshot().1, 0);

    // Append to peer before expiry and step to the 20ms reprobe so peer refreshes its activity clock.
    append_file(&peer, peer_growth);
    clock.send(start + Duration::from_millis(20)).unwrap();
    pipeline.wait_for_file_eofs(2);
    assert_eq!(pipeline.files_snapshot().1, 0);

    // At +50ms only app.log's idle deadline expires; peer.log's deadline moved to +70ms.
    clock.send(start + Duration::from_millis(50)).unwrap();
    let first = pipeline.next("START a1\n  detail-a");
    assert_eq!(
        first.rows,
        vec![(
            "START a1\n  detail-a".into(),
            fixture.path.to_str().unwrap().into()
        )]
    );
    first.reply.send(true).unwrap();
    assert_eq!(
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
        first_initial.len() as u64
    );
    clock.send(start + Duration::from_millis(69)).unwrap();
    assert_eq!(pipeline.files_snapshot().1, 1);

    // At +70ms peer.log's refreshed deadline expires with the appended continuation included.
    clock.send(start + Duration::from_millis(70)).unwrap();
    let second = pipeline.next("START b1\n  detail-b\n  more-b");
    assert_eq!(
        second.rows,
        vec![(
            "START b1\n  detail-b\n  more-b".into(),
            peer.to_str().unwrap().into()
        )]
    );
    second.reply.send(true).unwrap();
    assert_eq!(
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
        (peer_initial.len() + peer_growth.len()) as u64
    );
    pipeline.shutdown();
    pipeline.join();
    drop(clock);
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (
                fixture.path.to_str().unwrap().to_owned(),
                first_initial.len() as u64
            ),
            (
                peer.to_str().unwrap().to_owned(),
                (peer_initial.len() + peer_growth.len()) as u64
            ),
        ])
    );
}

/// Scenario: two files share an open batch under on_decode_error: fail when one hits idle flush with an incomplete UTF-8 sequence.
/// Guarantees: earlier valid records from both files are delivered and checkpointed before the worker stops, and restart resumes after them once the UTF-8 sequence completes.
#[test]
fn multi_file_idle_flush_decode_fail_delivers_open_batch_first() {
    let mut fixture = Fixture::new(b"");
    fixture.multifile();
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"").unwrap();
    fixture.config["on_decode_error"] = "fail".into();
    fixture.config["batch"] = serde_json::json!({
        "max_records": 16,
        "max_flush_period": "1s",
    });
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "200ms"});
    fixture.config["framing"] = serde_json::json!({"force_flush_period": "50ms"});
    let clock = fixture.clock();
    let start = *clock.borrow();
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.wait_for_file_eofs(2);

    // Populate both admitted files together so their valid records share one open batch.
    fixture.append(b"good-a\n");
    append_file(&peer, b"good-b\nbad\xe2\x82");
    let read_at = start + Duration::from_millis(200);
    clock.send(read_at).unwrap();
    pipeline.wait_for_file_eofs(2);
    let (offsets, frames) = pipeline.files_snapshot();
    assert_eq!(frames, 2);
    assert!(offsets.values().all(|offset| *offset == 0));
    assert!(pipeline.received.is_empty());

    // Idle expiry precedes batch.max_flush_period and must still resolve the open batch first.
    clock.send(read_at + Duration::from_millis(50)).unwrap();
    let batch = pipeline
        .received
        .recv_timeout(LIMIT)
        .expect("open batch delivered before idle decode failure");
    let rows: std::collections::BTreeMap<_, _> = batch
        .rows
        .into_iter()
        .map(|(body, path)| (path, body))
        .collect();
    assert_eq!(
        rows,
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), "good-a".into()),
            (peer.to_str().unwrap().to_owned(), "good-b".into()),
        ])
    );
    batch.reply.send(true).unwrap();
    let applied = [
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
        pipeline.applied.recv_timeout(LIMIT).unwrap(),
    ];
    assert_eq!(applied, [7, 7]);

    let err = pipeline
        .join_result()
        .expect_err("incomplete UTF-8 fails after resolving earlier open-batch records");
    assert!(err.contains("Framing("), "{err}");
    drop(clock);
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 7),
            (peer.to_str().unwrap().to_owned(), 7),
        ])
    );

    // Completing the trailing UTF-8 sequence allows restart to resume at offset 7 without replaying earlier records.
    append_file(&peer, b"\xac\n");
    fixture.config["batch"]["max_records"] = 1.into();
    let clock2 = fixture.clock();
    let restarted = Pipeline::start(&fixture, None);
    let recovered = restarted.next("bad\u{20ac}");
    assert_eq!(
        recovered.rows,
        vec![("bad\u{20ac}".into(), peer.to_str().unwrap().into())]
    );
    recovered.reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 14);
    restarted.shutdown();
    restarted.join();
    drop(clock2);
    assert_eq!(
        fixture.saved_offsets(),
        std::collections::BTreeMap::from([
            (fixture.path.to_str().unwrap().to_owned(), 7),
            (peer.to_str().unwrap().to_owned(), 14),
        ])
    );
}

/// Scenario: a file is truncated in place (copytruncate) to shorter content and to zero bytes under `rotation.on_truncate: read_new`, then restarted.
/// Guarantees: pre-truncate and post-truncate records are delivered, the epoch increments on each reset, and restart resumes from the post-truncate offset without replay.
#[test]
fn truncate_in_place_read_new_delivers_before_and_after() {
    let mut fixture = Fixture::new(b"before-1\nbefore-2\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("before-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.next("before-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 18);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before truncate");

    // Truncate in place (copytruncate style) to shorter content, then append more.
    std::fs::write(&fixture.path, b"after-1\n").unwrap();
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("first truncate reset"),
        2
    );
    pipeline.next("after-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);

    fixture.append(b"after-2\n");
    pipeline.next("after-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 16);

    // Truncate in place to 0 bytes (empty replacement fingerprint), then write new content.
    let _ = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&fixture.path)
        .unwrap();
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("empty truncate reset"),
        3
    );
    fixture.append(b"after-empty\n");
    pipeline.next("after-empty").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 12);

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), 1);
    let record = state.records().next().unwrap();
    assert_eq!(record.file_epoch, 3);
    assert_eq!(record.committed_offset, 12);
    drop(store);

    // Restart after truncate must resume at epoch 3 offset 12 without replaying post-truncate lines.
    fixture.append(b"after-restart\n");
    let restarted = Pipeline::start(&fixture, None);
    restarted.next("after-restart").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 26);
    restarted.shutdown();
    restarted.join();
    assert_eq!(fixture.saved_offset(), 26);
}

/// Scenario: a file is truncated in place under the default `rotation.on_truncate: fail`.
/// Guarantees: the receiver stops fail-closed on `Transition(Shrunk)` and preserves the last Acked offset.
#[test]
fn truncate_in_place_fail_stops_receiver() {
    let mut fixture = Fixture::new(b"before-1\nbefore-2\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("before-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.next("before-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 18);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before truncate");

    std::fs::write(&fixture.path, b"short\n").unwrap();
    let error = pipeline
        .join_result()
        .expect_err("on_truncate=fail must stop receiver");
    assert!(error.contains("Transition(Shrunk)"), "{error}");
    assert_eq!(fixture.saved_offset(), 18);
}

/// Scenario: a file is overwritten in place without shrinking (`Transition::Changed`) under both `read_new` and `fail`.
/// Guarantees: `read_new` resets the epoch and delivers the overwritten content, while `fail` stops fail-closed with `Transition(Changed)`.
#[test]
fn transition_changed_in_place_overwrite_obeys_truncate_policy() {
    use std::io::{Seek, SeekFrom};

    // Case 1: on_truncate=read_new resets epoch and reads the overwritten content from offset 0.
    let mut fixture_read_new = Fixture::new(b"alpha-1\n");
    fixture_read_new.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    fixture_read_new.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let mut pipeline = Pipeline::start(&fixture_read_new, None);
    pipeline.next("alpha-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before overwrite");
    // Pause source work across eviction and equal-length overwrite so the 20ms EOF reprobe
    // cannot reopen and revalidate the original bytes before the overwrite finishes.
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    pipeline.send_worker_command(super::runtime_worker::Command::Evict);
    assert_eq!(pipeline.snapshot().0, 8);

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&fixture_read_new.path)
        .unwrap();
    let _ = file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"omega-2\n").unwrap();
    drop(file);
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);

    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("changed overwrite triggers reset"),
        2
    );
    pipeline.next("omega-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline.shutdown();
    pipeline.join();
    let store = fixture_read_new.open_store();
    let record = store.state().unwrap().records().next().unwrap().clone();
    assert_eq!(record.file_epoch, 2);
    assert_eq!(record.committed_offset, 8);

    // Case 2: on_truncate=fail stops fail-closed on Transition(Changed).
    let mut fixture_fail = Fixture::new(b"alpha-1\n");
    fixture_fail.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let mut pipeline = Pipeline::start(&fixture_fail, None);
    pipeline.next("alpha-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before overwrite");
    pipeline.set_pressure(MemoryPressureLevel::Hard);
    pipeline.wait_for_pause(true);
    pipeline.send_worker_command(super::runtime_worker::Command::Evict);
    assert_eq!(pipeline.snapshot().0, 8);

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&fixture_fail.path)
        .unwrap();
    let _ = file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"omega-2\n").unwrap();
    drop(file);
    pipeline.set_pressure(MemoryPressureLevel::Normal);
    pipeline.wait_for_pause(false);

    let error = pipeline
        .join_result()
        .expect_err("on_truncate=fail must stop on Changed");
    assert!(error.contains("Transition(Changed)"), "{error}");
    assert_eq!(fixture_fail.saved_offset(), 8);
}

/// Scenario: a resident reader buffers `part` after acknowledging `old\n`, then the same file is overwritten in place with longer content (`new\nfull-line\n`) without descriptor eviction.
/// Guarantees: discovery's changed fingerprint triggers resident handle revalidation so `on_truncate: read_new` resets to epoch 2 and emits `new` and `full-line` (never `part-line`), while `on_truncate: fail` stops fail-closed with `Transition(Changed)`.
#[test]
fn resident_in_place_overwrite_regrowth_obeys_truncate_policy() {
    use std::io::{Seek, SeekFrom};

    // Case 1: on_truncate=read_new resets without forced eviction and never mixes old partial bytes with new bytes.
    let mut fixture_read_new = Fixture::new(b"old\npart");
    fixture_read_new.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    fixture_read_new.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture_read_new.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    let pipeline = Pipeline::start(&fixture_read_new, None);

    pipeline.next("old").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF with buffered partial before resident overwrite");

    // Overwrite in place with longer content while the descriptor remains resident (no Command::Evict).
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&fixture_read_new.path)
        .unwrap();
    let _ = file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"new\nfull-line\n").unwrap();
    file.sync_all().unwrap();
    drop(file);

    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("resident overwrite triggers truncate reset"),
        2
    );
    let rows = collect_rows(&pipeline, 2);
    let bodies: Vec<&str> = rows.iter().map(|(body, _)| body.as_str()).collect();
    assert_eq!(bodies, vec!["new", "full-line"]);

    pipeline.shutdown();
    pipeline.join();
    let store = fixture_read_new.open_store();
    let record = store.state().unwrap().records().next().unwrap().clone();
    assert_eq!(record.file_epoch, 2);
    assert_eq!(record.committed_offset, 14);

    // Case 2: on_truncate=fail stops fail-closed without forced eviction.
    let mut fixture_fail = Fixture::new(b"old\npart");
    fixture_fail.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture_fail.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    let pipeline = Pipeline::start(&fixture_fail, None);

    pipeline.next("old").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 4);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF with buffered partial before resident overwrite");

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&fixture_fail.path)
        .unwrap();
    let _ = file.seek(SeekFrom::Start(0)).unwrap();
    file.write_all(b"new\nfull-line\n").unwrap();
    file.sync_all().unwrap();
    drop(file);

    let error = pipeline
        .join_result()
        .expect_err("on_truncate=fail must stop on resident overwrite");
    assert!(error.contains("Transition(Changed)"), "{error}");
    assert_eq!(fixture_fail.saved_offset(), 4);
}

/// Scenario: in-place truncation happens while an open batch holds a split fragment (`Continuation`) and speculative partial bytes remain buffered.
/// Guarantees: `Truncating` seals and drains the open batch first, discards speculative continuation state, resets to epoch 2 with `FramingResume::Clean`, and delivers post-truncate lines.
#[test]
fn truncate_read_new_drains_open_batch_discards_partial_and_resets_continuation() {
    use otel_arrow_dfe_filelog_checkpoint as cp;

    let mut fixture = Fixture::new(b"0123456789abcdefTAIL");
    fixture.config["batch"] = serde_json::json!({
        "max_records": 2,
        "max_flush_period": "1h"
    });
    fixture.config["framing"] = serde_json::json!({
        "max_line_bytes": "16B",
        "max_record_bytes": "16B",
        "max_log_size_behavior": "split"
    });
    fixture.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF with open batch and speculative tail");
    assert!(pipeline.received.is_empty());

    std::fs::write(&fixture.path, b"fresh\n").unwrap();
    let split = pipeline
        .received
        .recv_timeout(LIMIT)
        .expect("receive split fragment");
    assert_eq!(split.body, "0123456789abcdef");
    assert_eq!(split.rows.len(), 1);
    split.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 16);
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("reset after open batch drain"),
        2
    );

    // Wait until the worker reads `"fresh\n"` into its open batch (cumulative frame count 2), then drain cleanly.
    let deadline = Instant::now() + LIMIT;
    while pipeline.snapshot() != (0, 2) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for fresh frame"
        );
        std::thread::yield_now();
    }
    pipeline.shutdown();
    pipeline.next("fresh").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let record = state.records().next().unwrap();
    assert_eq!(record.file_epoch, 2);
    assert_eq!(record.committed_offset, 6);
    assert_eq!(record.framing_resume, cp::FramingResume::Clean);
}

/// Scenario: shutdown drain arrives during `Truncating` while an open pre-truncate batch is in flight, and a partial WAL write interrupts `ResetAfterTruncate`.
/// Guarantees: drain during `Truncating` finishes pre-truncate delivery without resetting the epoch, and `append_durable` resolves `PendingWrite` before resuming at epoch 2.
#[test]
fn truncate_read_new_handles_drain_and_pending_wal_write() {
    // Case 1: drain during Truncating finishes pre-truncate delivery and exits cleanly.
    let mut fixture_drain = Fixture::new(b"before-1\n");
    fixture_drain.config["batch"] = serde_json::json!({
        "max_records": 2,
        "max_flush_period": "1h"
    });
    fixture_drain.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    fixture_drain.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let pipeline = Pipeline::start(&fixture_drain, None);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before truncate");
    std::fs::write(&fixture_drain.path, b"short\n").unwrap();
    let held = pipeline.next("before-1");
    pipeline.shutdown();
    pipeline.expect_drain_event(DrainEvent::Queued);
    held.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.join();
    let store = fixture_drain.open_store();
    let record = store.state().unwrap().records().next().unwrap().clone();
    assert_eq!(record.file_epoch, 1);
    assert_eq!(record.committed_offset, 9);

    // Case 2: partial WAL write during ResetAfterTruncate settles via retry backoff.
    let mut fixture_wal = Fixture::new(b"before-1\n");
    fixture_wal.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    fixture_wal.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture_wal.config["retry"] = serde_json::json!({
        "initial_backoff": "20ms",
        "max_backoff": "20ms"
    });
    let pipeline = Pipeline::start(&fixture_wal, None);
    pipeline.next("before-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before truncate");

    pipeline.send_worker_command(super::runtime_worker::Command::InjectPartialWrite(12));
    assert_eq!(pipeline.snapshot().0, 9);

    std::fs::write(&fixture_wal.path, b"after-1\n").unwrap();
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("truncate reset after pending write resolution"),
        2
    );
    pipeline.next("after-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline.shutdown();
    pipeline.join();
    let store = fixture_wal.open_store();
    let record = store.state().unwrap().records().next().unwrap().clone();
    assert_eq!(record.file_epoch, 2);
    assert_eq!(record.committed_offset, 8);
}

/// Scenario: in a multi-file receiver with `on_truncate: read_new`, one file truncates in place while a sibling file continues receiving appends.
/// Guarantees: only the truncated file increments its epoch and resets to offset zero, while the sibling keeps its epoch and delivers continuously.
#[test]
fn multi_file_truncate_read_new_isolates_reset_to_truncated_file() {
    let mut fixture = Fixture::new(b"alpha-old-line\n");
    fixture.multifile();
    let peer = fixture.temp.path().join("peer.log");
    std::fs::write(&peer, b"peer-1\n").unwrap();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["rotation"] = serde_json::json!({"on_truncate": "read_new"});
    let pipeline = Pipeline::start(&fixture, None);

    let mut seen = Vec::new();
    while seen.len() < 2 {
        let batch = pipeline.received.recv_timeout(LIMIT).expect("initial row");
        seen.push(batch.body.clone());
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    seen.sort();
    assert_eq!(seen, vec!["alpha-old-line", "peer-1"]);
    pipeline.wait_for_file_eofs(2);

    std::fs::write(&fixture.path, b"alpha-new\n").unwrap();
    append_file(&peer, b"peer-2\n");
    let mut post = Vec::new();
    while post.len() < 2 {
        let batch = pipeline.received.recv_timeout(LIMIT).expect("post row");
        post.push(batch.body.clone());
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    post.sort();
    assert_eq!(post, vec!["alpha-new", "peer-2"]);
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("alpha truncate reset"),
        2
    );

    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), 2);
    let alpha_path = fixture.path.to_str().unwrap();
    let peer_path = peer.to_str().unwrap();
    let mut by_path = std::collections::BTreeMap::new();
    for rec in state.records() {
        let p = String::from_utf8(rec.advisory_path.stored_path_bytes().to_vec()).unwrap();
        let _ = by_path.insert(p, (rec.file_epoch, rec.committed_offset));
    }
    assert_eq!(by_path[alpha_path], (2, 10));
    assert_eq!(by_path[peer_path], (1, 14));
}

fn collect_rows(pipeline: &Pipeline, expected_records: usize) -> Vec<(String, String)> {
    let mut rows = Vec::with_capacity(expected_records);
    while rows.len() < expected_records {
        let batch = pipeline.received.recv_timeout(LIMIT).expect("receive row");
        assert_eq!(batch.raw_records, 0);
        let batch_len = batch.rows.len();
        rows.extend(batch.rows);
        batch.reply.send(true).expect("ack batch");
        for _ in 0..batch_len {
            let _ = pipeline
                .applied
                .recv_timeout(LIMIT)
                .expect("checkpoint applied");
        }
    }
    rows
}

/// Scenario: kubelet-style rename+recreate rotation occurs twice while trailing bytes (including an unterminated line) are written to the rotated file before finalization.
/// Guarantees: every trailing record on the rotated descriptor and every new record on the replacement inode are delivered with zero loss, and rotated records finalize as `RotatedFinalized`.
#[test]
fn rename_recreate_rotation_drains_trailing_and_switches_losslessly() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"pre-1\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("pre-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before rotation");

    // Hold a writer handle to the first inode, rename it away, write trailing bytes
    // (including an unterminated final line), and create the replacement file.
    let mut writer1 = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    let meta1 = writer1.metadata().unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let rotated1 = fixture.temp.path().join("app.log.20261208-115000");
    std::fs::rename(&fixture.path, &rotated1).unwrap();
    writer1
        .write_all(b"trailing-1\ntrailing-2\ntrailing-eof")
        .unwrap();
    drop(writer1);
    std::fs::write(&fixture.path, b"new-1\nnew-2\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };
    assert_ne!(loc1, loc2);

    let batch1: Vec<String> = collect_rows(&pipeline, 5)
        .into_iter()
        .map(|(body, _)| body)
        .collect();
    let trailing: Vec<&str> = batch1
        .iter()
        .map(String::as_str)
        .filter(|s| s.starts_with("trailing-"))
        .collect();
    let replacement: Vec<&str> = batch1
        .iter()
        .map(String::as_str)
        .filter(|s| s.starts_with("new-"))
        .collect();
    assert_eq!(trailing, vec!["trailing-1", "trailing-2", "trailing-eof"]);
    assert_eq!(replacement, vec!["new-1", "new-2"]);
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("first rotated inode finalized");

    // Perform a second consecutive rotation to verify repeated inode replacement.
    let rotated2 = fixture.temp.path().join("app.log.20261208-115100");
    std::fs::rename(&fixture.path, &rotated2).unwrap();
    std::fs::write(&fixture.path, b"gen3-1\n").unwrap();
    let meta3 = std::fs::metadata(&fixture.path).unwrap();
    let loc3 = cp::Locator::PosixDevIno {
        dev: meta3.dev(),
        ino: meta3.ino(),
    };

    pipeline.next("gen3-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 7);
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("second rotated inode finalized");

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), 3);
    let finalized: Vec<_> = state
        .records()
        .filter(|r| r.lifecycle_state == cp::LifecycleState::RotatedFinalized)
        .collect();
    assert_eq!(finalized.len(), 2);
    assert!(
        finalized
            .iter()
            .any(|r| r.locator == loc1 && r.committed_offset == 40)
    );
    assert!(
        finalized
            .iter()
            .any(|r| r.locator == loc2 && r.committed_offset == 12)
    );
    let active = state
        .get_by_locator(&loc3)
        .expect("replacement inode active");
    assert_eq!(active.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(active.committed_offset, 7);
}

/// Scenario: a receiver configured with `start_at: end` observes rename+recreate rotation after the replacement file already contains records.
/// Guarantees: the replacement inode is admitted with `Context::Replacement` and read from byte zero rather than skipping existing bytes.
#[test]
fn rename_recreate_rotation_with_start_at_end_reads_replacement_from_zero() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"ignored-initial\n");
    fixture.config["start_at"] = "end".into();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);

    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF at initial end");
    assert!(pipeline.received.is_empty());

    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"replacement-1\nreplacement-2\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };

    pipeline.next("replacement-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 14);
    pipeline.next("replacement-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 28);
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("rotated start_at=end inode finalized");

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("old record");
    assert_eq!(old.lifecycle_state, cp::LifecycleState::RotatedFinalized);
    assert_eq!(old.committed_offset, 16);
    let active = state.get_by_locator(&loc2).expect("replacement active");
    assert_eq!(active.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(active.committed_offset, 28);
}

/// Scenario: a receiver restarts after completing a rename+recreate rotation and finalizing the rotated record.
/// Guarantees: restart replays neither the finalized rotated file nor already-committed bytes from the replacement file, resuming at the replacement's committed offset.
#[test]
fn restart_recovery_after_rename_recreate_rotation() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"old-1\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("old-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"new-1\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };
    pipeline.next("new-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("rotated inode finalized");
    pipeline.shutdown();
    pipeline.join();

    fixture.append(b"new-2\n");
    let restarted = Pipeline::start(&fixture, None);
    restarted.next("new-2").reply.send(true).unwrap();
    assert_eq!(restarted.applied.recv_timeout(LIMIT).unwrap(), 12);
    restarted.shutdown();
    restarted.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), 2);
    let old = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("finalized old record");
    assert_eq!(old.lifecycle_state, cp::LifecycleState::RotatedFinalized);
    assert_eq!(old.committed_offset, 6);
    let active = state.get_by_locator(&loc2).expect("active replacement");
    assert_eq!(active.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(active.committed_offset, 12);
}

/// Scenario: late bytes arrive on a rotated descriptor right before `rotate_wait` completes under a deterministic worker clock.
/// Guarantees: `scheduler::Disappearance` holds finalization until `rotate_wait` elapses after EOF, drains the late bytes on recheck, resets the EOF inactivity window, and finalizes only after a full quiet interval.
#[test]
fn rotate_wait_drains_late_trailing_bytes_before_finalization() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"pre-1\n");
    let clock = fixture.clock();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "10s"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("pre-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let mut writer1 = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    let meta1 = writer1.metadata().unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"new-1\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };

    pipeline.next("new-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let old_file_id = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("two complete missing passes confirm disappearance");

    // Halfway through rotate_wait, the rotated descriptor must remain open and unfinalized.
    clock.send_modify(|now| *now += Duration::from_secs(5));
    let _ = pipeline.files_snapshot();
    assert!(pipeline.finalized.try_recv().is_err());

    // Write late bytes before the recheck deadline fires. The recheck drains them and
    // resets the scheduler EOF inactivity interval rather than finalizing immediately.
    writer1.write_all(b"late-trailing\n").unwrap();
    drop(writer1);
    clock.send_modify(|now| *now += Duration::from_secs(6));
    pipeline.next("late-trailing").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 20);
    let _ = pipeline.files_snapshot();
    assert!(pipeline.finalized.try_recv().is_err());

    // Advancing less than rotate_wait after the late EOF still must not finalize.
    clock.send_modify(|now| *now += Duration::from_secs(5));
    let _ = pipeline.files_snapshot();
    assert!(pipeline.finalized.try_recv().is_err());

    // Completing the full rotate_wait quiet interval finalizes the rotated inode.
    clock.send_modify(|now| *now += Duration::from_secs(6));
    assert_eq!(
        pipeline
            .finalized
            .recv_timeout(LIMIT)
            .expect("finalization after quiet rotate_wait"),
        old_file_id
    );

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("finalized old record");
    assert_eq!(old.lifecycle_state, cp::LifecycleState::RotatedFinalized);
    assert_eq!(old.committed_offset, 20);
    let active = state.get_by_locator(&loc2).expect("active replacement");
    assert_eq!(active.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(active.committed_offset, 6);
}

/// Scenario: a rotated file confirms disappearance and enters `rotate_wait`, then the original inode reappears at an eligible path before finalization.
/// Guarantees: discovery remains active during `rotate_wait`, reappearance cancels `scheduler::Disappearance` finalization, unpins the reader, rebinds its advisory path, and continues delivering subsequent writes.
#[test]
fn reappearance_during_rotate_wait_cancels_rotation_finalization() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"before-1\n");
    fixture.multifile();
    let clock = fixture.clock();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "50ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "10s"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("before-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let mut writer1 = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    let meta1 = writer1.metadata().unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let away = fixture.temp.path().join("app.log.away");
    std::fs::rename(&fixture.path, &away).unwrap();
    std::fs::write(&fixture.path, b"rep-1\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };

    pipeline.next("rep-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let _ = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("disappearance confirmed during rotate_wait");

    // Reintroduce the original inode under the include glob before rotate_wait expires.
    let recovered = fixture.temp.path().join("recovered.log");
    writer1.write_all(b"after-reappear\n").unwrap();
    std::fs::rename(&away, &recovered).unwrap();
    pipeline.next("after-reappear").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 24);

    // Wait for discovery to publish the rebind to recovered.log and confirm advancing well
    // past rotate_wait does not finalize the reappeared inode.
    let recovered_str = recovered.to_str().unwrap().to_owned();
    let deadline = Instant::now() + LIMIT;
    while !pipeline.files_snapshot().0.contains_key(&recovered_str) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for rebind to recovered.log"
        );
        std::thread::yield_now();
    }
    clock.send_modify(|now| *now += Duration::from_secs(30));
    let _ = pipeline.files_snapshot();
    assert!(pipeline.finalized.try_recv().is_err());

    writer1.write_all(b"still-alive\n").unwrap();
    drop(writer1);
    clock.send_modify(|now| *now += Duration::from_secs(1));
    let row = pipeline.next("still-alive");
    assert_eq!(row.rows[0].1, recovered_str);
    row.reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 36);

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let original = state
        .get_by_locator(&loc1)
        .expect("reappeared inode remains active");
    assert_eq!(original.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(original.committed_offset, 36);
    assert_eq!(
        original.advisory_path.stored_path_bytes(),
        recovered_str.as_bytes()
    );
    let replacement = state.get_by_locator(&loc2).expect("replacement active");
    assert_eq!(replacement.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(replacement.committed_offset, 6);
}

/// Scenario: an evicted reader's file is renamed to another matching include path while a replacement file takes its original name.
/// Guarantees: the evicted reader parks on `Transition::Replaced`, discovery admits the replacement and publishes the rebind, and the original reader reopens at the renamed path and drains its tail.
#[test]
fn multi_file_rename_within_include_rebinds_and_continues_reading() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"first-1\n");
    fixture.multifile();
    fixture.config["include"] = serde_json::json!([fixture.temp.path().join("*.log*")]);
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("first-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 8);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before evict");

    pipeline.send_worker_command(super::runtime_worker::Command::EvictPath(
        fixture.path.clone(),
    ));
    let _ = pipeline.files_snapshot();

    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    append_file(&rotated, b"renamed-tail\n");
    std::fs::write(&fixture.path, b"new-1\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };

    let rows = collect_rows(&pipeline, 2);
    let rotated_str = rotated.to_str().unwrap().to_owned();
    let live_str = fixture.path.to_str().unwrap().to_owned();
    assert!(
        rows.iter()
            .any(|(body, path)| body == "renamed-tail" && path == &rotated_str),
        "expected renamed-tail from {rotated_str}, got {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|(body, path)| body == "new-1" && path == &live_str),
        "expected new-1 from {live_str}, got {rows:?}"
    );
    assert!(pipeline.finalized.try_recv().is_err());

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let rec1 = state
        .get_by_locator(&loc1)
        .expect("rebound original active");
    assert_eq!(rec1.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(rec1.committed_offset, 21);
    assert_eq!(
        rec1.advisory_path.stored_path_bytes(),
        rotated_str.as_bytes()
    );
    let rec2 = state.get_by_locator(&loc2).expect("replacement active");
    assert_eq!(rec2.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(rec2.committed_offset, 6);
}

/// Scenario: rename+recreate rotation occurs with multiline grouping holding an incomplete trailing entry and `batch.max_records: 1`.
/// Guarantees: permanent EOF flushes the buffered multiline entry, handles sink stops cleanly, finalizes the rotated inode, and delivers records from the replacement inode.
#[test]
fn rename_recreate_rotation_flushes_multiline_and_handles_batch_stop() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"ENTRY 1\n  detail-a\nENTRY 2\n  detail-b");
    fixture.config["framing"] = serde_json::json!({
        "multiline": {
            "line_start_pattern": "^ENTRY "
        }
    });
    fixture.config["batch"] = serde_json::json!({
        "max_records": 1,
        "max_flush_period": "1h"
    });
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);

    pipeline
        .next("ENTRY 1\n  detail-a")
        .reply
        .send(true)
        .unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 19);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"ENTRY 3\n  detail-c\nENTRY 4\n").unwrap();

    let bodies: Vec<String> = collect_rows(&pipeline, 2)
        .into_iter()
        .map(|(body, _)| body)
        .collect();
    assert!(
        bodies.iter().any(|b| b == "ENTRY 2\n  detail-b"),
        "expected flushed multiline tail, got {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b == "ENTRY 3\n  detail-c"),
        "expected replacement multiline entry, got {bodies:?}"
    );
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("multiline rotated inode finalized");

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("finalized multiline record");
    assert_eq!(old.lifecycle_state, cp::LifecycleState::RotatedFinalized);
    assert_eq!(old.committed_offset, 37);
}

/// Scenario: an active reader's descriptor is evicted, then rename+recreate replaces the path before reopen and before discovery completes.
/// Guarantees: `scheduler::contain_disappearance` detaches the closed-handle reader without finalizing its `Active` checkpoint record, and the replacement inode is admitted and read.
#[test]
fn evicted_handle_rename_recreate_switches_and_keeps_old_active() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    for reprobe in ["20ms", "1h"] {
        let mut fixture = Fixture::new(b"old-1\n");
        fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": reprobe});
        fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
        fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
        let meta1 = std::fs::metadata(&fixture.path).unwrap();
        let loc1 = cp::Locator::PosixDevIno {
            dev: meta1.dev(),
            ino: meta1.ino(),
        };
        let pipeline = Pipeline::start(&fixture, None);

        pipeline.next("old-1").reply.send(true).unwrap();
        assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
        pipeline.eof.recv_timeout(LIMIT).expect("EOF before evict");

        pipeline.send_worker_command(super::runtime_worker::Command::Evict);
        assert_eq!(pipeline.snapshot().0, 6);

        let rotated = fixture.temp.path().join("app.log.1");
        std::fs::rename(&fixture.path, &rotated).unwrap();
        std::fs::write(&fixture.path, b"new-1\n").unwrap();
        let meta2 = std::fs::metadata(&fixture.path).unwrap();
        let loc2 = cp::Locator::PosixDevIno {
            dev: meta2.dev(),
            ino: meta2.ino(),
        };

        pipeline.next("new-1").reply.send(true).unwrap();
        assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
        pipeline.shutdown();
        pipeline.join();

        let store = fixture.open_store();
        let state = store.state().unwrap();
        let old_rec = state
            .records()
            .find(|r| r.locator == loc1)
            .expect("evicted old inode record");
        assert_eq!(old_rec.lifecycle_state, cp::LifecycleState::Active);
        assert_eq!(old_rec.committed_offset, 6);
        let new_rec = state.get_by_locator(&loc2).expect("new active record");
        assert_eq!(new_rec.lifecycle_state, cp::LifecycleState::Active);
        assert_eq!(new_rec.committed_offset, 6);
    }
}

/// Scenario: an evicted reader's file disappears outside the include set, gets detached via closed-handle containment, and the same inode later returns under a new included path (`recovered.log`).
/// Guarantees: `try_publish_rebinds` checks tracked and durable paths rather than skipping on the newly installed opener, updates `Batcher` metadata so subsequent records emit `log.file.path = recovered.log`, and persists `recovered.log` in the durable checkpoint.
#[test]
fn evicted_disappeared_inode_returning_under_new_name_rebinds_path_and_checkpoint() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"old-1\n");
    fixture.multifile();
    fixture.config["include"] = serde_json::json!([fixture.temp.path().join("*.log")]);
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "50ms"});
    let meta = std::fs::metadata(&fixture.path).unwrap();
    let loc = cp::Locator::PosixDevIno {
        dev: meta.dev(),
        ino: meta.ino(),
    };
    let app_str = fixture.path.to_str().unwrap().to_owned();
    let pipeline = Pipeline::start(&fixture, None);

    let first = collect_rows(&pipeline, 1);
    assert_eq!(first, vec![("old-1".to_owned(), app_str)]);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before evict");

    pipeline.send_worker_command(super::runtime_worker::Command::EvictPath(
        fixture.path.clone(),
    ));
    let _ = pipeline.files_snapshot();

    // Move outside the include glob so discovery records closed-handle absence and detaches the reader.
    let outside = fixture.temp.path().join("outside.tmp");
    std::fs::rename(&fixture.path, &outside).unwrap();
    let deadline = Instant::now() + LIMIT;
    loop {
        if pipeline.files_snapshot().0.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for closed-handle containment"
        );
        let _ = pipeline.discovery.recv_timeout(LIMIT);
    }

    // Return the same inode under a new included path and verify immediate and subsequent metadata.
    let recovered = fixture.temp.path().join("recovered.log");
    let recovered_str = recovered.to_str().unwrap().to_owned();
    std::fs::rename(&outside, &recovered).unwrap();
    append_file(&recovered, b"returned-1\n");

    let second = collect_rows(&pipeline, 1);
    assert_eq!(
        second,
        vec![("returned-1".to_owned(), recovered_str.clone())]
    );

    // Allow three more complete discovery passes before appending again to confirm the binding stays updated.
    while pipeline.discovery.try_recv().is_ok() {}
    let mut completed_passes = 0usize;
    let mut saw_pass_start = false;
    while completed_passes < 3 {
        match pipeline
            .discovery
            .recv_timeout(LIMIT)
            .expect("discovery event after return")
        {
            DiscoveryEvent::Pass => saw_pass_start = true,
            DiscoveryEvent::PassFinished if saw_pass_start => {
                completed_passes += 1;
                saw_pass_start = false;
            }
            DiscoveryEvent::PassFinished | DiscoveryEvent::DeliveryPaused => {}
        }
    }
    append_file(&recovered, b"returned-2\n");
    let third = collect_rows(&pipeline, 1);
    assert_eq!(
        third,
        vec![("returned-2".to_owned(), recovered_str.clone())]
    );

    pipeline.shutdown();
    pipeline.join();

    let store = fixture.open_store();
    let state = store.state().unwrap();
    let rec = state
        .get_by_locator(&loc)
        .expect("reconnected active record");
    assert_eq!(rec.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(rec.committed_offset, 28);
    assert_eq!(
        rec.advisory_path.stored_path_bytes(),
        recovered_str.as_bytes()
    );
}

/// Scenario: the symlinked parent directory of the configured literal file is retargeted after handle eviction.
/// Guarantees: `Transition::Replaced` checks `Source::parent_unchanged` and stops fail-closed instead of parking in discovery.
#[test]
fn parent_directory_replacement_stops_fail_closed() {
    let mut fixture = Fixture::new(b"ignored\n");
    let dir_a = fixture.temp.path().join("dir_a");
    let dir_b = fixture.temp.path().join("dir_b");
    std::fs::create_dir(&dir_a).unwrap();
    std::fs::create_dir(&dir_b).unwrap();
    std::fs::write(dir_a.join("app.log"), b"seed\n").unwrap();
    std::fs::write(dir_b.join("app.log"), b"other\n").unwrap();
    let alias = fixture.temp.path().join("current");
    std::os::unix::fs::symlink(&dir_a, &alias).unwrap();
    fixture.path = alias.join("app.log");
    fixture.config["include"] = serde_json::json!([fixture.path]);
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("seed").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 5);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before retarget");

    pipeline.send_worker_command(super::runtime_worker::Command::Evict);
    assert_eq!(pipeline.snapshot().0, 5);

    let tmp_alias = fixture.temp.path().join("next-current");
    std::os::unix::fs::symlink(&dir_b, &tmp_alias).unwrap();
    std::fs::rename(&tmp_alias, &alias).unwrap();

    let error = pipeline
        .join_result()
        .expect_err("parent directory replacement must fail closed");
    assert!(error.contains("Transition(Replaced)"), "{error}");
    assert_eq!(fixture.saved_offset(), 5);
}

/// Scenario: shutdown drain arrives while a rotated descriptor is still pinned waiting out `rotate_wait`.
/// Guarantees: the receiver reports incomplete drain while syncing committed progress and keeping the unfinalized record `Active`.
#[test]
fn shutdown_drain_during_rotating_reports_incomplete_drain() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"pre-1\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "1h"});
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("pre-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let mut writer1 = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    let meta1 = writer1.metadata().unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    writer1.write_all(b"trailing-1\n").unwrap();
    drop(writer1);
    std::fs::write(&fixture.path, b"new-1\n").unwrap();

    let bodies: Vec<String> = collect_rows(&pipeline, 2)
        .into_iter()
        .map(|(body, _)| body)
        .collect();
    assert!(bodies.iter().any(|b| b == "trailing-1"));
    assert!(bodies.iter().any(|b| b == "new-1"));
    let _ = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("missing state established before shutdown");

    pipeline.shutdown();
    let error = pipeline
        .join_result()
        .expect_err("interrupted rotation must report drain failure");
    assert!(error.contains("stopped before completing drain"), "{error}");
    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old = state.get_by_locator(&loc1).expect("unfinalized old record");
    assert_eq!(old.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(old.committed_offset, 17);
}

/// Scenario: an already-rotated file descriptor is truncated in place during `rotate_wait` under `rotation.on_truncate: fail`.
/// Guarantees: truncation on a rotated descriptor does not masquerade as handle loss and instead stops fail-closed with `Transition(Shrunk)`.
#[test]
fn rotating_truncated_descriptor_obeys_on_truncate_fail() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"pre-1\n");
    let clock = fixture.clock();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "10s"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("pre-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let mut writer1 = std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap();
    let meta1 = writer1.metadata().unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    writer1.write_all(b"trailing-1\n").unwrap();
    std::fs::write(&fixture.path, b"new-1\n").unwrap();

    let bodies: Vec<String> = collect_rows(&pipeline, 2)
        .into_iter()
        .map(|(body, _)| body)
        .collect();
    assert!(bodies.iter().any(|b| b == "trailing-1"));
    assert!(bodies.iter().any(|b| b == "new-1"));
    let _ = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("disappearance confirmed before truncate");

    // Truncate the rotated inode and advance the clock to trigger the rotate_wait EOF recheck.
    writer1.set_len(0).unwrap();
    drop(writer1);
    clock.send_modify(|now| *now += Duration::from_secs(11));

    let error = pipeline
        .join_result()
        .expect_err("rotated truncation under on_truncate=fail must fail closed");
    assert!(error.contains("Transition(Shrunk)"), "{error}");
    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old = state.get_by_locator(&loc1).expect("old record");
    assert_eq!(old.committed_offset, 17);
}

/// Scenario: the checkpoint WAL suffers a partial write during rotation finalization (`UpdateProgress { finalize: true }`).
/// Guarantees: `append_durable` resolves `PendingWrite` after retry backoff and finalizes the rotated record durably without data loss.
#[test]
fn append_durable_resolves_pending_write_on_rotation_finalize() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"old-1\n");
    let clock = fixture.clock();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "1h"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "10s"});
    fixture.config["retry"] = serde_json::json!({
        "initial_backoff": "20ms",
        "max_backoff": "20ms"
    });
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);
    pipeline.next("old-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"new-1\n").unwrap();

    pipeline.next("new-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 6);
    let old_file_id = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("disappearance confirmed before partial write injection");

    // Inject the partial WAL write after replacement admission settles so it hits finalize.
    pipeline.send_worker_command(super::runtime_worker::Command::InjectPartialWrite(12));
    let _ = pipeline.files_snapshot();
    clock.send_modify(|now| *now += Duration::from_secs(11));
    assert_eq!(
        pipeline
            .finalized
            .recv_timeout(LIMIT)
            .expect("rotation finalized after pending write recovery"),
        old_file_id
    );

    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let state = store.state().unwrap();
    let finalized = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("finalized rotated record");
    assert_eq!(
        finalized.lifecycle_state,
        cp::LifecycleState::RotatedFinalized
    );
    assert_eq!(finalized.committed_offset, 6);
}

/// Scenario: a newly admitted file is renamed in-include and replaced at its original path before its first open.
/// Guarantees: `Transition::Replaced` on an unvalidated reader does not stop the receiver; discovery re-admits the renamed file and admits the replacement.
#[test]
fn file_rotated_before_first_open_handled_by_discovery() {
    let mut fixture = Fixture::new(b"first-1\n");
    fixture.config["include"] = serde_json::json!([fixture.temp.path().join("app.log*")]);
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    let (gate_tx, gate_rx) = flume::bounded(1);
    fixture.open_gate = Some((
        fixture.path.clone(),
        Arc::new(AtomicBool::new(false)),
        gate_tx,
    ));
    let pipeline = Pipeline::start(&fixture, None);

    let release = gate_rx
        .recv_timeout(LIMIT)
        .expect("pause before first open");
    let rotated = fixture.temp.path().join("app.log.1");
    std::fs::rename(&fixture.path, &rotated).unwrap();
    std::fs::write(&fixture.path, b"second-1\n").unwrap();
    release.send(()).unwrap();

    let mut seen = Vec::new();
    for _ in 0..2 {
        let batch = pipeline
            .received
            .recv_timeout(LIMIT)
            .expect("receive record");
        seen.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline
            .applied
            .recv_timeout(LIMIT)
            .expect("applied offset");
    }
    seen.sort();
    assert_eq!(seen, vec!["first-1", "second-1"]);

    pipeline.shutdown();
    pipeline.join();
}

/// Scenario: a file is truncated in place under `on_truncate: read_new` and concurrently renamed out of include with a new file created at the original path.
/// Guarantees: preserving the open descriptor across the truncate reset drains post-truncate bytes from the rotated inode while discovery admits the replacement.
#[test]
fn truncate_read_new_preserves_open_descriptor_across_concurrent_rotation() {
    use std::io::Write;

    let mut fixture = Fixture::new(b"before-1\nbefore-2\n");
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["rotation"] =
        serde_json::json!({"on_truncate": "read_new", "rotate_wait": "50ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("before-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 9);
    pipeline.next("before-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 18);
    pipeline
        .eof
        .recv_timeout(LIMIT)
        .expect("EOF before truncate");

    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&fixture.path)
            .unwrap();
        f.write_all(b"after-trunc\n").unwrap();
        f.sync_all().unwrap();
    }
    let outside = fixture.temp.path().join("outside.log");
    std::fs::rename(&fixture.path, &outside).unwrap();
    std::fs::write(&fixture.path, b"replacement-1\n").unwrap();

    assert_eq!(pipeline.truncated_reset.recv_timeout(LIMIT).unwrap(), 2);
    let mut seen = Vec::new();
    for _ in 0..2 {
        let batch = pipeline
            .received
            .recv_timeout(LIMIT)
            .expect("receive record");
        seen.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline
            .applied
            .recv_timeout(LIMIT)
            .expect("applied offset");
    }
    seen.sort();
    assert_eq!(seen, vec!["after-trunc", "replacement-1"]);
    let _ = pipeline
        .finalized
        .recv_timeout(LIMIT)
        .expect("rotated truncated file finalized after rotate_wait");

    pipeline.shutdown();
    pipeline.join();
}

/// Scenario: with `app.log*`, an evicted `app.log.1` rotates to `app.log.2` while already-tracked `app.log` rotates to `app.log.1`.
/// Guarantees: `resolve_rebound()` clears the resident-replacement rebound so binding updates unblock and the evicted reader reopens `app.log.2` to drain unread bytes.
#[test]
fn chained_in_include_rotation_resolves_resident_rebound_and_drains_evicted_reader() {
    use std::io::Write;

    let mut fixture = Fixture::new(b"cur-1\n");
    let log1 = fixture.temp.path().join("app.log.1");
    let log2 = fixture.temp.path().join("app.log.2");
    std::fs::write(&log1, b"old-1\n").unwrap();
    fixture.config["include"] = serde_json::json!([fixture.temp.path().join("app.log*")]);
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    let pipeline = Pipeline::start(&fixture, None);

    let mut initial = Vec::new();
    for _ in 0..2 {
        let batch = pipeline
            .received
            .recv_timeout(LIMIT)
            .expect("initial record");
        initial.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline
            .applied
            .recv_timeout(LIMIT)
            .expect("applied offset");
    }
    initial.sort();
    assert_eq!(initial, vec!["cur-1", "old-1"]);

    pipeline.send_worker_command(super::runtime_worker::Command::EvictPath(log1.clone()));
    let _ = pipeline.files_snapshot();

    std::fs::rename(&log1, &log2).unwrap();
    std::fs::rename(&fixture.path, &log1).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&log2)
        .unwrap()
        .write_all(b"old-2\n")
        .unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&log1)
        .unwrap()
        .write_all(b"cur-2\n")
        .unwrap();

    let mut after = Vec::new();
    for _ in 0..2 {
        let batch = pipeline
            .received
            .recv_timeout(LIMIT)
            .expect("post-rotation record after rebound resolution");
        after.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline
            .applied
            .recv_timeout(LIMIT)
            .expect("applied offset");
    }
    after.sort();
    assert_eq!(after, vec!["cur-2", "old-2"]);

    pipeline.shutdown();
    pipeline.join();
}

/// Scenario: a missing file's `rotate_wait` expires and the read worker is about to halt it, while discovery observes reappearance in parallel before the cutoff rendezvous completes.
/// Guarantees: the discovery-coordinated cutoff applies the reappearance evidence before deciding, cancels finalization instead of finalizing on stale evidence, and continues reading new bytes on the active record.
#[test]
fn finalization_cutoff_cancels_when_reappearance_arrives_before_cutoff() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::io::Write;

    let mut fixture = Fixture::new(b"line-1\n");
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "200ms"});
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["rotation"] = serde_json::json!({"rotate_wait": "10s"});
    let clock = fixture.clock();
    let (cutoff_tx, cutoff_rx) = flume::bounded(1);
    fixture.cutoff_gate = Some((Arc::new(AtomicBool::new(false)), cutoff_tx));
    let pipeline = Pipeline::start(&fixture, None);

    pipeline.next("line-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 7);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    let outside = fixture.temp.path().join("outside.log");
    std::fs::rename(&fixture.path, &outside).unwrap();
    let _file_id = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("disappearance confirmed after two missing passes");
    while pipeline.discovery.try_recv().is_ok() {}

    clock.send_modify(|now| *now += Duration::from_secs(11));
    let release = cutoff_rx
        .recv_timeout(LIMIT)
        .expect("read worker reached finalization cutoff");

    // Reappear the file while the read worker is paused before requesting the cutoff,
    // and wait for discovery to finish a pass so reappearance evidence is queued ahead
    // of the cutoff rendezvous.
    std::fs::rename(&outside, &fixture.path).unwrap();
    let mut saw_pass_start = false;
    loop {
        match pipeline
            .discovery
            .recv_timeout(LIMIT)
            .expect("discovery event")
        {
            DiscoveryEvent::Pass => saw_pass_start = true,
            DiscoveryEvent::PassFinished if saw_pass_start => break,
            DiscoveryEvent::PassFinished | DiscoveryEvent::DeliveryPaused => {}
        }
    }
    while pipeline.discovery.try_recv().is_ok() {}
    release.send(()).unwrap();
    // Discovery cannot begin its next pass until the read worker has processed Cutoff
    // and cancelled finalization on the queued reappearance evidence.
    loop {
        if matches!(
            pipeline
                .discovery
                .recv_timeout(LIMIT)
                .expect("discovery pass after cutoff"),
            DiscoveryEvent::Pass
        ) {
            break;
        }
    }
    let _ = pipeline.files_snapshot();

    // Appending new data to the reappeared file must be delivered on the still-Active record.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&fixture.path)
        .unwrap()
        .write_all(b"line-2\n")
        .unwrap();
    clock.send_modify(|now| *now += Duration::from_millis(50));
    pipeline.next("line-2").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 14);
    assert!(
        pipeline.finalized.try_recv().is_err(),
        "reappeared file must not be finalized"
    );

    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let state = store.state().unwrap();
    assert_eq!(state.records().len(), 1);
    let rec = state.records().next().unwrap();
    assert_eq!(rec.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(rec.committed_offset, 14);
}

/// Scenario: an already-rotating file with a waiting replacement is truncated in place during `rotate_wait` under `limits.max_open_files: 1`, leaving an unterminated post-truncate tail.
/// Guarantees: the truncate reset carries disappearance evidence and the rotation descriptor pin into epoch 2, preventing eviction by the replacement reader, flushing the unterminated tail at fresh permanent EOF, finalizing epoch 2, and then delivering the replacement file.
#[test]
fn truncate_read_new_on_rotating_file_preserves_pin_under_single_descriptor_limit() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"before-01234567890123456789\n");
    let clock = fixture.clock();
    fixture.config["limits"] = serde_json::json!({"max_open_files": 1});
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] =
        serde_json::json!({"on_truncate": "read_new", "rotate_wait": "10s"});
    let meta1 = std::fs::metadata(&fixture.path).unwrap();
    let loc1 = cp::Locator::PosixDevIno {
        dev: meta1.dev(),
        ino: meta1.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);

    pipeline
        .next("before-01234567890123456789")
        .reply
        .send(true)
        .unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 28);
    pipeline.eof.recv_timeout(LIMIT).expect("EOF before rotate");

    // Rename out of include and create replacement while max_open_files is 1.
    let outside = fixture.temp.path().join("outside.log");
    std::fs::rename(&fixture.path, &outside).unwrap();
    std::fs::write(&fixture.path, b"replacement-1\n").unwrap();
    let meta2 = std::fs::metadata(&fixture.path).unwrap();
    let loc2 = cp::Locator::PosixDevIno {
        dev: meta2.dev(),
        ino: meta2.ino(),
    };

    // Wait until disappearance is confirmed and the rotated file holds the only pinned slot,
    // while the replacement is admitted and waiting on descriptor capacity.
    let old_file_id = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("disappearance confirmed on rotating file");
    let deadline = Instant::now() + LIMIT;
    while pipeline.registered_files().0.len() < 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for replacement admission"
        );
        std::thread::yield_now();
    }
    assert!(
        pipeline.received.is_empty(),
        "pinned rotated descriptor must block replacement under max_open_files=1"
    );

    // Drain stale EOF notifications before truncating the rotated inode below its committed offset
    // with an unterminated post-truncate tail.
    while pipeline.file_eof.try_recv().is_ok() {}
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&outside)
            .unwrap();
        f.write_all(b"post-trunc").unwrap();
        f.sync_all().unwrap();
    }
    // Advance the synthetic clock past the 20ms EOF reprobe interval (still well under 10s rotate_wait).
    clock.send_modify(|now| *now += Duration::from_millis(50));

    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("truncate reset on rotating file"),
        2
    );
    // Wait until epoch 2 reads the post-truncate tail and reaches a fresh EOF before advancing clock.
    let _ = pipeline
        .file_eof
        .recv_timeout(LIMIT)
        .expect("fresh EOF on post-truncate epoch");
    // The old EOF interval was cleared, so rotate_wait must not have fired immediately.
    assert!(
        pipeline.finalized.try_recv().is_err(),
        "reset generation must observe a fresh rotate_wait interval"
    );

    clock.send_modify(|now| *now += Duration::from_secs(11));
    pipeline.next("post-trunc").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 10);
    assert_eq!(
        pipeline
            .finalized
            .recv_timeout(LIMIT)
            .expect("rotating file finalized after flushing post-truncate tail"),
        old_file_id
    );

    // Once the rotated handle retires and releases its pin, the waiting replacement runs.
    pipeline.next("replacement-1").reply.send(true).unwrap();
    assert_eq!(pipeline.applied.recv_timeout(LIMIT).unwrap(), 14);

    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let state = store.state().unwrap();
    let old_rec = state
        .records()
        .find(|r| r.locator == loc1)
        .expect("finalized old record");
    assert_eq!(
        old_rec.lifecycle_state,
        cp::LifecycleState::RotatedFinalized
    );
    assert_eq!(old_rec.file_epoch, 2);
    assert_eq!(old_rec.committed_offset, 10);
    let new_rec = state
        .records()
        .find(|r| r.locator == loc2)
        .expect("active replacement record");
    assert_eq!(new_rec.lifecycle_state, cp::LifecycleState::Active);
    assert_eq!(new_rec.committed_offset, 14);
}

/// Scenario: Under `batch.max_in_flight: 2`, a busy sibling file has queued records while another file enters `Truncating` and later `Finalizing`.
/// Guarantees: Lifecycle barriers quiesce normal source work while draining the retained delivery window so the busy sibling cannot refill the window and starve truncate reset or rotation finalization.
#[test]
fn multi_in_flight_lifecycle_barriers_quiesce_busy_sibling() {
    use otel_arrow_dfe_filelog_checkpoint as cp;
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;

    let mut fixture = Fixture::new(b"target-initial-long-record\n");
    fixture.multifile();
    let clock = fixture.clock();
    fixture.config["batch"]["max_records"] = 1.into();
    fixture.config["batch"]["max_in_flight"] = 2.into();
    fixture.config["reader"] = serde_json::json!({"eof_reprobe_interval": "20ms"});
    fixture.config["discovery"] = serde_json::json!({"reconcile_interval": "100ms"});
    fixture.config["rotation"] =
        serde_json::json!({"on_truncate": "read_new", "rotate_wait": "10s"});
    let busy = fixture.temp.path().join("busy.log");
    std::fs::write(&busy, b"b0\n").unwrap();
    let target_meta = std::fs::metadata(&fixture.path).unwrap();
    let target_loc = cp::Locator::PosixDevIno {
        dev: target_meta.dev(),
        ino: target_meta.ino(),
    };
    let pipeline = Pipeline::start(&fixture, None);

    // Deliver and commit initial lines from both files.
    let mut initial = Vec::new();
    for _ in 0..2 {
        let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
        initial.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    initial.sort();
    assert_eq!(initial, vec!["b0", "target-initial-long-record"]);
    pipeline.wait_for_file_eofs(2);

    // Phase 1: Truncating barrier with busy sibling under max_in_flight=2.
    // Fill the 2-slot delivery window from busy.log first so target.log is guaranteed
    // to detect truncation while the window is non-empty and busy.log still has queued lines.
    append_file(&busy, b"b1\nb2\nb3\nb4\nb5\nb6\n");
    clock.send_modify(|now| *now += Duration::from_millis(50));
    let rx1 = pipeline.received.recv_timeout(LIMIT).unwrap();
    let rx2 = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(rx1.body, "b1");
    assert_eq!(rx2.body, "b2");
    assert_eq!(pipeline.retained_item_counts(), vec![1, 1]);

    // Truncate target.log while the delivery window is full, then advance the EOF reprobe clock.
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&fixture.path)
            .unwrap();
        f.write_all(b"t1\n").unwrap();
        f.sync_all().unwrap();
    }
    clock.send_modify(|now| *now += Duration::from_millis(50));

    // Ack one batch at a time while holding the second slot. At most one extra busy batch can
    // slip in before target.log takes its scheduler turn and latches Truncating; after that,
    // quiescing keeps retained_item_counts at [1] instead of letting busy.log refill slot 2.
    let mut held = std::collections::VecDeque::from([rx1, rx2]);
    let mut seen_phase1 = Vec::new();
    let mut quiesced_at_one = false;
    for _ in 0..3 {
        let front = held.pop_front().expect("held batch");
        seen_phase1.push(front.body);
        front.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
        // Synchronize with the worker loop: if busy.log were not quiesced, it would immediately
        // refill the freed second in-flight slot before answering InspectRetained.
        let retained = pipeline.retained_item_counts();
        if retained == vec![1] && pipeline.received.is_empty() {
            quiesced_at_one = true;
            break;
        }
        held.push_back(pipeline.received.recv_timeout(LIMIT).unwrap());
    }
    assert!(
        quiesced_at_one,
        "Truncating barrier must quiesce busy sibling before draining all queued busy lines"
    );

    // Release the single held batch so the window empties and truncate reset completes.
    let last_held = held.pop_front().expect("single held batch");
    seen_phase1.push(last_held.body);
    last_held.reply.send(true).unwrap();
    let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    assert_eq!(
        pipeline
            .truncated_reset
            .recv_timeout(LIMIT)
            .expect("truncate reset completes under busy sibling"),
        2
    );
    while seen_phase1.len() < 7 {
        let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
        seen_phase1.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    seen_phase1.sort();
    assert_eq!(seen_phase1, vec!["b1", "b2", "b3", "b4", "b5", "b6", "t1"]);

    // Phase 2: Finalizing barrier with busy sibling under max_in_flight=2.
    while pipeline.file_eof.try_recv().is_ok() {}
    let outside = fixture.temp.path().join("outside.bak");
    std::fs::rename(&fixture.path, &outside).unwrap();
    let target_id = pipeline
        .disappearance_confirmed
        .recv_timeout(LIMIT)
        .expect("target disappearance confirmed");

    // Append an unterminated tail to the rotated file and wait specifically for the rotated
    // reader's EOF after reading the tail (not busy.log's EOF) before advancing rotate_wait.
    let _ = pipeline.registered_files();
    while pipeline.file_eof.try_recv().is_ok() {}
    append_file(&outside, b"tail-final");
    clock.send_modify(|now| *now += Duration::from_millis(50));
    loop {
        let path = pipeline
            .file_eof
            .recv_timeout(LIMIT)
            .expect("rotated file EOF after tail");
        if path == fixture.path {
            break;
        }
    }

    // Fill the 2-slot window from busy.log while queuing more busy lines behind it.
    append_file(&busy, b"c1\nc2\nc3\nc4\nc5\nc6\n");
    clock.send_modify(|now| *now += Duration::from_millis(50));
    let cx1 = pipeline.received.recv_timeout(LIMIT).unwrap();
    let cx2 = pipeline.received.recv_timeout(LIMIT).unwrap();
    assert_eq!(cx1.body, "c1");
    assert_eq!(cx2.body, "c2");
    assert_eq!(pipeline.retained_item_counts(), vec![1, 1]);

    // Advance past rotate_wait while the window is full, then drain one batch at a time
    // until target.log reaches Finalizing and quiesces busy.log at [1].
    clock.send_modify(|now| *now += Duration::from_secs(11));
    let mut held2 = std::collections::VecDeque::from([cx1, cx2]);
    let mut seen_phase2 = Vec::new();
    let mut quiesced_finalizing = false;
    for _ in 0..4 {
        let front = held2.pop_front().expect("held batch");
        seen_phase2.push(front.body);
        front.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
        let retained = pipeline.retained_item_counts();
        if retained == vec![1] && pipeline.received.is_empty() {
            quiesced_finalizing = true;
            break;
        }
        held2.push_back(pipeline.received.recv_timeout(LIMIT).unwrap());
    }
    assert!(
        quiesced_finalizing,
        "Finalizing barrier must quiesce busy sibling before draining all queued busy lines"
    );

    // Release the held batch; target.log must flush its unterminated tail and finalize cleanly.
    let last_held2 = held2.pop_front().expect("single held batch");
    seen_phase2.push(last_held2.body);
    last_held2.reply.send(true).unwrap();
    let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();

    while seen_phase2.len() < 7 {
        let batch = pipeline.received.recv_timeout(LIMIT).unwrap();
        seen_phase2.push(batch.body);
        batch.reply.send(true).unwrap();
        let _ = pipeline.applied.recv_timeout(LIMIT).unwrap();
    }
    assert_eq!(
        pipeline
            .finalized
            .recv_timeout(LIMIT)
            .expect("rotated file finalized under busy sibling"),
        target_id
    );
    seen_phase2.sort();
    assert_eq!(
        seen_phase2,
        vec!["c1", "c2", "c3", "c4", "c5", "c6", "tail-final"]
    );

    pipeline.shutdown();
    pipeline.join();
    let store = fixture.open_store();
    let state = store.state().unwrap();
    let finalized = state
        .records()
        .find(|r| r.locator == target_loc)
        .expect("finalized target record");
    assert_eq!(
        finalized.lifecycle_state,
        cp::LifecycleState::RotatedFinalized
    );
    assert_eq!(finalized.file_epoch, 2);
    assert_eq!(finalized.committed_offset, 13);
}
