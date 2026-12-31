// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Pipeline configuration specification.
pub mod telemetry;

use crate::codecs::CodecsConfig;
use crate::error::{Context, Error, HyperEdgeSpecDetails};
use crate::extension::ExtensionUserConfig;
use crate::node::{NodeKind, NodeUserConfig};
use crate::policy::Policies;
use crate::{Description, ExtensionId, NodeId, NodeUrn, PipelineGroupId, PipelineId, PortName};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// A pipeline configuration describing the interconnections between nodes.
/// A pipeline is a directed acyclic graph that could be qualified as a hyper-DAG:
/// - "Hyper" because the edges connecting the nodes can be hyper-edges.
/// - A node can be connected to multiple outgoing nodes.
/// - The way messages are dispatched over each hyper-edge is defined by a dispatch policy representing
///   communication semantics. For example, it can route each message to one destination (`one_of`), or
///   in the future it can broadcast to every destination.
///
/// This configuration defines the pipeline's nodes, the interconnections
/// (hyper-edges) and optional pipeline-level policies.
///
/// Use `PipelineConfig::from_yaml` or `PipelineConfig::from_json` instead of
/// deserializing directly with serde to ensure plugin URNs are normalized.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PipelineConfig {
    /// Type of the pipeline, which determines the type of PData it processes.
    ///
    /// Note: Even though technically our engine can support several types of pdata, we
    /// are focusing our efforts on the OTAP pipeline (hence the default value).
    #[serde(default = "default_pipeline_type")]
    r#type: PipelineType,

    /// Optional policy set for this pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    policies: Option<Policies>,

    /// Codec bindings and definitions overriding group and root declarations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    codecs: Option<CodecsConfig>,

    /// All data-path nodes in this pipeline, keyed by node ID.
    ///
    /// This includes receivers, processors, and exporters -- but NOT extensions.
    /// Extensions are configured in the sibling `extensions` section.
    #[serde(default)]
    nodes: PipelineNodes,

    /// Pipeline extensions, keyed by extension ID.
    ///
    /// Extensions are long-lived components that run alongside the pipeline and
    /// expose functionality (e.g., authentication, service discovery) to other
    /// components. Unlike nodes, extensions do NOT participate in data-path
    /// connections.
    #[serde(default, skip_serializing_if = "PipelineExtensions::is_empty")]
    extensions: PipelineExtensions,

    /// Explicit graph connections between nodes.
    ///
    /// When provided, these connections are used as the authoritative topology for
    /// the main pipeline graph.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    connections: Vec<PipelineConnection>,
}

const fn default_pipeline_type() -> PipelineType {
    PipelineType::Otap
}

/// The type of pipeline, which can be either OTLP (OpenTelemetry Protocol) or
/// OTAP (OpenTelemetry with Apache Arrow Protocol).
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PipelineType {
    /// OpenTelemetry Protocol (OTLP) pipeline.
    /// ToDo: With the recent benchmark results on proto_bytes->views->OTAP, we could consider to get rid of the OTLP pipeline type.
    Otlp,
    /// OpenTelemetry with Apache Arrow Protocol (OTAP) pipeline.
    Otap,
}

/// Connection source selector.
///
/// Supports either:
/// - `<node-id>`
/// - `<node-id>["<port-name>"]`
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq, Hash)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct ConnectionSource {
    node_id: NodeId,
    output_port: Option<PortName>,
}

const DEFAULT_CONNECTION_SOURCE_PORT: &str = "default";

fn default_connection_source_port() -> PortName {
    DEFAULT_CONNECTION_SOURCE_PORT.into()
}

impl ConnectionSource {
    /// Creates a connection source referencing a node with no explicit port selector.
    #[must_use]
    pub const fn from_node(node_id: NodeId) -> Self {
        Self {
            node_id,
            output_port: None,
        }
    }

    /// Creates a connection source referencing a node and an explicit port selector.
    #[must_use]
    pub const fn from_node_with_port(node_id: NodeId, output_port: PortName) -> Self {
        Self {
            node_id,
            output_port: Some(output_port),
        }
    }

    /// Returns the source node id.
    #[must_use]
    pub const fn node_id(&self) -> &NodeId {
        &self.node_id
    }

    /// Returns the optional explicit source output port selector.
    #[must_use]
    pub const fn output_port(&self) -> Option<&PortName> {
        self.output_port.as_ref()
    }

    /// Returns the effective output port for this source.
    #[must_use]
    pub fn resolved_output_port(&self) -> PortName {
        self.output_port
            .clone()
            .unwrap_or_else(default_connection_source_port)
    }
}

impl TryFrom<String> for ConnectionSource {
    type Error = Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let value = value.trim();
        if value.is_empty() {
            return Err(Error::InvalidConnectionSource {
                selector: value.to_string(),
                message: "connection source must be non-empty".to_string(),
            });
        }

        if let Some(open) = value.find('[') {
            if !value.ends_with(']') {
                return Err(Error::InvalidConnectionSource {
                    selector: value.to_string(),
                    message: "expected `<node>[\"<output>\"]`".to_string(),
                });
            }
            let node = value[..open].trim();
            if node.is_empty() {
                return Err(Error::InvalidConnectionSource {
                    selector: value.to_string(),
                    message: "missing node id before `[`".to_string(),
                });
            }
            let selector = value[open + 1..value.len() - 1].trim();
            let quoted_port = if selector.len() >= 2
                && ((selector.starts_with('"') && selector.ends_with('"'))
                    || (selector.starts_with('\'') && selector.ends_with('\'')))
            {
                &selector[1..selector.len() - 1]
            } else {
                return Err(Error::InvalidConnectionSource {
                    selector: value.to_string(),
                    message: "expected quoted output selector".to_string(),
                });
            };
            if quoted_port.is_empty() {
                return Err(Error::InvalidConnectionSource {
                    selector: value.to_string(),
                    message: "output selector must be non-empty".to_string(),
                });
            }
            Ok(Self::from_node_with_port(
                node.to_string().into(),
                quoted_port.to_string().into(),
            ))
        } else {
            if value.contains(']') {
                return Err(Error::InvalidConnectionSource {
                    selector: value.to_string(),
                    message: "unexpected closing `]`".to_string(),
                });
            }
            Ok(Self::from_node(value.to_string().into()))
        }
    }
}

impl From<ConnectionSource> for String {
    fn from(value: ConnectionSource) -> Self {
        match value.output_port {
            Some(output_port) => format!("{}[\"{}\"]", value.node_id, output_port),
            None => value.node_id.to_string(),
        }
    }
}

/// A set of source selectors used by a connection.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum ConnectionSourceSet {
    /// A single source selector.
    One(ConnectionSource),
    /// Multiple source selectors (fan-in).
    Many(Vec<ConnectionSource>),
}

impl ConnectionSourceSet {
    /// Returns this source set as a concrete list of selectors.
    #[must_use]
    pub fn sources(&self) -> Vec<ConnectionSource> {
        match self {
            Self::One(source) => vec![source.clone()],
            Self::Many(sources) => sources.clone(),
        }
    }
}

/// A set of destination node ids used by a connection endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(untagged)]
pub enum ConnectionNodeSet {
    /// A single node id.
    One(NodeId),
    /// Multiple node ids (fan-out).
    Many(Vec<NodeId>),
}

impl ConnectionNodeSet {
    /// Returns this endpoint set as a concrete list of node ids.
    #[must_use]
    pub fn nodes(&self) -> Vec<NodeId> {
        match self {
            Self::One(node_id) => vec![node_id.clone()],
            Self::Many(node_ids) => node_ids.clone(),
        }
    }
}

/// A connection between source and destination node sets.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PipelineConnection {
    /// Source node selector(s). A list denotes fan-in.
    pub from: ConnectionSourceSet,
    /// Destination node id(s). A list denotes fan-out.
    pub to: ConnectionNodeSet,
    /// Optional policy set for this connection.
    #[serde(default, skip_serializing_if = "ConnectionPolicies::is_empty")]
    pub policies: ConnectionPolicies,
}

impl PipelineConnection {
    /// Returns the list of source selectors for this connection.
    #[must_use]
    pub fn from_sources(&self) -> Vec<ConnectionSource> {
        self.from.sources()
    }

    /// Returns the list of source node ids for this connection.
    #[must_use]
    pub fn from_nodes(&self) -> Vec<NodeId> {
        self.from_sources()
            .into_iter()
            .map(|source| source.node_id)
            .collect()
    }

    /// Returns the list of destination node ids for this connection.
    #[must_use]
    pub fn to_nodes(&self) -> Vec<NodeId> {
        self.to.nodes()
    }

    /// Returns the effective dispatch policy for this connection.
    ///
    /// For single-destination connections this always resolves to `one_of`,
    /// regardless of the configured policy.
    #[must_use]
    pub fn effective_dispatch_policy(&self) -> DispatchPolicy {
        if !self.has_multiple_destinations() {
            return DispatchPolicy::OneOf;
        }
        self.policies
            .dispatch
            .clone()
            .unwrap_or(DispatchPolicy::OneOf)
    }

    /// Renders this connection as `[sources] -> [destinations]` for error messages.
    fn describe(&self) -> String {
        let sources: Vec<String> = self.from_sources().into_iter().map(String::from).collect();
        let targets: Vec<String> = self.to_nodes().iter().map(ToString::to_string).collect();
        format!("[{}] -> [{}]", sources.join(", "), targets.join(", "))
    }

    #[must_use]
    const fn has_multiple_destinations(&self) -> bool {
        match &self.to {
            ConnectionNodeSet::One(_) => false,
            ConnectionNodeSet::Many(node_ids) => node_ids.len() > 1,
        }
    }
}

/// Policy set for a connection.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectionPolicies {
    /// Optional dispatch policy for this connection.
    ///
    /// When omitted, `one_of` is used.
    /// For single-destination connections this field has no runtime effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<DispatchPolicy>,
}

impl ConnectionPolicies {
    /// Returns whether this policy set has no configured policies.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.dispatch.is_none()
    }
}

/// Dispatch policy for a connection.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DispatchPolicy {
    /// Send each message to exactly one destination.
    ///
    /// When `to` contains multiple destinations, they act as competing
    /// consumers of the same queue. Selection is runtime-driven and
    /// best-effort balanced (not strict deterministic round-robin).
    OneOf,
    /// Send each message to every destination.
    Broadcast,
}

/// A collection of nodes forming a pipeline graph.
///
/// Note: We use `Arc<NodeUserConfig>` to allow sharing the same pipeline configuration
/// across multiple cores/threads without cloning the entire configuration.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, Default, PartialEq)]
#[serde(transparent)]
pub struct PipelineNodes(HashMap<NodeId, Arc<NodeUserConfig>>);

impl PipelineNodes {
    /// Returns true if the node collection is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of nodes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns a reference to the node with the given ID, if it exists.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Arc<NodeUserConfig>> {
        self.0.get(id)
    }

    /// Returns true if a node with the given ID exists.
    #[must_use]
    pub fn contains_key(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// Returns a clone of this node set with every node's credential header
    /// values redacted, for safe exposure through the admin/config snapshot
    /// APIs. See [`NodeUserConfig::redacted_for_snapshot`]. The stored config is
    /// left unchanged.
    #[must_use]
    pub fn redacted_for_snapshot(&self) -> PipelineNodes {
        let mut redacted = self.clone();
        for node in redacted.0.values_mut() {
            *node = Arc::new(node.redacted_for_snapshot());
        }
        redacted
    }

    /// Returns an iterator visiting all nodes.
    pub fn iter(&self) -> impl Iterator<Item = (&NodeId, &Arc<NodeUserConfig>)> {
        self.0.iter()
    }

    /// Canonicalize node type URNs for all nodes in this collection.
    ///
    /// This rewrites each node's `type` to the canonical form and
    /// attaches node/pipeline context to any validation errors.
    fn canonicalize_plugin_urns(
        &mut self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
    ) -> Result<(), Error> {
        for (node_id, node) in self.0.iter_mut() {
            let mut updated = (**node).clone();
            let normalized = crate::node_urn::canonicalize_plugin_urn(updated.r#type.as_ref())
                .map_err(|e| {
                    if let Error::InvalidUserConfig { error } = e {
                        Error::InvalidNodeType {
                            context: Box::new(Context::new(
                                pipeline_group_id.clone(),
                                pipeline_id.clone(),
                            )),
                            node_id: node_id.clone(),
                            details: error,
                        }
                    } else {
                        e
                    }
                })?;
            updated.r#type = normalized;
            *node = Arc::new(updated);
        }
        Ok(())
    }

    /// Returns an iterator over node IDs.
    pub fn keys(&self) -> impl Iterator<Item = &NodeId> {
        self.0.keys()
    }
}

impl std::ops::Index<&str> for PipelineNodes {
    type Output = Arc<NodeUserConfig>;

    fn index(&self, id: &str) -> &Self::Output {
        &self.0[id]
    }
}

impl IntoIterator for PipelineNodes {
    type Item = (NodeId, Arc<NodeUserConfig>);
    type IntoIter = std::collections::hash_map::IntoIter<NodeId, Arc<NodeUserConfig>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

/// A collection of pipeline extensions, keyed by extension ID.
///
/// Mirrors [`PipelineNodes`] but uses [`ExtensionUserConfig`] instead of
/// [`NodeUserConfig`], reflecting that extensions have a simpler configuration
/// model (no output ports, wiring, or header policies).
///
/// Deserialization rejects duplicate extension IDs (see
/// [`Self::deserialize`]) so a config that accidentally repeats an
/// `extensions.<id>` entry fails fast instead of silently overwriting
/// the earlier one.
#[derive(Debug, Clone, Serialize, JsonSchema, Default, PartialEq)]
#[serde(transparent)]
pub struct PipelineExtensions(HashMap<ExtensionId, Arc<ExtensionUserConfig>>);

impl<'de> Deserialize<'de> for PipelineExtensions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::{MapAccess, Visitor};
        use std::fmt;

        struct NoDupExtensionVisitor;

        impl<'de> Visitor<'de> for NoDupExtensionVisitor {
            type Value = PipelineExtensions;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a map of extension IDs to extension configs with no duplicate keys")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut result: HashMap<ExtensionId, Arc<ExtensionUserConfig>> = HashMap::new();
                while let Some((key, value)) =
                    map.next_entry::<ExtensionId, ExtensionUserConfig>()?
                {
                    if result.contains_key(&key) {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate extension key '{}'",
                            key.as_ref()
                        )));
                    }
                    let _ = result.insert(key, Arc::new(value));
                }
                Ok(PipelineExtensions(result))
            }
        }

        deserializer.deserialize_map(NoDupExtensionVisitor)
    }
}

impl PipelineExtensions {
    /// Returns true if the extensions collection is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the number of extensions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns a reference to the extension with the given ID, if it exists.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Arc<ExtensionUserConfig>> {
        self.0.get(id)
    }

    /// Returns true if an extension with the given ID exists.
    #[must_use]
    pub fn contains_key(&self, id: &str) -> bool {
        self.0.contains_key(id)
    }

    /// Inserts an extension into the collection.
    pub fn insert(&mut self, id: ExtensionId, config: ExtensionUserConfig) {
        _ = self.0.insert(id, Arc::new(config));
    }

    /// Returns an iterator visiting all extensions.
    pub fn iter(&self) -> impl Iterator<Item = (&ExtensionId, &Arc<ExtensionUserConfig>)> {
        self.0.iter()
    }

    /// Returns an iterator over extension IDs.
    pub fn keys(&self) -> impl Iterator<Item = &ExtensionId> {
        self.0.keys()
    }

    /// Returns a clone with credential header values redacted for config snapshots.
    #[must_use]
    pub(crate) fn redacted_for_snapshot(&self) -> Self {
        let mut redacted = self.clone();
        for extension in redacted.0.values_mut() {
            *extension = Arc::new(extension.redacted_for_snapshot());
        }
        redacted
    }
}

impl IntoIterator for PipelineExtensions {
    type Item = (ExtensionId, Arc<ExtensionUserConfig>);
    type IntoIter = std::collections::hash_map::IntoIter<ExtensionId, Arc<ExtensionUserConfig>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl FromIterator<(ExtensionId, Arc<ExtensionUserConfig>)> for PipelineExtensions {
    fn from_iter<T: IntoIterator<Item = (ExtensionId, Arc<ExtensionUserConfig>)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl FromIterator<(NodeId, Arc<NodeUserConfig>)> for PipelineNodes {
    fn from_iter<T: IntoIterator<Item = (NodeId, Arc<NodeUserConfig>)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl PipelineConfig {
    /// Compares pipeline shape, excluding inherited policies and codec settings.
    ///
    /// This keeps the "what is pipeline shape vs. what is inherited" decision next
    /// to the struct definition so new fields require an explicit choice.
    #[must_use]
    pub fn eq_ignoring_inherited_settings(&self, other: &Self) -> bool {
        let Self {
            r#type: self_type,
            policies: _,
            codecs: _,
            nodes: self_nodes,
            extensions: self_extensions,
            connections: self_connections,
        } = self;
        let Self {
            r#type: other_type,
            policies: _,
            codecs: _,
            nodes: other_nodes,
            extensions: other_extensions,
            connections: other_connections,
        } = other;

        self_type == other_type
            && self_nodes == other_nodes
            && self_extensions == other_extensions
            && self_connections == other_connections
    }

    /// Create a new [`PipelineConfig`] from a JSON string.
    pub fn from_json(
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        json_str: &str,
    ) -> Result<Self, Error> {
        let mut cfg: PipelineConfig =
            serde_json::from_str(json_str).map_err(|e| Error::DeserializationError {
                context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                format: "JSON".to_string(),
                details: e.to_string(),
            })?;

        cfg.canonicalize_plugin_urns(&pipeline_group_id, &pipeline_id)?;
        cfg.validate(&pipeline_group_id, &pipeline_id)?;
        Ok(cfg)
    }

    /// Create a new [`PipelineConfig`] from a YAML string.
    pub fn from_yaml(
        pipeline_group_id: PipelineGroupId,
        pipeline_id: PipelineId,
        yaml_str: &str,
    ) -> Result<Self, Error> {
        let mut spec: PipelineConfig =
            serde_yaml::from_str(yaml_str).map_err(|e| Error::DeserializationError {
                context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                format: "YAML".to_string(),
                details: e.to_string(),
            })?;

        spec.canonicalize_plugin_urns(&pipeline_group_id, &pipeline_id)?;
        spec.validate(&pipeline_group_id, &pipeline_id)?;
        Ok(spec)
    }

    /// Returns the policy set for this pipeline, if defined.
    #[must_use]
    pub const fn policies(&self) -> Option<&Policies> {
        self.policies.as_ref()
    }

    /// Returns codec declarations for this pipeline, before scope resolution.
    #[must_use]
    pub const fn codecs(&self) -> Option<&CodecsConfig> {
        self.codecs.as_ref()
    }

    /// Returns a reference to the main pipeline nodes (receivers, processors, exporters).
    #[must_use]
    pub const fn nodes(&self) -> &PipelineNodes {
        &self.nodes
    }

    /// Returns a clone of this pipeline config with every node's and
    /// extension's credential header values redacted, for safe exposure through
    /// the admin/config snapshot APIs. See
    /// [`NodeUserConfig::redacted_for_snapshot`] and
    /// [`ExtensionUserConfig::redacted_for_snapshot`]. The stored config is left
    /// unchanged.
    #[must_use]
    pub fn redacted_for_snapshot(&self) -> PipelineConfig {
        let mut redacted = self.clone();
        for node in redacted.nodes.0.values_mut() {
            *node = Arc::new(node.redacted_for_snapshot());
        }
        redacted.extensions = redacted.extensions.redacted_for_snapshot();
        redacted
    }

    /// Returns a reference to the pipeline extensions.
    #[must_use]
    pub const fn extensions(&self) -> &PipelineExtensions {
        &self.extensions
    }

    /// Returns an iterator visiting all data-path nodes in the pipeline.
    pub fn node_iter(&self) -> impl Iterator<Item = (&NodeId, &Arc<NodeUserConfig>)> {
        self.nodes.iter()
    }

    /// Returns an iterator visiting all extension nodes in the pipeline.
    pub fn extension_iter(
        &self,
    ) -> impl Iterator<Item = (&ExtensionId, &Arc<ExtensionUserConfig>)> {
        self.extensions.iter()
    }

    /// Returns true if the pipeline graph is defined with top-level connections.
    #[must_use]
    pub fn has_connections(&self) -> bool {
        !self.connections.is_empty()
    }

    /// Returns an iterator over top-level pipeline connections.
    pub fn connection_iter(&self) -> impl Iterator<Item = &PipelineConnection> {
        self.connections.iter()
    }

    /// Creates a consuming iterator over the data-path nodes in the pipeline.
    pub fn node_into_iter(self) -> impl Iterator<Item = (NodeId, Arc<NodeUserConfig>)> {
        self.nodes.into_iter()
    }

    /// Creates a consuming iterator over the extensions in the pipeline.
    pub fn extension_into_iter(
        self,
    ) -> impl Iterator<Item = (ExtensionId, Arc<ExtensionUserConfig>)> {
        self.extensions.into_iter()
    }

    /// Remove unconnected nodes from the main pipeline graph and return removed node descriptors.
    ///
    /// Connectivity is defined by top-level `connections`:
    /// - receiver: must have at least one outgoing connection
    /// - processor: must have at least one incoming and one outgoing connection
    /// - exporter: must have at least one incoming connection
    ///
    /// Removal is iterative. Removing one node can orphan additional nodes, which are removed in
    /// subsequent passes. Connections are pruned as nodes are removed.
    pub fn remove_unconnected_nodes(&mut self) -> Vec<(NodeId, NodeKind)> {
        let mut removed = Vec::new();

        loop {
            let connected = self.connected_sets();
            let mut to_remove = Vec::new();

            for (node_id, node_cfg) in self.nodes.iter() {
                let has_incoming = connected.incoming.contains(node_id);
                let has_outgoing = connected.outgoing.contains(node_id);
                let should_remove = match node_cfg.kind() {
                    NodeKind::Receiver => !has_outgoing,
                    NodeKind::Processor => !has_incoming || !has_outgoing,
                    NodeKind::Exporter => !has_incoming,
                };

                if should_remove {
                    to_remove.push((node_id.clone(), node_cfg.kind()));
                }
            }

            if to_remove.is_empty() {
                break;
            }

            let removed_ids: HashSet<NodeId> = to_remove
                .iter()
                .map(|(node_id, _)| node_id.clone())
                .collect();

            for (node_id, node_kind) in &to_remove {
                let _ = self.nodes.0.remove(node_id);
                removed.push((node_id.clone(), *node_kind));
            }

            self.connections = self
                .connections
                .drain(..)
                .filter_map(|connection| prune_connection(connection, &removed_ids))
                .collect();
        }

        removed
    }

    fn connected_sets(&self) -> ConnectedSets {
        let mut incoming = HashSet::new();
        let mut outgoing = HashSet::new();

        for connection in &self.connections {
            for source in connection.from_sources() {
                let source_id = source.node_id().clone();
                if self.nodes.contains_key(source_id.as_ref()) {
                    _ = outgoing.insert(source_id);
                }
            }

            for target in connection.to_nodes() {
                if self.nodes.contains_key(target.as_ref()) {
                    _ = incoming.insert(target);
                }
            }
        }

        ConnectedSets { incoming, outgoing }
    }

    /// Builds a dedicated engine observability pipeline configuration.
    #[must_use]
    pub fn for_observability_pipeline(
        policies: Option<Policies>,
        codecs: Option<CodecsConfig>,
        nodes: PipelineNodes,
        extensions: PipelineExtensions,
        connections: Vec<PipelineConnection>,
    ) -> Self {
        Self {
            r#type: PipelineType::Otap,
            policies,
            codecs,
            nodes,
            extensions,
            connections,
        }
    }

    /// Normalize plugin URNs for pipeline nodes.
    ///
    /// Extensions do not need canonicalization because `ExtensionUrn` is
    /// already normalized at parse time via `#[serde(try_from = "String")]`.
    fn canonicalize_plugin_urns(
        &mut self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
    ) -> Result<(), Error> {
        self.nodes
            .canonicalize_plugin_urns(pipeline_group_id, pipeline_id)
    }

    /// Validate the pipeline specification.
    ///
    /// This method checks for:
    /// - Duplicate node IDs
    /// - Duplicate output ports (same source node + port name)
    /// - Invalid hyper-edges (missing source or target nodes)
    /// - Connections that would give a node more than one inbound hyper-edge
    /// - Invalid node-level transport header policy overrides
    pub fn validate(
        &self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
    ) -> Result<(), Error> {
        let mut errors = Vec::new();

        for (node_name, node_config) in self.nodes.iter() {
            node_config.validate_transport_header_policies(node_name, &mut errors);
        }

        self.validate_connections(
            &self.nodes,
            &self.connections,
            pipeline_group_id,
            pipeline_id,
            &mut errors,
        );

        self.validate_capability_bindings(&mut errors);

        if !errors.is_empty() {
            Err(Error::InvalidConfiguration { errors })
        } else {
            Ok(())
        }
    }

    /// Validates that every capability binding references an extension that
    /// exists in the `extensions:` section, and that extensions themselves
    /// do not declare capability bindings (they provide capabilities, not
    /// consume them).
    fn validate_capability_bindings(&self, errors: &mut Vec<Error>) {
        // Check that capability bindings on nodes reference valid extensions
        for (node_id, node_config) in self.nodes.iter() {
            for (capability_name, extension_name) in &node_config.capabilities {
                if !self.extensions.contains_key(extension_name.as_ref()) {
                    errors.push(Error::InvalidUserConfig {
                        error: format!(
                            "Node '{}' binds capability '{}' to extension '{}', \
                             but no extension with that name exists in the `extensions` section.",
                            node_id.as_ref(),
                            capability_name,
                            extension_name,
                        ),
                    });
                }
            }
        }
        // Extension URN format validation happens at parse time via ExtensionUrn::parse(),
        // so no runtime kind check is needed here.
    }

    fn validate_connections(
        &self,
        nodes: &PipelineNodes,
        connections: &[PipelineConnection],
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        errors: &mut Vec<Error>,
    ) {
        for connection in connections {
            let source_selectors = connection.from_sources();
            let source_nodes = source_selectors
                .iter()
                .map(|source| source.node_id().clone())
                .collect::<Vec<_>>();
            let target_nodes = connection.to_nodes();
            let from_empty = source_selectors.is_empty();
            let to_empty = target_nodes.is_empty();
            if from_empty || to_empty {
                errors.push(Error::EmptyConnectionEndpointSet {
                    context: Box::new(Context::new(pipeline_group_id.clone(), pipeline_id.clone())),
                    from_empty,
                    to_empty,
                });
                continue;
            }
            if let Some(DispatchPolicy::Broadcast) = &connection.policies.dispatch
                && target_nodes.len() > 1
            {
                errors.push(Error::UnsupportedConnectionDispatchPolicy {
                    context: Box::new(Context::new(pipeline_group_id.clone(), pipeline_id.clone())),
                    dispatch_policy: DispatchPolicy::Broadcast,
                    source_nodes: source_nodes.into_boxed_slice(),
                    target_nodes: target_nodes.into_boxed_slice(),
                });
                continue;
            }

            let missing_targets: Vec<_> = target_nodes
                .iter()
                .filter(|target| !nodes.contains_key(target.as_ref()))
                .cloned()
                .collect();

            for source in source_selectors {
                let source_node = source.node_id().clone();
                let missing_source = !nodes.contains_key(source_node.as_ref());
                if missing_source || !missing_targets.is_empty() {
                    errors.push(Error::InvalidHyperEdgeSpec {
                        context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                        source_node: source_node.clone(),
                        missing_source,
                        details: Box::new(HyperEdgeSpecDetails {
                            target_nodes: target_nodes.clone(),
                            dispatch_policy: connection.effective_dispatch_policy(),
                            missing_targets: missing_targets.clone(),
                        }),
                    });
                    continue;
                }

                if let Some(node_cfg) = nodes.get(source_node.as_ref()) {
                    let source_kind = node_cfg.kind();
                    if !matches!(source_kind, NodeKind::Receiver | NodeKind::Processor) {
                        errors.push(Error::InvalidConnectionNodeKind {
                            context: Box::new(Context::new(
                                pipeline_group_id.clone(),
                                pipeline_id.clone(),
                            )),
                            node_id: source_node.clone(),
                            endpoint: "from".to_string(),
                            actual_kind: source_kind,
                            expected_kinds: vec![NodeKind::Receiver, NodeKind::Processor]
                                .into_boxed_slice(),
                        });
                        continue;
                    }
                    let resolved_port = source.resolved_output_port();
                    if !node_cfg.outputs.is_empty()
                        && !node_cfg
                            .outputs
                            .iter()
                            .any(|output| output == &resolved_port)
                    {
                        errors.push(Error::UndeclaredConnectionOutput {
                            context: Box::new(Context::new(
                                pipeline_group_id.clone(),
                                pipeline_id.clone(),
                            )),
                            source_node: source_node.clone(),
                            selected_output: resolved_port.clone(),
                            declared_outputs: node_cfg.outputs.clone().into_boxed_slice(),
                        });
                    }
                }
            }
        }

        // Only check for cycles if no hyper-edge errors.
        if errors.is_empty() {
            for cycle in Self::detect_cycles_from_connections(nodes, connections) {
                errors.push(Error::CycleDetected {
                    context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                    nodes: cycle,
                });
            }
            self.validate_inbound_hyper_edges(pipeline_group_id, pipeline_id, errors);
        }
    }

    /// Validates that all connections to a node can share one inbound hyper-edge.
    ///
    /// The engine gives each node a single pdata input, and merges connections into one hyper-edge
    /// only when they have the same dispatch policy and destination set, and do not use different
    /// output ports of the same source node.
    fn validate_inbound_hyper_edges(
        &self,
        pipeline_group_id: &PipelineGroupId,
        pipeline_id: &PipelineId,
        errors: &mut Vec<Error>,
    ) {
        fn can_merge(left: &PipelineConnection, right: &PipelineConnection) -> bool {
            let left_targets: HashSet<_> = left.to_nodes().into_iter().collect();
            let right_targets: HashSet<_> = right.to_nodes().into_iter().collect();
            let right_sources = right.from_sources();
            left.effective_dispatch_policy() == right.effective_dispatch_policy()
                && left_targets == right_targets
                && !left.from_sources().iter().any(|l| {
                    right_sources.iter().any(|r| {
                        l.node_id() == r.node_id()
                            && l.resolved_output_port() != r.resolved_output_port()
                    })
                })
        }

        // The engine drops unconnected nodes before wiring, which can remove a conflict.
        let mut wired = self.clone();
        let _ = wired.remove_unconnected_nodes();

        let mut inbound: BTreeMap<NodeId, Vec<&PipelineConnection>> = BTreeMap::new();
        for connection in &wired.connections {
            for target in connection.to_nodes().into_iter().collect::<HashSet<_>>() {
                inbound.entry(target).or_default().push(connection);
            }
        }

        for (node_id, connections) in inbound {
            let conflict = connections
                .iter()
                .enumerate()
                .any(|(i, left)| connections[..i].iter().any(|right| !can_merge(left, right)));
            if conflict {
                errors.push(Error::ConflictingInboundConnections {
                    context: Box::new(Context::new(pipeline_group_id.clone(), pipeline_id.clone())),
                    node_id,
                    connections: connections.iter().map(|c| c.describe()).collect(),
                });
            }
        }
    }

    fn detect_cycles_from_connections(
        nodes: &PipelineNodes,
        connections: &[PipelineConnection],
    ) -> Vec<Vec<NodeId>> {
        fn visit(
            node: &NodeId,
            adjacency: &HashMap<NodeId, Vec<NodeId>>,
            visiting: &mut HashSet<NodeId>,
            visited: &mut HashSet<NodeId>,
            current_path: &mut Vec<NodeId>,
            cycles: &mut Vec<Vec<NodeId>>,
        ) {
            if visited.contains(node) {
                return;
            }
            if visiting.contains(node) {
                if let Some(pos) = current_path.iter().position(|n| n == node) {
                    cycles.push(current_path[pos..].to_vec());
                }
                return;
            }
            let _ = visiting.insert(node.clone());
            current_path.push(node.clone());

            if let Some(targets) = adjacency.get(node) {
                for target in targets {
                    visit(target, adjacency, visiting, visited, current_path, cycles);
                }
            }

            let _ = visiting.remove(node);
            let _ = visited.insert(node.clone());
            let _ = current_path.pop();
        }

        let mut adjacency: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for connection in connections {
            let sources = connection.from_nodes();
            let targets = connection.to_nodes();
            for source in &sources {
                let entry = adjacency.entry(source.clone()).or_default();
                for target in &targets {
                    if !entry.contains(target) {
                        entry.push(target.clone());
                    }
                }
            }
        }

        let mut visiting = HashSet::new();
        let mut current_path = Vec::new();
        let mut visited = HashSet::new();
        let mut cycles = Vec::new();

        for node in nodes.keys() {
            if !visited.contains(node) {
                visit(
                    node,
                    &adjacency,
                    &mut visiting,
                    &mut visited,
                    &mut current_path,
                    &mut cycles,
                );
            }
        }

        cycles
    }
}

struct ConnectedSets {
    incoming: HashSet<NodeId>,
    outgoing: HashSet<NodeId>,
}

fn prune_connection(
    connection: PipelineConnection,
    removed_ids: &HashSet<NodeId>,
) -> Option<PipelineConnection> {
    let mut kept_sources = connection
        .from_sources()
        .into_iter()
        .filter(|source| !removed_ids.contains(source.node_id()))
        .collect::<Vec<_>>();
    let mut kept_targets = connection
        .to_nodes()
        .into_iter()
        .filter(|target| !removed_ids.contains(target))
        .collect::<Vec<_>>();

    if kept_sources.is_empty() || kept_targets.is_empty() {
        return None;
    }

    kept_sources.sort_by(|left, right| {
        let left_key = (
            left.node_id().as_ref(),
            left.output_port().map(|port| port.as_ref()),
        );
        let right_key = (
            right.node_id().as_ref(),
            right.output_port().map(|port| port.as_ref()),
        );
        left_key.cmp(&right_key)
    });
    kept_sources.dedup_by(|left, right| {
        left.node_id().as_ref() == right.node_id().as_ref()
            && left.output_port().map(|port| port.as_ref())
                == right.output_port().map(|port| port.as_ref())
    });

    kept_targets.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));
    kept_targets.dedup_by(|left, right| left.as_ref() == right.as_ref());

    let from = if kept_sources.len() == 1 {
        ConnectionSourceSet::One(kept_sources.remove(0))
    } else {
        ConnectionSourceSet::Many(kept_sources)
    };
    let to = if kept_targets.len() == 1 {
        ConnectionNodeSet::One(kept_targets.remove(0))
    } else {
        ConnectionNodeSet::Many(kept_targets)
    };

    Some(PipelineConnection {
        from,
        to,
        policies: connection.policies,
    })
}

/// A builder for constructing a [`PipelineConfig`]. This type is used
/// for easy testing of the PipelineNodes logic.
pub struct PipelineConfigBuilder {
    description: Option<Description>,
    nodes: HashMap<NodeId, NodeUserConfig>,
    extensions: HashMap<ExtensionId, ExtensionUserConfig>,
    duplicate_nodes: Vec<NodeId>,
    duplicate_extensions: Vec<ExtensionId>,
    pending_connections: Vec<PendingConnection>,
}

struct PendingConnection {
    src: NodeId,
    output_port: PortName,
    targets: HashSet<NodeId>,
    dispatch: DispatchPolicy,
}

impl PipelineConfigBuilder {
    /// Create a new pipeline builder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            description: None,
            nodes: HashMap::new(),
            extensions: HashMap::new(),
            duplicate_nodes: Vec::new(),
            duplicate_extensions: Vec::new(),
            pending_connections: Vec::new(),
        }
    }

    /// Set the description of the pipeline.
    #[must_use]
    pub fn description(mut self, description: Description) -> Self {
        self.description = Some(description);
        self
    }

    /// Add a node with a given id and type URN.
    /// Optionally provide config.
    pub fn add_node<S: Into<NodeId>, U: Into<NodeUrn>>(
        mut self,
        id: S,
        node_type: U,
        config: Option<Value>,
    ) -> Self {
        let id = id.into();
        let node_type = node_type.into();
        if self.nodes.contains_key(&id) {
            self.duplicate_nodes.push(id.clone());
        } else {
            _ = self.nodes.insert(
                id.clone(),
                NodeUserConfig {
                    r#type: node_type,
                    description: None,
                    entity: None,
                    outputs: Vec::new(),
                    default_output: None,
                    config: config.unwrap_or(Value::Null),
                    capabilities: HashMap::new(),
                    rate_limiters: None,
                    header_capture: None,
                    header_propagation: None,
                    policies: None,
                },
            );
        }
        self
    }

    /// Add a receiver node.
    pub fn add_receiver<S: Into<NodeId>, U: Into<NodeUrn>>(
        self,
        id: S,
        node_type: U,
        config: Option<Value>,
    ) -> Self {
        self.add_node(id, node_type, config)
    }

    /// Add a processor node.
    pub fn add_processor<S: Into<NodeId>, U: Into<NodeUrn>>(
        self,
        id: S,
        node_type: U,
        config: Option<Value>,
    ) -> Self {
        self.add_node(id, node_type, config)
    }

    /// Add an exporter node.
    pub fn add_exporter<S: Into<NodeId>, U: Into<NodeUrn>>(
        self,
        id: S,
        node_type: U,
        config: Option<Value>,
    ) -> Self {
        self.add_node(id, node_type, config)
    }

    /// Add an extension (configured as a sibling to nodes, not as a node).
    pub fn add_extension<S: Into<ExtensionId>, U: Into<crate::extension::ExtensionUrn>>(
        mut self,
        id: S,
        ext_type: U,
        config: Option<Value>,
    ) -> Self {
        let id = id.into();
        let ext_type = ext_type.into();
        if self.extensions.contains_key(&id) {
            self.duplicate_extensions.push(id.clone());
        } else {
            _ = self.extensions.insert(
                id.clone(),
                ExtensionUserConfig {
                    r#type: ext_type,
                    description: None,
                    config: config.unwrap_or(Value::Null),
                },
            );
        }
        self
    }

    /// Connects a source node output port to one or more target nodes
    /// with a given dispatch policy.
    pub fn connect<S, P, T, I>(
        mut self,
        src: S,
        output_port: P,
        targets: I,
        dispatch: DispatchPolicy,
    ) -> Self
    where
        S: Into<NodeId>,
        P: Into<PortName>,
        T: Into<NodeId>,
        I: IntoIterator<Item = T>,
    {
        self.pending_connections.push(PendingConnection {
            src: src.into(),
            output_port: output_port.into(),
            targets: targets.into_iter().map(Into::into).collect(),
            dispatch,
        });
        self
    }

    /// Connects a source node default output port to one or more target nodes
    /// with a broadcast dispatch policy.
    pub fn broadcast<S, T, I>(self, src: S, targets: I) -> Self
    where
        S: Into<NodeId>,
        T: Into<NodeId>,
        I: IntoIterator<Item = T>,
    {
        self.broadcast_output(src, DEFAULT_CONNECTION_SOURCE_PORT, targets)
    }

    /// Connects a source node output port to one or more target nodes
    /// with a broadcast dispatch policy.
    pub fn broadcast_output<S, P, T, I>(self, src: S, output_port: P, targets: I) -> Self
    where
        S: Into<NodeId>,
        P: Into<PortName>,
        T: Into<NodeId>,
        I: IntoIterator<Item = T>,
    {
        self.connect(src, output_port, targets, DispatchPolicy::Broadcast)
    }

    /// Connects a source node default output port to one or more target nodes
    /// with a one-of dispatch policy.
    pub fn one_of<S, T, I>(self, src: S, targets: I) -> Self
    where
        S: Into<NodeId>,
        T: Into<NodeId>,
        I: IntoIterator<Item = T>,
    {
        self.one_of_output(src, DEFAULT_CONNECTION_SOURCE_PORT, targets)
    }

    /// Connects a source node output port to one or more target nodes
    /// with a one-of dispatch policy.
    pub fn one_of_output<S, P, T, I>(self, src: S, output_port: P, targets: I) -> Self
    where
        S: Into<NodeId>,
        P: Into<PortName>,
        T: Into<NodeId>,
        I: IntoIterator<Item = T>,
    {
        self.connect(src, output_port, targets, DispatchPolicy::OneOf)
    }

    /// Connects a source node default output to a single destination node
    /// using one-of dispatch.
    pub fn to<S, T>(self, src: S, dst: T) -> Self
    where
        S: Into<NodeId>,
        T: Into<NodeId>,
    {
        self.one_of(src, std::iter::once(dst))
    }

    /// Connects a source node named output to a single destination node
    /// using one-of dispatch.
    pub fn to_output<S, P, T>(self, src: S, output_port: P, dst: T) -> Self
    where
        S: Into<NodeId>,
        P: Into<PortName>,
        T: Into<NodeId>,
    {
        self.one_of_output(src, output_port, std::iter::once(dst))
    }

    /// Validate and build the pipeline specification.
    ///
    /// We collect all possible errors (duplicate nodes, duplicate output ports,
    /// missing source/targets, invalid edges, cycles) into one `InvalidHyperDag`
    /// report. This lets callers see every problem at once, rather than failing
    /// fast on the first error.
    pub fn build<T, P>(
        mut self,
        pipeline_type: PipelineType,
        pipeline_group_id: T,
        pipeline_id: P,
    ) -> Result<PipelineConfig, Error>
    where
        T: Into<PipelineGroupId>,
        P: Into<PipelineId>,
    {
        let mut errors = Vec::new();
        let pipeline_group_id = pipeline_group_id.into();
        let pipeline_id = pipeline_id.into();

        // Report duplicated nodes
        for node_id in &self.duplicate_nodes {
            errors.push(Error::DuplicateNode {
                context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                node_id: node_id.clone(),
            });
        }

        // Report duplicated extensions
        for ext_id in &self.duplicate_extensions {
            errors.push(Error::DuplicateExtension {
                context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                extension_id: ext_id.clone(),
            });
        }

        // Detect duplicate output ports (same src + port used twice)
        {
            let mut seen_ports = HashSet::new();
            for conn in &self.pending_connections {
                let key = (conn.src.clone(), conn.output_port.clone());
                if !seen_ports.insert(key.clone()) {
                    errors.push(Error::DuplicateOutputPort {
                        context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                        source_node: conn.src.clone(),
                        port: conn.output_port.clone(),
                    });
                }
            }
        }

        // Process each pending connection (skipping any 2nd+ duplicates)
        let mut inserted_ports = HashSet::new();
        let mut built_connections = Vec::new();
        for conn in self.pending_connections {
            let dispatch_policy = conn.dispatch.clone();
            let key = (conn.src.clone(), conn.output_port.clone());
            if !inserted_ports.insert(key.clone()) {
                // skip this duplicate
                continue;
            }

            // check that source & all targets exist
            let mut missing = Vec::new();
            let src_exists = self.nodes.contains_key(&conn.src);
            for t in &conn.targets {
                if !self.nodes.contains_key(t) {
                    missing.push(t.clone());
                }
            }

            // if anything is missing, record as InvalidHyperEdgeSpec
            if !src_exists || !missing.is_empty() {
                errors.push(Error::InvalidHyperEdgeSpec {
                    context: Context::new(pipeline_group_id.clone(), pipeline_id.clone()),
                    source_node: conn.src.clone(),
                    missing_source: !src_exists,
                    details: Box::new(HyperEdgeSpecDetails {
                        target_nodes: conn.targets.iter().cloned().collect(),
                        dispatch_policy: dispatch_policy.clone(),
                        missing_targets: missing,
                    }),
                });
                continue;
            }

            // record declared output for this source node
            if let Some(node) = self.nodes.get_mut(&conn.src) {
                node.add_output(conn.output_port.clone());
            }

            let mut targets = conn.targets.iter().cloned().collect::<Vec<_>>();
            targets.sort_unstable_by(|a, b| a.as_ref().cmp(b.as_ref()));
            let source = if conn.output_port.as_ref() == DEFAULT_CONNECTION_SOURCE_PORT {
                ConnectionSource::from_node(conn.src)
            } else {
                ConnectionSource::from_node_with_port(conn.src, conn.output_port)
            };
            built_connections.push(PipelineConnection {
                from: ConnectionSourceSet::One(source),
                to: ConnectionNodeSet::Many(targets),
                policies: ConnectionPolicies {
                    dispatch: (dispatch_policy != DispatchPolicy::OneOf).then_some(dispatch_policy),
                },
            });
        }

        if !errors.is_empty() {
            Err(Error::InvalidConfiguration { errors })
        } else {
            // Build the spec and validate it
            let mut spec = PipelineConfig {
                nodes: self
                    .nodes
                    .into_iter()
                    .map(|(id, node)| (id, Arc::new(node)))
                    .collect(),
                extensions: self
                    .extensions
                    .into_iter()
                    .map(|(id, node)| (id, Arc::new(node)))
                    .collect(),
                connections: built_connections,
                policies: None,
                codecs: None,
                r#type: pipeline_type,
            };

            spec.canonicalize_plugin_urns(&pipeline_group_id, &pipeline_id)?;
            spec.validate(&pipeline_group_id, &pipeline_id)?;
            Ok(spec)
        }
    }
}

impl Default for PipelineConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use crate::error::Error;
    use crate::node::NodeKind;
    use crate::pipeline::DispatchPolicy;
    use crate::pipeline::telemetry::{AttributeValue, TelemetryConfig};
    use crate::pipeline::{PipelineConfigBuilder, PipelineType};
    use serde_json::json;

    /// Scenario: Only inherited resource policy declarations differ between two pipelines.
    /// Guarantees: The graph-shape comparison excludes settings compared by resolved configuration.
    #[test]
    fn eq_ignoring_inherited_settings_ignores_policy_only_changes() {
        let current = super::PipelineConfig::from_yaml(
            "g1".into(),
            "p1".into(),
            r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 1
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
        )
        .expect("current pipeline should parse");
        let candidate = super::PipelineConfig::from_yaml(
            "g1".into(),
            "p1".into(),
            r#"
policies:
  resources:
    core_allocation:
      type: core_count
      count: 2
  telemetry:
    pipeline_metrics: false
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
        )
        .expect("candidate pipeline should parse");

        assert_ne!(current, candidate);
        assert!(current.eq_ignoring_inherited_settings(&candidate));
    }

    /// Scenario: A pipeline changes its receiver identity and connection source.
    /// Guarantees: The graph-shape comparison still detects topology changes.
    #[test]
    fn eq_ignoring_inherited_settings_detects_topology_change() {
        let current = super::PipelineConfig::from_yaml(
            "g1".into(),
            "p1".into(),
            r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: receiver
    to: exporter
"#,
        )
        .expect("current pipeline should parse");
        let candidate = super::PipelineConfig::from_yaml(
            "g1".into(),
            "p1".into(),
            r#"
nodes:
  input:
    type: "urn:test:receiver:example"
    config: null
  exporter:
    type: "urn:test:exporter:example"
    config: null
connections:
  - from: input
    to: exporter
"#,
        )
        .expect("candidate pipeline should parse");

        assert!(!current.eq_ignoring_inherited_settings(&candidate));
    }

    #[test]
    fn test_duplicate_node_errors() {
        let result = PipelineConfigBuilder::new()
            .add_receiver("A", "urn:test:receiver:example", None)
            .add_processor("A", "urn:test:processor:example", None) // duplicate
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                // Should only report one DuplicateNode
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::DuplicateNode { node_id, .. } if node_id == "A" => {}
                    other => panic!("expected DuplicateNode(\"A\"), got {other:?}"),
                }
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_duplicate_output_port_errors() {
        let result = PipelineConfigBuilder::new()
            .add_receiver("A", "urn:test:receiver:example", None)
            .add_exporter("B", "urn:test:exporter:example", None)
            .one_of_output("A", "p", ["B"])
            .one_of_output("A", "p", ["B"]) // duplicate port on A
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                // One DuplicateOutPort, no InvalidHyperEdge, no cycles
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::DuplicateOutputPort {
                        source_node, port, ..
                    } if source_node == "A" && port == "p" => {}
                    other => panic!("expected DuplicateOutPort(A, p), got {other:?}"),
                }
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_missing_source_error() {
        let result = PipelineConfigBuilder::new()
            .add_receiver("B", "urn:test:receiver:example", None)
            .connect("X", "out", ["B"], DispatchPolicy::Broadcast) // X does not exist
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::InvalidHyperEdgeSpec {
                        source_node,
                        missing_source,
                        details,
                        ..
                    } if source_node == "X"
                        && *missing_source
                        && details.missing_targets.is_empty() => {}
                    other => panic!("expected InvalidHyperEdge missing_source, got {other:?}"),
                }
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_missing_target_error() {
        let result = PipelineConfigBuilder::new()
            .add_receiver("A", "urn:test:receiver:example", None)
            .connect("A", "out", ["Y"], DispatchPolicy::Broadcast) // Y does not exist
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::InvalidHyperEdgeSpec {
                        source_node,
                        missing_source,
                        details,
                        ..
                    } if source_node == "A"
                        && !*missing_source
                        && details.missing_targets.as_slice() == ["Y"]
                        && details.target_nodes.as_slice() == ["Y"] => {}
                    other => panic!("expected InvalidHyperEdge missing_targets, got {other:?}"),
                }
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_builder_rejects_empty_target_set() {
        let result = PipelineConfigBuilder::new()
            .add_receiver("A", "urn:test:receiver:example", None)
            .connect(
                "A",
                "out",
                std::iter::empty::<&str>(),
                DispatchPolicy::OneOf,
            )
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::EmptyConnectionEndpointSet {
                        from_empty,
                        to_empty,
                        ..
                    } => {
                        assert!(!from_empty);
                        assert!(*to_empty);
                    }
                    other => panic!("expected EmptyConnectionEndpointSet, got {other:?}"),
                }
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_cycle_detection_error() {
        let result = PipelineConfigBuilder::new()
            .add_processor("A", "urn:test:processor:example", None)
            .add_processor("B", "urn:test:processor:example", None)
            .one_of_output("A", "p", ["B"])
            .one_of_output("B", "p", ["A"])
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                // exactly one cycle error
                let mut found = false;
                for err in errors {
                    if let Error::CycleDetected { nodes, .. } = err {
                        // cycle should include A and B
                        assert!(nodes.contains(&"A".into()));
                        assert!(nodes.contains(&"B".into()));
                        found = true;
                    }
                }
                assert!(found, "expected a CycleDetected error");
            }
            other => panic!("expected Err(InvalidPipelineSpec), got {other:?}"),
        }
    }

    #[test]
    fn test_successful_simple_build() {
        let dag = PipelineConfigBuilder::new()
            .add_receiver(
                "Start",
                "urn:test:receiver:example",
                Some(json!({"foo": 1})),
            )
            .add_exporter("End", "urn:test:exporter:example", None)
            .broadcast_output("Start", "out", ["End"])
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match dag {
            Ok(pipeline_spec) => {
                // two nodes, one edge on Start
                assert_eq!(pipeline_spec.nodes.len(), 2);
                let start = &pipeline_spec.nodes["Start"];
                assert_eq!(start.outputs, vec![crate::PortName::from("out")]);
                assert_eq!(pipeline_spec.connection_iter().count(), 1);
                let conn = pipeline_spec
                    .connection_iter()
                    .next()
                    .expect("missing connection");
                assert_eq!(
                    conn.from_sources()
                        .iter()
                        .map(|source| source.node_id().as_ref())
                        .collect::<Vec<_>>(),
                    vec!["Start"]
                );
                assert_eq!(
                    conn.to_nodes()
                        .iter()
                        .map(|id| id.as_ref())
                        .collect::<Vec<_>>(),
                    vec!["End"]
                );
            }
            Err(e) => panic!("expected successful build, got {e:?}"),
        }
    }

    #[test]
    fn test_builder_to_uses_default_output() {
        let dag = PipelineConfigBuilder::new()
            .add_receiver(
                "Start",
                "urn:test:receiver:example",
                Some(json!({"foo": 1})),
            )
            .add_exporter("End", "urn:test:exporter:example", None)
            .to("Start", "End")
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match dag {
            Ok(pipeline_spec) => {
                let start = &pipeline_spec.nodes["Start"];
                assert_eq!(start.outputs, vec![crate::PortName::from("default")]);
                let conn = pipeline_spec
                    .connection_iter()
                    .next()
                    .expect("missing connection");
                assert!(
                    conn.from_sources()
                        .iter()
                        .all(|source| source.output_port().is_none()),
                    "default output should be implicit in source selector"
                );
            }
            Err(e) => panic!("expected successful build, got {e:?}"),
        }
    }

    #[test]
    fn test_builder_to_output_uses_named_output() {
        let dag = PipelineConfigBuilder::new()
            .add_receiver(
                "Start",
                "urn:test:receiver:example",
                Some(json!({"foo": 1})),
            )
            .add_exporter("End", "urn:test:exporter:example", None)
            .to_output("Start", "alt", "End")
            .build(PipelineType::Otap, "pgroup", "pipeline");

        match dag {
            Ok(pipeline_spec) => {
                let start = &pipeline_spec.nodes["Start"];
                assert_eq!(start.outputs, vec![crate::PortName::from("alt")]);
                let conn = pipeline_spec
                    .connection_iter()
                    .next()
                    .expect("missing connection");
                let from_sources = conn.from_sources();
                assert_eq!(from_sources.len(), 1);
                assert_eq!(
                    from_sources[0].output_port().map(|port| port.as_ref()),
                    Some("alt")
                );
            }
            Err(e) => panic!("expected successful build, got {e:?}"),
        }
    }

    #[test]
    fn test_valid_complex_pipeline_spec() {
        let dag = PipelineConfigBuilder::new()
            // ----- TRACES pipeline -----
            .add_receiver(
                "receiver_otlp_traces",
                "urn:test:receiver:example",
                Some(json!({"desc": "OTLP trace receiver"})),
            )
            .add_processor(
                "processor_batch_traces",
                "urn:test:processor:example",
                Some(json!({"name": "batch_traces"})),
            )
            .add_processor(
                "processor_resource_traces",
                "urn:test:processor:example",
                Some(json!({"name": "resource_traces"})),
            )
            .add_processor(
                "processor_traces_to_metrics",
                "urn:test:processor:example",
                Some(json!({"desc": "convert traces to metrics"})),
            )
            .add_exporter(
                "exporter_otlp_traces",
                "urn:test:exporter:example",
                Some(json!({"desc": "OTLP trace exporter"})),
            )
            .one_of("receiver_otlp_traces", ["processor_batch_traces"])
            .one_of("processor_batch_traces", ["processor_resource_traces"])
            .one_of("processor_resource_traces", ["processor_traces_to_metrics"])
            .one_of_output(
                "processor_resource_traces",
                "out2",
                ["exporter_otlp_traces"],
            )
            // ----- METRICS pipeline -----
            .add_receiver(
                "receiver_otlp_metrics",
                "urn:test:receiver:example",
                Some(json!({"desc": "OTLP metric receiver"})),
            )
            .add_processor(
                "processor_batch_metrics",
                "urn:test:processor:example",
                Some(json!({"name": "batch_metrics"})),
            )
            .add_processor(
                "processor_metrics_to_events",
                "urn:test:processor:example",
                Some(json!({"desc": "convert metrics to events"})),
            )
            .add_exporter(
                "exporter_prometheus",
                "urn:test:exporter:example",
                Some(json!({"desc": "Prometheus exporter"})),
            )
            .add_exporter(
                "exporter_otlp_metrics",
                "urn:test:exporter:example",
                Some(json!({"desc": "OTLP metric exporter"})),
            )
            .one_of("receiver_otlp_metrics", ["processor_batch_metrics"])
            .one_of("processor_batch_metrics", ["processor_metrics_to_events"])
            .one_of_output("processor_batch_metrics", "out2", ["exporter_prometheus"])
            .one_of_output("processor_batch_metrics", "out3", ["exporter_otlp_metrics"])
            .one_of("processor_traces_to_metrics", ["processor_batch_metrics"])
            // ----- LOGS pipeline -----
            .add_receiver(
                "receiver_filelog",
                "urn:test:receiver:example",
                Some(json!({"desc": "file log receiver"})),
            )
            .add_receiver(
                "receiver_syslog",
                "urn:test:receiver:example",
                Some(json!({"desc": "syslog receiver"})),
            )
            .add_processor(
                "processor_filter_logs",
                "urn:test:processor:example",
                Some(json!({"name": "filter_logs"})),
            )
            .add_processor(
                "processor_logs_to_events",
                "urn:test:processor:example",
                Some(json!({"desc": "convert logs to events"})),
            )
            .add_exporter(
                "exporter_otlp_logs",
                "urn:test:exporter:example",
                Some(json!({"desc": "OTLP log exporter"})),
            )
            .one_of("receiver_filelog", ["processor_filter_logs"])
            .one_of("receiver_syslog", ["processor_filter_logs"])
            .one_of("processor_filter_logs", ["processor_logs_to_events"])
            .one_of_output("processor_filter_logs", "out2", ["exporter_otlp_logs"])
            // ----- EVENTS pipeline -----
            .add_receiver(
                "receiver_some_events",
                "urn:test:receiver:example",
                Some(json!({"desc": "custom event receiver"})),
            )
            .add_processor(
                "processor_enrich_events",
                "urn:test:processor:example",
                Some(json!({"name": "enrich_events"})),
            )
            .add_exporter(
                "exporter_queue_events",
                "urn:test:exporter:example",
                Some(json!({"desc": "push events to queue"})),
            )
            .one_of("receiver_some_events", ["processor_enrich_events"])
            .one_of("processor_enrich_events", ["exporter_queue_events"])
            .one_of("processor_logs_to_events", ["processor_enrich_events"])
            .one_of("processor_metrics_to_events", ["processor_enrich_events"])
            // Finalize build
            .build(PipelineType::Otap, "pgroup", "pipeline");

        // Assert the DAG is valid and acyclic
        match dag {
            Ok(pipeline_spec) => {
                assert_eq!(pipeline_spec.nodes.len(), 18);
            }
            Err(e) => panic!("Failed to build pipeline DAG: {e:?}"),
        }
    }

    #[test]
    fn test_telemetry_config_deserialization() {
        let yaml_data: &str = r#"
            reporting_channel_size: 200
            reporting_interval: "5s"
            resource:
              service.name: "my_service"
              service.version: "1.2.3"
            "#;
        let config: TelemetryConfig = serde_yaml::from_str(yaml_data).unwrap();
        assert_eq!(config.reporting_channel_size, 200);
        assert_eq!(config.reporting_interval.as_secs(), 5);

        let resource_attrs = &config.resource;

        if let AttributeValue::String(ref val) = resource_attrs["service.name"] {
            assert_eq!(val, "my_service");
        } else {
            panic!("Expected service.name to be a string");
        }
        if let AttributeValue::String(ref val) = resource_attrs["service.version"] {
            assert_eq!(val, "1.2.3");
        } else {
            panic!("Expected service.version to be a string");
        }
    }

    #[test]
    fn test_for_observability_pipeline_defaults() {
        let nodes: super::PipelineNodes = serde_yaml::from_str(
            r#"
itr:
  type: "urn:otel:receiver:internal_telemetry"
  config: {}
sink:
  type: "urn:otel:exporter:console"
  config: {}
"#,
        )
        .expect("nodes should parse");
        let connections: Vec<super::PipelineConnection> = serde_yaml::from_str(
            r#"
- from: itr
  to: sink
"#,
        )
        .expect("connections should parse");

        let config = super::PipelineConfig::for_observability_pipeline(
            None,
            None,
            nodes,
            super::PipelineExtensions::default(),
            connections,
        );
        assert_eq!(config.node_iter().count(), 2);
        assert_eq!(config.connection_iter().count(), 1);
        assert!(config.policies().is_none());
        assert!(config.extensions().is_empty());
    }

    #[test]
    fn test_pipeline_from_yaml_normalizes_plugin_urns() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              processor:
                type: "processor:attribute"
                config: {}
              exporter:
                type: "urn:otel:exporter:otlp_grpc"
                config: {}
            connections:
              - from: receiver
                to: processor
              - from: processor
                to: exporter
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        assert_eq!(
            config.nodes["receiver"].r#type.as_ref(),
            "urn:otel:receiver:otlp"
        );
        assert_eq!(
            config.nodes["processor"].r#type.as_ref(),
            "urn:otel:processor:attribute"
        );
        assert_eq!(
            config.nodes["exporter"].r#type.as_ref(),
            "urn:otel:exporter:otlp_grpc"
        );
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_invalid_urns_with_doc_link() {
        let yaml = r#"
            nodes:
              exporter:
                type: "urn:otel:otap:perf:exporter"
                config: {}
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        let message = err.to_string();
        assert!(message.contains("invalid plugin urn"));
        assert!(message.contains("urn:<namespace>:<kind>:<id>"));
        assert!(message.contains("rust/otap-dataflow/docs/urns.md"));
    }

    #[test]
    fn test_pipeline_from_yaml_with_connections() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              processor:
                type: "processor:attribute"
                config: {}
              exporter:
                type: "urn:otel:exporter:otlp_grpc"
                config: {}
            connections:
              - from: receiver
                to: processor
              - from: processor
                to: exporter
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        assert!(config.has_connections());
        assert_eq!(config.connection_iter().count(), 2);
        for connection in config.connection_iter() {
            for source in connection.from_sources() {
                assert!(source.output_port().is_none());
            }
            assert!(matches!(
                connection.effective_dispatch_policy(),
                DispatchPolicy::OneOf
            ));
        }
        assert_eq!(
            config.nodes["receiver"].r#type.as_ref(),
            "urn:otel:receiver:otlp"
        );
        assert_eq!(
            config.nodes["processor"].r#type.as_ref(),
            "urn:otel:processor:attribute"
        );
        assert_eq!(
            config.nodes["exporter"].r#type.as_ref(),
            "urn:otel:exporter:otlp_grpc"
        );
    }

    #[test]
    fn test_pipeline_from_yaml_with_fan_in_connection() {
        let yaml = r#"
            nodes:
              receiver_a:
                type: "receiver:otlp"
                config: {}
              receiver_b:
                type: "receiver:otlp"
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: [receiver_a, receiver_b]
                to: exporter
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        let connection = config
            .connection_iter()
            .next()
            .expect("missing expected connection");
        let mut from_nodes = connection
            .from_nodes()
            .into_iter()
            .map(|node| node.as_ref().to_string())
            .collect::<Vec<_>>();
        from_nodes.sort();
        assert_eq!(from_nodes, vec!["receiver_a", "receiver_b"]);
        let to_nodes = connection.to_nodes();
        assert_eq!(to_nodes.len(), 1);
        assert_eq!(to_nodes[0].as_ref(), "exporter");
    }

    #[test]
    fn test_pipeline_from_yaml_with_named_source_port() {
        let yaml = r#"
            nodes:
              router:
                type: "processor:type_router"
                outputs: ["logs", "metrics", "traces"]
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: router["logs"]
                to: exporter
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        let connection = config
            .connection_iter()
            .next()
            .expect("missing expected connection");
        let from_sources = connection.from_sources();
        assert_eq!(from_sources.len(), 1);
        assert_eq!(from_sources[0].node_id().as_ref(), "router");
        assert_eq!(
            from_sources[0].output_port().map(|port| port.as_ref()),
            Some("logs")
        );
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_unknown_declared_output_port_usage() {
        let yaml = r#"
            nodes:
              router:
                type: "processor:type_router"
                outputs: ["metrics"]
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: router["logs"]
                to: exporter
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        match err {
            Error::InvalidConfiguration { errors } => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::UndeclaredConnectionOutput {
                        source_node,
                        selected_output,
                        declared_outputs,
                        ..
                    } => {
                        assert_eq!(source_node.as_ref(), "router");
                        assert_eq!(selected_output.as_ref(), "logs");
                        assert_eq!(declared_outputs.as_ref(), ["metrics"]);
                    }
                    other => panic!("expected UndeclaredConnectionOutput, got {other:?}"),
                }
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_invalid_from_node_kind() {
        let yaml = r#"
            nodes:
              exporter:
                type: "exporter:noop"
                config: {}
              processor:
                type: "processor:attribute"
                config: {}
            connections:
              - from: exporter
                to: processor
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        match err {
            Error::InvalidConfiguration { errors } => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::InvalidConnectionNodeKind {
                        node_id,
                        endpoint,
                        actual_kind,
                        expected_kinds,
                        ..
                    } => {
                        assert_eq!(node_id.as_ref(), "exporter");
                        assert_eq!(endpoint, "from");
                        assert!(matches!(actual_kind, NodeKind::Exporter));
                        assert_eq!(
                            expected_kinds.as_ref(),
                            [NodeKind::Receiver, NodeKind::Processor]
                        );
                    }
                    other => panic!("expected InvalidConnectionNodeKind, got {other:?}"),
                }
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn test_pipeline_from_yaml_with_policies_dispatch_one_of() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              exporter_a:
                type: "exporter:noop"
                config: {}
              exporter_b:
                type: "exporter:noop"
                config: {}
            connections:
              - from: receiver
                to: [exporter_a, exporter_b]
                policies:
                  dispatch: one_of
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        let connection = config
            .connection_iter()
            .next()
            .expect("missing expected connection");
        assert!(matches!(
            connection.effective_dispatch_policy(),
            DispatchPolicy::OneOf
        ));
    }

    #[test]
    fn test_pipeline_from_yaml_with_single_destination_broadcast_noop() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: receiver
                to: exporter
                policies:
                  dispatch: broadcast
        "#;

        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("should parse");
        let connection = config
            .connection_iter()
            .next()
            .expect("missing expected connection");
        assert!(matches!(
            connection.effective_dispatch_policy(),
            DispatchPolicy::OneOf
        ));
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_multi_destination_broadcast_dispatch() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              exporter_a:
                type: "exporter:noop"
                config: {}
              exporter_b:
                type: "exporter:noop"
                config: {}
            connections:
              - from: receiver
                to: [exporter_a, exporter_b]
                policies:
                  dispatch: broadcast
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        match err {
            Error::InvalidConfiguration { errors } => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::UnsupportedConnectionDispatchPolicy {
                        dispatch_policy,
                        source_nodes,
                        target_nodes,
                        ..
                    } => {
                        assert!(matches!(dispatch_policy, DispatchPolicy::Broadcast));
                        assert_eq!(source_nodes.as_ref(), ["receiver"]);
                        assert_eq!(target_nodes.as_ref(), ["exporter_a", "exporter_b"]);
                    }
                    other => panic!("expected UnsupportedConnectionDispatchPolicy, got {other:?}"),
                }
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    /// Parses a pipeline whose nodes are fixed and whose `connections` vary.
    fn pipeline_with_connections(connections: &str) -> Result<super::PipelineConfig, Error> {
        let yaml = format!(
            r#"
nodes:
  receiver_a: {{ type: "receiver:otlp", config: {{}} }}
  receiver_b: {{ type: "receiver:otlp", config: {{}} }}
  router:
    type: "processor:type_router"
    outputs: ["traces", "default"]
    config: {{}}
  exporter_x: {{ type: "exporter:noop", config: {{}} }}
  exporter_y: {{ type: "exporter:noop", config: {{}} }}
connections: {connections}
"#
        );
        super::PipelineConfig::from_yaml("group".into(), "pipe".into(), &yaml)
    }

    /// Asserts that `connections` is rejected with one error that mentions every name in `expected`.
    fn assert_inbound_conflict(connections: &str, expected: &[&str]) {
        match pipeline_with_connections(connections) {
            Err(Error::InvalidConfiguration { errors }) => {
                assert_eq!(errors.len(), 1, "expected one error, got {errors:?}");
                let message = errors[0].to_string();
                for name in expected {
                    assert!(message.contains(name), "`{name}` missing from: {message}");
                }
            }
            Err(other) => panic!("expected InvalidConfiguration, got {other:?}"),
            Ok(_) => panic!("config was accepted, but a node has two inbound hyper-edges"),
        }
    }

    /// Scenario: Two output ports of one node reach the same exporter through separate connections.
    /// Guarantees: The config is rejected and the error names the exporter and both sources.
    #[test]
    fn test_rejects_two_ports_of_one_node_to_same_destination() {
        assert_inbound_conflict(
            r#"[
                { from: receiver_a, to: router },
                { from: 'router["traces"]', to: exporter_x },
                { from: router, to: exporter_x },
            ]"#,
            &["exporter_x", r#"[router["traces"]]"#, "[router]"],
        );
    }

    /// Scenario: Two connections have different destination sets that share one exporter.
    /// Guarantees: The config is rejected and the error names the shared exporter and both sources.
    #[test]
    fn test_rejects_overlapping_destination_sets() {
        assert_inbound_conflict(
            "[{ from: receiver_a, to: exporter_x }, { from: receiver_b, to: [exporter_x, exporter_y] }]",
            &["exporter_x", "receiver_a", "receiver_b"],
        );
    }

    /// Scenario: Connections share a destination in ways the engine merges into one hyper-edge.
    /// Guarantees: These configs stay valid, whatever the order of the destinations.
    #[test]
    fn test_accepts_connections_that_merge_into_one_hyper_edge() {
        for connections in [
            // Separate sources, same destination.
            "[{ from: receiver_a, to: exporter_x }, { from: receiver_b, to: exporter_x }]",
            // Same destination set, listed in a different order.
            "[{ from: receiver_a, to: [exporter_x, exporter_y] }, { from: receiver_b, to: [exporter_y, exporter_x] }]",
            // Two ports of one node inside a single connection.
            r#"[
                { from: receiver_a, to: router },
                { from: ['router["traces"]', 'router["default"]'], to: exporter_x },
            ]"#,
        ] {
            let result = pipeline_with_connections(connections);
            assert!(result.is_ok(), "rejected {connections}: {result:?}");
        }
    }

    /// Scenario: Destination sets differ only by a processor with no output, which the engine drops.
    /// Guarantees: The config stays valid, because the wired graph has no conflict.
    #[test]
    fn test_accepts_conflict_removed_by_pruning_unconnected_nodes() {
        let result = pipeline_with_connections(
            "[{ from: receiver_a, to: exporter_x }, { from: receiver_b, to: [exporter_x, router] }]",
        );
        assert!(result.is_ok(), "rejected: {result:?}");
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_empty_from_set() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: []
                to: exporter
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        match err {
            Error::InvalidConfiguration { errors } => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::EmptyConnectionEndpointSet {
                        from_empty,
                        to_empty,
                        ..
                    } => {
                        assert!(*from_empty);
                        assert!(!to_empty);
                    }
                    other => panic!("expected EmptyConnectionEndpointSet, got {other:?}"),
                }
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn test_pipeline_from_yaml_rejects_empty_to_set() {
        let yaml = r#"
            nodes:
              receiver:
                type: "receiver:otlp"
                config: {}
              exporter:
                type: "exporter:noop"
                config: {}
            connections:
              - from: receiver
                to: []
        "#;

        let err =
            super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml).unwrap_err();
        match err {
            Error::InvalidConfiguration { errors } => {
                assert_eq!(errors.len(), 1);
                match &errors[0] {
                    Error::EmptyConnectionEndpointSet {
                        from_empty,
                        to_empty,
                        ..
                    } => {
                        assert!(!from_empty);
                        assert!(*to_empty);
                    }
                    other => panic!("expected EmptyConnectionEndpointSet, got {other:?}"),
                }
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn test_remove_unconnected_receiver_with_no_outgoing_connection() {
        // A receiver with no outgoing connection should be removed.
        let yaml = r#"
            nodes:
              connected_recv:
                type: "urn:test:receiver:a"
                config: {}
              disconnected_recv:
                type: "urn:test:receiver:b"
                config: {}
              exporter:
                type: "urn:test:exporter:c"
                config: {}
            connections:
              - from: connected_recv
                to: exporter
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        assert!(
            removed_ids.contains(&"disconnected_recv"),
            "should remove disconnected receiver, got: {removed_ids:?}"
        );
        assert!(config.nodes().contains_key("connected_recv"));
        assert!(config.nodes().contains_key("exporter"));
        assert!(!config.nodes().contains_key("disconnected_recv"));
    }

    #[test]
    fn test_remove_unconnected_processor_not_a_destination() {
        // A processor not referenced as any node's destination should be removed.
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              connected_proc:
                type: "urn:test:processor:b"
                config: {}
              orphan_proc:
                type: "urn:test:processor:c"
                config: {}
              exporter:
                type: "urn:test:exporter:d"
                config: {}
            connections:
              - from: recv
                to: connected_proc
              - from: connected_proc
                to: exporter
              - from: orphan_proc
                to: exporter
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        assert!(
            removed_ids.contains(&"orphan_proc"),
            "should remove orphan processor, got: {removed_ids:?}"
        );
        assert!(config.nodes().contains_key("recv"));
        assert!(config.nodes().contains_key("connected_proc"));
        assert!(config.nodes().contains_key("exporter"));
    }

    #[test]
    fn test_remove_unconnected_exporter_not_a_destination() {
        // An exporter not referenced as any node's destination should be removed.
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              connected_exp:
                type: "urn:test:exporter:b"
                config: {}
              orphan_exp:
                type: "urn:test:exporter:c"
                config: {}
            connections:
              - from: recv
                to: connected_exp
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        assert!(
            removed_ids.contains(&"orphan_exp"),
            "should remove orphan exporter, got: {removed_ids:?}"
        );
        assert!(config.nodes().contains_key("recv"));
        assert!(config.nodes().contains_key("connected_exp"));
    }

    #[test]
    fn test_remove_unconnected_cascading_removal() {
        // 3-level cascade: orphan_proc1 has no incoming edges so it is removed on pass 1.
        // orphan_proc2's only incoming was from orphan_proc1, so it becomes orphaned on pass 2.
        // orphan_exp's only incoming was from orphan_proc2, so it becomes orphaned on pass 3.
        // Meanwhile, recv -> connected_exp stays intact.
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              orphan_proc1:
                type: "urn:test:processor:b"
                config: {}
              orphan_proc2:
                type: "urn:test:processor:c"
                config: {}
              connected_exp:
                type: "urn:test:exporter:d"
                config: {}
              orphan_exp:
                type: "urn:test:exporter:e"
                config: {}
            connections:
              - from: recv
                to: connected_exp
              - from: orphan_proc1
                to: orphan_proc2
              - from: orphan_proc2
                to: orphan_exp
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        // Pass 1: orphan_proc1 removed (no incoming edges)
        assert!(
            removed_ids.contains(&"orphan_proc1"),
            "orphan_proc1 should be removed, got: {removed_ids:?}"
        );
        // Pass 2: orphan_proc2 removed (only incoming was orphan_proc1)
        assert!(
            removed_ids.contains(&"orphan_proc2"),
            "orphan_proc2 should cascade-remove, got: {removed_ids:?}"
        );
        // Pass 3: orphan_exp removed (only incoming was orphan_proc2)
        assert!(
            removed_ids.contains(&"orphan_exp"),
            "orphan_exp should cascade-remove, got: {removed_ids:?}"
        );
        // Only the connected chain should remain
        assert_eq!(config.nodes().len(), 2);
        assert!(config.nodes().contains_key("recv"));
        assert!(config.nodes().contains_key("connected_exp"));
    }

    #[test]
    fn test_remove_unconnected_nodes_fully_connected_no_removals() {
        // A fully connected pipeline should have no removals.
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              proc:
                type: "urn:test:processor:b"
                config: {}
              exp:
                type: "urn:test:exporter:c"
                config: {}
            connections:
              - from: recv
                to: proc
              - from: proc
                to: exp
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        assert!(
            removed.is_empty(),
            "fully connected pipeline should have no removals, got: {removed:?}"
        );
        assert_eq!(config.nodes().len(), 3);
    }

    #[test]
    fn test_remove_unconnected_all_nodes_removed() {
        // Receiver has no outgoing connection, processor has no incoming
        // connection, and exporter is only reachable from that orphan processor.
        // All nodes should eventually be removed.
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              proc:
                type: "urn:test:processor:b"
                config: {}
              exp:
                type: "urn:test:exporter:c"
                config: {}
            connections:
              - from: proc
                to: exp
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        assert!(
            removed_ids.contains(&"recv"),
            "recv should be removed (no out_ports)"
        );
        assert!(
            removed_ids.contains(&"proc"),
            "proc should be removed (no incoming)"
        );
        assert!(
            removed_ids.contains(&"exp"),
            "exp should be removed (cascade)"
        );
        assert_eq!(
            config.nodes().len(),
            0,
            "all nodes should be removed, got: {:?}",
            config.nodes().keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_header_capture_on_exporter_rejected_by_validate() {
        let yaml = r#"
            nodes:
              recv:
                type: "receiver:otap"
                config: {}
              exp:
                type: "exporter:otap"
                header_capture:
                  headers:
                    - match_names: ["x-tenant-id"]
                config: {}
            connections:
              - from: recv
                to: exp
        "#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                let msgs: Vec<_> = errors
                    .iter()
                    .filter_map(|e| match e {
                        Error::InvalidUserConfig { error } => Some(error.as_str()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    msgs.iter().any(|m| m.contains("header_capture")),
                    "expected a header_capture validation error, got: {msgs:?}"
                );
            }
            other => panic!(
                "expected Err(InvalidConfiguration) with header_capture error, got {other:?}"
            ),
        }
    }

    #[test]
    fn test_header_propagation_on_receiver_rejected_by_validate() {
        let yaml = r#"
            nodes:
              recv:
                type: "receiver:otap"
                header_propagation:
                  default:
                    selector:
                        type: all_captured
                config: {}
              exp:
                type: "exporter:otap"
                config: {}
            connections:
              - from: recv
                to: exp
        "#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                let msgs: Vec<_> = errors
                    .iter()
                    .filter_map(|e| match e {
                        Error::InvalidUserConfig { error } => Some(error.as_str()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    msgs.iter().any(|m| m.contains("header_propagation")),
                    "expected a header_propagation validation error, got: {msgs:?}"
                );
            }
            other => panic!(
                "expected Err(InvalidConfiguration) with header_propagation error, got {other:?}"
            ),
        }
    }

    #[test]
    fn test_valid_header_overrides_pass_validation() {
        let yaml = r#"
            nodes:
              recv:
                type: "receiver:otap"
                header_capture:
                  headers:
                    - match_names: ["x-tenant-id"]
                config: {}
              exp:
                type: "exporter:otap"
                header_propagation:
                  default:
                    selector:
                        type: all_captured
                config: {}
            connections:
              - from: recv
                to: exp
        "#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        assert!(
            result.is_ok(),
            "expected valid pipeline with correct header overrides, got: {result:?}"
        );
    }

    #[test]
    fn test_remove_unconnected_prunes_connections_for_removed_nodes() {
        let yaml = r#"
            nodes:
              recv:
                type: "urn:test:receiver:a"
                config: {}
              orphan_proc:
                type: "urn:test:processor:b"
                config: {}
              exp:
                type: "urn:test:exporter:c"
                config: {}
            connections:
              - from: orphan_proc
                to: exp
        "#;
        let mut config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let removed = config.remove_unconnected_nodes();
        let removed_ids: Vec<_> = removed.iter().map(|(id, _)| id.as_ref()).collect();
        assert_eq!(removed_ids.len(), 3);
        assert!(config.connection_iter().next().is_none());
    }

    // -- Extension config tests --------------------------------------

    #[test]
    fn test_extensions_parsed_separately_from_nodes() {
        let config = PipelineConfigBuilder::new()
            .add_receiver("recv", "urn:test:receiver:example", None)
            .add_exporter("exp", "urn:test:exporter:example", None)
            .add_extension("auth", "urn:test:extension:auth", None)
            .connect("recv", "", ["exp"], DispatchPolicy::Broadcast)
            .build(PipelineType::Otap, "g", "p")
            .unwrap();

        // Extensions should NOT appear in node_iter
        let node_names: Vec<_> = config.node_iter().map(|(id, _)| id.as_ref()).collect();
        assert!(node_names.contains(&"recv"));
        assert!(node_names.contains(&"exp"));
        assert!(!node_names.contains(&"auth"));

        // Extensions should appear in extension_iter
        let ext_names: Vec<_> = config.extension_iter().map(|(id, _)| id.as_ref()).collect();
        assert_eq!(ext_names, vec!["auth"]);
    }

    #[test]
    fn test_extension_with_config_and_capabilities() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"
    capabilities:
      bearer_token_provider: "auth"

extensions:
  auth:
    type: "urn:test:extension:auth"
    config:
      method: "managed_identity"
      scope: "https://example.com/.default"

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        // Extension parsed with config
        let (_, ext_cfg) = config.extension_iter().next().unwrap();
        assert_eq!(ext_cfg.r#type.as_ref(), "urn:test:extension:auth");
        assert_eq!(ext_cfg.config["method"], "managed_identity");

        // Exporter has capabilities binding
        let (_, exp_cfg) = config
            .node_iter()
            .find(|(id, _)| id.as_ref() == "exporter")
            .unwrap();
        assert_eq!(
            exp_cfg.capabilities.get("bearer_token_provider"),
            Some(&crate::NodeId::from("auth".to_string()))
        );
    }

    #[test]
    fn test_extension_urn_parsing() {
        use crate::extension::ExtensionUrn;

        let urn = ExtensionUrn::parse("urn:test:extension:auth").unwrap();
        assert_eq!(urn.namespace(), "test");
        assert_eq!(urn.id(), "auth");
    }

    #[test]
    fn test_same_name_in_nodes_and_extensions_allowed() {
        // Nodes and extensions are separate namespaces -- same name is valid.
        let config = PipelineConfigBuilder::new()
            .add_receiver("myname", "urn:test:receiver:example", None)
            .add_exporter("exp", "urn:test:exporter:example", None)
            .add_extension("myname", "urn:test:extension:auth", None)
            .connect("myname", "", ["exp"], DispatchPolicy::Broadcast)
            .build(PipelineType::Otap, "g", "p")
            .unwrap();

        assert!(config.nodes().contains_key("myname"));
        assert!(config.extensions().contains_key("myname"));
    }

    #[test]
    fn test_extension_urn_format_rejected_in_nodes_section() {
        // Both node and extension URNs share the canonical 4-segment shape
        // `urn:<ns>:<kind>:<id>`, but the kind segment is disjoint:
        // NodeUrn rejects `extension`, ExtensionUrn rejects
        // `receiver`/`processor`/`exporter`. So an extension URN placed
        // under `nodes:` is rejected at parse time.
        let yaml = r#"
nodes:
  auth:
    type: "urn:test:extension:auth"
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"

connections:
  - from: receiver
    to: exporter
"#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        assert!(
            result.is_err(),
            "extension URN should be rejected in nodes section"
        );
    }

    #[test]
    fn test_receiver_urn_in_extensions_section_rejected() {
        // ExtensionUrn requires the kind segment to be `extension`, so a
        // node URN (kind `receiver`/`processor`/`exporter`) placed in
        // the `extensions:` section is rejected at parse time.
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"

extensions:
  misplaced:
    type: "urn:test:receiver:example"

connections:
  - from: receiver
    to: exporter
"#;
        let err = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml)
            .expect_err("should reject node URN in extensions section");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("misplaced") || msg.contains("invalid extension URN"),
            "expected rejection of node URN in extensions section, got: {msg}"
        );
    }

    #[test]
    fn test_empty_extensions_section_allowed() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"

extensions: {}

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();
        assert_eq!(config.extension_iter().count(), 0);
    }

    #[test]
    fn test_missing_extensions_section_allowed() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();
        assert_eq!(config.extension_iter().count(), 0);
    }

    #[test]
    fn test_capabilities_empty_allowed() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"
    capabilities: {}

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();
        let (_, exp_cfg) = config
            .node_iter()
            .find(|(id, _)| id.as_ref() == "exporter")
            .unwrap();
        assert!(exp_cfg.capabilities.is_empty());
    }

    #[test]
    fn test_multiple_extensions_parsed() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"
    capabilities:
      bearer_token_provider: "auth"
      key_value_store: "kv"

extensions:
  auth:
    type: "urn:test:extension:auth"
    config:
      method: dev
  kv:
    type: "urn:test:extension:kv_store"

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();

        let ext_names: Vec<_> = config
            .extension_iter()
            .map(|(id, _)| id.as_ref().to_string())
            .collect();
        assert_eq!(ext_names.len(), 2);
        assert!(ext_names.contains(&"auth".to_string()));
        assert!(ext_names.contains(&"kv".to_string()));

        // Exporter binds two capabilities
        let (_, exp_cfg) = config
            .node_iter()
            .find(|(id, _)| id.as_ref() == "exporter")
            .unwrap();
        assert_eq!(exp_cfg.capabilities.len(), 2);
        assert_eq!(exp_cfg.capabilities["bearer_token_provider"], "auth");
        assert_eq!(exp_cfg.capabilities["key_value_store"], "kv");
    }

    #[test]
    fn test_capability_binding_to_nonexistent_extension_rejected() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"
    capabilities:
      bearer_token_provider: "nonexistent_auth"

connections:
  - from: receiver
    to: exporter
"#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        match result {
            Err(Error::InvalidConfiguration { errors }) => {
                assert!(
                    errors.iter().any(|e| matches!(
                        e,
                        Error::InvalidUserConfig { error } if error.contains("nonexistent_auth")
                    )),
                    "expected error naming 'nonexistent_auth', got: {errors:?}"
                );
            }
            other => panic!("expected InvalidConfiguration, got {other:?}"),
        }
    }

    #[test]
    fn test_capability_binding_to_existing_extension_passes() {
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"
    capabilities:
      bearer_token_provider: "auth"

extensions:
  auth:
    type: "urn:test:extension:auth"

connections:
  - from: receiver
    to: exporter
"#;
        let config = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml).unwrap();
        let result = config.validate(&"g".into(), &"p".into());
        assert!(
            result.is_ok(),
            "capability binding to existing extension should pass: {:?}",
            result.err()
        );
    }

    #[test]
    fn test_capabilities_on_extension_rejected() {
        // ExtensionUserConfig uses #[serde(deny_unknown_fields)], so
        // `capabilities` on an extension is caught at deserialization time
        // (extensions don't consume capabilities -- they provide them).
        let yaml = r#"
nodes:
  receiver:
    type: "urn:test:receiver:example"
  exporter:
    type: "urn:test:exporter:example"

extensions:
  auth:
    type: "urn:test:extension:auth"
    capabilities:
      some_capability: "other_ext"

connections:
  - from: receiver
    to: exporter
"#;
        let result = super::PipelineConfig::from_yaml("g".into(), "p".into(), yaml);
        assert!(
            result.is_err(),
            "extensions with `capabilities` should be rejected"
        );
        let err = result.unwrap_err();
        let err_str = format!("{err:?}");
        assert!(
            err_str.contains("capabilities"),
            "error should mention `capabilities`, got: {err_str}"
        );
    }

    #[test]
    fn test_extensions_at_group_level_rejected_by_serde() {
        // PipelineGroupConfig uses #[serde(deny_unknown_fields)],
        // so `extensions:` at the group level is rejected by deserialization.
        let yaml = r#"
pipelines:
  main:
    nodes:
      recv:
        type: "urn:test:receiver:example"
      exp:
        type: "urn:test:exporter:example"
    connections:
      - from: recv
        to: exp
extensions:
  auth:
    type: "urn:test:extension:auth"
"#;
        let result: Result<crate::pipeline_group::PipelineGroupConfig, _> =
            serde_yaml::from_str(yaml);
        assert!(
            result.is_err(),
            "extensions at group level should be rejected by serde"
        );
    }

    #[test]
    fn extensions_reject_duplicate_keys_yaml() {
        let yaml = r#"
nodes: {}
extensions:
  auth:
    type: "urn:test:extension:auth"
  auth:
    type: "urn:test:extension:other"
"#;
        let result: Result<super::PipelineConfig, _> = serde_yaml::from_str(yaml);
        let err = result.expect_err("should reject duplicate extension keys");
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate extension key"),
            "error should mention duplicate extension key: {msg}"
        );
    }

    #[test]
    fn extensions_reject_duplicate_keys_json() {
        let json = r#"{
            "nodes": {},
            "extensions": {
                "auth": { "type": "urn:test:extension:auth" },
                "auth": { "type": "urn:test:extension:other" }
            }
        }"#;
        let result: Result<super::PipelineConfig, _> = serde_json::from_str(json);
        let err = result.expect_err("should reject duplicate extension keys");
        let msg = err.to_string();
        assert!(
            msg.contains("duplicate extension key"),
            "error should mention duplicate extension key: {msg}"
        );
    }

    #[test]
    fn redacted_for_snapshot_masks_exporter_headers() {
        let yaml = r#"
            nodes:
              receiver:
                type: "urn:otel:receiver:otlp"
                config: {}
              exporter:
                type: "urn:otel:exporter:otlp_http"
                config:
                  endpoint: "https://backend.example"
                  http:
                    headers:
                      authorization: "Bearer super-secret-token"
            connections:
              - from: receiver
                to: exporter
        "#;
        let config = super::PipelineConfig::from_yaml("group".into(), "pipe".into(), yaml)
            .expect("pipeline should parse and validate");
        let redacted = config.redacted_for_snapshot();

        let redacted_json = serde_json::to_string(&redacted).expect("redacted serializes");
        assert!(
            !redacted_json.contains("Bearer super-secret-token"),
            "credential must not survive redaction: {redacted_json}"
        );
        assert!(
            redacted_json.contains(crate::node::REDACTED_HEADER_VALUE),
            "redaction placeholder should be present"
        );
        // The stored pipeline config keeps the cleartext for runtime use.
        let original_json = serde_json::to_string(&config).expect("config serializes");
        assert!(original_json.contains("Bearer super-secret-token"));
    }

    #[test]
    fn redacted_for_snapshot_masks_extension_headers() {
        // Extensions carry the same raw `config` Value as nodes; an extension
        // that holds static `headers` must be redacted too. Deserialize
        // directly (no validation) so the test stays focused on redaction.
        let yaml = r#"
            nodes:
              receiver:
                type: "urn:otel:receiver:otlp"
                config: {}
            extensions:
              auth:
                type: "urn:otap:extension:headers_setter"
                config:
                  headers:
                    authorization: "Bearer ext-super-secret"
        "#;
        let config: super::PipelineConfig =
            serde_yaml::from_str(yaml).expect("pipeline should deserialize");
        let redacted = config.redacted_for_snapshot();

        let redacted_json = serde_json::to_string(&redacted).expect("redacted serializes");
        assert!(
            !redacted_json.contains("Bearer ext-super-secret"),
            "extension credential must not survive redaction: {redacted_json}"
        );
        assert!(
            redacted_json.contains(crate::node::REDACTED_HEADER_VALUE),
            "redaction placeholder should be present"
        );
    }
}
