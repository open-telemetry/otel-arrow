// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Wire-protocol and lifecycle tests for the bounded WEF HTTP server.
//!
//! Most cases run real mTLS and Hyper over in-memory duplex streams, allowing
//! controlled backpressure and paused-time deadline checks without socket timing.
//! The loopback test additionally exercises listener binding, engine feedback,
//! and ingress drain through the public server entry point.
//!
//! Each harness owns isolated credentials and bounded pipeline channels. Tests
//! drive client and server futures locally without detached background work,
//! and use downstream receipt or explicit signals to coordinate lifecycle changes.
//! Filesystem setup and listener binding finish before timer tests pause the clock.

use super::super::tls::tests::{connector, fixture};
use super::*;
use futures::poll;
use otel_arrow_dfe_channel::mpsc::{Channel, Receiver};
use otel_arrow_dfe_engine::{
    control::{AckMsg, RuntimeControlMsg, runtime_ctrl_msg_channel},
    local::message::{LocalReceiver, LocalSender},
    message::{Receiver as EngineReceiver, Sender},
    testing::{test_node, test_pipeline_runtime_services},
};
use otel_arrow_dfe_otap::testing::next_ack;
use otel_arrow_dfe_telemetry::reporter::MetricsReporter;
use otel_arrow_dfe_test_tls_certs::{ExtendedKeyUsage, GeneratedCert};
use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::TlsConnector;

/// Per-test server, authorized TLS client, and observable pipeline endpoints.
///
/// The local effect handler forwards into `output`; tests decide when to provide
/// Ack/Nack feedback. `runtime` receives server-to-engine lifecycle notifications,
/// not the control messages sent to the server by individual tests.
struct Harness {
    /// Keep credential files alive for the lifetime of the fixture.
    _directory: tempfile::TempDir,
    server: Server,
    connector: TlsConnector,
    other_connector: TlsConnector,
    client: GeneratedCert,
    handler: receiver::EffectHandler<OtapPdata>,
    output: Receiver<OtapPdata>,
    runtime: otel_arrow_dfe_engine::control::RuntimeCtrlMsgReceiver<OtapPdata>,
}

/// Bind an ephemeral loopback listener with a one-slot downstream channel.
///
/// `advertise` enables the public collector origin and subscription delivery;
/// false keeps the server in handshake-only mode with empty enumeration.
async fn harness(advertise: bool) -> Harness {
    harness_with_config(advertise, |_| {}).await
}

async fn harness_with_config(advertise: bool, configure: impl FnOnce(&mut Config)) -> Harness {
    let (directory, server_ca, client_ca, mut config) = fixture();
    if advertise {
        config.public_endpoint = Some("https://collector".into());
    }
    configure(&mut config);
    let client = client_ca.issue_leaf(
        "host",
        Some("host.example.com"),
        Some(ExtendedKeyUsage::ClientAuth),
    );
    let connector = connector(&server_ca.cert_pem, Some(&client));
    let other = client_ca.issue_leaf(
        "other",
        Some("other.example.com"),
        Some(ExtendedKeyUsage::ClientAuth),
    );
    let other_connector = super::super::tls::tests::connector(&server_ca.cert_pem, Some(&other));
    config.auth.allowed_sources.push("other.example.com".into());
    let context = otel_arrow_dfe_engine::testing::exporter::create_test_pipeline_context()
        .with_node_context(
            "wef".into(),
            "urn:otel:receiver:windows_event_forwarding".into(),
            otel_arrow_dfe_config::node::NodeKind::Receiver,
            Default::default(),
        );
    let server = Server::bind(config, "wef", &context).await.unwrap();
    let (sender, output) = Channel::new(1);
    let (runtime, runtime_rx) = runtime_ctrl_msg_channel(8);
    let (_, reporter) = MetricsReporter::create_new_and_receiver(1);
    let handler = receiver::EffectHandler::new(
        test_node("wef"),
        [("out".into(), Sender::Local(LocalSender::mpsc(sender)))].into(),
        Some("out".into()),
        runtime,
        reporter,
        test_pipeline_runtime_services(),
    );
    Harness {
        _directory: directory,
        server,
        connector,
        other_connector,
        client,
        handler,
        output,
        runtime: runtime_rx,
    }
}

/// Use an opaque old version to exercise routing by stable subscription ID.
fn path(h: &Harness) -> String {
    format!(
        "/wsman/subscriptions/{}/old-version",
        h.server.transport.subscription_id
    )
}

/// Build action-specific SOAP fixtures, including one event and cursor for Events.
///
/// SubscriptionEnd identifies the source's subscription manager, independently
/// of the collector Identifier in the header.
fn soap(h: &Harness, action: Action, path: &str) -> String {
    let id = h.server.transport.subscription_id;
    let (headers, body) = match action {
        Action::Enumerate => (
            "<w:ResourceURI>http://schemas.microsoft.com/wbem/wsman/1/SubscriptionManager/Subscription</w:ResourceURI>".to_owned(),
            "<n:Enumerate><w:OptimizeEnumeration/></n:Enumerate>".to_owned(),
        ),
        Action::End => (
            "<w:ResourceURI>http://schemas.microsoft.com/wbem/wsman/1/wsman/FullDuplex</w:ResourceURI>".to_owned(),
            String::new(),
        ),
        _ => (
            format!("<e:Identifier>{id}</e:Identifier><w:AckRequested/>{}", if action == Action::Events { "<w:Bookmark>cursor</w:Bookmark>" } else { "" }),
            match action {
                Action::Events => r#"<w:Events><w:Event Action="http://schemas.dmtf.org/wbem/wsman/1/wsman/Event"><![CDATA[<Event xmlns="http://schemas.microsoft.com/win/2004/08/events/event"><System><Provider Name="Example"/><EventID>42</EventID><TimeCreated SystemTime="2026-09-22T19:28:11Z"/></System></Event>]]></w:Event></w:Events>"#.to_owned(),
                Action::Heartbeat => "<w:Events/>".to_owned(),
                _ => "<e:SubscriptionEnd><e:SubscriptionManager><a:Address>https://source.example/wsman</a:Address></e:SubscriptionManager><e:Status>http://schemas.xmlsoap.org/ws/2004/08/eventing/SourceShuttingDown</e:Status></e:SubscriptionEnd>".to_owned(),
            },
        ),
    };
    format!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:a="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:w="http://schemas.dmtf.org/wbem/wsman/1/wsman.xsd" xmlns:e="http://schemas.xmlsoap.org/ws/2004/08/eventing" xmlns:n="http://schemas.xmlsoap.org/ws/2004/09/enumeration"><s:Header><a:Action>{}</a:Action><a:MessageID>request</a:MessageID><a:To>https://collector{path}</a:To>{headers}</s:Header><s:Body>{body}</s:Body></s:Envelope>"#,
        action.uri()
    )
}

/// Frame already-encoded body bytes without normalizing headers or request paths,
/// so callers can mutate the raw request to exercise transport rejection paths.
fn http(path: &str, body: &[u8], charset: &str) -> Vec<u8> {
    let mut request = format!("POST {path} HTTP/1.1\r\nHost: collector\r\nContent-Type: application/soap+xml;charset={charset}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    request.extend_from_slice(body);
    request
}

/// Drive one authenticated connection to completion and retain its raw response.
///
/// This helper supplies no downstream feedback or drain signal. Delivery and
/// lifecycle tests instead drive their own client/server futures to control those
/// transitions. The outer timeout is a failure guard, not a synchronization delay.
async fn exchange(h: &Harness, request: &[u8]) -> (io::Result<()>, Vec<u8>) {
    exchange_as(h, &h.connector, request).await
}

async fn exchange_as(
    h: &Harness,
    connector: &TlsConnector,
    request: &[u8],
) -> (io::Result<()>, Vec<u8>) {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (_signal, drain) = oneshot::channel();
    let draining = Cell::new(false);
    let server = h.server.transport.connection(
        server_io,
        "127.0.0.1:1234".parse().unwrap(),
        &h.handler,
        &draining,
        drain.shared(),
    );
    let client = async {
        let mut stream = connector
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        stream.write_all(request).await.unwrap();
        let mut response = Vec::new();
        // A protocol error can close TLS without close_notify after writing HTTP.
        let result = stream.read_to_end(&mut response).await;
        if let Err(error) = result {
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        }
        response
    };
    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::join!(server, client)
    })
    .await
    .expect("connection and client must finish")
}

fn assert_status(bytes: &[u8], status: u16) {
    assert!(
        bytes.starts_with(format!("HTTP/1.1 {status} ").as_bytes()),
        "{:?}",
        String::from_utf8_lossy(bytes)
    );
}

/// Check the successful response's content type and close policy, then decode
/// its UTF-16LE body. Server responses use a fixed-length, non-chunked body.
fn response_xml(bytes: &[u8]) -> String {
    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
    assert!(headers.contains(SOAP_CONTENT_TYPE));
    assert!(headers.contains("connection: close"));
    wsman::decode_body(&bytes[end..], Encoding::Utf16Le, 32768).unwrap()
}

/// Scenario: Authorized sources send supported control actions with UTF-8 and both UTF-16 byte orders.
/// Guarantees: Only validated actions succeed, responses use UTF-16LE, and handshake-only mode advertises nothing.
#[tokio::test]
async fn serves_control_actions_and_encodings() {
    for advertise in [false, true] {
        let h = harness(advertise).await;
        let manager = "/wsman/SubscriptionManager/WEC";
        let xml = soap(&h, Action::Enumerate, manager);
        let (result, bytes) = exchange(&h, &http(manager, xml.as_bytes(), "utf-8")).await;
        result.unwrap();
        assert_status(&bytes, 200);
        let response = response_xml(&bytes);
        assert_eq!(response.contains("<e:Subscribe>"), advertise);
        for action in [Action::Heartbeat, Action::End, Action::SubscriptionEnd] {
            let path = path(&h);
            let xml = soap(&h, action, &path);
            for charset in ["utf-8", "UTF-16", "\"utf-16be\""] {
                let body = match charset {
                    "utf-8" => xml.as_bytes().to_vec(),
                    "UTF-16" => xml.encode_utf16().flat_map(u16::to_le_bytes).collect(),
                    _ => xml.encode_utf16().flat_map(u16::to_be_bytes).collect(),
                };
                let (result, bytes) = exchange(&h, &http(&path, &body, charset)).await;
                result.unwrap();
                let status = if !advertise {
                    404
                } else {
                    match action {
                        Action::Heartbeat => 200,
                        Action::End => 204,
                        _ => 200,
                    }
                };
                assert!(
                    bytes.starts_with(format!("HTTP/1.1 {status} ").as_bytes()),
                    "{action:?} {charset} advertise={advertise}: {:?}",
                    String::from_utf8_lossy(&bytes)
                );
                if status == 200 {
                    assert!(response_xml(&bytes).contains("/Ack"));
                }
            }
        }
    }
}

/// Scenario: HTTP metadata, wire bodies, and decoded XML violate independent transport bounds.
/// Guarantees: Unsupported requests fail explicitly without downstream output or a SOAP success response.
#[tokio::test]
async fn rejects_invalid_and_oversized_requests() {
    let mut h = harness(true).await;
    let path = path(&h);
    let xml = soap(&h, Action::Heartbeat, &path);
    let valid = String::from_utf8(http(&path, xml.as_bytes(), "utf-8")).unwrap();
    for (request, status) in [
        (valid.replacen("POST ", "GET ", 1), 405),
        (
            valid.replacen(&format!("POST {path}"), "POST /unknown", 1),
            404,
        ),
        (
            valid.replacen(&format!("POST {path}"), &format!("POST {path}?x=1"), 1),
            400,
        ),
        (valid.replace("charset=utf-8", "charset=ascii"), 415),
        (
            valid.replace("charset=utf-8", "charset=utf-8;charset=utf-16"),
            415,
        ),
        (
            valid.replace(
                "Content-Length:",
                "Content-Encoding: gzip\r\nContent-Length:",
            ),
            415,
        ),
        (
            valid.replace("Content-Length:", "Trailer: x\r\nContent-Length:"),
            415,
        ),
        (
            valid.replace(
                "Content-Length:",
                "Content-Type: application/soap+xml;charset=utf-8\r\nContent-Length:",
            ),
            415,
        ),
    ] {
        let (result, bytes) = exchange(&h, request.as_bytes()).await;
        result.unwrap();
        assert_status(&bytes, status);
    }

    h.server.transport.config.limits.max_request_bytes = xml.len() - 1;
    let (_, bytes) = exchange(&h, valid.as_bytes()).await;
    assert_status(&bytes, 413);
    let chunked = format!(
        "POST {path} HTTP/1.1\r\nHost: collector\r\nContent-Type: application/soap+xml;charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{xml}\r\n0\r\n\r\n",
        xml.len()
    );
    let (_, bytes) = exchange(&h, chunked.as_bytes()).await;
    assert_status(&bytes, 413);
    h.server.transport.config.limits.max_request_bytes = 16384;
    h.server.transport.config.limits.max_decompressed_bytes = xml.len() - 1;
    let (_, bytes) = exchange(&h, valid.as_bytes()).await;
    assert_status(&bytes, 413);
    assert!(h.output.recv().now_or_never().is_none());
}

/// Scenario: Generic and explicitly endian-qualified UTF-16 requests carry either BOM byte order.
/// Guarantees: Generic UTF-16 follows the BOM, explicit mismatches fail, and existing unmarked little-endian WEF requests remain accepted.
#[tokio::test]
async fn honors_utf16_bom_without_overriding_explicit_charset() {
    let h = harness(true).await;
    let path = path(&h);
    let xml = soap(&h, Action::Heartbeat, &path);
    for little_endian in [true, false] {
        let bom = if little_endian {
            [0xff, 0xfe]
        } else {
            [0xfe, 0xff]
        };
        let body: Vec<u8> = bom
            .into_iter()
            .chain(xml.encode_utf16().flat_map(|unit| {
                if little_endian {
                    unit.to_le_bytes()
                } else {
                    unit.to_be_bytes()
                }
            }))
            .collect();
        for charset in ["UTF-16", "\"utf-16\"", "utf-16le", "utf-16be"] {
            let explicit_mismatch = (charset == "utf-16le" && !little_endian)
                || (charset == "utf-16be" && little_endian);
            let (result, bytes) = exchange(&h, &http(&path, &body, charset)).await;
            result.unwrap();
            assert_status(&bytes, if explicit_mismatch { 400 } else { 200 });
            if !explicit_mismatch {
                assert!(response_xml(&bytes).contains("/Ack"));
            }
        }
    }
    let unmarked: Vec<u8> = xml.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let (result, bytes) = exchange(&h, &http(&path, &unmarked, "utf-16")).await;
    result.unwrap();
    assert_status(&bytes, 200);
}

/// Scenario: Accept fails twice while an existing Events request awaits downstream feedback.
/// Guarantees: Retries are delayed, Ack and response writes progress during backoff, and a later connection succeeds without losing committed progress.
#[tokio::test]
async fn accept_errors_back_off_without_cancelling_delivery() {
    let h = harness(true).await;
    let path = path(&h);
    let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
    let heartbeat = http(
        &path,
        soap(&h, Action::Heartbeat, &path).as_bytes(),
        "utf-8",
    );
    let source = SourceIdentity::from_verified_certificate(
        &CertificateDer::from_pem_slice(h.client.cert_pem.as_bytes()).unwrap(),
        &h.server.transport.config.auth,
    )
    .unwrap();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let peer = "127.0.0.1:1234".parse().unwrap();
    let (mut input_tx, input_rx) = futures::channel::mpsc::channel(3);
    input_tx.try_send(Ok((server_io, peer))).unwrap();
    let attempts = Cell::new(0);
    let incoming = input_rx.inspect(|_| attempts.set(attempts.get() + 1));
    let (control_tx, control_rx) = Channel::new(8);
    let control =
        receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
    let mut run = Box::pin(h.server.transport.run(incoming, control, h.handler));
    tokio::time::pause();
    let (mut stream, pdata) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut run => panic!("server stopped before delivery: {:?}", result.err()),
            ready = async {
                let mut stream = h.connector.connect(
                    ServerName::try_from("localhost").unwrap(), client_io,
                ).await.unwrap();
                stream.write_all(&request).await.unwrap();
                let pdata = h.output.recv().await.unwrap();
                (stream, pdata)
            } => ready,
        }
    })
    .await
    .expect("delivery reaches downstream");
    input_tx
        .try_send(Err(io::Error::other("temporary descriptor exhaustion")))
        .unwrap();
    input_tx
        .try_send(Err(io::Error::from(io::ErrorKind::ConnectionAborted)))
        .unwrap();
    let (second_server, second_client) = tokio::io::duplex(64 * 1024);
    input_tx.try_send(Ok((second_server, peer))).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        futures::future::poll_fn(|cx| {
            assert!(
                run.as_mut().poll(cx).is_pending(),
                "accept failure must not stop the server"
            );
            if attempts.get() == 2 {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .expect("first accept error is processed");
    let failed_at = Instant::now();
    tokio::time::advance(ACCEPT_RETRY_DELAY / 2).await;
    assert!(poll!(&mut run).is_pending());
    assert_eq!(attempts.get(), 2, "must not retry before backoff expires");
    control_tx
        .send(NodeControlMsg::Ack(next_ack(AckMsg::new(pdata)).unwrap().1))
        .unwrap();
    let bytes = tokio::time::timeout(ACCEPT_RETRY_DELAY / 4, async {
        tokio::select! {
            result = &mut run => panic!("accept backoff cancelled delivery: {:?}", result.err()),
            bytes = async {
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes).await.unwrap();
                bytes
            } => bytes,
        }
    })
    .await
    .expect("feedback and response must progress before accept retry");
    assert_status(&bytes, 200);
    assert!(response_xml(&bytes).contains("/Ack"));
    assert!(
        h.server
            .transport
            .delivery
            .bookmark(&source)
            .unwrap()
            .as_xml()
            .contains("cursor")
    );
    assert_eq!(attempts.get(), 2);
    assert!(Instant::now() < failed_at + ACCEPT_RETRY_DELAY);

    tokio::time::advance(ACCEPT_RETRY_DELAY).await;
    tokio::time::timeout(
        Duration::from_secs(5),
        futures::future::poll_fn(|cx| {
            assert!(run.as_mut().poll(cx).is_pending());
            if attempts.get() == 3 {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .expect("retry consumes the second error");
    tokio::time::advance(ACCEPT_RETRY_DELAY / 2).await;
    assert!(poll!(&mut run).is_pending());
    assert_eq!(attempts.get(), 3, "each failure must restart backoff");
    tokio::time::advance(ACCEPT_RETRY_DELAY).await;
    let client = async {
        let mut stream = h
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), second_client)
            .await
            .unwrap();
        stream.write_all(&heartbeat).await.unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes).await.unwrap();
        assert_status(&bytes, 200);
        control_tx
            .send(NodeControlMsg::Shutdown {
                deadline: Instant::now().into_std(),
                reason: "test".into(),
            })
            .unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, client) })
            .await
            .expect("accepting resumes after backoff");
    let _terminal = result.unwrap();
    assert_eq!(attempts.get(), 4);
}

/// Scenario: Drain or shutdown arrives while a listener is backing off after an accept error.
/// Guarantees: Lifecycle controls complete without waiting for the retry timer or polling ingress again.
#[tokio::test]
async fn lifecycle_interrupts_accept_backoff() {
    for drain in [false, true] {
        let mut h = harness(false).await;
        let attempts = Cell::new(0);
        let incoming = futures::stream::poll_fn(|_| {
            attempts.set(attempts.get() + 1);
            std::task::Poll::Ready(Some(Err::<(tokio::io::DuplexStream, SocketAddr), _>(
                io::Error::other("temporary descriptor exhaustion"),
            )))
        });
        let (control_tx, control_rx) = Channel::new(8);
        let control =
            receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
        let mut run = Box::pin(h.server.transport.run(incoming, control, h.handler));
        tokio::time::pause();
        assert!(poll!(&mut run).is_pending());
        assert_eq!(attempts.get(), 1);
        let started = Instant::now();
        if drain {
            control_tx
                .send(NodeControlMsg::DrainIngress {
                    deadline: (started + Duration::from_secs(30)).into_std(),
                    reason: "test".into(),
                })
                .unwrap();
            tokio::time::timeout(ACCEPT_RETRY_DELAY / 2, async {
                tokio::select! {
                    result = &mut run => panic!("server stopped during drain: {:?}", result.err()),
                    message = h.runtime.recv() => assert!(matches!(
                        message.unwrap(), RuntimeControlMsg::ReceiverDrained { .. }
                    )),
                }
            })
            .await
            .expect("drain must interrupt accept backoff");
        }
        control_tx
            .send(NodeControlMsg::Shutdown {
                deadline: Instant::now().into_std(),
                reason: "test".into(),
            })
            .unwrap();
        let _terminal = tokio::time::timeout(ACCEPT_RETRY_DELAY / 2, run)
            .await
            .expect("shutdown must interrupt accept backoff")
            .unwrap();
        assert_eq!(attempts.get(), 1);
        assert_eq!(Instant::now(), started);
        tokio::time::resume();
    }
}
/// Scenario: discovery and termination overlap a delivery awaiting downstream feedback.
/// Guarantees: notices preserve pending work; enumeration advertises only committed, source-scoped progress, including after Nack.
#[tokio::test]
async fn events_wait_for_ack_and_commit() {
    let h = harness(true).await;
    let path = path(&h);
    let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
    let source = SourceIdentity::from_verified_certificate(
        &CertificateDer::from_pem_slice(h.client.cert_pem.as_bytes()).unwrap(),
        &h.server.transport.config.auth,
    )
    .unwrap();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (_signal, drain) = oneshot::channel();
    let draining = Cell::new(false);
    let server = h.server.transport.connection(
        server_io,
        "127.0.0.1:1234".parse().unwrap(),
        &h.handler,
        &draining,
        drain.shared(),
    );
    let client = async {
        let mut stream = h
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        stream.write_all(&request).await.unwrap();
        let pdata = h.output.recv().await.unwrap();
        let mut bytes = Vec::new();
        let mut reading = Box::pin(stream.read_to_end(&mut bytes));
        assert!(
            poll!(&mut reading).is_pending(),
            "must not Ack before feedback"
        );
        assert!(h.server.transport.delivery.bookmark(&source).is_none());
        {
            let manager = "/wsman/SubscriptionManager/WEC";
            let enumerate = http(
                manager,
                soap(&h, Action::Enumerate, manager).as_bytes(),
                "utf-8",
            );
            let (result, bytes) = exchange(&h, &enumerate).await;
            result.unwrap();
            assert!(!response_xml(&bytes).contains(">cursor<"));
            let termination = http(
                &path,
                soap(&h, Action::SubscriptionEnd, &path).as_bytes(),
                "utf-8",
            );
            let (result, bytes) = exchange(&h, &termination).await;
            result.unwrap();
            assert_status(&bytes, 200);
            assert_eq!(h.server.transport.delivery.counts(), (1, 1));
            assert_eq!(
                request_count(&h.server.transport, Action::Events, RequestOutcome::Success),
                0
            );
        }
        let ack = next_ack(AckMsg::new(pdata)).unwrap().1;
        assert!(h.server.transport.delivery.handle_ack(ack).unwrap());
        let _ = reading.await.unwrap();
        assert_status(&bytes, 200);
        assert!(response_xml(&bytes).contains("/Ack"));
        assert!(
            h.server
                .transport
                .delivery
                .bookmark(&source)
                .unwrap()
                .as_xml()
                .contains("cursor")
        );
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(server, client)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(
        request_count(&h.server.transport, Action::Events, RequestOutcome::Success),
        1
    );
    let manager = "/wsman/SubscriptionManager/WEC";
    let enumerate = http(
        manager,
        soap(&h, Action::Enumerate, manager).as_bytes(),
        "utf-8",
    );
    let (result, bytes) = exchange(&h, &enumerate).await;
    result.unwrap();
    assert!(response_xml(&bytes).contains(">cursor<"));
    let (result, bytes) = exchange_as(&h, &h.other_connector, &enumerate).await;
    result.unwrap();
    assert!(!response_xml(&bytes).contains(">cursor<"));

    let rejected = http(
        &path,
        soap(&h, Action::Events, &path)
            .replace(">cursor<", ">uncommitted<")
            .as_bytes(),
        "utf-8",
    );
    let feedback = async {
        let pdata = h.output.recv().await.unwrap();
        let (result, bytes) = exchange(&h, &enumerate).await;
        result.unwrap();
        let xml = response_xml(&bytes);
        assert!(xml.contains(">cursor<") && !xml.contains(">uncommitted<"));
        let nack = otel_arrow_dfe_otap::testing::next_nack(
            otel_arrow_dfe_engine::control::NackMsg::new("rejected", pdata),
        )
        .unwrap()
        .1;
        assert!(h.server.transport.delivery.handle_nack(nack).unwrap());
    };
    let ((result, bytes), ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(exchange(&h, &rejected), feedback)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_status(&bytes, 503);
    assert_eq!(
        request_count(
            &h.server.transport,
            Action::Events,
            RequestOutcome::Rejected
        ),
        1
    );
    let (result, bytes) = exchange(&h, &enumerate).await;
    result.unwrap();
    assert!(response_xml(&bytes).contains(">cursor<"));
}

/// Scenario: UTF-16 deliveries carry bookmarks that fit the request but may overflow enumeration.
/// Guarantees: Acked progress can be re-advertised; oversized candidates never forward or replace it.
#[tokio::test]
async fn rejects_unadvertisable_bookmarks_before_forwarding() {
    let h = harness_with_config(true, |config| {
        config.limits.max_request_bytes = 32768;
    })
    .await;
    let path = path(&h);
    let manager = "/wsman/SubscriptionManager/WEC";
    let enumerate = http(
        manager,
        soap(&h, Action::Enumerate, manager)
            .replace(
                "<a:MessageID>request</a:MessageID>",
                "<a:MessageID>urn:uuid:11111111-2222-3333-4444-555555555555</a:MessageID>",
            )
            .as_bytes(),
        "utf-8",
    );
    let committed = "x".repeat(12000);
    for (cursor, status) in [(&committed, 200), (&"y".repeat(15000), 413)] {
        let xml = soap(&h, Action::Events, &path)
            .replace(">cursor<", &format!(">{cursor}<"))
            .replace(
                "<w:AckRequested/>",
                "<w:AckRequested/><w:MaxEnvelopeSize>4096</w:MaxEnvelopeSize>",
            );
        let mut body = vec![0xff, 0xfe];
        for unit in xml.encode_utf16() {
            body.extend_from_slice(&unit.to_le_bytes());
        }
        assert!(
            body.len() <= 32768,
            "delivery itself must fit the input limit"
        );
        let request = http(&path, &body, "utf-16");
        let forwarded = Cell::new(false);
        let feedback = async {
            let pdata = h.output.recv().await.unwrap();
            forwarded.set(true);
            let ack = next_ack(AckMsg::new(pdata)).unwrap().1;
            assert!(h.server.transport.delivery.handle_ack(ack).unwrap());
            std::future::pending::<()>().await;
        };
        let (result, bytes) = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::select! {
                result = exchange(&h, &request) => result,
                () = feedback => unreachable!("feedback remains pending after Ack"),
            }
        })
        .await
        .unwrap();
        result.unwrap();
        assert_status(&bytes, status);
        assert_eq!(forwarded.get(), status == 200);
        assert!(poll!(Box::pin(h.output.recv())).is_pending());
        let (result, bytes) = exchange(&h, &enumerate).await;
        result.unwrap();
        assert_status(&bytes, 200);
        assert!(response_xml(&bytes).contains(&format!(">{committed}<")));
    }
}

fn request_count(transport: &Transport, action: Action, outcome: RequestOutcome) -> u64 {
    transport
        .metrics
        .requests
        .borrow()
        .get(super::super::metrics::RequestAttributes {
            action: action.into(),
            outcome,
        })
        .requests
        .get()
}

/// Scenario: the engine collects telemetry while a delivery awaits Ack and after its response.
/// Guarantees: live gauges reflect admission, success is counted only after commit, and reports do not duplicate deltas.
#[tokio::test]
async fn reports_live_delivery_state_and_request_outcomes() {
    use otel_arrow_dfe_telemetry::metrics::MetricValue;
    let h = harness(true).await;
    let path = path(&h);
    let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let incoming = futures::stream::iter([Ok((server_io, "127.0.0.1:1234".parse().unwrap()))])
        .chain(futures::stream::pending());
    let (control_tx, control_rx) = Channel::new(8);
    let control =
        receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
    let (snapshots, reporter) = MetricsReporter::create_new_and_receiver(32);
    let run = h.server.transport.run(incoming, control, h.handler);
    let client = async {
        let mut stream = h
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        stream.write_all(&request).await.unwrap();
        let pdata = h.output.recv().await.unwrap();
        control_tx
            .send(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter.clone(),
            })
            .unwrap();
        let state = snapshots.recv_async().await.unwrap();
        let value =
            |name: &str, snapshot: &otel_arrow_dfe_telemetry::metrics::MetricSetSnapshot| {
                let index = snapshot
                    .descriptor()
                    .metrics
                    .iter()
                    .position(|metric| metric.name == name)
                    .unwrap();
                snapshot.get_metrics()[index].clone()
            };
        assert_eq!(value("active.connections", &state), MetricValue::U64(1));
        assert_eq!(value("retained.sources", &state), MetricValue::U64(1));
        assert_eq!(value("in.flight.batches", &state), MetricValue::U64(1));
        control_tx
            .send(NodeControlMsg::Ack(next_ack(AckMsg::new(pdata)).unwrap().1))
            .unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes).await.unwrap();
        assert_status(&bytes, 200);
        control_tx
            .send(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter.clone(),
            })
            .unwrap();
        let state = snapshots.recv_async().await.unwrap();
        assert_eq!(value("in.flight.batches", &state), MetricValue::U64(0));
        let requests = snapshots.recv_async().await.unwrap();
        assert_eq!(
            requests.measurement_attribute_value("wef.action"),
            Some("events")
        );
        assert_eq!(
            requests.measurement_attribute_value("wef.outcome"),
            Some("success")
        );
        assert_eq!(value("requests", &requests), MetricValue::U64(1));
        control_tx
            .send(NodeControlMsg::CollectTelemetry {
                metrics_reporter: reporter,
            })
            .unwrap();
        control_tx
            .send(NodeControlMsg::Shutdown {
                deadline: Instant::now().into_std(),
                reason: "test".into(),
            })
            .unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(run, client) })
            .await
            .expect("telemetry collection and server shutdown must complete");
    let terminal = result.unwrap();
    assert_eq!(
        terminal.metrics().len(),
        1,
        "reported deltas are not repeated at shutdown"
    );
    let remaining: Vec<_> = snapshots.try_iter().collect();
    assert_eq!(remaining.len(), 1, "only the final state snapshot remains");
    assert_eq!(remaining[0].measurement_attributes().count(), 0);
}

/// Scenario: A real loopback TLS delivery is draining while downstream Ack is pending.
/// Guarantees: The engine control loop routes feedback during drain, completes the response, and closes the listener.
#[tokio::test]
async fn drains_admitted_delivery_with_live_feedback() {
    let mut h = harness(true).await;
    let path = path(&h);
    let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
    let address = h.server.local_addr().unwrap();
    let (control_tx, control_rx) = Channel::new(8);
    let control =
        receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
    let run = h.server.run(control, h.handler);
    let client = async {
        let socket = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut stream = h
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), socket)
            .await
            .unwrap();
        stream.write_all(&request).await.unwrap();
        let pdata = h.output.recv().await.unwrap();
        control_tx
            .send(NodeControlMsg::DrainIngress {
                deadline: (Instant::now() + Duration::from_secs(30)).into_std(),
                reason: "test".into(),
            })
            .unwrap();
        control_tx
            .send(NodeControlMsg::Ack(next_ack(AckMsg::new(pdata)).unwrap().1))
            .unwrap();
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes).await.unwrap();
        assert_status(&bytes, 200);
        assert!(matches!(
            h.runtime.recv().await.unwrap(),
            RuntimeControlMsg::ReceiverDrained { .. }
        ));
        assert!(
            tokio::net::TcpStream::connect(address).await.is_err(),
            "drain must close the listener"
        );
        control_tx
            .send(NodeControlMsg::Shutdown {
                deadline: Instant::now().into_std(),
                reason: "test".into(),
            })
            .unwrap();
    };
    // Real sockets cannot use paused-time auto-advance.
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(60), async { tokio::join!(run, client) })
            .await
            .unwrap();
    let _terminal = result.unwrap();
}

/// Scenario: Ingress has closed and drain completion is polled while a delivered batch still awaits Ack.
/// Guarantees: No drained notification is sent before feedback; Ack completes the response and then permits drain completion.
#[tokio::test]
async fn withholds_drained_notification_until_ack() {
    let mut h = harness(true).await;
    let path = path(&h);
    let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let (ingress_alive, ingress_closed) = oneshot::channel::<()>();
    let incoming = futures::stream::iter([Ok((server_io, "127.0.0.1:1234".parse().unwrap()))])
        .chain(futures::stream::pending())
        .map(move |item| {
            // Dropping the incoming stream cancels this channel, proving drain was processed.
            let _ = &ingress_alive;
            item
        });
    let (control_tx, control_rx) = Channel::new(8);
    let control =
        receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
    let mut run = Box::pin(h.server.transport.run(incoming, control, h.handler));
    tokio::time::pause();
    let setup = async {
        tokio::select! {
            result = &mut run => panic!("server stopped before delivery: {:?}", result.err()),
            ready = async {
            let mut stream = h
                .connector
                .connect(ServerName::try_from("localhost").unwrap(), client_io)
                .await
                .unwrap();
            stream.write_all(&request).await.unwrap();
                let pdata = h.output.recv().await.unwrap();
                (stream, pdata)
            } => ready,
        }
    };
    let (mut stream, pdata) = tokio::time::timeout(Duration::from_secs(5), setup)
        .await
        .expect("delivery must reach downstream");
    control_tx
        .send(NodeControlMsg::DrainIngress {
            deadline: (Instant::now() + Duration::from_secs(30)).into_std(),
            reason: "test".into(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut run => panic!("server stopped during drain: {:?}", result.err()),
            closed = ingress_closed => assert!(closed.is_err(), "drain must drop ingress"),
        }
    })
    .await
    .expect("server must process ingress drain");
    // Drain handling yields at the end of its control-loop iteration. Poll the
    // next iteration's completion branch with Ack still withheld.
    assert!(poll!(&mut run).is_pending());
    assert!(
        h.runtime.recv().now_or_never().is_none(),
        "processed drain must not report completion while Ack is withheld"
    );
    control_tx
        .send(NodeControlMsg::Ack(next_ack(AckMsg::new(pdata)).unwrap().1))
        .unwrap();
    let finish = async {
        let mut bytes = Vec::new();
        let _ = stream.read_to_end(&mut bytes).await.unwrap();
        assert_status(&bytes, 200);
        assert!(response_xml(&bytes).contains("/Ack"));
        assert!(matches!(
            h.runtime.recv().await.unwrap(),
            RuntimeControlMsg::ReceiverDrained { .. }
        ));
        control_tx
            .send(NodeControlMsg::Shutdown {
                deadline: Instant::now().into_std(),
                reason: "test".into(),
            })
            .unwrap();
    };
    let (result, ()) =
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, finish) })
            .await
            .expect("Ack must complete response and drain");
    let _terminal = result.unwrap();
}

/// Scenario: An authenticated client stalls in HTTP headers or body using in-memory TLS I/O.
/// Guarantees: The original request deadline is finite and a partial body never reaches downstream.
#[tokio::test]
async fn bounds_header_and_body_read_time() {
    let h = harness(true).await;
    let path = path(&h);
    let partial = format!(
        "POST {path} HTTP/1.1\r\nHost: collector\r\nContent-Type: application/soap+xml;charset=utf-8\r\nContent-Length: 100\r\n\r\n<"
    );
    tokio::time::pause();
    for request in [b"POST /".as_slice(), partial.as_bytes()] {
        let start = Instant::now();
        let (result, bytes) = exchange(&h, request).await;
        let elapsed = Instant::now() - start;
        let limit = h.server.transport.config.limits.request_timeout;
        // Tokio's timer wheel rounds deadlines up to the next millisecond.
        assert!(elapsed >= limit && elapsed <= limit + Duration::from_millis(1));
        if request == partial.as_bytes() {
            result.unwrap();
            assert_status(&bytes, 408);
        } else {
            assert!(result.is_err());
        }
        assert!(h.output.recv().now_or_never().is_none());
    }
}

/// Scenario: Valid request bodies reach the wire-byte bound, then exceed it; HTTP headers exceed either cap.
/// Guarantees: Exact body limits work, overflow is rejected for both framing modes, and oversized headers cannot bypass Hyper's bounds.
#[tokio::test]
async fn enforces_wire_and_header_boundaries() {
    let mut h = harness(true).await;
    let path = path(&h);
    let mut xml = soap(&h, Action::Heartbeat, &path);
    xml.extend(std::iter::repeat_n(' ', 4096 - xml.len()));
    h.server.transport.config.limits.max_request_bytes = 4096;
    for extra in ["", " "] {
        let body = format!("{xml}{extra}");
        let chunked = format!(
            "POST {path} HTTP/1.1\r\nHost: collector\r\nContent-Type: application/soap+xml;charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
            body.len()
        );
        for request in [http(&path, body.as_bytes(), "utf-8"), chunked.into_bytes()] {
            let (result, response) = exchange(&h, &request).await;
            result.unwrap();
            assert_status(&response, if extra.is_empty() { 200 } else { 413 });
        }
    }
    for headers in [
        format!("X-Oversized: {}\r\n", "a".repeat(MAX_HEADER_BYTES)),
        "X-Header: value\r\n".repeat(MAX_HEADERS + 1),
    ] {
        let request = format!("POST {path} HTTP/1.1\r\nHost: collector\r\n{headers}\r\n");
        let (_, response) = exchange(&h, request.as_bytes()).await;
        assert_status(&response, 431);
    }
}

/// Scenario: An Events client disconnects after enqueue, or receives a downstream Nack.
/// Guarantees: Neither failure commits progress or returns HTTP success, and late feedback cannot resurrect a cancelled request.
#[tokio::test]
async fn rejects_nack_and_disconnected_delivery() {
    use otel_arrow_dfe_engine::control::NackMsg;
    use otel_arrow_dfe_otap::testing::next_nack;

    for disconnect in [false, true] {
        let h = harness(true).await;
        let path = path(&h);
        let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
        let source = SourceIdentity::from_verified_certificate(
            &CertificateDer::from_pem_slice(h.client.cert_pem.as_bytes()).unwrap(),
            &h.server.transport.config.auth,
        )
        .unwrap();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (_signal, drain) = oneshot::channel();
        let draining = Cell::new(false);
        let server = h.server.transport.connection(
            server_io,
            "127.0.0.1:1234".parse().unwrap(),
            &h.handler,
            &draining,
            drain.shared(),
        );
        let client = async {
            let mut stream = h
                .connector
                .connect(ServerName::try_from("localhost").unwrap(), client_io)
                .await
                .unwrap();
            stream.write_all(&request).await.unwrap();
            let pdata = h.output.recv().await.unwrap();
            if disconnect {
                drop(stream);
                Some(next_ack(AckMsg::new(pdata)).unwrap().1)
            } else {
                let nack = next_nack(NackMsg::new("rejected", pdata)).unwrap().1;
                assert!(h.server.transport.delivery.handle_nack(nack).unwrap());
                let mut bytes = Vec::new();
                let _ = stream.read_to_end(&mut bytes).await.unwrap();
                assert_status(&bytes, 503);
                None
            }
        };
        let (result, late) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
        if let Some(ack) = late {
            assert!(result.is_err());
            assert!(!h.server.transport.delivery.handle_ack(ack).unwrap());
        } else {
            result.unwrap();
        }
        assert!(h.server.transport.delivery.bookmark(&source).is_none());
    }
}

/// Scenario: A client completes mTLS and starts reading enumeration, then stops before the response completes.
/// Guarantees: Response writes release their connection slot at the finite connection deadline.
#[tokio::test]
async fn bounds_blocked_response_writes() {
    let mut h = harness(true).await;
    h.server.transport.config.subscriptions[0].query =
        format!("<QueryList>{}</QueryList>", "<Query/>".repeat(8192));
    h.server.transport.advertisement =
        Advertisement::from_config(&h.server.transport.config, "wef").unwrap();
    let path = "/wsman/SubscriptionManager/WEC";
    let request = http(path, soap(&h, Action::Enumerate, path).as_bytes(), "utf-8");
    // Use 16 KiB (TLS's maximum plaintext record size) to let handshake traffic
    // progress; the much larger enumeration response still blocks without reads.
    let (server_io, client_io) = tokio::io::duplex(16 * 1024);
    let (_signal, drain) = oneshot::channel();
    let draining = Cell::new(false);
    let server = h.server.transport.connection(
        server_io,
        "127.0.0.1:1234".parse().unwrap(),
        &h.handler,
        &draining,
        drain.shared(),
    );
    tokio::time::pause();
    let (done_tx, done_rx) = oneshot::channel();
    let server = async {
        let result = server.await;
        done_tx.send(()).unwrap();
        result
    };
    let client = async {
        let mut stream = h
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), client_io)
            .await
            .unwrap();
        stream.write_all(&request).await.unwrap();
        let mut first = [0];
        let _ = stream.read_exact(&mut first).await.unwrap();
        assert_eq!(
            first, *b"H",
            "response has started before the reader stalls"
        );
        done_rx.await.unwrap();
        drop(stream);
    };
    let start = Instant::now();
    let (result, ()) = tokio::join!(server, client);
    let error = result.unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error:?}");
    let elapsed = Instant::now() - start;
    let limit = h.server.transport.connection_budget;
    assert!(elapsed >= limit && elapsed <= limit + Duration::from_millis(1));
}

/// Scenario: Ingress drain arrives while a client has sent no TLS handshake bytes.
/// Guarantees: Draining cancels unauthenticated work immediately rather than waiting for its handshake timeout.
#[tokio::test]
async fn drain_cancels_handshakes() {
    let h = harness(false).await;
    let (server_io, _client_io) = tokio::io::duplex(512);
    let (signal, drain) = oneshot::channel();
    let draining = Cell::new(false);
    tokio::time::pause();
    let mut server = Box::pin(h.server.transport.connection(
        server_io,
        "127.0.0.1:1234".parse().unwrap(),
        &h.handler,
        &draining,
        drain.shared(),
    ));
    assert!(poll!(&mut server).is_pending());
    let start = Instant::now();
    draining.set(true);
    signal.send(()).unwrap();
    server.await.unwrap();
    assert_eq!(Instant::now(), start);
}

/// Scenario: Two connections arrive with a one-connection limit and the first stalls during TLS.
/// Guarantees: Handshakes consume admission capacity, and closing one releases exactly one slot.
#[tokio::test]
async fn bounds_connections_including_handshakes() {
    let mut h = harness(false).await;
    h.server.transport.config.limits.max_connections = 1;
    let (first, first_client) = tokio::io::duplex(512);
    let (second, _second_client) = tokio::io::duplex(512);
    let accepted = Cell::new(0);
    let peer = "127.0.0.1:1234".parse().unwrap();
    let incoming = futures::stream::iter([Ok((first, peer)), Ok((second, peer))])
        .inspect(|_| accepted.set(accepted.get() + 1))
        .chain(futures::stream::pending());
    let (control_tx, control_rx) = Channel::new(8);
    let control =
        receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
    let mut run = Box::pin(h.server.transport.run(incoming, control, h.handler));
    tokio::time::pause();
    assert!(poll!(&mut run).is_pending());
    assert_eq!(accepted.get(), 1);
    assert!(poll!(&mut run).is_pending());
    assert_eq!(
        accepted.get(),
        1,
        "TLS must count against the connection cap"
    );
    drop(first_client);
    tokio::time::timeout(
        Duration::from_secs(1),
        futures::future::poll_fn(|cx| {
            assert!(run.as_mut().poll(cx).is_pending());
            if accepted.get() == 2 {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        }),
    )
    .await
    .expect("closing the first connection releases its slot");
    control_tx
        .send(NodeControlMsg::Shutdown {
            deadline: Instant::now().into_std(),
            reason: "test".into(),
        })
        .unwrap();
    let _terminal = run.await.unwrap();
}

/// Scenario: Drain expires or immediate shutdown arrives while a forwarded delivery awaits Ack.
/// Guarantees: Owned connections close, pending progress is rejected, and late Ack cannot commit.
#[tokio::test]
async fn forced_stop_rejects_pending_delivery() {
    for shutdown in [false, true] {
        let mut h = harness(true).await;
        let path = path(&h);
        let request = http(&path, soap(&h, Action::Events, &path).as_bytes(), "utf-8");
        let source = SourceIdentity::from_verified_certificate(
            &CertificateDer::from_pem_slice(h.client.cert_pem.as_bytes()).unwrap(),
            &h.server.transport.config.auth,
        )
        .unwrap();
        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let incoming = futures::stream::iter([Ok((server_io, "127.0.0.1:1234".parse().unwrap()))])
            .chain(futures::stream::pending());
        let (control_tx, control_rx) = Channel::new(8);
        let control =
            receiver::ControlChannel::new(EngineReceiver::Local(LocalReceiver::mpsc(control_rx)));
        let run = h.server.transport.run(incoming, control, h.handler);
        tokio::time::pause();
        let client = async {
            let mut stream = h
                .connector
                .connect(ServerName::try_from("localhost").unwrap(), client_io)
                .await
                .unwrap();
            stream.write_all(&request).await.unwrap();
            let pdata = h.output.recv().await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(1);
            let message = if shutdown {
                NodeControlMsg::Shutdown {
                    deadline: Instant::now().into_std(),
                    reason: "test".into(),
                }
            } else {
                NodeControlMsg::DrainIngress {
                    deadline: deadline.into_std(),
                    reason: "test".into(),
                }
            };
            control_tx.send(message).unwrap();
            let mut bytes = Vec::new();
            let error = stream.read_to_end(&mut bytes).await.unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
            assert!(bytes.is_empty(), "a forced stop cannot send a SOAP Ack");
            if !shutdown {
                assert!(Instant::now() >= deadline);
                assert!(matches!(
                    h.runtime.recv().await.unwrap(),
                    RuntimeControlMsg::ReceiverDrained { .. }
                ));
                control_tx
                    .send(NodeControlMsg::Shutdown {
                        deadline: Instant::now().into_std(),
                        reason: "test".into(),
                    })
                    .unwrap();
            }
            next_ack(AckMsg::new(pdata)).unwrap().1
        };
        let (result, ack) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, client) })
                .await
                .unwrap();
        let terminal = result.unwrap();
        assert!(!h.server.transport.delivery.handle_ack(ack).unwrap());
        assert!(h.server.transport.delivery.bookmark(&source).is_none());
        assert_eq!(h.server.transport.delivery.counts(), (1, 0));
        let requests: Vec<_> = terminal
            .metrics()
            .iter()
            .filter(|snapshot| snapshot.measurement_attribute_value("wef.action") == Some("events"))
            .collect();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].measurement_attribute_value("wef.outcome"),
            Some("cancelled")
        );
        assert_eq!(
            requests[0].get_metrics(),
            &[otel_arrow_dfe_telemetry::metrics::MetricValue::U64(1)]
        );
        tokio::time::resume();
    }
}
