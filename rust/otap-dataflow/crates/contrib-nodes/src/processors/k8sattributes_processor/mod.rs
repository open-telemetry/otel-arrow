// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Dynamic Kubernetes Pod Metadata Processor (`k8sattributes`).
//!
//! Enriches incoming OTAP telemetry (logs, metrics, and traces) with Kubernetes pod metadata
//! (`k8s.namespace.name`, `k8s.pod.name`, `k8s.pod.uid`, `k8s.container.name`, `k8s.node.name`,
//! workload owner references, and configured pod labels) backed by a lightweight background
//! kubelet `/pods` JSON poller and in-memory snapshot cache.
//!
//! No network I/O is performed on the per-batch hot path. Cache misses and unreachable kubelet
//! endpoints degrade gracefully by passing telemetry through untouched.

otel_arrow_dfe_telemetry::otel_component_scope!(
    urn = K8S_ATTRIBUTES_PROCESSOR_URN,
    target = "otel.processor.k8sattributes",
);

mod config;
mod enrich;
mod kubelet;
mod metrics;

pub use config::{Config, ExtractConfig, LabelsConfig, PodAssociationConfig, PodAssociationSource};

use async_trait::async_trait;
use enrich::enrich_otap_batch;
use kubelet::{KubeletPoller, PodCache, build_http_client};
use linkme::distributed_slice;
use metrics::K8sAttributesMetrics;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::validation::deserialize_typed_config;
use otel_arrow_dfe_engine::config::ProcessorConfig;
use otel_arrow_dfe_engine::context::PipelineContext;
use otel_arrow_dfe_engine::control::{NackMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::local::processor as local;
use otel_arrow_dfe_engine::message::Message;
use otel_arrow_dfe_engine::node::NodeId;
use otel_arrow_dfe_engine::process_duration::ComputeDuration;
use otel_arrow_dfe_engine::processor::ProcessorWrapper;
use otel_arrow_dfe_engine::{
    ConsumerEffectHandlerExtension, MessageSourceLocalEffectHandlerExtension,
};
use otel_arrow_dfe_otap::OTAP_PROCESSOR_FACTORIES;
use otel_arrow_dfe_otap::pdata::{OtapPdata, OtapPdataUpdateCause, PdataEffectHandlerExtension};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// URN identifier for the Kubernetes Attributes Processor.
pub const K8S_ATTRIBUTES_PROCESSOR_URN: &str = "urn:otel:processor:k8sattributes";

/// Processor that enriches OTAP resource attributes from a periodic kubelet `/pods` cache.
pub struct K8sAttributesProcessor {
    config: Config,
    cache: PodCache,
    pending_poller: Option<KubeletPoller>,
    poller_handle: Option<(watch::Sender<bool>, JoinHandle<()>)>,
    stopped: bool,
    metrics: K8sAttributesMetrics,
    compute_duration: ComputeDuration,
}

impl Drop for K8sAttributesProcessor {
    fn drop(&mut self) {
        self.abort_poller();
    }
}

impl K8sAttributesProcessor {
    /// Creates a new `K8sAttributesProcessor` from JSON configuration.
    pub fn from_config(pipeline_ctx: PipelineContext, config: &Value) -> Result<Self, ConfigError> {
        let cfg: Config = deserialize_typed_config(config)?;
        Self::new(pipeline_ctx, cfg)
    }

    /// Creates a new `K8sAttributesProcessor` from a typed `Config`.
    pub fn new(pipeline_ctx: PipelineContext, config: Config) -> Result<Self, ConfigError> {
        config.validate()?;
        let endpoint = config.resolve_kubelet_endpoint()?;
        let client = build_http_client(&config)?;

        let cache = PodCache::new();
        let poller = KubeletPoller::new(
            client,
            endpoint,
            config.token_file.clone(),
            config.refresh_interval,
            config.extract.clone(),
            cache.clone(),
        );

        // Always defer spawning until `process()` runs inside the pipeline's runtime task so the
        // poller never binds to a caller/controller runtime.
        Ok(Self {
            config,
            cache,
            pending_poller: Some(poller),
            poller_handle: None,
            stopped: false,
            metrics: K8sAttributesMetrics::new(&pipeline_ctx),
            compute_duration: ComputeDuration::new(&pipeline_ctx),
        })
    }

    fn ensure_poller_started(&mut self) {
        if self.stopped {
            return;
        }
        if let Some(poller) = self.pending_poller.take() {
            self.poller_handle = Some(poller.spawn());
        }
    }

    fn abort_poller(&mut self) {
        self.stopped = true;
        self.pending_poller = None;
        if let Some((shutdown_tx, handle)) = self.poller_handle.take() {
            let _ = shutdown_tx.send(true);
            handle.abort();
        }
    }

    async fn shutdown_poller(&mut self, deadline: std::time::Instant) {
        self.stopped = true;
        self.pending_poller = None;
        if let Some((shutdown_tx, mut handle)) = self.poller_handle.take() {
            let _ = shutdown_tx.send(true);
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if tokio::time::timeout(remaining, &mut handle).await.is_err() {
                handle.abort();
                let _ = handle.await;
            }
        }
    }

    fn sync_poller_metrics(&mut self) {
        let (successes, failures) = self.cache.stats().take_deltas();
        self.metrics.add_refresh_successes(successes);
        self.metrics.add_refresh_failures(failures);
    }

    #[cfg(test)]
    fn subscribe_refreshes(&self) -> watch::Receiver<u64> {
        self.cache.subscribe_refreshes()
    }
}

/// Factory function to create a Kubernetes Attributes Processor.
pub fn create_k8sattributes_processor(
    pipeline_ctx: PipelineContext,
    node: NodeId,
    node_config: Arc<NodeUserConfig>,
    processor_config: &ProcessorConfig,
) -> Result<ProcessorWrapper<OtapPdata>, ConfigError> {
    let processor = K8sAttributesProcessor::from_config(pipeline_ctx, &node_config.config)?;
    Ok(ProcessorWrapper::local(
        processor,
        node,
        node_config,
        processor_config,
    ))
}

/// Register `K8sAttributesProcessor` as an OTAP processor factory.
#[allow(unsafe_code)]
#[otel_arrow_dfe_engine::component_inventory(
    category = Processor,
    description = "Enriches telemetry with Kubernetes pod metadata polled from kubelet /pods",
    attributes(
        remote_port = "10250",
        protocol = "HTTP",
        auth = "bearer_token",
        filesystem_access = "READ_ONLY",
        feature_flag = "k8sattributes"
    )
)]
#[distributed_slice(OTAP_PROCESSOR_FACTORIES)]
pub static K8S_ATTRIBUTES_PROCESSOR_FACTORY: otel_arrow_dfe_engine::ProcessorFactory<OtapPdata> =
    otel_arrow_dfe_engine::ProcessorFactory {
        name: K8S_ATTRIBUTES_PROCESSOR_URN,
        create:
            |pipeline_ctx: PipelineContext,
             node: NodeId,
             node_config: Arc<NodeUserConfig>,
             proc_cfg: &ProcessorConfig,
             _capabilities: &otel_arrow_dfe_engine::capability::registry::Capabilities| {
                create_k8sattributes_processor(pipeline_ctx, node, node_config, proc_cfg)
            },
        context_declarations: None,
        wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: |config| {
            let parsed: Config = deserialize_typed_config(config)?;
            parsed.validate()
        },
    };

#[async_trait(?Send)]
impl local::Processor<OtapPdata> for K8sAttributesProcessor {
    async fn process(
        &mut self,
        msg: Message<OtapPdata>,
        effect_handler: &mut local::EffectHandler<OtapPdata>,
    ) -> Result<(), EngineError> {
        match msg {
            Message::Control(control) => match control {
                NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                } => {
                    self.ensure_poller_started();
                    self.sync_poller_metrics();
                    let _ = self.metrics.report(&mut metrics_reporter);
                    self.compute_duration.report(&mut metrics_reporter);
                    Ok(())
                }
                NodeControlMsg::Shutdown { deadline, .. } => {
                    self.shutdown_poller(deadline).await;
                    Ok(())
                }
                _ => {
                    self.ensure_poller_started();
                    Ok(())
                }
            },
            Message::PData(pdata) => {
                self.ensure_poller_started();

                let snapshot = self.cache.snapshot();
                let association = &self.config.pod_association;
                let compute_duration = &self.compute_duration;

                match effect_handler
                    .update_otap(pdata, |records| {
                        effect_handler.timed(compute_duration, || {
                            enrich_otap_batch(records, &snapshot, association)
                        })
                    })
                    .await
                {
                    Ok((updated_pdata, stats)) => {
                        self.metrics.add_cache_hits(stats.cache_hits);
                        self.metrics.add_cache_misses(stats.cache_misses);
                        effect_handler
                            .send_message_with_source_node(updated_pdata.into_pdata())
                            .await
                            .map_err(Into::into)
                    }
                    Err(error) => {
                        let (cause, pdata) = error.into_parts();
                        let reason = match cause {
                            OtapPdataUpdateCause::Decode(err) => err.to_string(),
                            OtapPdataUpdateCause::Update(err) => err.to_string(),
                        };
                        effect_handler
                            .notify_nack(NackMsg::new_permanent(reason, pdata))
                            .await?;
                        Ok(())
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use bytes::BytesMut;
    use otel_arrow_dfe_engine::Interests;
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::{
        NodeControlMsg, PipelineCompletionMsg, pipeline_completion_msg_channel,
    };
    use otel_arrow_dfe_engine::testing::{node::test_node, processor::TestRuntime};
    use otel_arrow_dfe_otap::testing::{TestCallData, next_nack};
    use otel_arrow_dfe_pdata::TryIntoWithOptions;
    use otel_arrow_dfe_pdata::otlp::OtlpProtoBytes;
    use otel_arrow_dfe_pdata::proto::opentelemetry::{
        collector::logs::v1::ExportLogsServiceRequest,
        common::v1::{AnyValue, InstrumentationScope, KeyValue},
        logs::v1::{LogRecord, ResourceLogs, ScopeLogs, SeverityNumber},
        resource::v1::Resource,
    };
    use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
    use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
    use prost::Message as ProstMessage;
    use serde_json::json;
    use std::collections::HashMap;
    use std::net::TcpListener as StdTcpListener;
    use std::sync::RwLock;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;

    const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Clone)]
    struct MockKubeletState {
        response: Arc<RwLock<(u64, StatusCode, String)>>,
        expected_auth: Option<String>,
        requests: Arc<AtomicU64>,
        // Publishes `(body_version, request_seq)` whenever a request reads a given body version.
        served_version_req: Arc<watch::Sender<(u64, u64)>>,
    }

    impl MockKubeletState {
        fn new(status: StatusCode, body: String, expected_auth: Option<String>) -> Self {
            let (served_version_req, _) = watch::channel((0, 0));
            Self {
                response: Arc::new(RwLock::new((1, status, body))),
                expected_auth,
                requests: Arc::new(AtomicU64::new(0)),
                served_version_req: Arc::new(served_version_req),
            }
        }

        fn update_body(&self, version: u64, status: StatusCode, body: String) {
            *self.response.write().expect("response write lock") = (version, status, body);
        }

        fn subscribe_served(&self) -> watch::Receiver<(u64, u64)> {
            self.served_version_req.subscribe()
        }
    }

    async fn mock_pods_handler(
        State(state): State<MockKubeletState>,
        headers: HeaderMap,
    ) -> (StatusCode, String) {
        let req_seq = state.requests.fetch_add(1, Ordering::SeqCst) + 1;
        let (version, status, body) = state.response.read().expect("response lock").clone();
        let _ = state.served_version_req.send((version, req_seq));
        if let Some(expected) = &state.expected_auth {
            let actual = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if actual != expected {
                return (StatusCode::UNAUTHORIZED, "unauthorized".to_string());
            }
        }
        (status, body)
    }

    fn bind_ephemeral_listener() -> (StdTcpListener, std::net::SocketAddr) {
        let listener = StdTcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let addr = listener.local_addr().expect("local addr");
        (listener, addr)
    }

    struct MockKubeletServer {
        shutdown_tx: Option<oneshot::Sender<()>>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockKubeletServer {
        fn spawn(listener: StdTcpListener, state: MockKubeletState) -> Self {
            let app = Router::new()
                .route("/pods", get(mock_pods_handler))
                .with_state(state);
            let tokio_listener =
                tokio::net::TcpListener::from_std(listener).expect("convert std tcp listener");
            let (shutdown_tx, shutdown_rx) = oneshot::channel();
            let handle = tokio::task::spawn_local(async move {
                let _ = axum::serve(tokio_listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = shutdown_rx.await;
                    })
                    .await;
            });
            Self {
                shutdown_tx: Some(shutdown_tx),
                handle: Some(handle),
            }
        }

        async fn shutdown(mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(mut handle) = self.handle.take() {
                match tokio::time::timeout(TEST_WAIT_TIMEOUT, &mut handle).await {
                    Ok(join_res) => join_res.expect("mock kubelet server panicked"),
                    Err(_) => {
                        handle.abort();
                        let _ = handle.await;
                        panic!("timed out waiting for mock kubelet server shutdown");
                    }
                }
            }
        }
    }

    impl Drop for MockKubeletServer {
        fn drop(&mut self) {
            if let Some(tx) = self.shutdown_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.handle.take() {
                handle.abort();
            }
        }
    }

    fn create_test_processor(
        cfg: Value,
        node_name: &'static str,
        rt: &TestRuntime<OtapPdata>,
    ) -> (ProcessorWrapper<OtapPdata>, watch::Receiver<u64>) {
        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let mut node_config = NodeUserConfig::new_processor_config(K8S_ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let processor = K8sAttributesProcessor::from_config(pipeline_ctx, &node_config.config)
            .expect("create processor");
        let refresh_rx = processor.subscribe_refreshes();
        let wrapper = ProcessorWrapper::local(
            processor,
            test_node(node_name),
            Arc::new(node_config),
            rt.config(),
        );
        (wrapper, refresh_rx)
    }

    async fn wait_for_refresh(refresh_rx: &mut watch::Receiver<u64>, target: u64) {
        let res =
            tokio::time::timeout(TEST_WAIT_TIMEOUT, refresh_rx.wait_for(|&seq| seq >= target))
                .await
                .map(|inner| inner.map(|g| *g));
        match res {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("refresh watch closed before reaching {target}: {e}"),
            Err(_) => panic!(
                "timed out waiting for refresh_seq >= {target} (last observed: {})",
                *refresh_rx.borrow()
            ),
        }
    }

    async fn wait_for_served_version(
        served_rx: &mut watch::Receiver<(u64, u64)>,
        target_version: u64,
    ) -> u64 {
        let res = tokio::time::timeout(
            TEST_WAIT_TIMEOUT,
            served_rx.wait_for(|&(ver, _)| ver >= target_version),
        )
        .await
        .map(|inner| inner.map(|g| g.1));
        match res {
            Ok(Ok(req_seq)) => req_seq,
            Ok(Err(e)) => panic!("served version watch closed before {target_version}: {e}"),
            Err(_) => panic!(
                "timed out waiting for mock kubelet to serve version >= {target_version} (last: {:?})",
                *served_rx.borrow()
            ),
        }
    }

    fn encode_logs(req: ExportLogsServiceRequest) -> OtapPdata {
        let mut bytes = BytesMut::new();
        req.encode(&mut bytes).expect("encode logs");
        OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(bytes.freeze()).into())
    }

    fn decode_logs(pdata: OtapPdata) -> ExportLogsServiceRequest {
        let otlp_bytes: OtlpProtoBytes = pdata
            .payload()
            .try_into_with_default()
            .expect("convert otap to otlp");
        let bytes = match otlp_bytes {
            OtlpProtoBytes::ExportLogsRequest(b) => b,
            other => panic!("unexpected otlp variant: {other:?}"),
        };
        ExportLogsServiceRequest::decode(bytes.as_ref()).expect("decode otlp logs")
    }

    fn resource_attrs_map(rl: &ResourceLogs) -> HashMap<String, AnyValue> {
        let mut attrs = HashMap::new();
        if let Some(r) = rl.resource.as_ref() {
            for kv in &r.attributes {
                if let Some(v) = kv.value.clone() {
                    let prev = attrs.insert(kv.key.clone(), v);
                    assert!(
                        prev.is_none(),
                        "duplicate resource attribute key: {}",
                        kv.key
                    );
                }
            }
        }
        attrs
    }

    fn log_bodies(rl: &ResourceLogs) -> Vec<String> {
        rl.scope_logs
            .iter()
            .flat_map(|sl| sl.log_records.iter())
            .filter_map(|lr| match lr.body.as_ref() {
                Some(AnyValue {
                    value:
                        Some(
                            otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(s),
                        ),
                }) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// Scenario: Validating static configuration JSON via `K8S_ATTRIBUTES_PROCESSOR_FACTORY`.
    /// Guarantees: Default and valid explicit endpoints succeed while unknown fields are rejected.
    #[test]
    fn test_factory_validate_config() {
        (K8S_ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&json!({
            "refresh_interval": "30s"
        }))
        .expect("default config validates");

        (K8S_ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&json!({
            "kubelet_endpoint": "https://10.0.0.5:10250/pods",
            "refresh_interval": "30s"
        }))
        .expect("explicit endpoint config validates");

        let err = (K8S_ATTRIBUTES_PROCESSOR_FACTORY.validate_config)(&json!({
            "kubelet_endpoint": "http://127.0.0.1:10255/pods",
            "unknown_field": 123
        }))
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    /// Scenario: Enriching a multi-pod `filelog`-style batch with bearer token auth against a mock
    /// kubelet `/pods` server.
    /// Guarantees: Mixed logs split cleanly by `resource.id` with each log body paired to its pod's
    /// metadata, allowlisted labels are emitted without duplicates, and positive cache/refresh
    /// metrics report and drain cleanly.
    #[test]
    fn test_end_to_end_enrichment_log_file_path_and_multi_pod_split() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let token_file = tempfile::NamedTempFile::new().expect("create temp token file");
        std::fs::write(token_file.path(), "secret-k8s-sa-token\n").expect("write token");

        let pods_json = json!({
            "kind": "PodList",
            "items": [
                {
                    "metadata": {
                        "name": "frontend-7d4b8c9f5b-abcde",
                        "namespace": "prod",
                        "uid": "uid-frontend-1",
                        "labels": {
                            "app": "frontend",
                            "tier": "web",
                            "ignored": "skip-me"
                        },
                        "ownerReferences": [{
                            "kind": "ReplicaSet",
                            "name": "frontend-7d4b8c9f5b",
                            "controller": true
                        }]
                    },
                    "spec": { "nodeName": "gke-node-1" }
                },
                {
                    "metadata": {
                        "name": "db-0",
                        "namespace": "storage",
                        "uid": "uid-db-0",
                        "labels": {
                            "app": "postgres"
                        },
                        "ownerReferences": [{
                            "kind": "StatefulSet",
                            "name": "db",
                            "controller": true
                        }]
                    },
                    "spec": { "nodeName": "gke-node-1" }
                }
            ]
        })
        .to_string();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(
            StatusCode::OK,
            pods_json,
            Some("Bearer secret-k8s-sa-token".to_string()),
        );

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": token_file.path().to_str().expect("utf8 path"),
            "refresh_interval": "5s",
            "extract": {
                "pod_uid": true,
                "node_name": true,
                "owner_references": true,
                "labels": {
                    "prefix": "k8s.pod.label.",
                    "allowlist": ["app", "tier"]
                }
            }
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) = create_test_processor(cfg, "k8sattributes-test", &rt);
        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = MockKubeletServer::spawn(listener, state_for_test.clone());

                // Kick off the background poller via a TimerTick control message and wait for initial sync.
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_refresh(&mut refresh_rx, 1).await;

                // Single ResourceLogs containing two log records from two different pods
                // (mirroring multi-file batches emitted by `filelog_receiver`).
                let input = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
                    Resource {
                        attributes: vec![
                            KeyValue::new("cluster.name", AnyValue::new_string("gke-us-central1")),
                            KeyValue::new("host.cpu.count", AnyValue::new_int(8)),
                        ],
                        ..Default::default()
                    },
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(1u64)
                                .severity_number(SeverityNumber::Info)
                                .body(AnyValue::new_string("frontend log"))
                                .attributes(vec![KeyValue::new(
                                    "log.file.path",
                                    AnyValue::new_string(
                                        "/var/log/containers/frontend-7d4b8c9f5b-abcde_prod_envoy-proxy-deadbeef0123.log",
                                    ),
                                )])
                                .finish(),
                            LogRecord::build()
                                .time_unix_nano(2u64)
                                .severity_number(SeverityNumber::Info)
                                .body(AnyValue::new_string("db log"))
                                .attributes(vec![KeyValue::new(
                                    "log.file.path",
                                    AnyValue::new_string(
                                        "/var/log/pods/storage_db-0_uid-db-0/postgres/0.log",
                                    ),
                                )])
                                .finish(),
                        ],
                    )],
                )]);

                ctx.process(Message::PData(encode_logs(input)))
                    .await
                    .expect("process batch");

                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 1);
                let decoded = decode_logs(out.into_iter().next().expect("one output"));
                assert_eq!(decoded.resource_logs.len(), 2);

                let by_pod: HashMap<String, (HashMap<String, AnyValue>, Vec<String>)> = decoded
                    .resource_logs
                    .iter()
                    .map(|rl| {
                        let attrs = resource_attrs_map(rl);
                        let pod = match attrs.get("k8s.pod.name") {
                            Some(AnyValue {
                                value: Some(otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::any_value::Value::StringValue(s)),
                            }) => s.clone(),
                            other => panic!("missing k8s.pod.name: {other:?}"),
                        };
                        (pod, (attrs, log_bodies(rl)))
                    })
                    .collect();

                let (fe, fe_bodies) = by_pod
                    .get("frontend-7d4b8c9f5b-abcde")
                    .expect("frontend resource");
                assert_eq!(fe_bodies, &vec!["frontend log".to_string()]);
                assert_eq!(fe.get("cluster.name"), Some(&AnyValue::new_string("gke-us-central1")));
                assert_eq!(fe.get("host.cpu.count"), Some(&AnyValue::new_int(8)));
                assert_eq!(fe.get("k8s.namespace.name"), Some(&AnyValue::new_string("prod")));
                assert_eq!(fe.get("k8s.container.name"), Some(&AnyValue::new_string("envoy-proxy")));
                assert_eq!(fe.get("k8s.pod.uid"), Some(&AnyValue::new_string("uid-frontend-1")));
                assert_eq!(fe.get("k8s.node.name"), Some(&AnyValue::new_string("gke-node-1")));
                assert_eq!(
                    fe.get("k8s.replicaset.name"),
                    Some(&AnyValue::new_string("frontend-7d4b8c9f5b"))
                );
                assert_eq!(fe.get("k8s.deployment.name"), Some(&AnyValue::new_string("frontend")));
                assert_eq!(fe.get("k8s.pod.label.app"), Some(&AnyValue::new_string("frontend")));
                assert_eq!(fe.get("k8s.pod.label.tier"), Some(&AnyValue::new_string("web")));
                assert!(!fe.contains_key("k8s.pod.label.ignored"));

                let (db, db_bodies) = by_pod.get("db-0").expect("db resource");
                assert_eq!(db_bodies, &vec!["db log".to_string()]);
                assert_eq!(db.get("cluster.name"), Some(&AnyValue::new_string("gke-us-central1")));
                assert_eq!(db.get("k8s.namespace.name"), Some(&AnyValue::new_string("storage")));
                assert_eq!(db.get("k8s.container.name"), Some(&AnyValue::new_string("postgres")));
                assert_eq!(db.get("k8s.pod.uid"), Some(&AnyValue::new_string("uid-db-0")));
                assert_eq!(db.get("k8s.statefulset.name"), Some(&AnyValue::new_string("db")));
                assert_eq!(db.get("k8s.pod.label.app"), Some(&AnyValue::new_string("postgres")));

                // Verify positive telemetry counters report and drain across consecutive collects.
                let (metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(8);
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect telemetry");
                let snapshots: Vec<_> = metrics_rx.try_iter().collect();
                let cache_hit = snapshots
                    .iter()
                    .find(|s| {
                        s.descriptor().name == "processor.k8sattributes.cache"
                            && s.measurement_attribute_value("result") == Some("hit")
                    })
                    .expect("cache hit snapshot");
                assert_eq!(cache_hit.get_metrics()[0].to_u64_lossy(), 2);
                let refresh_ok = snapshots
                    .iter()
                    .find(|s| {
                        s.descriptor().name == "processor.k8sattributes"
                            && s.measurement_attribute_value("outcome") == Some("success")
                    })
                    .expect("refresh success snapshot");
                assert!(refresh_ok.get_metrics()[0].to_u64_lossy() >= 1);

                // Second collection with no new activity reports zero new cache lookups.
                let (metrics_rx2, metrics_reporter2) = MetricsReporter::create_new_and_receiver(8);
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: metrics_reporter2,
                }))
                .await
                .expect("second collect telemetry");
                let snapshots2: Vec<_> = metrics_rx2.try_iter().collect();
                let cache_hit2 = snapshots2.iter().find(|s| {
                    s.descriptor().name == "processor.k8sattributes.cache"
                        && s.measurement_attribute_value("result") == Some("hit")
                });
                assert!(
                    cache_hit2.is_none_or(|s| s.get_metrics()[0].to_u64_lossy() == 0),
                    "expected zero delta on second collect"
                );

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.shutdown().await;
            })
            .validate(|_| async move {});
    }

    /// Scenario: Enriching logs already carrying `k8s.namespace.name` and `k8s.pod.name` with
    /// `extract.labels.all = true`.
    /// Guarantees: DaemonSet metadata, pod UID, node name, and all pod labels are attached while
    /// preserving non-string resource attributes.
    #[test]
    fn test_end_to_end_enrichment_from_existing_resource_attributes() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let pods_json = json!({
            "kind": "PodList",
            "items": [{
                "metadata": {
                    "name": "node-exporter-xyz",
                    "namespace": "monitoring",
                    "uid": "uid-ds-99",
                    "labels": { "component": "metrics" },
                    "ownerReferences": [{
                        "kind": "DaemonSet",
                        "name": "node-exporter",
                        "controller": true
                    }]
                },
                "spec": { "nodeName": "node-42" }
            }]
        })
        .to_string();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(StatusCode::OK, pods_json, None);

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "5s",
            "extract": {
                "labels": {
                    "all": true
                }
            }
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) =
            create_test_processor(cfg, "k8sattributes-res-attrs-test", &rt);
        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = MockKubeletServer::spawn(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_refresh(&mut refresh_rx, 1).await;

                let input = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
                    Resource {
                        attributes: vec![
                            KeyValue::new("k8s.namespace.name", AnyValue::new_string("monitoring")),
                            KeyValue::new(
                                "k8s.pod.name",
                                AnyValue::new_string("node-exporter-xyz"),
                            ),
                            KeyValue::new("keep.bool", AnyValue::new_bool(true)),
                        ],
                        ..Default::default()
                    },
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(1u64)
                                .severity_number(SeverityNumber::Info)
                                .body(AnyValue::new_string("hello"))
                                .finish(),
                        ],
                    )],
                )]);

                ctx.process(Message::PData(encode_logs(input)))
                    .await
                    .expect("process");

                let out = ctx.drain_pdata().await;
                let decoded = decode_logs(out.into_iter().next().expect("one output"));
                let attrs = resource_attrs_map(&decoded.resource_logs[0]);

                assert_eq!(
                    attrs.get("k8s.pod.uid"),
                    Some(&AnyValue::new_string("uid-ds-99"))
                );
                assert_eq!(
                    attrs.get("k8s.node.name"),
                    Some(&AnyValue::new_string("node-42"))
                );
                assert_eq!(
                    attrs.get("k8s.daemonset.name"),
                    Some(&AnyValue::new_string("node-exporter"))
                );
                assert_eq!(
                    attrs.get("k8s.pod.label.component"),
                    Some(&AnyValue::new_string("metrics"))
                );
                assert_eq!(attrs.get("keep.bool"), Some(&AnyValue::new_bool(true)));

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.shutdown().await;
            })
            .validate(|_| async move {});
    }

    /// Scenario: Processing telemetry while kubelet returns HTTP 500 and the cache is empty.
    /// Guarantees: Telemetry passes through untouched without dropping data and failure/miss
    /// metrics record the outage accurately.
    #[test]
    fn test_unreachable_kubelet_and_cache_miss_passthrough() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server error".to_string(),
            None,
        );

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "5s"
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) = create_test_processor(cfg, "k8sattributes-miss-test", &rt);
        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = MockKubeletServer::spawn(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_refresh(&mut refresh_rx, 1).await;

                let input = ExportLogsServiceRequest::new(vec![ResourceLogs::new(
                    Resource {
                        attributes: vec![
                            KeyValue::new("k8s.namespace.name", AnyValue::new_string("default")),
                            KeyValue::new("k8s.pod.name", AnyValue::new_string("unknown-pod")),
                        ],
                        ..Default::default()
                    },
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(1u64)
                                .severity_number(SeverityNumber::Info)
                                .body(AnyValue::new_string("must not drop"))
                                .finish(),
                        ],
                    )],
                )]);

                ctx.process(Message::PData(encode_logs(input)))
                    .await
                    .expect("process should succeed on cache miss");

                let out = ctx.drain_pdata().await;
                assert_eq!(out.len(), 1);
                let decoded = decode_logs(out.into_iter().next().expect("one output"));
                let attrs = resource_attrs_map(&decoded.resource_logs[0]);
                assert_eq!(
                    attrs.get("k8s.pod.name"),
                    Some(&AnyValue::new_string("unknown-pod"))
                );
                assert!(!attrs.contains_key("k8s.pod.uid"));

                // Verify telemetry reports cache miss = 1 and refresh failure >= 1.
                let (metrics_rx, metrics_reporter) = MetricsReporter::create_new_and_receiver(8);
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter,
                }))
                .await
                .expect("collect telemetry");

                let snapshots: Vec<_> = metrics_rx.try_iter().collect();
                let cache_miss = snapshots
                    .iter()
                    .find(|s| {
                        s.descriptor().name == "processor.k8sattributes.cache"
                            && s.measurement_attribute_value("result") == Some("miss")
                    })
                    .expect("k8sattributes cache miss snapshot");
                assert_eq!(cache_miss.get_metrics()[0].to_u64_lossy(), 1);
                assert!(!snapshots.iter().any(|s| {
                    s.descriptor().name == "processor.k8sattributes.cache"
                        && s.measurement_attribute_value("result") == Some("hit")
                }));

                let refresh_failure = snapshots
                    .iter()
                    .find(|s| {
                        s.descriptor().name == "processor.k8sattributes"
                            && s.measurement_attribute_value("outcome") == Some("failure")
                    })
                    .expect("k8sattributes refresh failure snapshot");
                assert!(refresh_failure.get_metrics()[0].to_u64_lossy() >= 1);
                assert!(!snapshots.iter().any(|s| {
                    s.descriptor().name == "processor.k8sattributes"
                        && s.measurement_attribute_value("outcome") == Some("success")
                }));

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.shutdown().await;
            })
            .validate(|_| async move {});
    }

    /// Scenario: A new pod appears in kubelet `/pods` on a subsequent periodic refresh.
    /// Guarantees: Batches pass through unenriched before the refresh and are enriched with the new
    /// pod's metadata once the refresh completes.
    #[test]
    fn test_periodic_cache_refresh_picks_up_newly_scheduled_pod() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let initial_pods = json!({
            "kind": "PodList",
            "items": [{
                "metadata": {
                    "name": "existing-pod",
                    "namespace": "default",
                    "uid": "uid-existing"
                },
                "spec": { "nodeName": "node-1" }
            }]
        })
        .to_string();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(StatusCode::OK, initial_pods, None);

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "50ms"
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) = create_test_processor(cfg, "k8sattributes-refresh-test", &rt);
        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let mut served_rx = state_for_test.subscribe_served();
                let server = MockKubeletServer::spawn(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_refresh(&mut refresh_rx, 1).await;

                let make_new_pod_batch = || {
                    encode_logs(ExportLogsServiceRequest::new(vec![ResourceLogs::new(
                        Resource {
                            attributes: vec![
                                KeyValue::new(
                                    "k8s.namespace.name",
                                    AnyValue::new_string("default"),
                                ),
                                KeyValue::new("k8s.pod.name", AnyValue::new_string("new-pod-1")),
                            ],
                            ..Default::default()
                        },
                        vec![ScopeLogs::new(
                            InstrumentationScope::default(),
                            vec![
                                LogRecord::build()
                                    .time_unix_nano(1u64)
                                    .severity_number(SeverityNumber::Info)
                                    .body(AnyValue::new_string("hello from new pod"))
                                    .finish(),
                            ],
                        )],
                    )]))
                };

                // Before refresh adds `new-pod-1`, batch passes through unenriched.
                ctx.process(Message::PData(make_new_pod_batch()))
                    .await
                    .expect("process before refresh");
                let before = decode_logs(
                    ctx.drain_pdata()
                        .await
                        .into_iter()
                        .next()
                        .expect("output before refresh"),
                );
                assert!(!resource_attrs_map(&before.resource_logs[0]).contains_key("k8s.pod.uid"));

                // Update mock kubelet response to include `new-pod-1` and wait for a subsequent poll.
                let updated_pods = json!({
                    "kind": "PodList",
                    "items": [{
                        "metadata": {
                            "name": "new-pod-1",
                            "namespace": "default",
                            "uid": "uid-new-pod-1",
                            "ownerReferences": [{
                                "kind": "ReplicaSet",
                                "name": "worker-6c9d8f7b5",
                                "controller": true
                            }]
                        },
                        "spec": { "nodeName": "node-2" }
                    }]
                })
                .to_string();
                state_for_test.update_body(2, StatusCode::OK, updated_pods);
                let v2_req_seq = wait_for_served_version(&mut served_rx, 2).await;
                wait_for_refresh(&mut refresh_rx, v2_req_seq).await;

                // After periodic refresh, `new-pod-1` is enriched from the updated cache.
                ctx.process(Message::PData(make_new_pod_batch()))
                    .await
                    .expect("process after refresh");
                let after = decode_logs(
                    ctx.drain_pdata()
                        .await
                        .into_iter()
                        .next()
                        .expect("output after refresh"),
                );
                let attrs = resource_attrs_map(&after.resource_logs[0]);
                assert_eq!(
                    attrs.get("k8s.pod.uid"),
                    Some(&AnyValue::new_string("uid-new-pod-1"))
                );
                assert_eq!(
                    attrs.get("k8s.node.name"),
                    Some(&AnyValue::new_string("node-2"))
                );
                assert_eq!(
                    attrs.get("k8s.deployment.name"),
                    Some(&AnyValue::new_string("worker"))
                );

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.shutdown().await;
            })
            .validate(|_| async move {});
    }

    /// Scenario: Receiving malformed `OtlpProtoBytes` with `Interests::NACKS | RETURN_DATA`.
    /// Guarantees: The processor sends a permanent NACK returning the original payload, emits
    /// nothing downstream, returns `Ok(())`, and continues processing subsequent valid batches.
    #[test]
    fn test_malformed_pdata_sends_permanent_nack_and_keeps_processor_alive() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(
            StatusCode::OK,
            json!({"kind": "PodList", "items": []}).to_string(),
            None,
        );
        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "5s"
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) = create_test_processor(cfg, "k8sattributes-nack-test", &rt);
        let phase = rt.set_processor(proc);

        phase
            .run_test(move |mut ctx| async move {
                let server = MockKubeletServer::spawn(listener, state);
                let (completion_tx, mut completion_rx) = pipeline_completion_msg_channel(8);
                ctx.set_pipeline_completion_sender(completion_tx);

                let bad_bytes = bytes::Bytes::from_static(&[0xff, 0xff, 0xff, 0xff]);
                let malformed = OtapPdata::new_default(
                    OtlpProtoBytes::ExportLogsRequest(bad_bytes.clone()).into(),
                )
                .test_subscribe_to(
                    Interests::NACKS | Interests::RETURN_DATA,
                    TestCallData::default().into(),
                    42,
                );

                // First PData also starts the deferred poller cleanly.
                ctx.process(Message::PData(malformed))
                    .await
                    .expect("malformed pdata must not crash processor");
                wait_for_refresh(&mut refresh_rx, 1).await;

                assert!(ctx.drain_pdata().await.is_empty());
                match tokio::time::timeout(TEST_WAIT_TIMEOUT, completion_rx.recv())
                    .await
                    .expect("nack timeout")
                    .expect("nack msg")
                {
                    PipelineCompletionMsg::DeliverNack { nack } => {
                        let (node_id, nack) = next_nack(nack).expect("nack subscriber");
                        assert_eq!(node_id, 42);
                        assert!(nack.permanent, "decode error must be permanent nack");
                        let returned: OtlpProtoBytes = nack
                            .refused
                            .payload()
                            .try_into_with_default()
                            .expect("returned otlp payload");
                        match returned {
                            OtlpProtoBytes::ExportLogsRequest(returned_bytes) => {
                                assert_eq!(returned_bytes, bad_bytes);
                            }
                            other => panic!("unexpected returned payload variant: {other:?}"),
                        }
                    }
                    other => panic!("expected DeliverNack, got {other:?}"),
                }

                // Subsequent valid batch still processes normally.
                let valid = encode_logs(ExportLogsServiceRequest::new(vec![ResourceLogs::new(
                    Resource::default(),
                    vec![ScopeLogs::new(
                        InstrumentationScope::default(),
                        vec![
                            LogRecord::build()
                                .time_unix_nano(1u64)
                                .severity_number(SeverityNumber::Info)
                                .body(AnyValue::new_string("still alive"))
                                .finish(),
                        ],
                    )],
                )]));
                ctx.process(Message::PData(valid))
                    .await
                    .expect("valid batch after nack");
                assert_eq!(ctx.drain_pdata().await.len(), 1);

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.shutdown().await;
            })
            .validate(|_| async move {});
    }

    /// Scenario: Starting the deferred poller on `CollectTelemetry` and shutting down via
    /// `NodeControlMsg::Shutdown` (including shutdown before startup).
    /// Guarantees: `CollectTelemetry` warms the cache without waiting for `PData`, and `Shutdown`
    /// stops the poller and prevents later messages from spawning a new poller.
    #[test]
    fn test_collect_telemetry_starts_poller_and_shutdown_prevents_restart() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState::new(
            StatusCode::OK,
            json!({"kind": "PodList", "items": []}).to_string(),
            None,
        );
        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "50ms"
        });

        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc, mut refresh_rx) =
            create_test_processor(cfg.clone(), "k8sattributes-lifecycle-test", &rt);
        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = MockKubeletServer::spawn(listener, state_for_test.clone());

                // CollectTelemetry triggers initial poller startup without any PData or TimerTick.
                let (_rx, reporter) = MetricsReporter::create_new_and_receiver(8);
                ctx.process(Message::Control(NodeControlMsg::CollectTelemetry {
                    metrics_reporter: reporter,
                }))
                .await
                .expect("collect telemetry starts poller");
                wait_for_refresh(&mut refresh_rx, 1).await;

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "lifecycle test".to_string(),
                }))
                .await
                .expect("shutdown");

                // Subsequent control message after shutdown must not restart the poller.
                let reqs_after_shutdown = state_for_test.requests.load(Ordering::SeqCst);
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick after shutdown");
                assert_eq!(
                    state_for_test.requests.load(Ordering::SeqCst),
                    reqs_after_shutdown
                );

                server.shutdown().await;
            })
            .validate(|_| async move {});

        // Verify Shutdown before any startup clears `pending_poller` so no HTTP requests are sent.
        let (listener2, addr2) = bind_ephemeral_listener();
        let state2 = MockKubeletState::new(
            StatusCode::OK,
            json!({"kind": "PodList", "items": []}).to_string(),
            None,
        );
        let cfg2 = json!({
            "kubelet_endpoint": format!("http://{addr2}/pods"),
            "token_file": null,
            "refresh_interval": "50ms"
        });
        let rt2: TestRuntime<OtapPdata> = TestRuntime::new();
        let (proc2, _rx2) = create_test_processor(cfg2, "k8sattributes-pre-shutdown-test", &rt2);
        let phase2 = rt2.set_processor(proc2);
        let state2_for_test = state2.clone();
        phase2
            .run_test(move |mut ctx| async move {
                let server2 = MockKubeletServer::spawn(listener2, state2_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "early shutdown".to_string(),
                }))
                .await
                .expect("early shutdown");
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("post-shutdown tick");
                assert_eq!(state2_for_test.requests.load(Ordering::SeqCst), 0);
                server2.shutdown().await;
            })
            .validate(|_| async move {});
    }
}
