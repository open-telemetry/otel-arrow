// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Contract tests for the `metadata_lookup` capability, run against
//! [`TestMetadataProvider`] bound through the real capability registry.

use super::metadata_lookup::{IndexSpec, IndexSpecError, KeyShape, MetadataLookup, RegistrantId};
use super::{EnrichmentRecord, EnrichmentValue, KeyScalar, Scalar};
use crate::context::ControllerContext;
use crate::shared::capability::metadata::metadata_lookup::MetadataLookup as SharedMetadataLookup;
use crate::testing::capability::metadata_lookup::TestMetadataProvider;
use otel_arrow_dfe_telemetry::registry::TelemetryRegistryHandle;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

const POD_UID: &str = "k8s.pod.uid";
const POD_NAME: &str = "k8s.pod.name";
const NAMESPACE: &str = "k8s.namespace.name";
const LABEL_PREFIX: &str = "k8s.pod.label.";

fn provider() -> TestMetadataProvider {
    TestMetadataProvider::new(&[POD_UID, POD_NAME, NAMESPACE], &[LABEL_PREFIX])
}

fn registrant(node: &'static str, generation: u64) -> RegistrantId {
    RegistrantId {
        pipeline_group: "group".into(),
        pipeline: "pipeline".into(),
        node: node.into(),
        deployment_generation: generation,
    }
}

fn spec(fields: &[&str]) -> IndexSpec {
    IndexSpec {
        key_shapes: vec![KeyShape::Composite(vec![POD_UID.to_owned()])],
        record_fields: fields.iter().map(|f| (*f).to_owned()).collect(),
    }
}

fn handle(provider: &TestMetadataProvider) -> Box<dyn SharedMetadataLookup> {
    provider
        .capabilities()
        .require_shared::<MetadataLookup>()
        .expect("metadata_lookup binding")
}

fn record(name: &str) -> EnrichmentRecord {
    HashMap::from([(
        POD_NAME.to_owned(),
        EnrichmentValue::Scalar(Scalar::Str(name.to_owned())),
    )])
}

/// Scenario: Four per-core handles of one processor node register the same
/// spec under the same registrant, then one of them registers a new spec.
/// Guarantees: The provider keeps exactly one spec for the registrant, and a
/// later call under the same registrant replaces it instead of adding one.
#[test]
fn per_core_handles_of_one_registrant_share_one_spec() {
    let provider = provider();
    let handles: Vec<_> = (0..4).map(|_| handle(&provider)).collect();
    let reg = registrant("enrich", 1);

    for h in &handles {
        h.set_index_spec(reg.clone(), &spec(&[POD_NAME]));
    }
    assert_eq!(provider.registrant_count(), 1);
    assert_eq!(provider.spec(&reg), Some(spec(&[POD_NAME])));

    handles[2].set_index_spec(reg.clone(), &spec(&[NAMESPACE]));
    assert_eq!(provider.registrant_count(), 1);
    assert_eq!(provider.spec(&reg), Some(spec(&[NAMESPACE])));
}

/// Scenario: Three handles register under one registrant and are dropped one
/// at a time.
/// Guarantees: The spec stays registered while any registering handle is
/// alive and is removed exactly when the last one drops, so one core shutting
/// down never removes a spec its sibling cores still use.
#[test]
fn spec_is_removed_only_when_last_registering_handle_drops() {
    let provider = provider();
    let reg = registrant("enrich", 1);
    let mut handles: Vec<_> = (0..3).map(|_| handle(&provider)).collect();
    for h in &handles {
        h.set_index_spec(reg.clone(), &spec(&[POD_NAME]));
    }
    // A handle that never registered must not affect the count on drop.
    drop(handle(&provider));

    drop(handles.pop());
    drop(handles.pop());
    assert_eq!(provider.spec(&reg), Some(spec(&[POD_NAME])));

    drop(handles.pop());
    assert_eq!(provider.spec(&reg), None);
    assert_eq!(provider.registrant_count(), 0);
}

/// Scenario: During a rolling reload, the old and new deployment generations
/// of the same node register different specs; then the old generation's
/// handle drops.
/// Guarantees: The two generations keep separate specs, and dropping the old
/// generation removes only its own spec.
#[test]
fn deployment_generations_keep_separate_specs() {
    let provider = provider();
    let old_reg = registrant("enrich", 1);
    let new_reg = registrant("enrich", 2);
    let old = handle(&provider);
    let new = handle(&provider);

    old.set_index_spec(old_reg.clone(), &spec(&[POD_NAME]));
    new.set_index_spec(new_reg.clone(), &spec(&[NAMESPACE]));
    assert_eq!(provider.registrant_count(), 2);

    drop(old);
    assert_eq!(provider.spec(&old_reg), None);
    assert_eq!(provider.spec(&new_reg), Some(spec(&[NAMESPACE])));
}

/// Scenario: Specs that name an unknown key attribute, an unknown record
/// field, or a malformed open-namespace field, and a valid spec that uses an
/// open-namespace field.
/// Guarantees: `validate_index_spec` reports the matching `IndexSpecError`
/// with the offending name, and accepts names under a declared prefix.
#[test]
fn validate_index_spec_reports_unknown_names() {
    let h = handle(&provider());

    let bad_key = IndexSpec {
        key_shapes: vec![KeyShape::Composite(vec![
            POD_NAME.to_owned(),
            "k8s.pod.nmae".to_owned(),
        ])],
        record_fields: vec![POD_UID.to_owned()],
    };
    assert_eq!(
        h.validate_index_spec(&bad_key),
        Err(IndexSpecError::UnknownKeyAttribute {
            attribute: "k8s.pod.nmae".to_owned()
        })
    );

    assert_eq!(
        h.validate_index_spec(&spec(&[POD_NAME, "k8s.deployment.name"])),
        Err(IndexSpecError::UnknownRecordField {
            field: "k8s.deployment.name".to_owned()
        })
    );
    assert_eq!(
        h.validate_index_spec(&spec(&[LABEL_PREFIX])),
        Err(IndexSpecError::UnknownRecordField {
            field: LABEL_PREFIX.to_owned()
        })
    );

    assert_eq!(
        h.validate_index_spec(&spec(&[POD_NAME, "k8s.pod.label.app"])),
        Ok(())
    );
}

/// Scenario: A spec with a connection key shape is validated against a
/// provider without `ConnectionLookup` and against one with it.
/// Guarantees: The first is rejected with `ConnectionSourceUnsupported` and
/// `as_connection_lookup` returns `None`; the second is accepted and
/// `as_connection_lookup` returns `Some`.
#[test]
fn connection_shape_requires_connection_lookup() {
    let connection_spec = IndexSpec {
        key_shapes: vec![KeyShape::Connection],
        record_fields: vec![POD_NAME.to_owned()],
    };

    let without = handle(&provider());
    assert!(without.as_connection_lookup().is_none());
    assert_eq!(
        without.validate_index_spec(&connection_spec),
        Err(IndexSpecError::ConnectionSourceUnsupported)
    );

    let with = handle(&provider().with_connection_lookup());
    assert!(with.as_connection_lookup().is_some());
    assert_eq!(with.validate_index_spec(&connection_spec), Ok(()));
}

/// Scenario: Records are published, a snapshot is taken, and then a new
/// record is published; lookups go through a shared handle, a local handle
/// (via the shared-as-local adapter), and the connection companion trait.
/// Guarantees: Composite and connection lookups return the record borrowed
/// from the snapshot on both execution models, unknown keys miss, and a
/// snapshot does not see records published after it was taken.
#[test]
fn lookups_borrow_from_a_stable_snapshot() {
    let provider = provider().with_connection_lookup();
    let peer = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));
    provider.insert(&[(POD_UID, KeyScalar::Str("uid-1"))], record("pod-1"));
    provider.insert(
        &[
            (POD_NAME, KeyScalar::Str("pod-1")),
            (NAMESPACE, KeyScalar::Str("shop")),
        ],
        record("pod-1"),
    );
    provider.insert_connection(peer, record("pod-1"));

    let shared = handle(&provider);
    let local = provider
        .capabilities()
        .require_local::<MetadataLookup>()
        .expect("metadata_lookup local binding");

    let snapshot = shared.snapshot();
    provider.insert(&[(POD_UID, KeyScalar::Str("uid-2"))], record("pod-2"));

    let uid_key = [(POD_UID, KeyScalar::Str("uid-1"))];
    let composite = [
        (POD_NAME, KeyScalar::Str("pod-1")),
        (NAMESPACE, KeyScalar::Str("shop")),
    ];
    assert_eq!(shared.lookup(&snapshot, &uid_key), Some(&record("pod-1")));
    assert_eq!(local.lookup(&snapshot, &composite), Some(&record("pod-1")));
    assert_eq!(
        shared.lookup(&snapshot, &[(POD_UID, KeyScalar::Str("uid-2"))]),
        None
    );
    assert_eq!(
        shared.lookup(&snapshot, &[(POD_UID, KeyScalar::Str("nope"))]),
        None
    );

    let by_connection = local
        .as_connection_lookup()
        .expect("connection lookup")
        .lookup_by_connection(&snapshot, peer);
    assert_eq!(by_connection, Some(&record("pod-1")));

    let fresh = local.snapshot();
    assert_eq!(
        shared.lookup(&fresh, &[(POD_UID, KeyScalar::Str("uid-2"))]),
        Some(&record("pod-2"))
    );
}

/// Scenario: A record is published under an integer-valued key
/// (`process.pid = 42`) and looked up with the same integer, a different
/// integer, and the string `"42"`.
/// Guarantees: Lookup keys keep their attribute type: the matching integer
/// hits, and neither a different integer nor the same digits as a string
/// match the record.
#[test]
fn typed_key_values_do_not_match_across_types() {
    const PID: &str = "process.pid";
    let provider = provider();
    provider.insert(&[(PID, KeyScalar::Int(42))], record("pod-1"));

    let h = handle(&provider);
    let snapshot = h.snapshot();
    assert_eq!(
        h.lookup(&snapshot, &[(PID, KeyScalar::Int(42))]),
        Some(&record("pod-1"))
    );
    assert_eq!(h.lookup(&snapshot, &[(PID, KeyScalar::Int(43))]), None);
    assert_eq!(h.lookup(&snapshot, &[(PID, KeyScalar::Str("42"))]), None);
}

/// Scenario: `RegistrantId::from_context` runs for two cores of the same node
/// and for the same node in a later deployment generation.
/// Guarantees: The core ID does not affect the registrant, so per-core copies
/// collapse to one registrant; the deployment generation does.
#[test]
fn registrant_id_ignores_core_and_keeps_generation() {
    let controller = ControllerContext::new(TelemetryRegistryHandle::new());
    let node_ctx = |core_id, generation| {
        controller
            .pipeline_context_with_generation(
                "group".into(),
                "pipeline".into(),
                core_id,
                4,
                core_id,
                generation,
            )
            .with_node_context(
                "enrich".into(),
                "urn:otel:processor:resource_enricher".into(),
                otel_arrow_dfe_config::node::NodeKind::Processor,
                HashMap::new(),
            )
    };

    let core0 = RegistrantId::from_context(&node_ctx(0, 1));
    let core3 = RegistrantId::from_context(&node_ctx(3, 1));
    let next_generation = RegistrantId::from_context(&node_ctx(0, 2));

    assert_eq!(core0, registrant("enrich", 1));
    assert_eq!(core0, core3);
    assert_ne!(core0, next_generation);
}
