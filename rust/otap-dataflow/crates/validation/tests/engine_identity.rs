// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Checks on a running engine how its own telemetry identifies the engine and the
//! controller extension that logs.

use async_trait::async_trait;
use linkme::distributed_slice;
use otel_arrow_dfe_admin_api::operations::OperationOptions;
use otel_arrow_dfe_admin_api::{AdminClient, AdminEndpoint, HttpAdminClientSettings};
use otel_arrow_dfe_config::SignalType;
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_controller::{Controller, ControllerRunOptions};
use otel_arrow_dfe_core_nodes as _;
use otel_arrow_dfe_dev_nodes as _;
use otel_arrow_dfe_engine::control::{AckMsg, NodeControlMsg};
use otel_arrow_dfe_engine::error::Error as EngineError;
use otel_arrow_dfe_engine::exporter::ExporterWrapper;
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Message};
use otel_arrow_dfe_engine::terminal_state::TerminalState;
use otel_arrow_dfe_engine::{ConsumerEffectHandlerExtension, ExporterFactory};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::{OTAP_EXPORTER_FACTORIES, OTAP_PIPELINE_FACTORY};
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::ExportLogsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::metrics::v1::ExportMetricsServiceRequest;
use otel_arrow_dfe_pdata::proto::opentelemetry::common::v1::{KeyValue, any_value};
use parking_lot::Mutex;
use prost::Message as _;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Sender, channel};
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);
static SENDER: Mutex<Option<Sender<(SignalType, Vec<u8>)>>> = Mutex::new(None);

struct ForwardExporter(Sender<(SignalType, Vec<u8>)>);

#[async_trait(?Send)]
impl Exporter<OtapPdata> for ForwardExporter {
    async fn start(
        self: Box<Self>,
        mut inbox: ExporterInbox<OtapPdata>,
        effect_handler: EffectHandler<OtapPdata>,
    ) -> Result<TerminalState, EngineError> {
        loop {
            match inbox.recv().await? {
                Message::Control(NodeControlMsg::Shutdown { .. }) => break,
                Message::PData(data) => {
                    let bytes = data.payload_ref().encoded_bytes().expect("OTLP bytes");
                    let _ = self.0.send((data.signal_type(), bytes.to_vec()));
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
static FORWARD_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: "urn:test:exporter:forward",
    create: |_, node, node_config, exporter_config, _| {
        let sender = SENDER.lock().clone().expect("sender should be set");
        Ok(ExporterWrapper::local(
            ForwardExporter(sender),
            node,
            node_config,
            exporter_config,
        ))
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: otel_arrow_dfe_engine::wiring_contract::WiringContract::UNRESTRICTED,
    validate_config: otel_arrow_dfe_config::validation::no_config,
};

fn config() -> OtelDataflowSpec {
    OtelDataflowSpec::from_yaml(
        r#"
version: otel_dataflow/v1
policies:
  resources:
    core_allocation: {type: core_count, count: 1}
engine:
  controller:
    extensions:
      monitor:
        type: urn:otel:extension:controller_monitor
        config: {interval: 100ms, log_snapshots: true}
  telemetry:
    reporting_interval: 100ms
    resource:
      engine.uid: configured
      engine_uid: configured_label
    logs:
      providers: {global: its, engine: its, internal: noop, admin: its}
  observability:
    pipeline:
      nodes:
        telemetry:
          type: receiver:internal_telemetry
          config: {}
        forward:
          type: urn:test:exporter:forward
          config: {}
      connections:
        - {from: telemetry, to: forward}
groups:
  default:
    pipelines:
      idle:
        nodes:
          source:
            type: receiver:traffic_generator
            config:
              data_source: synthetic
              traffic_config: {signals_per_second: 1, log_weight: 100}
          sink:
            type: exporter:noop
            config: {}
        connections:
          - {from: source, to: sink}
"#,
    )
    .expect("config should be valid")
}

/// Returns the single string value of `key`.
fn string_value(attributes: &[KeyValue], key: &str) -> Option<String> {
    let mut values = attributes.iter().filter(|a| a.key == key);
    let value = values.next()?.value.clone()?.value?;
    assert!(values.next().is_none(), "{key} is repeated");
    match value {
        any_value::Value::StringValue(value) => Some(value),
        other => panic!("{key} is not a string: {other:?}"),
    }
}

fn target_info(admin_port: u16) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", admin_port)).expect("connect to admin");
    stream.set_read_timeout(Some(DEADLINE)).expect("timeout");
    write!(
        stream,
        "GET /api/v1/telemetry/metrics?format=prometheus HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n"
    )
    .expect("send request");
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response).expect("response");
    response
        .lines()
        .find(|line| line.starts_with("target_info{"))
        .unwrap_or_else(|| panic!("no target_info in:\n{response}"))
        .to_owned()
}

/// Scenario: an engine whose resource configures `engine.uid` and `engine_uid` runs a controller extension that
/// logs, and exports its own metrics and logs.
/// Guarantees: OTLP metrics, OTLP logs and `target_info` carry the same generated `engine.uid`,
/// a warning reports the ignored value, and the extension's logs carry the extension's entity.
#[test]
fn telemetry_identifies_the_engine_and_the_logging_extension() {
    let (sender, receiver) = channel();
    *SENDER.lock() = Some(sender);
    let admin_listener = TcpListener::bind("127.0.0.1:0").expect("bind admin listener");
    let admin_port = admin_listener.local_addr().expect("admin address").port();
    let spec = config();
    let engine = std::thread::spawn(move || {
        let result = Controller::new(&OTAP_PIPELINE_FACTORY)
            .run_till_shutdown_with_options(
                spec,
                ControllerRunOptions {
                    admin_listener: Some(admin_listener),
                    ..Default::default()
                },
            )
            .map_err(|error| error.to_string());
        if let Err(error) = &result {
            eprintln!("engine failed: {error}");
        }
        // Closes the channel, so the test does not wait for an engine that stopped.
        *SENDER.lock() = None;
        result
    });

    let deadline = Instant::now() + DEADLINE;
    let (mut metrics_uid, mut logs_uid) = (None, None);
    let (mut extension_id, mut warned) = (None, false);
    while metrics_uid.is_none() || logs_uid.is_none() || extension_id.is_none() || !warned {
        let (signal, bytes) = receiver
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| {
                panic!(
                    "{error}: metrics {metrics_uid:?}, logs {logs_uid:?}, \
                     extension {extension_id:?}, warned {warned}"
                )
            });
        if signal == SignalType::Metrics {
            let request = ExportMetricsServiceRequest::decode(bytes.as_slice()).expect("metrics");
            let resource = request.resource_metrics[0].resource.as_ref();
            let attributes = &resource.expect("resource").attributes;
            assert_eq!(string_value(attributes, "engine_uid"), None);
            metrics_uid = string_value(attributes, "engine.uid");
            continue;
        }
        let request = ExportLogsServiceRequest::decode(bytes.as_slice()).expect("logs");
        for resource_logs in request.resource_logs {
            let resource = resource_logs.resource.expect("resource");
            assert_eq!(string_value(&resource.attributes, "engine_uid"), None);
            logs_uid = string_value(&resource.attributes, "engine.uid");
            for scope_logs in resource_logs.scope_logs {
                let scope = scope_logs.scope.unwrap_or_default();
                for record in scope_logs.log_records {
                    match record.event_name.as_str() {
                        "controller.monitor.snapshot" => {
                            assert_eq!(scope.name, "otel.extension.controller_monitor");
                            extension_id =
                                string_value(&scope.attributes, "controller_extension.id");
                        }
                        "controller.configured_engine_uid_ignored" => warned = true,
                        _ => {}
                    }
                }
            }
        }
    }

    let uid = metrics_uid.expect("metrics should have engine.uid");
    assert_ne!(uid, "configured");
    assert_eq!(logs_uid.as_deref(), Some(uid.as_str()));
    assert_eq!(extension_id.as_deref(), Some("monitor"));
    let target_info = target_info(admin_port);
    assert!(
        target_info.contains(&format!("engine_uid=\"{uid}\"")),
        "unexpected engine.uid in {target_info}"
    );

    let endpoint =
        AdminEndpoint::from_url(&format!("http://127.0.0.1:{admin_port}")).expect("endpoint");
    let client = AdminClient::builder()
        .http(HttpAdminClientSettings::new(endpoint).with_timeout(DEADLINE))
        .build()
        .expect("admin client");
    let _ = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(client.groups().shutdown(&OperationOptions::default()))
        .expect("shutdown should be accepted");
    let deadline = Instant::now() + DEADLINE;
    while receiver
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .is_ok()
    {}
    assert!(Instant::now() < deadline, "engine did not stop");
    engine
        .join()
        .expect("engine thread should not panic")
        .expect("engine should stop cleanly");
}
