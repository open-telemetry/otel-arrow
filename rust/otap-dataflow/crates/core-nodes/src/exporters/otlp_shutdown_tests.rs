// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Shutdown contract shared by the OTLP HTTP and gRPC exporters.

use super::{otlp_grpc_exporter::OTLPExporter, otlp_http_exporter::OtlpHttpExporter};
use bytes::Bytes;
use futures::FutureExt;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use otel_arrow_dfe_engine::Interests;
use otel_arrow_dfe_engine::capability::registry::Capabilities;
use otel_arrow_dfe_engine::clock::SimClock;
use otel_arrow_dfe_engine::control::{
    NodeControlMsg, PipelineCompletionMsg, pipeline_completion_msg_channel,
};
use otel_arrow_dfe_engine::local::exporter::{EffectHandler, Exporter};
use otel_arrow_dfe_engine::message::{ExporterInbox, Receiver};
use otel_arrow_dfe_engine::shared::message::SharedReceiver;
use otel_arrow_dfe_engine::testing::{
    test_node, test_pipeline_ctx_with_interests, test_pipeline_runtime_services,
};
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::testing::TestCallData;
use otel_arrow_dfe_pdata::OtlpProtoBytes;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
    logs_service_server::{LogsService, LogsServiceServer},
};
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::TcpListenerStream;

#[derive(Clone, Copy, Debug)]
enum Transport {
    Http,
    Grpc,
}

#[derive(Clone, Copy, Debug)]
enum Shutdown {
    Complete,
    Timeout,
    Expired,
    Full,
}

/// The request itself is the readiness signal. Only the test can release its response.
#[derive(Clone)]
struct Backend(mpsc::Sender<oneshot::Sender<()>>);

impl Backend {
    async fn hold(&self) {
        let (release, held) = oneshot::channel();
        self.0.send(release).await.expect("request observer");
        let _ = held.await;
    }

    async fn serve(self, listener: TcpListener, transport: Transport) {
        match transport {
            Transport::Http => {
                let (stream, _) = listener.accept().await.expect("HTTP connection");
                let service = service_fn(move |_| {
                    let backend = self.clone();
                    async move {
                        backend.hold().await;
                        Ok::<_, hyper::Error>(hyper::Response::new(Full::new(Bytes::new())))
                    }
                });
                http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                    .expect("HTTP server");
            }
            Transport::Grpc => {
                tonic::transport::Server::builder()
                    .add_service(LogsServiceServer::new(self))
                    .serve_with_incoming(TcpListenerStream::new(listener))
                    .await
                    .expect("gRPC server");
            }
        }
    }
}

#[tonic::async_trait]
impl LogsService for Backend {
    async fn export(
        &self,
        _: tonic::Request<ExportLogsServiceRequest>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        self.hold().await;
        Ok(tonic::Response::new(ExportLogsServiceResponse::default()))
    }
}

async fn check_shutdown(transport: Transport, shutdown: Shutdown) {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let clock = SimClock::new();
    let _guard = clock.install();
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test backend");
    let endpoint = format!(
        "http://{}",
        listener.local_addr().expect("test backend address")
    );
    let (pipeline, _registry) = test_pipeline_ctx_with_interests(Interests::NODE_INPUT_METRICS);
    let full = matches!(shutdown, Shutdown::Full);
    let limit = if full { 1 } else { 2 };
    let capabilities = Capabilities::empty();
    let exporter: Box<dyn Exporter<OtapPdata>> = match transport {
        Transport::Http => Box::new(
            OtlpHttpExporter::from_config(
                pipeline,
                &json!({"http": {}, "endpoint": endpoint, "client_pool_size": 1, "max_in_flight": limit}),
                &capabilities,
            )
            .expect("configure HTTP exporter"),
        ),
        Transport::Grpc => Box::new(
            OTLPExporter::from_config(
                pipeline,
                &json!({"grpc_endpoint": endpoint, "max_in_flight": limit}),
                &capabilities,
            )
                .expect("configure gRPC exporter"),
        ),
    };
    let (data, data_rx) = mpsc::channel(1);
    let (control, control_rx) = mpsc::channel(1);
    let inbox = ExporterInbox::new(
        Receiver::Shared(SharedReceiver::mpsc(control_rx)),
        Receiver::Shared(SharedReceiver::mpsc(data_rx)),
        0,
        Interests::empty(),
    );
    let (_metrics, reporter) = MetricsReporter::create_new_and_receiver(1);
    let mut effects = EffectHandler::new(
        test_node("otlp"),
        reporter,
        test_pipeline_runtime_services(),
    );
    let (completions, mut completed) = pipeline_completion_msg_channel(2);
    effects.set_pipeline_completion_msg_sender(completions);
    let (requests, mut received) = mpsc::channel::<oneshot::Sender<()>>(1);
    let mut run = std::pin::pin!(exporter.start(inbox, effects));

    // Drive the server only for the lifetime of this scenario. Wall time bounds
    // failures in real loopback I/O, while only the simulated clock drives shutdown.
    let scenario = async {
        data.send(
            OtapPdata::new_default(OtlpProtoBytes::ExportLogsRequest(Bytes::new()).into())
                .test_subscribe_to(
                    Interests::ACKS | Interests::NACKS,
                    TestCallData::default().into(),
                    123,
                ),
        )
        .await
        .expect("send log batch");
        let release = tokio::select! {
            _ = &mut run => panic!("exporter exited before the request arrived"),
            request = received.recv() => request.expect("request reached backend"),
        };
        if full {
            // With one occupied slot gRPC parks one extra batch, while HTTP
            // leaves it in the inbox. Neither may wait forever for capacity.
            data.send(OtapPdata::new_default(
                OtlpProtoBytes::ExportMetricsRequest(Bytes::new()).into(),
            ))
            .await
            .expect("send queued metrics batch");
            assert!(run.as_mut().now_or_never().is_none());
        }
        let deadline = clock.now() + Duration::from_secs(1);
        if matches!(shutdown, Shutdown::Expired) {
            clock.advance(Duration::from_secs(2));
        }
        control
            .send(NodeControlMsg::Shutdown {
                deadline,
                reason: "test shutdown".into(),
            })
            .await
            .expect("send shutdown");
        drop(data);
        if !matches!(shutdown, Shutdown::Expired) {
            // Poll until the control message leaves the channel. A full
            // exporter keeps Shutdown latched until a slot opens or time expires.
            tokio::select! {
                biased;
                _ = &mut run => panic!("shutdown abandoned a request before its deadline"),
                permit = control.reserve() => {
                    if !full {
                        assert!(permit.is_err(), "inbox must close after delivering Shutdown");
                    }
                }
            }
            clock.advance_to(deadline - Duration::from_millis(1));
            assert!(run.as_mut().now_or_never().is_none());
            if matches!(shutdown, Shutdown::Complete) {
                release.send(()).expect("release held response");
            } else {
                clock.advance_to(deadline);
            }
        }
        let state = run.await.expect("shutdown returns terminal metrics");
        assert_eq!(state.deadline(), deadline);
        let failures = match transport {
            Transport::Http => "exporter.otlp_http.failures",
            Transport::Grpc => "exporter.otlp_grpc.failures",
        };
        let messages = |signal: &str, name: &str, attr: &str, value: &str| -> u64 {
            state
                .metrics()
                .iter()
                .filter(|m| {
                    m.descriptor().name == name
                        && m.measurement_attribute_value("signal") == Some(signal)
                        && m.measurement_attribute_value(attr) == Some(value)
                })
                .map(|m| m.get_metrics()[0].to_u64_lossy())
                .sum()
        };
        let success = u64::from(matches!(shutdown, Shutdown::Complete));
        assert_eq!(
            messages("logs", "exporter.attempted", "outcome", "success"),
            success
        );
        assert_eq!(
            messages("logs", "exporter.attempted", "outcome", "failure"),
            1 - success
        );
        assert_eq!(
            messages("logs", failures, "error.type", "timeout"),
            1 - success
        );
        let parked = u64::from(full && matches!(transport, Transport::Grpc));
        assert_eq!(
            messages("metrics", failures, "error.type", "timeout"),
            parked
        );
        assert_eq!(
            messages("metrics", "exporter.attempted", "outcome", "failure"),
            parked
        );
        if matches!(shutdown, Shutdown::Complete) {
            assert!(matches!(
                completed.try_recv(),
                Ok(PipelineCompletionMsg::DeliverAck { .. })
            ));
        }
        assert!(completed.try_recv().is_err(), "unexpected completion");
    };
    tokio::select! {
        biased;
        result = tokio::time::timeout(Duration::from_secs(10), scenario) => {
            result.unwrap_or_else(|_| panic!("{transport:?} stalled during {shutdown:?}"));
        }
        () = Backend(requests).serve(listener, transport) => panic!("backend exited early"),
    }
}

/// Scenario: The backend releases a held request after shutdown starts, before its deadline.
/// Guarantees: Each exporter drains it once and returns the original deadline and success metrics.
#[tokio::test]
async fn shutdown_drains_before_deadline() {
    for transport in [Transport::Http, Transport::Grpc] {
        check_shutdown(transport, Shutdown::Complete).await;
    }
}

/// Scenario: The backend holds an admitted request through the shutdown deadline.
/// Guarantees: Each exporter waits until the deadline, then reports one failed attempt and timeout.
#[tokio::test]
async fn shutdown_times_out_in_flight_export() {
    for transport in [Transport::Http, Transport::Grpc] {
        check_shutdown(transport, Shutdown::Timeout).await;
    }
}

/// Scenario: Shutdown arrives with an expired deadline and a request still in flight.
/// Guarantees: Neither exporter needs a fresh timer or a response to report the timeout.
#[tokio::test]
async fn shutdown_with_expired_deadline() {
    for transport in [Transport::Http, Transport::Grpc] {
        check_shutdown(transport, Shutdown::Expired).await;
    }
}

/// Scenario: One held request fills the exporter and another batch waits for capacity.
/// Guarantees: Shutdown remains observable and only admitted batches count as timed out.
#[tokio::test]
async fn shutdown_at_capacity() {
    for transport in [Transport::Http, Transport::Grpc] {
        check_shutdown(transport, Shutdown::Full).await;
    }
}
