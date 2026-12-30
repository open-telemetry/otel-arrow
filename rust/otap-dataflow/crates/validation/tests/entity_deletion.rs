// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Checks on a running engine that the metrics of replaced pipeline instances are exported
//! completely.

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_admin_api::operations::OperationOptions;
use otel_arrow_dfe_admin_api::pipelines::{ReconfigureOutcome, ReconfigureRequest};
use otel_arrow_dfe_admin_api::{AdminClient, AdminEndpoint, HttpAdminClientSettings};
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_config::validation::no_config;
use otel_arrow_dfe_controller::{Controller, ControllerRunOptions};
use otel_arrow_dfe_core_nodes as _;
use otel_arrow_dfe_engine::control::{AckMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::{exporter, receiver};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::receiver::ReceiverWrapper;
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory, ReceiverFactory};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::{
    OTAP_EXPORTER_FACTORIES, OTAP_PIPELINE_FACTORY, OTAP_RECEIVER_FACTORIES,
};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::metrics::v1::{metric, number_data_point};
use otel_arrow_dfe_telemetry::instrument::Counter;
use otel_arrow_dfe_telemetry::metrics::MetricSet;
use otel_arrow_dfe_telemetry::metrics::MetricSetRegistrar as _;
use otel_arrow_dfe_telemetry_macros::metric_set;
use prost::Message as _;
use serde_json::{Value, json};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(60);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
/// What every instance records when it starts and when it stops.
const RECORDED_AT_START: u64 = 3;
const RECORDED_AT_STOP: u64 = 4;

static STARTED: AtomicUsize = AtomicUsize::new(0);
static STOPPED: AtomicUsize = AtomicUsize::new(0);
static EXPORTED: AtomicI64 = AtomicI64::new(0);
static BLOCK_OUTPUT: AtomicBool = AtomicBool::new(false);
static OUTPUT_BLOCKED: AtomicBool = AtomicBool::new(false);

#[metric_set(name = "test.entity_deletion")]
#[derive(Debug, Default)]
struct TestMetrics {
    /// Number of events recorded by the test receiver.
    #[metric(unit = "{event}")]
    recorded: Counter<u64>,
}

struct RecordingReceiver(MetricSet<TestMetrics>);

#[async_trait(?Send)]
impl receiver::Receiver<OtapPdata> for RecordingReceiver {
    async fn start(
        mut self: Box<Self>,
        mut control: receiver::ControlChannel<OtapPdata>,
        effect_handler: receiver::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        let _ = STARTED.fetch_add(1, Ordering::SeqCst);
        self.0.recorded.add(RECORDED_AT_START);
        effect_handler.signal_ready();
        let _timer = effect_handler
            .start_periodic_telemetry(Duration::from_millis(20))
            .await?;
        let deadline = loop {
            match control.recv().await? {
                NodeControlMsg::CollectTelemetry {
                    mut metrics_reporter,
                } => {
                    let _ = metrics_reporter.report(&mut self.0);
                }
                NodeControlMsg::DrainIngress { deadline, .. } => {
                    effect_handler.notify_receiver_drained().await?;
                    break deadline;
                }
                NodeControlMsg::Shutdown { deadline, .. } => break deadline,
                _ => {}
            }
        };
        self.0.recorded.add(RECORDED_AT_STOP);
        let _ = STOPPED.fetch_add(1, Ordering::SeqCst);
        Ok(TerminalState::new(deadline, [self.0.snapshot()]))
    }
}

#[allow(unsafe_code)]
#[distributed_slice(OTAP_RECEIVER_FACTORIES)]
static RECORDING_RECEIVER: ReceiverFactory<OtapPdata> = ReceiverFactory {
    name: "urn:test:receiver:recording",
    create: |pipeline, node, node_config, receiver_config, _| {
        Ok(ReceiverWrapper::local(
            RecordingReceiver(pipeline.register_metric_set()),
            node,
            node_config,
            receiver_config,
        )
        .with_startup_readiness())
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: no_config,
};

/// Adds up the exported values. While the output is blocked, it takes no messages.
struct SummingExporter;

#[async_trait(?Send)]
impl exporter::Exporter<OtapPdata> for SummingExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effect_handler: exporter::EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            while BLOCK_OUTPUT.load(Ordering::SeqCst) {
                OUTPUT_BLOCKED.store(true, Ordering::SeqCst);
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            match inbox.recv().await? {
                Message::Control(NodeControlMsg::Shutdown { .. }) => break,
                Message::PData(data) => {
                    let bytes = data.payload_ref().encoded_bytes().expect("OTLP bytes");
                    let _ = EXPORTED.fetch_add(recorded_total(bytes), Ordering::SeqCst);
                    effect_handler.notify_ack(AckMsg::new(data)).await?;
                }
                Message::Control(_) => {}
            }
        }
        Ok(TerminalState::default())
    }
}

#[allow(unsafe_code)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
static SUMMING_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: "urn:test:exporter:summing",
    create: |_, node, node_config, exporter_config, _| {
        Ok(ExporterWrapper::local(
            SummingExporter,
            node,
            node_config,
            exporter_config,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: no_config,
};

/// Returns the sum of all data points of the metric of [`TestMetrics`].
fn recorded_total(bytes: &[u8]) -> i64 {
    let request = ExportMetricsServiceRequest::decode(bytes).expect("valid OTLP metrics");
    request
        .resource_metrics
        .iter()
        .flat_map(|resource| &resource.scope_metrics)
        .flat_map(|scope| &scope.metrics)
        .filter(|metric| metric.name == "test.entity_deletion.recorded")
        .flat_map(|metric| {
            let Some(metric::Data::Sum(sum)) = &metric.data else {
                panic!("expected a sum: {metric:?}");
            };
            &sum.data_points
        })
        .map(|point| {
            let Some(number_data_point::Value::AsInt(value)) = point.value else {
                panic!("expected an integer: {point:?}");
            };
            value
        })
        .sum()
}

/// Returns a pipeline whose sink has the given name, so that a new name replaces it.
fn pipeline(sink: &str) -> Value {
    json!({
        "type": "otap",
        "policies": {"resources": {"core_allocation": {"type": "core_count", "count": 1}}},
        "nodes": {
            "source": {"type": "urn:test:receiver:recording"},
            sink: {"type": "exporter:noop", "config": {}},
        },
        "connections": [{"from": "source", "to": sink}],
    })
}

async fn wait_until(description: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + DEADLINE;
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{description}: started {STARTED:?}, stopped {STOPPED:?}, exported {EXPORTED:?}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Replaces the pipeline three times, waiting for each rollout.
async fn replace_pipeline(client: &AdminClient, phase: &str) {
    for round in 0..3 {
        let request: ReconfigureRequest =
            serde_json::from_value(json!({"pipeline": pipeline(&format!("{phase}_{round}"))}))
                .expect("request should be valid");
        let outcome = client
            .pipelines()
            .reconfigure(
                "default",
                "main",
                &request,
                &OperationOptions {
                    wait: true,
                    timeout_secs: DEADLINE.as_secs(),
                },
            )
            .await
            .expect("reconfiguration should be accepted");
        assert!(
            matches!(outcome, ReconfigureOutcome::Completed(_)),
            "{outcome:?}"
        );
    }
}

/// Returns what all instances recorded so far. Only the running one has not stopped.
fn recorded() -> i64 {
    let started = STARTED.load(Ordering::SeqCst) as u64 * RECORDED_AT_START;
    let stopped = STOPPED.load(Ordering::SeqCst) as u64 * RECORDED_AT_STOP;
    (started + stopped) as i64
}

/// Scenario: a pipeline that records known values is replaced several times while the engine
/// exports its own metrics. It is replaced several more times while the output of the
/// internal telemetry receiver is blocked, which then recovers. Finally the engine stops.
/// Guarantees: each time, the exported total is exactly what all instances recorded, and only
/// the entities of the running instance are left.
#[tokio::test]
async fn exports_everything_that_replaced_instances_recorded() {
    let admin_listener = TcpListener::bind("127.0.0.1:0").expect("bind admin listener");
    let admin_port = admin_listener.local_addr().expect("admin address").port();
    let spec = json!({
        "version": "otel_dataflow/v1",
        "engine": {
            "telemetry": {
                "reporting_interval": "20ms",
                "logs": {"providers": {
                    "global": "noop", "engine": "noop", "internal": "noop", "admin": "noop",
                }},
            },
            "observability": {"pipeline": {
                "policies": {"channel_capacity": {"pdata": 1}},
                "nodes": {
                    "telemetry": {
                        "type": "receiver:internal_telemetry",
                        "config": {"signals": ["metrics"]},
                    },
                    "sum": {"type": "urn:test:exporter:summing"},
                },
                "connections": [{"from": "telemetry", "to": "sum"}],
            }},
        },
        "groups": {"default": {"pipelines": {"main": pipeline("sink")}}},
    });
    let spec = OtelDataflowSpec::from_yaml(&spec.to_string()).expect("config should be valid");
    let engine = std::thread::spawn(move || {
        Controller::new(&OTAP_PIPELINE_FACTORY)
            .run_till_shutdown_with_options(
                spec,
                ControllerRunOptions {
                    admin_listener: Some(admin_listener),
                    ..Default::default()
                },
            )
            .map_err(|error| error.to_string())
    });
    let endpoint =
        AdminEndpoint::from_url(&format!("http://127.0.0.1:{admin_port}")).expect("endpoint");
    let client = AdminClient::builder()
        .http(HttpAdminClientSettings::new(endpoint).with_timeout(DEADLINE))
        .build()
        .expect("admin client");
    let exported = || EXPORTED.load(Ordering::SeqCst);
    wait_until("the first instance should be exported", || {
        STARTED.load(Ordering::SeqCst) == 1 && exported() == recorded()
    })
    .await;

    replace_pipeline(&client, "working").await;
    assert_eq!(STARTED.load(Ordering::SeqCst), 4);
    wait_until("replaced instances should be exported", || {
        exported() == recorded()
    })
    .await;

    BLOCK_OUTPUT.store(true, Ordering::SeqCst);
    wait_until("the output should be blocked", || {
        OUTPUT_BLOCKED.load(Ordering::SeqCst)
    })
    .await;
    let before = exported();
    replace_pipeline(&client, "blocked").await;
    assert_eq!(STARTED.load(Ordering::SeqCst), 7);
    assert_eq!(exported(), before);
    BLOCK_OUTPUT.store(false, Ordering::SeqCst);
    wait_until("a recovered output should get everything", || {
        exported() == recorded()
    })
    .await;

    let deadline = Instant::now() + DEADLINE;
    loop {
        let entities = client.engine().entities().await.expect("entities");
        let recording = entities
            .iter()
            .filter(|entity| entity.r#type == "node" && entity.attributes["id"] == "source")
            .count();
        if recording == 1 {
            break;
        }
        assert!(Instant::now() < deadline, "{recording} instances are left");
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    let _ = client
        .groups()
        .shutdown(&OperationOptions::default())
        .await
        .expect("shutdown should be accepted");
    wait_until("the engine should stop", || engine.is_finished()).await;
    engine
        .join()
        .expect("engine thread should not panic")
        .expect("engine should stop cleanly");
    assert_eq!(STOPPED.load(Ordering::SeqCst), 7);
    assert_eq!(exported(), recorded());
}
