// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Checks the entities that a running engine lists on its admin server.

use linkme::distributed_slice;
use otel_arrow_dfe_admin_api::engine::ProbeStatus;
use otel_arrow_dfe_admin_api::operations::OperationOptions;
use otel_arrow_dfe_admin_api::pipelines::{
    PipelineRolloutState, ReconfigureOutcome, ReconfigureRequest,
};
use otel_arrow_dfe_admin_api::{AdminClient, AdminEndpoint, HttpAdminClientSettings};
use otel_arrow_dfe_config::engine::OtelDataflowSpec;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::validation::no_config;
use otel_arrow_dfe_controller::{Controller, ControllerRunOptions};
use otel_arrow_dfe_core_nodes as _;
use otel_arrow_dfe_dev_nodes as _;
use otel_arrow_dfe_engine::ExporterFactory;
use otel_arrow_dfe_engine::wiring_contract::WiringContract;
use otel_arrow_dfe_otap::pdata::OtapPdata;
use otel_arrow_dfe_otap::{OTAP_EXPORTER_FACTORIES, OTAP_PIPELINE_FACTORY};
use parking_lot::{Condvar, Mutex};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::net::TcpListener;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);
static MAY_START: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

/// Holds a rollout at the point where the old and the new instance both exist. Once
/// released, the node fails, so that the rollout is rolled back.
#[allow(unsafe_code)]
#[distributed_slice(OTAP_EXPORTER_FACTORIES)]
static GATED_EXPORTER: ExporterFactory<OtapPdata> = ExporterFactory {
    name: "urn:test:exporter:gated",
    create: |_, _, _, _, _| {
        let mut released = MAY_START.0.lock();
        let _ = MAY_START
            .1
            .wait_while_for(&mut released, |released| !*released, DEADLINE);
        Err(ConfigError::InvalidUserConfig {
            error: "this node fails on purpose".to_owned(),
        })
    },
    work_coordinators: None,
    context_declarations: None,
    wiring_contract: WiringContract::UNRESTRICTED,
    validate_config: no_config,
};

fn pipeline(exporter: &str) -> Value {
    json!({
        "type": "otap",
        "policies": {"resources": {"core_allocation": {"type": "core_count", "count": 1}}},
        "nodes": {
            "source": {
                "type": "receiver:traffic_generator",
                "config": {
                    "data_source": "synthetic",
                    "traffic_config": {"signals_per_second": 1, "log_weight": 100},
                },
            },
            "sink": {"type": exporter, "config": {}},
        },
        "connections": [{"from": "source", "to": "sink"}],
    })
}

/// The instances of the `main` pipeline in one response.
#[derive(Debug, PartialEq)]
struct MainPipeline {
    uid: String,
    /// Sorted deployment generations of the listed instances.
    generations: Vec<u64>,
}

/// Lists the entities and checks that every relationship resolves. Returns `None` if the
/// `main` pipeline is not listed.
async fn main_pipeline(client: &AdminClient) -> Option<MainPipeline> {
    let entities = client.engine().entities().await.expect("entities");
    let uids: HashSet<_> = entities.iter().map(|entity| &entity.uid).collect();
    assert_eq!(uids.len(), entities.len(), "an entity is repeated");
    for entity in &entities {
        for relationship in &entity.relationships {
            assert!(
                uids.contains(&relationship.uid),
                "{relationship:?} of {entity:?} is not listed"
            );
        }
    }

    let pipeline = entities
        .iter()
        .find(|entity| entity.r#type == "pipeline" && entity.attributes["id"] == "main")?;
    let mut generations: Vec<_> = entities
        .iter()
        .filter(|entity| entity.r#type == "pipeline_instance")
        .filter(|entity| {
            entity
                .relationships
                .iter()
                .any(|relationship| relationship.uid == pipeline.uid)
        })
        .filter_map(|entity| entity.attributes["deployment_generation"].as_u64())
        .collect();
    generations.sort_unstable();
    Some(MainPipeline {
        uid: pipeline.uid.clone(),
        generations,
    })
}

/// Lists the entities until the `main` pipeline has exactly the expected instances, and
/// returns the uid of the pipeline.
async fn wait_for_generations(client: &AdminClient, expected: &[u64]) -> String {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let found = main_pipeline(client).await;
        match found {
            Some(pipeline) if pipeline.generations == expected => return pipeline.uid,
            _ => assert!(
                Instant::now() < deadline,
                "expected generations {expected:?}, found {found:?}"
            ),
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Scenario: a rollout is held while the instance of the new generation starts, and is then
/// rolled back because that instance fails.
/// Guarantees: the client can list the entities before, during and after the rollout, and the
/// target of every relationship is always listed. During the rollout, the instances of both
/// generations are part of one unchanged pipeline entity, and the failed one is not listed
/// afterwards.
#[tokio::test]
async fn lists_consistent_entities_during_a_rollout() {
    let admin_listener = TcpListener::bind("127.0.0.1:0").expect("bind admin listener");
    let admin_port = admin_listener.local_addr().expect("admin address").port();
    let spec = json!({
        "version": "otel_dataflow/v1",
        "groups": {"default": {"pipelines": {"main": pipeline("exporter:noop")}}},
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

    let deadline = Instant::now() + DEADLINE;
    while !matches!(
        client.engine().readyz().await,
        Ok(response) if response.status == ProbeStatus::Ok
    ) {
        assert!(Instant::now() < deadline, "engine did not become ready");
        tokio::time::sleep(POLL_INTERVAL).await;
    }

    let before = wait_for_generations(&client, &[0]).await;
    let request: ReconfigureRequest =
        serde_json::from_value(json!({"pipeline": pipeline("urn:test:exporter:gated")}))
            .expect("request should be valid");
    let outcome = client
        .pipelines()
        .reconfigure("default", "main", &request, &OperationOptions::default())
        .await
        .expect("reconfiguration should be accepted");
    let ReconfigureOutcome::Accepted(rollout) = outcome else {
        panic!("rollout should be running: {outcome:?}");
    };

    assert_eq!(wait_for_generations(&client, &[0, 1]).await, before);

    *MAY_START.0.lock() = true;
    let _ = MAY_START.1.notify_all();
    let deadline = Instant::now() + DEADLINE;
    loop {
        let state = client
            .pipelines()
            .rollout_status("default", "main", &rollout.rollout_id)
            .await
            .expect("rollout status")
            .expect("rollout should exist")
            .state;
        if state == PipelineRolloutState::Failed {
            break;
        }
        assert!(Instant::now() < deadline, "rollout is still {state:?}");
        let _ = main_pipeline(&client).await;
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    assert_eq!(wait_for_generations(&client, &[0]).await, before);

    let _ = client
        .groups()
        .shutdown(&OperationOptions::default())
        .await
        .expect("shutdown should be accepted");
    let deadline = Instant::now() + DEADLINE;
    while !engine.is_finished() {
        assert!(Instant::now() < deadline, "engine did not stop");
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    engine
        .join()
        .expect("engine thread should not panic")
        .expect("engine should stop cleanly");
}
