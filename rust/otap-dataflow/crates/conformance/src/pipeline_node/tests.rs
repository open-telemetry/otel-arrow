// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_pdata::proto::opentelemetry::collector::{
    logs::v1::ExportLogsPartialSuccess, metrics::v1::ExportMetricsPartialSuccess,
};

/// Scenario: a silent peer feeds the processor while the injected record reaches out directly.
/// Guarantees: both syslog and OTLP probes reject disconnected and parallel bypasses before rollout.
#[test]
fn processor_must_own_the_observed_path() -> Result<()> {
    let baseline: Value =
        serde_yaml::from_str(include_str!("../../fixtures/baseline-pipeline.yaml"))?;
    for input in ["syslog", "otlp-logs"] {
        for connections in [
            json!([{"from":"input","to":"out"},{"from":"silent","to":"subject"},{"from":"subject","to":"discard"}]),
            json!([{"from":"input","to":["subject","helper"]},{"from":["subject","helper"],"to":"out"}]),
        ] {
            let probe: PipelineNodeProbe = serde_json::from_value(json!({
                "role":"processor", "input":input, "connections":connections,
            }))?;
            let error = probe
                .configure(
                    false,
                    &baseline,
                    json!({}),
                    &minijinja::context!(address => "127.0.0.1:4318"),
                )
                .unwrap_err();
            assert!(error.to_string().contains("bypasses subject"), "{error}");
        }
    }
    Ok(())
}

/// Scenario: the marker traverses a helper and a named processor port, or only reaches a discard sink.
/// Guarantees: intermediate peers and side branches are valid only with a complete route to out.
#[test]
fn processor_requires_a_complete_route() -> Result<()> {
    let mut edges: Vec<PipelineConnection> = serde_json::from_value(json!([
        {"from":"input","to":"helper"}, {"from":"helper","to":"subject"},
        {"from":"subject[\"miss\"]","to":"discard"}
    ]))?;
    assert!(check_processor_route("input", &edges).is_err());
    edges.push(serde_json::from_value(
        json!({"from":"subject[\"hit\"]","to":"out"}),
    )?);
    check_processor_route("input", &edges)
}

/// Scenario: a content router uses an OTLP feed, a discard peer, and two named outputs.
/// Guarantees: the fresh marker can reach the observed exporter only by the hit branch and the baseline input stays wired independently.
#[test]
fn content_router_preserves_the_observed_and_discard_routes() -> Result<()> {
    let catalog = crate::fixtures::catalog()?;
    let fixture = &catalog["urn:otel:processor:content_router"];
    let crate::fixtures::Probe::PipelineNode(probe) = &fixture.probe else {
        anyhow::bail!("expected the content-router pipeline-node fixture");
    };
    let baseline: Value =
        serde_yaml::from_str(include_str!("../../fixtures/baseline-pipeline.yaml"))?;
    let vars = minijinja::context!(address => "127.0.0.1:4318");
    let subject = json!({"type":fixture.urn,"config":rendered(fixture.template(true), &vars)?});
    let graph = probe.configure(true, &baseline, subject, &vars)?;
    assert_eq!(
        graph["nodes"]["subject"]["config"]["routes"],
        json!({"change":"hit"})
    );
    assert_eq!(graph["nodes"]["subject"]["outputs"], json!(["hit", "miss"]));
    assert_eq!(graph["nodes"]["discard"]["type"], "exporter:noop");
    assert_eq!(graph["nodes"]["baseline"], baseline["nodes"]["out"]);
    assert_eq!(
        graph["nodes"]["feed"]["config"]["protocols"]["http"]["listening_addr"],
        "127.0.0.1:4318"
    );
    let edges = graph["connections"].as_array().unwrap();
    assert_eq!(edges.len(), 4);
    for (from, to) in [
        ("feed", "subject"),
        (r#"subject["hit"]"#, "out"),
        (r#"subject["miss"]"#, "discard"),
        ("input", "baseline"),
    ] {
        assert!(
            edges.contains(&json!({"from":from,"to":to})),
            "{from} -> {to}"
        );
    }
    Ok(())
}

/// Scenario: while checking the new host root, an old-stage file, a partial line, or the old CPU count is visible.
/// Guarantees: the metric probe requires a complete change-stage export with both the named metric and the new sum.
#[tokio::test]
async fn host_metrics_require_the_new_count_in_the_changed_destination() -> Result<()> {
    let catalog = crate::fixtures::catalog()?;
    let fixture = &catalog["urn:otel:receiver:host_metrics"];
    let crate::fixtures::Probe::PipelineNode(probe) = &fixture.probe else {
        anyhow::bail!("expected the host-metrics pipeline-node fixture");
    };
    let dir = tempfile::tempdir()?;
    let server = MockServer::start().await;
    let ctx = ProbeContext {
        dir: dir.path(),
        operation: Operation::Change,
        marker: "change",
        input: 0,
        port: 0,
        server: &server,
    };
    let payload = |count, metric| {
        json!({"resourceMetrics":[{"scopeMetrics":[{"metrics":[
        {"name":metric}, {"name":"system.cpu.logical.count","sum":{"dataPoints":[{"asInt":count}]}}
    ]}]}]}).to_string()
    };
    let correct = payload("2", "system.cpu.time");
    fs::write(
        dir.path().join("add-metrics-0-1.jsonl"),
        format!("{correct}\n"),
    )?;
    let file = dir.path().join("change-metrics-0-2.jsonl");
    for data in [
        correct.clone(),
        format!("{}\n", payload("1", "system.cpu.time")),
        format!("{}\n", payload("2", "another.metric")),
    ] {
        fs::write(&file, data)?;
        assert!(!probe.observed(&ctx).await?);
    }
    fs::write(file, format!("{correct}\n"))?;
    assert!(probe.observed(&ctx).await?);
    Ok(())
}

/// Scenario: an OTLP peer acknowledges a marked request or returns HTTP success with rejected items.
/// Guarantees: the probe sends one request to the correct signal endpoint and only accepts zero rejections.
#[tokio::test]
async fn otlp_ack_requires_complete_acceptance() -> Result<()> {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let dir = tempfile::tempdir()?;
    for (input, endpoint) in [("otlp-logs", "/v1/logs"), ("otlp-metrics", "/v1/metrics")] {
        let probe: PipelineNodeProbe = serde_json::from_value(json!({
            "role":"exporter", "input":input, "expect":{"kind":"ack"}
        }))?;
        for rejected in [0, 1] {
            let server = MockServer::start().await;
            let body = if input == "otlp-logs" {
                ExportLogsServiceResponse {
                    partial_success: Some(ExportLogsPartialSuccess {
                        rejected_log_records: rejected,
                        ..Default::default()
                    }),
                }
                .encode_to_vec()
            } else {
                ExportMetricsServiceResponse {
                    partial_success: Some(ExportMetricsPartialSuccess {
                        rejected_data_points: rejected,
                        ..Default::default()
                    }),
                }
                .encode_to_vec()
            };
            Mock::given(method("POST"))
                .and(path(endpoint))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .expect(1)
                .mount(&server)
                .await;
            let ctx = ProbeContext {
                dir: dir.path(),
                operation: Operation::Change,
                marker: "changed",
                input: 0,
                port: server.address().port(),
                server: &server,
            };
            let result = probe.check(&ctx).await;
            if rejected == 0 {
                result?;
            } else {
                assert!(result.unwrap_err().to_string().contains("rejected 1 items"));
            }
        }
    }
    Ok(())
}

/// Scenario: a downstream refusal is returned for the changed exporter configuration.
/// Guarantees: only the expected HTTP status, RPC code and stage-specific refusal reason count as a NACK.
#[tokio::test]
async fn otlp_refusal_identifies_the_changed_stage() -> Result<()> {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let dir = tempfile::tempdir()?;
    let probe: PipelineNodeProbe = serde_json::from_value(json!({
        "role":"exporter", "input":"otlp-logs",
        "expect":{"kind":"nack","reason":"refused {{ phase }}"}
    }))?;
    for (http, code, message, expected_error) in [
        (503, 14, "refused change", None),
        (
            200,
            14,
            "refused change",
            Some("expected downstream refusal"),
        ),
        (
            503,
            13,
            "refused change",
            Some("missing downstream refusal reason"),
        ),
        (
            503,
            14,
            "refused add",
            Some("missing downstream refusal reason"),
        ),
    ] {
        let server = MockServer::start().await;
        let mut reply = otel_arrow_dfe_otap::http::otlp::RpcStatus::default();
        reply.code = code;
        reply.message = message.into();
        Mock::given(method("POST"))
            .and(path("/v1/logs"))
            .respond_with(ResponseTemplate::new(http).set_body_bytes(reply.encode_to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = ProbeContext {
            dir: dir.path(),
            operation: Operation::Change,
            marker: "changed",
            input: 0,
            port: server.address().port(),
            server: &server,
        };
        let result = probe.check(&ctx).await;
        match expected_error {
            Some(reason) => assert!(result.unwrap_err().to_string().contains(reason)),
            None => result?,
        }
    }
    Ok(())
}

/// Scenario: a listener or exporter is connected but the baseline can deliver the marker directly.
/// Guarantees: a valid peer round trip passes, while a disconnected leg or parallel bypass fails for either role.
#[test]
fn protocol_probes_require_both_legs_without_bypasses() -> Result<()> {
    let catalog = crate::fixtures::catalog()?;
    for urn in ["urn:otel:receiver:otlp", "urn:otel:exporter:otlp_grpc"] {
        let crate::fixtures::Probe::PipelineNode(probe) = &catalog[urn].probe else {
            anyhow::bail!("expected a protocol probe");
        };
        let mut legs: Vec<PipelineConnection> =
            serde_json::from_value(probe.connections.clone().unwrap())?;
        probe.check_routes(&legs)?;
        assert!(probe.check_routes(&legs[..1]).is_err());
        legs.push(serde_json::from_value(json!({"from":"input","to":"out"}))?);
        assert!(probe.check_routes(&legs).is_err());
        for edges in [
            json!([{"from":"input","to":"out"},{"from":"subject","to":"writer"}]),
            json!([{"from":"input","to":["subject","out"]},{"from":"reader","to":"out"}]),
            json!([{"from":"input","to":"writer"},{"from":["subject","input"],"to":"out"}]),
        ] {
            assert!(
                probe
                    .check_routes(&serde_json::from_value::<Vec<_>>(edges)?)
                    .is_err()
            );
        }
    }
    Ok(())
}

/// Scenario: an OTLP feed also drives a second exporter which could provide the observed response.
/// Guarantees: only the subject can acknowledge or reject the injected record.
#[test]
fn response_probes_require_an_isolated_exporter() -> Result<()> {
    let probe: PipelineNodeProbe = serde_json::from_value(json!({
        "role":"exporter","input":"otlp-logs","expect":{"kind":"ack"}
    }))?;
    let mut legs = vec![serde_json::from_value(
        json!({"from":"feed","to":"subject"}),
    )?];
    probe.check_routes(&legs)?;
    legs.push(serde_json::from_value(json!({"from":"feed","to":"other"}))?);
    assert!(probe.check_routes(&legs).is_err());
    Ok(())
}
