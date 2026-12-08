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
    use otel_arrow_dfe_engine::context::ControllerContext;
    use otel_arrow_dfe_engine::control::NodeControlMsg;
    use otel_arrow_dfe_engine::testing::{node::test_node, processor::TestRuntime};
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[derive(Clone)]
    struct MockKubeletState {
        body: Arc<RwLock<String>>,
        expected_auth: Option<String>,
        requests: Arc<AtomicUsize>,
        status: Arc<RwLock<StatusCode>>,
    }

    async fn mock_pods_handler(
        State(state): State<MockKubeletState>,
        headers: HeaderMap,
    ) -> (StatusCode, String) {
        let _ = state.requests.fetch_add(1, Ordering::SeqCst);
        if let Some(expected) = &state.expected_auth {
            let actual = headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if actual != expected {
                return (StatusCode::UNAUTHORIZED, "unauthorized".to_string());
            }
        }
        let status = *state.status.read().expect("status lock");
        let body = state.body.read().expect("body lock").clone();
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

    fn spawn_mock_kubelet(listener: StdTcpListener, state: MockKubeletState) -> JoinHandle<()> {
        let app = Router::new()
            .route("/pods", get(mock_pods_handler))
            .with_state(state);
        let tokio_listener =
            tokio::net::TcpListener::from_std(listener).expect("convert std tcp listener");
        tokio::spawn(async move {
            let _ = axum::serve(tokio_listener, app).await;
        })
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
        rl.resource
            .as_ref()
            .map(|r| {
                r.attributes
                    .iter()
                    .filter_map(|kv| kv.value.clone().map(|v| (kv.key.clone(), v)))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn wait_for_requests(counter: &AtomicUsize, target: usize) {
        for _ in 0..100 {
            if counter.load(Ordering::SeqCst) >= target {
                // Give the poller a brief moment to swap the parsed snapshot after writing response.
                tokio::time::sleep(Duration::from_millis(20)).await;
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "timed out waiting for mock kubelet request count >= {target} (got {})",
            counter.load(Ordering::SeqCst)
        );
    }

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
        let state = MockKubeletState {
            body: Arc::new(RwLock::new(pods_json)),
            expected_auth: Some("Bearer secret-k8s-sa-token".to_string()),
            requests: Arc::new(AtomicUsize::new(0)),
            status: Arc::new(RwLock::new(StatusCode::OK)),
        };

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

        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(K8S_ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc = create_k8sattributes_processor(
            pipeline_ctx,
            test_node("k8sattributes-test"),
            Arc::new(node_config),
            rt.config(),
        )
        .expect("create processor");

        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = spawn_mock_kubelet(listener, state_for_test.clone());

                // Kick off the background poller via a TimerTick control message and wait for initial sync.
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_requests(&state_for_test.requests, 1).await;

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

                let by_pod: HashMap<String, HashMap<String, AnyValue>> = decoded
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
                        (pod, attrs)
                    })
                    .collect();

                let fe = by_pod.get("frontend-7d4b8c9f5b-abcde").expect("frontend resource");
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

                let db = by_pod.get("db-0").expect("db resource");
                assert_eq!(db.get("cluster.name"), Some(&AnyValue::new_string("gke-us-central1")));
                assert_eq!(db.get("k8s.namespace.name"), Some(&AnyValue::new_string("storage")));
                assert_eq!(db.get("k8s.container.name"), Some(&AnyValue::new_string("postgres")));
                assert_eq!(db.get("k8s.pod.uid"), Some(&AnyValue::new_string("uid-db-0")));
                assert_eq!(db.get("k8s.statefulset.name"), Some(&AnyValue::new_string("db")));
                assert_eq!(db.get("k8s.pod.label.app"), Some(&AnyValue::new_string("postgres")));

                ctx.process(Message::Control(NodeControlMsg::Shutdown {
                    deadline: std::time::Instant::now() + Duration::from_secs(1),
                    reason: "test complete".to_string(),
                }))
                .await
                .expect("shutdown");
                server.abort();
            })
            .validate(|_| async move {});
    }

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
        let state = MockKubeletState {
            body: Arc::new(RwLock::new(pods_json)),
            expected_auth: None,
            requests: Arc::new(AtomicUsize::new(0)),
            status: Arc::new(RwLock::new(StatusCode::OK)),
        };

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

        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(K8S_ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc = create_k8sattributes_processor(
            pipeline_ctx,
            test_node("k8sattributes-res-attrs-test"),
            Arc::new(node_config),
            rt.config(),
        )
        .expect("create processor");

        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = spawn_mock_kubelet(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_requests(&state_for_test.requests, 1).await;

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

                server.abort();
            })
            .validate(|_| async move {});
    }

    #[test]
    fn test_unreachable_kubelet_and_cache_miss_passthrough() {
        otel_arrow_dfe_otap::crypto::ensure_crypto_provider();

        let (listener, addr) = bind_ephemeral_listener();
        let state = MockKubeletState {
            body: Arc::new(RwLock::new("server error".to_string())),
            expected_auth: None,
            requests: Arc::new(AtomicUsize::new(0)),
            status: Arc::new(RwLock::new(StatusCode::INTERNAL_SERVER_ERROR)),
        };

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "5s"
        });

        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(K8S_ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc = create_k8sattributes_processor(
            pipeline_ctx,
            test_node("k8sattributes-miss-test"),
            Arc::new(node_config),
            rt.config(),
        )
        .expect("create processor");

        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = spawn_mock_kubelet(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_requests(&state_for_test.requests, 1).await;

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

                server.abort();
            })
            .validate(|_| async move {});
    }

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
        let state = MockKubeletState {
            body: Arc::new(RwLock::new(initial_pods)),
            expected_auth: None,
            requests: Arc::new(AtomicUsize::new(0)),
            status: Arc::new(RwLock::new(StatusCode::OK)),
        };

        let cfg = json!({
            "kubelet_endpoint": format!("http://{addr}/pods"),
            "token_file": null,
            "refresh_interval": "50ms"
        });

        let registry = TelemetryRegistryHandle::new();
        let controller_ctx = ControllerContext::new(registry);
        let pipeline_ctx =
            controller_ctx.pipeline_context_with("grp".into(), "pipeline".into(), 0, 1, 0);
        let rt: TestRuntime<OtapPdata> = TestRuntime::new();
        let mut node_config = NodeUserConfig::new_processor_config(K8S_ATTRIBUTES_PROCESSOR_URN);
        node_config.config = cfg;
        let proc = create_k8sattributes_processor(
            pipeline_ctx,
            test_node("k8sattributes-refresh-test"),
            Arc::new(node_config),
            rt.config(),
        )
        .expect("create processor");

        let phase = rt.set_processor(proc);
        let state_for_test = state.clone();

        phase
            .run_test(move |mut ctx| async move {
                let server = spawn_mock_kubelet(listener, state_for_test.clone());
                ctx.process(Message::Control(NodeControlMsg::TimerTick {}))
                    .await
                    .expect("timer tick");
                wait_for_requests(&state_for_test.requests, 1).await;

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
                *state_for_test.body.write().expect("body write lock") = updated_pods;
                let current_reqs = state_for_test.requests.load(Ordering::SeqCst);
                wait_for_requests(&state_for_test.requests, current_reqs + 2).await;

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

                server.abort();
            })
            .validate(|_| async move {});
    }
}
