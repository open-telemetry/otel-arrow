// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Compiled context fixtures for node tests.
//!
//! Tests form request context through a compiled arrival binding and read it
//! back as plain values, so they do not depend on how context is stored.
//! Reads and sinks come from the same compile as the formed context.
//!
//! A fixture pipeline always contains an arrival receiver named
//! [`ARRIVAL_NODE`]. Tests add the nodes under test, either from a real
//! factory or as compile-only consumer and sink nodes.

use crate::PipelineFactory;
use crate::capability::auth::ClaimValue;
use crate::context::PipelineContext;
use crate::pdata_context::{
    Arrival, ArrivalBinding, ArrivalHeaders, ContextConsumerSelector, ContextDeclaration,
    ContextDeclarationProvider, ContextEntrySelector, ContextMaterializationPlan,
    ContextValueCardinality, ContextValueKind, Metadata, NodeBindings, NodeContextDeclarations,
    ValueRead,
};
use otel_arrow_dfe_config::ContextEntryName;
use otel_arrow_dfe_config::context::authorized_identity::AuthorizedIdentityPolicy;
use otel_arrow_dfe_config::context::transport_headers::{
    TransportHeaders, TransportHeadersData, ValueKind,
};
use otel_arrow_dfe_config::context::transport_policy::HeaderCapturePolicy;
use otel_arrow_dfe_config::error::Error as ConfigError;
use otel_arrow_dfe_config::node::NodeUserConfig;
use otel_arrow_dfe_config::pipeline::PipelineConfig;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Node id of the arrival receiver in every fixture pipeline.
pub const ARRIVAL_NODE: &str = "arrival";
/// Compile-only receiver that forms context at arrival.
pub const ARRIVAL_RECEIVER_URN: &str = "urn:test:receiver:arrival";
/// Compile-only processor whose declarations are supplied by the fixture.
pub const DECLARING_PROCESSOR_URN: &str = "urn:test:processor:declaring";
/// Compile-only exporter that only carries a propagation policy.
pub const SINK_EXPORTER_URN: &str = "urn:test:exporter:sink";

/// Node id of the sink added to retain original header names.
const RETAIN_NODE: &str = "retain_original_names";

/// Declarations registered for compile-only processors.
///
/// Factory declaration callbacks are plain functions, so each processor node
/// names its registered declarations by index. The registry only grows.
static PROCESSOR_DECLARATIONS: Mutex<Vec<Box<[ContextDeclaration]>>> = Mutex::new(Vec::new());

/// Configuration of a compile-only processor.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DeclaringProcessorConfig {
    /// Index into [`PROCESSOR_DECLARATIONS`].
    declarations: usize,
}

/// Registers processor declarations and returns their node configuration.
fn register_declarations(declarations: impl IntoIterator<Item = ContextDeclaration>) -> Value {
    let mut registry = PROCESSOR_DECLARATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    registry.push(declarations.into_iter().collect());
    json!({ "declarations": registry.len() - 1 })
}

/// Returns the declarations registered for a compile-only processor.
fn declaring_processor_declarations(
    config: &Value,
) -> Result<NodeContextDeclarations, ConfigError> {
    let config: DeclaringProcessorConfig =
        serde_json::from_value(config.clone()).map_err(|error| ConfigError::InvalidUserConfig {
            error: format!("invalid context fixture processor config: {error}"),
        })?;
    let registry = PROCESSOR_DECLARATIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let declarations =
        registry
            .get(config.declarations)
            .ok_or_else(|| ConfigError::InvalidUserConfig {
                error: format!(
                    "unknown context fixture declarations {}",
                    config.declarations
                ),
            })?;
    Ok(declarations.iter().cloned().collect())
}

/// Accepts any configuration for compile-only nodes.
fn accept_any_config(_: &Value) -> Result<(), ConfigError> {
    Ok(())
}

/// Returns the error reported when a compile-only node is built.
fn compile_only(node: &NodeUserConfig) -> ConfigError {
    ConfigError::InvalidUserConfig {
        error: format!("context fixture node `{}` is compile-only", node.r#type),
    }
}

/// Rejects construction of a compile-only receiver.
fn compile_only_receiver<PData>(
    _: PipelineContext,
    _: crate::node::NodeId,
    node: Arc<NodeUserConfig>,
    _: &crate::config::ReceiverConfig,
    _: &crate::capability::registry::Capabilities,
) -> Result<crate::receiver::ReceiverWrapper<PData>, ConfigError> {
    Err(compile_only(&node))
}

/// Rejects construction of a compile-only processor.
fn compile_only_processor<PData>(
    _: PipelineContext,
    _: crate::node::NodeId,
    node: Arc<NodeUserConfig>,
    _: &crate::config::ProcessorConfig,
    _: &crate::capability::registry::Capabilities,
) -> Result<crate::processor::ProcessorWrapper<PData>, ConfigError> {
    Err(compile_only(&node))
}

/// Rejects construction of a compile-only exporter.
fn compile_only_exporter<PData>(
    _: PipelineContext,
    _: crate::node::NodeId,
    node: Arc<NodeUserConfig>,
    _: &crate::config::ExporterConfig,
    _: &crate::capability::registry::Capabilities,
) -> Result<crate::exporter::ExporterWrapper<PData>, ConfigError> {
    Err(compile_only(&node))
}

/// Leaks a factory slice; fixture factories live for the test process.
fn leak<T>(factories: Vec<T>) -> &'static [T] {
    Box::leak(factories.into_boxed_slice())
}

/// Returns the compile-only fixture factories, built once per process.
fn standalone_factory() -> &'static PipelineFactory<()> {
    static STANDALONE: OnceLock<PipelineFactory<()>> = OnceLock::new();
    STANDALONE.get_or_init(|| with_fixture_factories(&PipelineFactory::new(&[], &[], &[], &[])))
}

/// Returns `base` plus the compile-only fixture factories.
///
/// The fixture factories are never registered in a distributed slice, so
/// component inventories do not see them. The factory slices are leaked.
fn with_fixture_factories<PData: 'static + Clone>(
    base: &PipelineFactory<PData>,
) -> PipelineFactory<PData> {
    let mut receivers = base.receiver_factories.to_vec();
    receivers.push(crate::ReceiverFactory {
        name: ARRIVAL_RECEIVER_URN,
        create: compile_only_receiver::<PData>,
        work_coordinators: None,
        context_declarations: Some(ContextDeclarationProvider::arriving()),
        wiring_contract: crate::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: accept_any_config,
    });
    let mut processors = base.processor_factories.to_vec();
    processors.push(crate::ProcessorFactory {
        name: DECLARING_PROCESSOR_URN,
        create: compile_only_processor::<PData>,
        work_coordinators: None,
        context_declarations: Some(ContextDeclarationProvider {
            declarations: declaring_processor_declarations,
        }),
        wiring_contract: crate::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: accept_any_config,
    });
    let mut exporters = base.exporter_factories.to_vec();
    exporters.push(crate::ExporterFactory {
        name: SINK_EXPORTER_URN,
        create: compile_only_exporter::<PData>,
        work_coordinators: None,
        context_declarations: None,
        wiring_contract: crate::wiring_contract::WiringContract::UNRESTRICTED,
        validate_config: accept_any_config,
    });
    PipelineFactory {
        receiver_factory_map: OnceLock::new(),
        processor_factory_map: OnceLock::new(),
        exporter_factory_map: OnceLock::new(),
        extension_factory_map: OnceLock::new(),
        receiver_factories: leak(receivers),
        processor_factories: leak(processors),
        exporter_factories: leak(exporters),
        extension_factories: base.extension_factories,
        context_materializer: base.context_materializer,
    }
}

/// Builds a [`ContextFixture`].
#[derive(Default)]
#[must_use]
pub struct ContextFixtureBuilder {
    policies: Map<String, Value>,
    arrival: Map<String, Value>,
    nodes: Map<String, Value>,
}

impl ContextFixtureBuilder {
    /// Sets one pipeline policy, such as `transport_headers`,
    /// `authorized_identity` or `context`, from its configuration form.
    ///
    /// # Panics
    ///
    /// Panics if the policy does not serialize.
    pub fn policy(mut self, name: &str, policy: impl serde::Serialize) -> Self {
        _ = self.policies.insert(
            name.to_owned(),
            serde_json::to_value(policy).expect("serializable policy"),
        );
        self
    }

    /// Sets the pipeline authorized identity policy.
    pub fn authorized_identity(self, policy: &AuthorizedIdentityPolicy) -> Self {
        self.policy("authorized_identity", policy)
    }

    /// Sets the arrival receiver's own header capture policy.
    ///
    /// # Panics
    ///
    /// Panics if the policy does not serialize.
    pub fn header_capture(mut self, policy: &HeaderCapturePolicy) -> Self {
        _ = self.arrival.insert(
            "header_capture".to_owned(),
            serde_json::to_value(policy).expect("serializable capture policy"),
        );
        self
    }

    /// Captures exactly the given headers at arrival.
    ///
    /// Derives one capture rule per wire name that stores the header under
    /// its name and kind, with limits large enough for the input. Original
    /// wire names are kept only when a node in the pipeline requests them;
    /// see [`Self::retain_original_names`]. Use
    /// [`ContextFixture::form_captured`] to form context from the headers.
    ///
    /// # Panics
    ///
    /// Panics if one wire name maps to two stored names or kinds.
    pub fn capture(mut self, headers: &TransportHeaders) -> Self {
        let mut rules: Vec<(String, String, ValueKind)> = Vec::new();
        let mut max_name_bytes = 128;
        let mut max_value_bytes = 4096;
        for header in headers.iter() {
            let wire = header.wire_name();
            max_name_bytes = max_name_bytes.max(wire.len());
            max_value_bytes = max_value_bytes.max(header.value.bytes.len());
            let stored = header.name.as_str();
            let kind = header.value.value_kind;
            match rules
                .iter()
                .find(|(existing, _, _)| existing.eq_ignore_ascii_case(wire))
            {
                Some((_, existing_stored, existing_kind)) => assert!(
                    existing_stored == stored && *existing_kind == kind,
                    "wire name `{wire}` is captured under two names or kinds"
                ),
                None => rules.push((wire.to_owned(), stored.to_owned(), kind)),
            }
        }
        let rules: Vec<Value> = rules
            .into_iter()
            .map(|(wire, stored, kind)| {
                json!({
                    "match_names": [wire],
                    "store_as": stored,
                    "value_kind": match kind {
                        ValueKind::Text => "text",
                        ValueKind::Binary => "binary",
                    },
                })
            })
            .collect();
        _ = self.arrival.insert(
            "header_capture".to_owned(),
            json!({
                "defaults": {
                    "max_entries": headers.len().max(32),
                    "max_name_bytes": max_name_bytes,
                    "max_value_bytes": max_value_bytes,
                },
                "headers": rules,
            }),
        );
        self
    }

    /// Adds a compile-only sink that propagates every captured header under
    /// its original name, so capture keeps original wire names.
    ///
    /// Use it only when no node under test requests original names itself;
    /// otherwise the test cannot detect that node no longer requesting them.
    pub fn retain_original_names(self) -> Self {
        self.sink(
            RETAIN_NODE,
            json!({ "default": { "selector": { "type": "all_captured" } } }),
        )
    }

    /// Adds a node from its configuration form, for example
    /// `{"type": "urn:...", "config": {...}}`.
    pub fn node(mut self, id: &str, config: Value) -> Self {
        _ = self.nodes.insert(id.to_owned(), config);
        self
    }

    /// Adds a compile-only processor with the given declarations.
    pub fn declaring(
        self,
        id: &str,
        declarations: impl IntoIterator<Item = ContextDeclaration>,
    ) -> Self {
        let config = register_declarations(declarations);
        self.node(
            id,
            json!({ "type": DECLARING_PROCESSOR_URN, "config": config }),
        )
    }

    /// Adds a compile-only processor that reads the given entries, in order.
    pub fn consumer(
        self,
        id: &str,
        entries: impl IntoIterator<Item = ContextEntrySelector>,
    ) -> Self {
        self.declaring(
            id,
            [ContextDeclaration::Consumes {
                selector: ContextConsumerSelector::Entries {
                    entries: entries.into_iter().collect(),
                },
            }],
        )
    }

    /// Adds a compile-only exporter with the given header propagation policy,
    /// typed or in its configuration form.
    ///
    /// # Panics
    ///
    /// Panics if the policy does not serialize.
    pub fn sink(self, id: &str, header_propagation: impl serde::Serialize) -> Self {
        let header_propagation =
            serde_json::to_value(header_propagation).expect("serializable propagation policy");
        self.node(
            id,
            json!({ "type": SINK_EXPORTER_URN, "header_propagation": header_propagation }),
        )
    }

    /// Compiles the fixture pipeline with `factory`'s components.
    ///
    /// Each call leaks a copy of `factory`'s component slices; compile once
    /// per test rather than in a loop.
    ///
    /// # Panics
    ///
    /// Panics if the pipeline does not compile.
    #[must_use]
    pub fn compile<PData: 'static + Clone + std::fmt::Debug>(
        self,
        factory: &PipelineFactory<PData>,
    ) -> ContextFixture {
        self.compile_extended(&with_fixture_factories(factory))
            .expect("context fixture pipeline compiles")
    }

    /// Compiles the fixture pipeline with only compile-only components.
    ///
    /// The compile-only factory is built once and reused. Each
    /// [`Self::consumer`] or [`Self::declaring`] node still registers its
    /// declarations for the rest of the test process.
    ///
    /// # Panics
    ///
    /// Panics if the pipeline does not compile.
    #[must_use]
    pub fn compile_standalone(self) -> ContextFixture {
        self.compile_extended(standalone_factory())
            .expect("context fixture pipeline compiles")
    }

    /// Compiles the fixture pipeline with a factory that already contains
    /// the fixture factories.
    fn compile_extended<PData: 'static + Clone + std::fmt::Debug>(
        self,
        factory: &PipelineFactory<PData>,
    ) -> Result<ContextFixture, crate::error::Error> {
        let Self {
            policies,
            mut arrival,
            mut nodes,
        } = self;
        _ = arrival.insert("type".to_owned(), json!(ARRIVAL_RECEIVER_URN));
        _ = nodes.insert(ARRIVAL_NODE.to_owned(), Value::Object(arrival));
        let invalid = |error: serde_json::Error| {
            crate::error::Error::ConfigError(Box::new(ConfigError::InvalidUserConfig {
                error: format!("invalid context fixture pipeline: {error}"),
            }))
        };
        // `Policies::resolve` ignores `context`; the engine resolver merges it
        // separately, so the fixture passes it through explicitly.
        let context = policies
            .get("context")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(invalid)?;
        let pipeline: PipelineConfig = serde_json::from_value(json!({
            "policies": policies,
            "nodes": nodes,
        }))
        .map_err(invalid)?;
        let nodes = pipeline
            .node_iter()
            .map(|(id, node)| (id.to_string(), Arc::clone(node)))
            .collect();
        let mut pipeline_ctx = super::test_pipeline_ctx().0;
        super::install_bindings_with_context_policy(&mut pipeline_ctx, factory, pipeline, context)?;
        Ok(ContextFixture {
            pipeline_ctx,
            nodes,
        })
    }
}

/// A compiled fixture pipeline.
pub struct ContextFixture {
    pipeline_ctx: PipelineContext,
    nodes: HashMap<String, Arc<NodeUserConfig>>,
}

impl ContextFixture {
    /// Starts a fixture pipeline that contains only the arrival receiver.
    pub fn builder() -> ContextFixtureBuilder {
        ContextFixtureBuilder::default()
    }

    /// Returns the compiled bindings of node `id`.
    ///
    /// # Panics
    ///
    /// Panics if the pipeline has no node `id`.
    #[must_use]
    pub fn node_bindings(&self, id: &str) -> Arc<NodeBindings> {
        _ = self.node(id);
        self.pipeline_ctx
            .compiled_context_bindings()
            .node_bindings(&self.pipeline_ctx.pipeline_key(), &id.to_owned().into())
            .cloned()
            .unwrap_or_else(|| panic!("node `{id}` has compiled bindings"))
    }

    /// Returns the pipeline context of node `id`, holding the fixture's
    /// compiled bindings, for constructing the node from its factory.
    ///
    /// # Panics
    ///
    /// Panics if the pipeline has no node `id`.
    #[must_use]
    pub fn node_context(&self, id: &str) -> PipelineContext {
        let node = self.node(id);
        self.pipeline_ctx.with_node_context(
            id.to_owned().into(),
            node.r#type.clone(),
            node.kind(),
            HashMap::new(),
        )
    }

    /// Returns the arrival receiver's binding.
    ///
    /// # Panics
    ///
    /// Panics if the arrival receiver has no arrival binding.
    #[must_use]
    pub fn arrival(&self) -> ArrivalBinding {
        self.node_bindings(ARRIVAL_NODE)
            .arrival()
            .cloned()
            .expect("arrival receiver has an arrival binding")
    }

    /// Returns the pipeline's plan for the composites that nodes select.
    ///
    /// Composite reads from this fixture accept only context materialized
    /// with this plan.
    #[must_use]
    pub fn materialization_plan(&self) -> ContextMaterializationPlan {
        self.pipeline_ctx
            .compiled_context_bindings()
            .context_materialization_plan(&self.pipeline_ctx.pipeline_key())
            .cloned()
            .unwrap_or_default()
    }

    /// Forms context for one arrival.
    ///
    /// # Panics
    ///
    /// Panics if forming fails.
    #[must_use]
    pub fn form(&self, arrival: Arrival<'_>) -> Metadata {
        self.arrival()
            .form(arrival)
            .expect("arrival forms context")
            .0
    }

    /// Forms context by sending `headers` under their wire names.
    ///
    /// With [`ContextFixtureBuilder::capture`] for the same headers, the
    /// formed context captures exactly `headers`.
    #[must_use]
    pub fn form_captured(&self, headers: &TransportHeaders, peer: Option<SocketAddr>) -> Metadata {
        let pairs: Vec<(&str, &[u8])> = headers
            .iter()
            .map(|header| (header.wire_name(), header.value.bytes))
            .collect();
        self.form(Arrival {
            headers: ArrivalHeaders::Pairs(&pairs),
            identity: None,
            peer,
        })
    }

    /// Forms context with no request inputs.
    #[must_use]
    pub fn form_empty(&self) -> Metadata {
        self.form(Arrival {
            headers: ArrivalHeaders::Pairs(&[]),
            identity: None,
            peer: None,
        })
    }

    /// Returns the configuration of node `id`.
    fn node(&self, id: &str) -> &NodeUserConfig {
        self.nodes
            .get(id)
            .unwrap_or_else(|| panic!("context fixture has node `{id}`"))
    }
}

/// Returns context that holds exactly `headers`, as captured at arrival,
/// including their original wire names.
#[must_use]
pub fn headers_metadata(headers: &TransportHeaders) -> Metadata {
    ContextFixture::builder()
        .capture(headers)
        .retain_original_names()
        .compile_standalone()
        .form_captured(headers, None)
}

/// Returns context that holds only the peer observed at arrival.
///
/// # Panics
///
/// Panics if forming fails.
#[must_use]
pub fn peer_metadata(peer: SocketAddr) -> Metadata {
    ArrivalBinding::default()
        .form(Arrival {
            headers: ArrivalHeaders::Pairs(&[]),
            identity: None,
            peer: Some(peer),
        })
        .expect("arrival forms context")
        .0
}

/// Returns the captured transport headers, in capture order.
#[must_use]
pub fn captured_headers(metadata: &Metadata) -> Option<TransportHeaders> {
    metadata
        .transport_headers()
        .map(TransportHeadersData::to_transport_headers)
}

/// Returns the peer observed at arrival.
#[must_use]
pub fn peer(metadata: &Metadata) -> Option<SocketAddr> {
    metadata.peer_addr()
}

/// Returns the authorized identity claim stored under `name`.
#[must_use]
pub fn identity_claim(metadata: &Metadata, name: &str) -> Option<ClaimValue> {
    let value = metadata.authorized_identity_entries()?.get(name)?.value();
    Some(if value.is_many() {
        ClaimValue::Many(value.values().map(str::to_owned).collect())
    } else {
        ClaimValue::One(value.as_str()?.to_owned())
    })
}

/// Returns the names under which authorized identity claims are stored, in
/// policy order.
#[must_use]
pub fn identity_claim_names(metadata: &Metadata) -> Vec<String> {
    metadata
        .authorized_identity_entries()
        .into_iter()
        .flat_map(|entries| entries.iter().map(|entry| entry.name().to_owned()))
        .collect()
}

/// One context value, as plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberValue {
    /// Original transport wire name, when retained.
    pub original_name: Option<String>,
    /// Whether the value is text or binary.
    pub kind: ValueKind,
    /// Raw value bytes.
    pub bytes: Vec<u8>,
}

impl MemberValue {
    /// Returns the value as UTF-8 when valid.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.bytes).ok()
    }
}

/// The values of one context member, as plain data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemberValues {
    /// Whether the source is multi-valued, even with one or no values.
    pub many: bool,
    /// Values in source order.
    pub values: Vec<MemberValue>,
}

/// Converts a stored value kind to its configuration form.
fn value_kind(kind: ContextValueKind) -> ValueKind {
    match kind {
        ContextValueKind::Text => ValueKind::Text,
        ContextValueKind::Binary => ValueKind::Binary,
    }
}

/// Returns the materialized values of one composite member.
///
/// # Panics
///
/// Panics if `composite` or `member` is not a valid context entry name.
#[must_use]
pub fn materialized_member(
    metadata: &Metadata,
    composite: &str,
    member: &str,
) -> Option<MemberValues> {
    let composite = ContextEntryName::try_from(composite).expect("valid composite name");
    let member = ContextEntryName::try_from(member).expect("valid member name");
    let values = metadata
        .materialized_context()?
        .entry(&composite)?
        .member(&member)?
        .values();
    Some(MemberValues {
        many: values.cardinality() == ContextValueCardinality::Many,
        values: values
            .values()
            .iter()
            .map(|value| MemberValue {
                original_name: value.original_name().map(str::to_owned),
                kind: value_kind(value.kind()),
                bytes: value.bytes().to_vec(),
            })
            .collect(),
    })
}

/// Reads `metadata` through a compiled read and returns each member with its
/// values, in read order, or `None` when the target is absent.
///
/// # Panics
///
/// Panics if `read` was compiled for a different context layout.
#[must_use]
pub fn read_members(read: &ValueRead, metadata: &Metadata) -> Option<Vec<(String, MemberValues)>> {
    let read = read.read(metadata).expect("read matches context")?;
    let mut members = Vec::new();
    read.visit_members(|member| {
        let name = member.name.to_owned();
        let many = member.cardinality == ContextValueCardinality::Many;
        let values = member
            .values()
            .map(|value| MemberValue {
                original_name: value.original_name.map(str::to_owned),
                kind: value_kind(value.kind),
                bytes: value.bytes.to_vec(),
            })
            .collect();
        members.push((name, MemberValues { many, values }));
    });
    Some(members)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capability::auth::AuthorizedIdentity;
    use crate::pdata_context::{
        ContextDomain, ContextEntrySelectorForm, ContextEntryTake, ContextEntryTarget,
        ContextNameMatching, PropagatedValue,
    };
    use otel_arrow_dfe_config::context::transport_headers::TransportHeader;

    /// Parses a context entry name.
    fn name(value: &str) -> ContextEntryName {
        value.try_into().expect("valid context entry name")
    }

    /// Scenario: headers with stored names, original wire names and binary
    /// values are captured through a derived capture policy.
    /// Guarantees: the formed context holds exactly the given headers, in
    /// order, with their kinds and original names.
    #[test]
    fn captured_headers_round_trip() {
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant-Id",
            true,
            ValueKind::Text,
            b"acme".to_vec(),
        ));
        headers.push(TransportHeader::binary(name("trace-bin"), [0_u8, 1, 2]));
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant-Id",
            true,
            ValueKind::Text,
            b"other".to_vec(),
        ));
        headers.push(TransportHeader::text(name("x-plain"), "value"));

        let metadata = headers_metadata(&headers);

        assert_eq!(captured_headers(&metadata), Some(headers));
        assert_eq!(peer(&metadata), None);
    }

    /// Scenario: two headers share a wire name, compared case-insensitively,
    /// but map to different stored names.
    /// Guarantees: `capture` rejects the input instead of silently keeping
    /// the first mapping.
    #[test]
    #[should_panic(expected = "captured under two names or kinds")]
    fn capture_rejects_wire_name_with_two_stored_names() {
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant",
            true,
            ValueKind::Text,
            b"a".to_vec(),
        ));
        headers.push(TransportHeader::captured(
            name("customer"),
            "x-tenant",
            true,
            ValueKind::Text,
            b"b".to_vec(),
        ));

        let _ = ContextFixture::builder().capture(&headers);
    }

    /// Scenario: two headers share a wire name, compared case-insensitively,
    /// but differ in text and binary kind.
    /// Guarantees: `capture` rejects the input instead of silently keeping
    /// the first kind.
    #[test]
    #[should_panic(expected = "captured under two names or kinds")]
    fn capture_rejects_wire_name_with_two_kinds() {
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant",
            true,
            ValueKind::Text,
            b"a".to_vec(),
        ));
        headers.push(TransportHeader::captured(
            name("tenant"),
            "x-tenant",
            true,
            ValueKind::Binary,
            b"b".to_vec(),
        ));

        let _ = ContextFixture::builder().capture(&headers);
    }

    /// Scenario: two headers use the same wire name in different cases with
    /// the same stored name and kind.
    /// Guarantees: `capture` accepts them as one rule and the formed context
    /// holds both values.
    #[test]
    fn capture_merges_wire_names_that_differ_only_in_case() {
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::captured(
            name("tenant"),
            "X-Tenant",
            true,
            ValueKind::Text,
            b"a".to_vec(),
        ));
        headers.push(TransportHeader::captured(
            name("tenant"),
            "x-tenant",
            true,
            ValueKind::Text,
            b"b".to_vec(),
        ));

        let metadata = headers_metadata(&headers);

        let values: Vec<Vec<u8>> = captured_headers(&metadata)
            .expect("captured headers")
            .iter()
            .map(|header| header.value.bytes.to_vec())
            .collect();
        assert_eq!(values, vec![b"a".to_vec(), b"b".to_vec()]);
    }

    /// Scenario: a fixture forms context from no inputs and from a peer only.
    /// Guarantees: no headers are reported, and the peer is reported only
    /// when supplied.
    #[test]
    fn empty_and_peer_context() {
        let addr: SocketAddr = "127.0.0.1:4317".parse().expect("socket address");

        assert_eq!(captured_headers(&peer_metadata(addr)), None);
        assert_eq!(peer(&peer_metadata(addr)), Some(addr));
        let empty = ContextFixture::builder().compile_standalone().form_empty();
        assert_eq!(peer(&empty), None);
        assert_eq!(identity_claim_names(&empty), Vec::<String>::new());
    }

    /// Scenario: the pipeline authorized identity policy selects scalar and
    /// multi-valued claims from a verified identity at arrival.
    /// Guarantees: claims are reported under their stored names with their
    /// cardinality, and unselected claims are absent.
    #[test]
    fn identity_claims_round_trip() {
        let policy: AuthorizedIdentityPolicy = serde_json::from_value(json!([
            {"claim": "sub", "store_as": "customer_id"},
            {"claim": "groups", "store_as": "groups"},
        ]))
        .expect("valid identity policy");
        let fixture = ContextFixture::builder()
            .authorized_identity(&policy)
            .compile_standalone();
        let identity = AuthorizedIdentity::new()
            .with_subject("alice")
            .with_claim_values("groups", ["a", "b"])
            .with_claim_str("ignored", "x");

        let metadata = fixture.form(Arrival {
            headers: ArrivalHeaders::Pairs(&[]),
            identity: Some(&identity),
            peer: None,
        });

        assert_eq!(
            identity_claim(&metadata, "customer_id"),
            Some(ClaimValue::one("alice"))
        );
        assert_eq!(
            identity_claim(&metadata, "groups"),
            Some(ClaimValue::many(["a", "b"]))
        );
        assert_eq!(identity_claim(&metadata, "ignored"), None);
        assert_eq!(
            identity_claim_names(&metadata),
            vec!["customer_id".to_owned(), "groups".to_owned()]
        );
    }

    /// Scenario: one fixture compiles a consumer read and a sink alongside the
    /// arrival receiver, then forms context from captured headers.
    /// Guarantees: the read and the sink accept context formed by the same
    /// compile and observe the captured values.
    #[test]
    fn reads_and_sinks_share_the_compile() {
        let mut headers = TransportHeaders::new();
        headers.push(TransportHeader::text(name("x-tenant"), "acme"));
        let selector = ContextEntrySelector {
            target: ContextEntryTarget::Primitive {
                domain: ContextDomain::TransportHeader,
                name: name("x-tenant"),
                matching: ContextNameMatching::Exact,
            },
            form: ContextEntrySelectorForm::Value,
            take: ContextEntryTake::First,
        };
        let fixture = ContextFixture::builder()
            .capture(&headers)
            .consumer("reader", [selector.clone()])
            .sink(
                "out",
                json!({ "default": { "selector": { "type": "all_captured" } } }),
            )
            .compile_standalone();
        let metadata = fixture.form_captured(&headers, None);

        let reader = fixture.node_bindings("reader");
        let read = reader.value(&selector).expect("compiled read");
        let mut values = Vec::new();
        read.read(&metadata)
            .expect("read matches context")
            .expect("header is present")
            .visit_members(|member| {
                values.extend(member.values().map(|value| value.bytes.to_vec()));
            });
        assert_eq!(values, vec![b"acme".to_vec()]);

        let mut propagated = Vec::new();
        fixture
            .node_bindings("out")
            .sink()
            .expect("sink binding")
            .propagate(&metadata, |value: PropagatedValue<'_>| {
                propagated.push((value.wire_name.to_owned(), value.bytes.to_vec()));
            })
            .expect("sink matches context");
        assert_eq!(propagated, vec![("x-tenant".to_owned(), b"acme".to_vec())]);
    }

    /// Scenario: a pipeline context policy defines a constant composite member.
    /// Guarantees: the member is materialized at arrival and reported with its
    /// value.
    #[test]
    fn materialized_member_is_reported() {
        let fixture = ContextFixture::builder()
            .policy(
                "context",
                json!({ "entries": { "tenant": [
                    { "type": "constant", "name": "route", "value": "dedicated" }
                ] } }),
            )
            .sink(
                "out",
                json!({ "default": { "selector": { "type": "named", "named": ["tenant:route"] } } }),
            )
            .compile_standalone();

        let metadata = fixture.form_empty();

        let route = materialized_member(&metadata, "tenant", "route").expect("route member");
        assert_eq!(
            route,
            MemberValues {
                many: false,
                values: vec![MemberValue {
                    original_name: None,
                    kind: ValueKind::Text,
                    bytes: b"dedicated".to_vec(),
                }],
            }
        );
        assert_eq!(materialized_member(&metadata, "tenant", "missing"), None);
    }

    /// Scenario: a consumer reads a whole composite through a read compiled
    /// with the same pipeline as the formed context.
    /// Guarantees: every member is returned in policy order with its values,
    /// and the fixture plan describes the selected composite.
    #[test]
    fn composite_read_returns_members_in_order() {
        let selector = ContextEntrySelector {
            target: ContextEntryTarget::Composite {
                name: name("tenant"),
            },
            form: ContextEntrySelectorForm::Value,
            take: ContextEntryTake::All,
        };
        let fixture = ContextFixture::builder()
            .policy(
                "context",
                json!({ "entries": { "tenant": [
                    { "type": "constant", "name": "route", "value": "dedicated" },
                    { "type": "constant", "name": "zone", "value": "west" }
                ] } }),
            )
            .consumer("reader", [selector.clone()])
            .compile_standalone();
        assert!(
            fixture
                .materialization_plan()
                .layout()
                .resolve_composite(&name("tenant"))
                .is_ok(),
            "plan holds the selected composite"
        );

        let metadata = fixture.form_empty();
        let reader = fixture.node_bindings("reader");
        let members = read_members(reader.value(&selector).expect("compiled read"), &metadata)
            .expect("composite is present");

        let text = |value: &str| MemberValues {
            many: false,
            values: vec![MemberValue {
                original_name: None,
                kind: ValueKind::Text,
                bytes: value.as_bytes().to_vec(),
            }],
        };
        assert_eq!(
            members,
            vec![
                ("route".to_owned(), text("dedicated")),
                ("zone".to_owned(), text("west")),
            ]
        );
    }
}
