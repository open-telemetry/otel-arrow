// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use otel_arrow_dfe_engine::{
    capability::{LocalInstanceFactory, registry::CapabilityRegistry},
    context::ControllerContext,
    control::{AckMsg, NodeControlMsg},
    testing::{capability::resolve_bindings_for_test, receiver::TestRuntime, test_node},
};
use otel_arrow_dfe_otap::testing::next_ack;
use otel_arrow_dfe_pdata_codec::PdataEncoding;
use otel_arrow_dfe_scraper::{
    SourceLease,
    database::{Cursor, ScalarValue},
};
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use serde_json::json;
use session::{
    live_tests::Metadata,
    tests::{Credentials, credential},
};
use std::{
    any::TypeId,
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

/// Scenario: The operational MySQL module is linked through its opt-in feature.
/// Guarantees: Exactly one factory is registered under the receiver's stable identifier.
#[test]
fn mysql_factory_is_registered() {
    assert_eq!(
        OTAP_RECEIVER_FACTORIES
            .iter()
            .filter(|factory| factory.name == MYSQL_RECEIVER_URN)
            .count(),
        1,
    );
}

fn configured(directory: &Path) -> Value {
    json!({
        "source_id": "mysql-source",
        "connection": {
            "host": "private-endpoint.invalid", "database": "private_database",
            "tls": {"ca_file": directory.join("private-missing-ca.pem")}
        },
        "query": {
            "statement": "SELECT label, value FROM snapshot_rows",
            "max_rows_per_poll": 10, "max_batch_bytes": "1MiB", "interval": "24h"
        },
        "watermark": {"mode": "snapshot"},
        "checkpoint": {
            "directory": directory.join("private-state"), "on_nack": "rewind",
            "nack_backoff": "1s", "max_consecutive_failures": 3
        }
    })
}

fn pipeline(cores: usize) -> PipelineContext {
    ControllerContext::new(TelemetryRegistryHandle::new()).pipeline_context_with(
        "mysql-group".into(),
        "mysql-pipeline".into(),
        0,
        cores,
        0,
    )
}

fn capabilities(provider: Credentials) -> Capabilities {
    let provider = Rc::new(RefCell::new(Some(provider)));
    let factory = LocalInstanceFactory::new(move || {
        Box::new(
            provider
                .borrow_mut()
                .take()
                .expect("one local capability claim"),
        )
    });
    let mut registry = CapabilityRegistry::new();
    registry
        .register_local(
            TypeId::of::<BasicAuthProvider>(),
            BasicAuthProvider::local_entry::<Credentials>("credentials".into(), factory),
        )
        .expect("local provider registration");
    resolve_bindings_for_test(
        &[("basic_auth_provider".into(), "credentials".into())].into(),
        &registry,
        &["credentials".into()].into(),
    )
    .expect("local provider binding")
}

fn construct(
    value: &Value,
    cores: usize,
    capabilities: &Capabilities,
) -> Result<ReceiverWrapper<OtapPdata>, ConfigError> {
    let mut node = NodeUserConfig::new_receiver_config(MYSQL_RECEIVER_URN);
    node.config = value.clone();
    (MYSQL_RECEIVER.create)(
        pipeline(cores),
        test_node("mysql"),
        Arc::new(node),
        &ReceiverConfig::new("mysql"),
        capabilities,
    )
}

fn store(value: &Value) -> CheckpointStore {
    let config = parse(value).expect("configuration");
    let plan = MySqlQueryPlan::prepare(&config).expect("query");
    CheckpointStore::new(
        Path::new(&config.checkpoint().directory),
        "mysql-group",
        "mysql-pipeline",
        "mysql",
        config.source_id(),
        plan.config_fingerprint().to_owned(),
    )
}

fn redacted(error: &ConfigError) {
    for diagnostic in [error.to_string(), format!("{error:?}")] {
        for secret in ["private-", "private_", "PRIVATE_SENTINEL"] {
            assert!(
                !diagnostic.contains(secret),
                "diagnostics must be data-free"
            );
        }
    }
}

/// Scenario: All documented shapes are validated with absent trust/state files and then an owned source.
/// Guarantees: Validation checks SQL but never loads a CA, connects, records a profile or acquires a lease.
#[test]
fn validation_is_pure_and_checks_all_query_shapes() {
    let directory = tempfile::tempdir().expect("isolated paths");
    let snapshot = configured(directory.path());
    let mut scalar = snapshot.clone();
    scalar["query"]["statement"] =
        json!("SELECT event_id FROM scalar_events WHERE event_id > :id ORDER BY event_id");
    scalar["watermark"] = json!({
        "mode": "scalar", "column": "event_id", "bind": "id",
        "initial": {"type": "int64", "value": -2}
    });
    let mut example: Value =
        serde_yaml::from_str(include_str!("../../../../../configs/mysql-console.yaml"))
            .expect("example YAML");
    let composite =
        &mut example["groups"]["default"]["pipelines"]["main"]["nodes"]["mysql"]["config"];
    // The engine resolves environment expressions before invoking the factory.
    composite["connection"]["host"] = json!("localhost");
    for value in [&snapshot, &scalar, composite] {
        (MYSQL_RECEIVER.validate_config)(value).expect("pure validation");
    }
    assert!(!directory.path().join("private-state").exists());
    assert!(!directory.path().join("private-missing-ca.pem").exists());
    let binding = SourceBinding::acquire(store(&snapshot)).expect("test owns source");
    (MYSQL_RECEIVER.validate_config)(&snapshot).expect("validation does not contend for source");
    drop(binding);
    for sql in [
        "DELETE FROM PRIVATE_SENTINEL",
        "SELECT * FROM PRIVATE_SENTINEL; SELECT 1",
    ] {
        let mut invalid = snapshot.clone();
        invalid["query"]["statement"] = json!(sql);
        redacted(&validate(&invalid).expect_err("unsafe query"));
    }
    let mut invalid = snapshot;
    invalid["PRIVATE_SENTINEL"] = json!("PRIVATE_SENTINEL");
    redacted(&validate(&invalid).expect_err("unknown field"));
}

/// Scenario: Construction receives multiple cores, no capability, or a local binding with invalid SQL.
/// Guarantees: Each error precedes source/credential ownership and exposes no configuration values.
#[test]
fn placement_capability_and_query_fail_before_resources() {
    let directory = tempfile::tempdir().expect("isolated paths");
    let mut value = configured(directory.path());
    let error = construct(&value, 2, &Capabilities::empty())
        .err()
        .expect("one core required");
    assert!(error.to_string().contains("single-core"));
    let error = construct(&value, 1, &Capabilities::empty())
        .err()
        .expect("binding required");
    assert!(error.to_string().contains("local basic_auth_provider"));
    let provider = Credentials::new(credential());
    let calls = provider.calls.clone();
    value["query"]["statement"] = json!("DELETE FROM PRIVATE_SENTINEL");
    let error = construct(&value, 1, &capabilities(provider))
        .err()
        .expect("read-only query required");
    redacted(&error);
    assert_eq!(calls.get(), 0);
    assert!(!directory.path().join("private-state").exists());
}

/// Scenario: A fresh process starts with an invalid packet-pool profile and a valid local binding.
/// Guarantees: Factory refusal precedes driver options, trust, credentials and leases; pure validation still works.
#[test]
fn startup_profile_guard_precedes_driver_and_lease() {
    const CHILD: &str = "MYSQL_FACTORY_PROFILE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let directory = tempfile::tempdir().expect("isolated paths");
        let value = configured(directory.path());
        validate(&value).expect("validation does not check or record process settings");
        let provider = Credentials::new(credential());
        let calls = provider.calls.clone();
        let error = construct(&value, 1, &capabilities(provider))
            .err()
            .expect("invalid profile");
        assert!(error.to_string().contains("process buffer configuration"));
        redacted(&error);
        assert_eq!(calls.get(), 0);
        assert!(!directory.path().join("private-state").exists());
        assert!(rustls::crypto::CryptoProvider::get_default().is_none());
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "receivers::mysql_receiver::factory_tests::startup_profile_guard_precedes_driver_and_lease"])
        .env(CHILD, "1")
        .env("MYSQL_ASYNC_BUFFER_POOL_CAP", "PRIVATE_SENTINEL")
        .env_remove("MYSQL_ASYNC_BUFFER_SIZE_CAP")
        .env_remove("MYSQL_ASYNC_BUFFER_INIT_CAP")
        .output().expect("isolated profile test");
    assert!(output.status.success(), "factory profile child failed");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed; 0 failed"));
}

/// Scenario: The bounded driver builds an unstarted local receiver against an already persisted source identity.
/// Guarantees: The exact shared store is leased without fetching credentials/CA, duplicate ownership fails, and drop releases it.
#[test]
fn factory_owns_exact_source_without_connecting() {
    let directory = tempfile::tempdir().expect("isolated paths");
    let value = configured(directory.path());
    let store = store(&value);
    let (before, _) = store
        .write(0, &Cursor::Snapshot)
        .expect("existing checkpoint");
    let provider = Credentials::new(credential());
    let calls = provider.calls.clone();
    let receiver = construct(&value, 1, &capabilities(provider)).expect("qualified factory");
    assert!(matches!(receiver, ReceiverWrapper::Local { .. }));
    assert_eq!(calls.get(), 0);
    assert!(!directory.path().join("private-missing-ca.pem").exists());
    assert!(matches!(
        SourceLease::acquire(store.lease_key()),
        Err(LeaseError::AlreadyOwned)
    ));
    let duplicate = construct(&value, 1, &capabilities(Credentials::new(credential())))
        .err()
        .expect("exclusive source");
    assert!(duplicate.to_string().contains("already owns"));
    redacted(&duplicate);
    assert_eq!(
        store.read().expect("unchanged progress"),
        Some(before.clone())
    );
    drop(receiver);
    drop(SourceBinding::acquire(store.clone()).expect("unstarted receiver released source"));
    assert_eq!(store.read().expect("preserved progress"), Some(before));
}

/// Scenario: The factory cannot acquire a lease below a private path that is a regular file.
/// Guarantees: Only the safe I/O category is reported, without paths or credential acquisition.
#[test]
fn factory_redacts_lease_errors() {
    let directory = tempfile::tempdir().expect("isolated paths");
    let mut value = configured(directory.path());
    let blocker = directory.path().join("PRIVATE_SENTINEL");
    std::fs::write(&blocker, b"not a directory").expect("blocked path");
    value["checkpoint"]["directory"] = json!(blocker.join("private-state"));
    let provider = Credentials::new(credential());
    let calls = provider.calls.clone();
    let error = construct(&value, 1, &capabilities(provider))
        .err()
        .expect("lease I/O failure");
    assert!(error.to_string().contains("lease I/O"));
    redacted(&error);
    assert_eq!(calls.get(), 0);
}

/// Scenario: The real verified-TLS fixture runs the registered factory and shared controller with a local provider.
/// Guarantees: Native rows reach OTLP, routed ACK commits the exact source, and joined shutdown releases ownership.
#[test]
#[ignore = "requires MYSQL_FIXTURE_METADATA within an owned TLS fixture lifetime"]
fn mysql_native_factory_shared_runtime() {
    otel_arrow_dfe_otap::crypto::ensure_crypto_provider();
    let metadata = Metadata::load();
    let directory = tempfile::tempdir().expect("checkpoint directory");
    let mut value = configured(directory.path());
    let connection = metadata.config();
    value["connection"] = json!({
        "host": connection.host(), "port": connection.port(), "database": connection.database(),
        "connect_timeout": "30s",
        "tls": {"ca_file": connection.ca_file(), "server_name_override": connection.server_name_override()}
    });
    value["query"]["statement"] =
        json!("SELECT event_id, payload FROM scalar_events WHERE event_id > :id ORDER BY event_id");
    value["query"]["max_rows_per_poll"] = json!(2);
    value["query"]["catch_up"] = json!({"max_pages": 1, "max_duration": "10s"});
    value["watermark"] = json!({
        "mode": "scalar", "column": "event_id", "bind": "id",
        "initial": {"type": "int64", "value": -2}
    });
    let provider = metadata.credentials();
    let calls = provider.calls.clone();
    let store = store(&value);
    let receiver = construct(&value, 1, &capabilities(provider)).expect("native factory");
    assert_eq!(calls.get(), 0);
    assert!(store.read().expect("no initial progress").is_none());
    let result = TestRuntime::<OtapPdata>::new()
        .set_receiver(receiver)
        .run_test(|_| async {})
        .run_validation_concurrent(|mut ctx| async move {
            // Return failures only after requesting shutdown, so the harness joins the owner.
            let result = async {
                let pdata = tokio::time::timeout(Duration::from_secs(90), ctx.recv())
                    .await
                    .map_err(|_| "native factory delivery deadline")?
                    .map_err(|_| "native factory output closed")?;
                let (_, ack) = next_ack(AckMsg::new(pdata.clone())).ok_or("missing ACK route")?;
                ctx.send_control_msg(NodeControlMsg::Ack(ack))
                    .await
                    .map_err(|_| "ACK send failed")?;
                Ok::<_, &str>(pdata)
            }
            .await;
            ctx.send_control_msg(NodeControlMsg::Shutdown {
                deadline: Instant::now() + Duration::from_secs(30),
                reason: "factory smoke complete".into(),
            })
            .await
            .expect("shutdown delivered");
            result
        });
    let mut pdata = result.expect("verified-TLS factory delivery");
    assert_eq!(pdata.num_items(), 2);
    assert_eq!(pdata.payload().encoding(), Some(&PdataEncoding::OTLP));
    let saved = store.read().expect("durable read").expect("ACK committed");
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.cursor, Cursor::Scalar(ScalarValue::Int64(0)));
    assert_eq!(calls.get(), 1);
    drop(SourceBinding::acquire(store).expect("confirmed shutdown released source"));
}
