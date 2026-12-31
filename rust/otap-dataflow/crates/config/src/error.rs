// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Errors for the config crate.

use crate::context::ContextEntryName;
use crate::context::policy::ContextDomain;
use crate::node::NodeKind;
use crate::pipeline::DispatchPolicy;
use crate::{ExtensionId, NodeId, PipelineGroupId, PipelineId, PortName};
use miette::Diagnostic;
use std::fmt::Display;

/// Details about an invalid hyper-edge specification.
#[derive(Debug)]
pub struct HyperEdgeSpecDetails {
    /// The target nodes of the hyper-edge.
    pub target_nodes: Vec<NodeId>,
    /// The dispatch policy for the hyper-edge.
    pub dispatch_policy: DispatchPolicy,
    /// The target nodes that are missing in the pipeline.
    pub missing_targets: Vec<NodeId>,
}

/// Errors that can occur while processing the configuration of a data plane, a pipeline group, a
/// pipeline, or a node.
///
/// Note: All errors are contextualized with the pipeline group and pipeline ids, if applicable.
#[derive(thiserror::Error, Debug, Diagnostic)]
pub enum Error {
    /// A collection of errors that occurred during parsing or validating the configuration.
    #[error("Invalid configuration: {errors:?}")]
    #[diagnostic(code(data_plane::invalid_configuration), url(docsrs))]
    InvalidConfiguration {
        /// A list of errors that occurred during parsing or validating the configuration.
        #[related]
        errors: Vec<Error>,
    },

    /// An error that occurred while reading a configuration file.
    #[error("File read error: {details}\nContext: {context}")]
    #[diagnostic(code(data_plane::file_read_error), url(docsrs))]
    FileReadError {
        /// The context in which the error occurred.
        context: Context,
        /// A description of the error that occurred.
        details: String,
    },

    /// An error that occurred while deserializing a configuration file.
    #[error("{format} deserialization error: {details}\nContext: {context}")]
    #[diagnostic(code(data_plane::deserialization_error), url(docsrs))]
    DeserializationError {
        /// The context in which the error occurred.
        context: Context,
        /// The format of the configuration file (e.g. "JSON").
        format: String,
        /// A description of the error that occurred.
        details: String,
    },

    /// A cycle was detected in the pipeline configuration.
    #[error("Cycle detected involving nodes: {nodes:?}\nContext: {context}")]
    #[diagnostic(code(data_plane::cycle_detected), url(docsrs))]
    CycleDetected {
        /// The context in which the error occurred.
        context: Context,
        /// The nodes involved in the cycle.
        nodes: Vec<NodeId>,
    },

    /// A node with the same id already exists in the pipeline.
    #[error("Duplicated node id `{node_id}`\nContext: {context}")]
    #[diagnostic(code(data_plane::duplicate_node), url(docsrs))]
    DuplicateNode {
        /// The context in which the error occurred.
        context: Context,
        /// The id of the node that was duplicated.
        node_id: NodeId,
    },

    /// An extension with the same id already exists in the pipeline.
    #[error("Duplicated extension id `{extension_id}`\nContext: {context}")]
    #[diagnostic(code(data_plane::duplicate_extension), url(docsrs))]
    DuplicateExtension {
        /// The context in which the error occurred.
        context: Context,
        /// The id of the extension that was duplicated.
        extension_id: ExtensionId,
    },

    /// The same output port was connected more than once on a single node.
    #[error(
        "The same output port `{port}` was connected more than once on the node `{source_node}`\nContext: {context}"
    )]
    #[diagnostic(code(data_plane::duplicate_out_port), url(docsrs))]
    DuplicateOutputPort {
        /// The context in which the error occurred.
        context: Context,
        /// The node on which the port was duplicated.
        source_node: NodeId,
        /// The port name that was used twice.
        port: PortName,
    },

    /// An edge was specified with a source node or target nodes that do not exist in the pipeline.
    #[error("Invalid hyper-edge specification: {source_node} -> {details:?}\nContext: {context}")]
    #[diagnostic(code(data_plane::invalid_hyper_edge_spec), url(docsrs))]
    InvalidHyperEdgeSpec {
        /// The context in which the error occurred.
        context: Context,

        /// The source node of the hyper-edge.
        source_node: NodeId,
        /// Whether the source node is missing.
        missing_source: bool,
        /// Details about the hyper-edge specification.
        details: Box<HyperEdgeSpecDetails>,
    },

    /// A connection source selector is malformed.
    #[error("Invalid connection source `{selector}`: {message}")]
    #[diagnostic(code(data_plane::invalid_connection_source), url(docsrs))]
    InvalidConnectionSource {
        /// The raw connection source selector.
        selector: String,
        /// A description of why parsing failed.
        message: String,
    },

    /// A node has an invalid type URN in pipeline configuration.
    #[error("Invalid node `type` for node `{node_id}`: {details}\nContext: {context}")]
    #[diagnostic(code(data_plane::invalid_node_type), url(docsrs))]
    InvalidNodeType {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// The node containing the invalid type.
        node_id: NodeId,
        /// Validation details from the URN parser.
        details: String,
    },

    /// A connection uses an unsupported dispatch policy for the requested topology.
    #[error(
        "Unsupported dispatch policy `{dispatch_policy:?}` for connection {source_nodes:?} -> {target_nodes:?}\nContext: {context}"
    )]
    #[diagnostic(code(data_plane::unsupported_dispatch_policy), url(docsrs))]
    UnsupportedConnectionDispatchPolicy {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// The dispatch policy configured on the connection.
        dispatch_policy: DispatchPolicy,
        /// Source node ids for the connection.
        source_nodes: Box<[NodeId]>,
        /// Destination node ids for the connection.
        target_nodes: Box<[NodeId]>,
    },

    /// A connection has an empty endpoint set.
    #[error(
        "Invalid connection endpoint set: `from` and `to` must both be non-empty (from_empty={from_empty}, to_empty={to_empty})\nContext: {context}"
    )]
    #[diagnostic(code(data_plane::empty_connection_endpoint_set), url(docsrs))]
    EmptyConnectionEndpointSet {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// Whether the connection source set is empty.
        from_empty: bool,
        /// Whether the connection destination set is empty.
        to_empty: bool,
    },

    /// Connections to the same destination cannot be merged into one inbound hyper-edge.
    #[error(
        "Node `{node_id}` is the destination of connections that cannot be combined: {}. Connections that share a destination must list the same `to` nodes (or use separate destination nodes), and different outputs of one source node must be listed in the `from` of a single connection\nContext: {context}",
        connections.join(", ")
    )]
    #[diagnostic(code(data_plane::conflicting_inbound_connections), url(docsrs))]
    ConflictingInboundConnections {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// The destination node id shared by the connections.
        node_id: NodeId,
        /// The connections that target the node, each rendered as `[sources] -> [destinations]`.
        connections: Box<[String]>,
    },

    /// A connection endpoint references a node kind not allowed at that endpoint.
    #[error(
        "Invalid connection `{endpoint}` endpoint node kind for `{node_id}`: expected one of {expected_kinds:?}, got {actual_kind:?}\nContext: {context}"
    )]
    #[diagnostic(code(data_plane::invalid_connection_node_kind), url(docsrs))]
    InvalidConnectionNodeKind {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// The node id referenced by the endpoint.
        node_id: NodeId,
        /// The endpoint role (`from` or `to`).
        endpoint: String,
        /// The actual node kind for this node id.
        actual_kind: NodeKind,
        /// The allowed node kinds for this endpoint.
        expected_kinds: Box<[NodeKind]>,
    },

    /// A connection selects an output that is not declared by the source node.
    #[error(
        "Connection source `{source_node}` selects output `{selected_output}` which is not declared in `outputs` ({declared_outputs:?})\nContext: {context}"
    )]
    #[diagnostic(code(data_plane::undeclared_connection_output), url(docsrs))]
    UndeclaredConnectionOutput {
        /// The context in which the error occurred.
        context: Box<Context>,
        /// The source node id.
        source_node: NodeId,
        /// The selected output name.
        selected_output: PortName,
        /// The output names declared on the source node.
        declared_outputs: Box<[PortName]>,
    },

    /// An environment variable referenced in the configuration is not set and no default was given.
    #[error("Environment variable `{var}` is not set and no default was provided")]
    #[diagnostic(code(data_plane::env_var_not_found), url(docsrs))]
    EnvVarNotFound {
        /// The name of the missing environment variable.
        var: String,
    },

    /// An environment variable referenced in the configuration cannot be parsed and no default was given.
    #[error("Environment variable `{var}` cannot be parsed and no default was provided")]
    #[diagnostic(code(data_plane::env_var_cannot_be_parsed), url(docsrs))]
    EnvVarCannotBeParsed {
        /// The name of the environment variable that cannot be parsed.
        var: String,
    },

    /// An invalid user configuration occurred.
    #[error("An invalid user configuration occurred: {error}")]
    InvalidUserConfig {
        /// An error message.
        error: String,
    },

    /// Topic name cannot be empty.
    #[error("invalid topic name: topic name must be non-empty")]
    #[diagnostic(code(data_plane::invalid_topic_name), url(docsrs))]
    TopicNameEmpty,

    /// Subscription group name cannot be empty.
    #[error("invalid subscription group name: subscription group name must be non-empty")]
    #[diagnostic(code(data_plane::invalid_subscription_group_name), url(docsrs))]
    SubscriptionGroupNameEmpty,

    /// A pipeline with the same id already exists in the pipeline group.
    #[error("Pipeline with id `{pipeline_id}` already exists in the pipeline group")]
    DuplicatePipeline {
        /// The id of the pipeline that was duplicated.
        pipeline_id: PipelineId,
    },

    /// A config URI uses an unrecognized scheme.
    #[error(
        "Unknown config URI scheme '{scheme}:'. Supported schemes are: file:, env:, yaml:, http:, https:"
    )]
    #[diagnostic(code(data_plane::config_uri_unknown_scheme), url(docsrs))]
    ConfigUriUnknownScheme {
        /// The unrecognized scheme prefix.
        scheme: String,
    },

    /// An HTTP or HTTPS config URI could not be fetched after exhausting the
    /// configured retry budget.
    #[error(
        "Could not fetch config from '{uri}': {details}\n\nHint: HTTP and HTTPS endpoints must be unauthenticated. Check connectivity and, for HTTPS, the server certificate. Use --config-max-attempts to bound retries; --validate-and-exit defaults to one attempt."
    )]
    #[diagnostic(code(data_plane::config_http_request_failed), url(docsrs))]
    ConfigHttpRequestFailed {
        /// The URI that failed to fetch, with supplied sensitive components replaced by redaction markers.
        uri: String,
        /// A description of the failure (network error, non-2xx status, etc.).
        details: String,
    },

    /// Remote config resource limits must be nonzero.
    #[error("Remote config max_attempts and max_bytes must both be greater than zero")]
    #[diagnostic(code(data_plane::config_remote_options_invalid), url(docsrs))]
    ConfigRemoteOptionsInvalid,

    /// A remote config URI is malformed or contains unsupported credentials.
    #[error("Invalid remote config URI '{uri}': {details}")]
    #[diagnostic(code(data_plane::config_remote_uri_invalid), url(docsrs))]
    ConfigRemoteUriInvalid {
        /// The redacted URI.
        uri: String,
        /// The reason the URI was rejected.
        details: String,
    },

    /// A remote config response exceeds the configured body limit.
    #[error(
        "Config from '{uri}' exceeds the {max_bytes}-byte response limit. Use --config-max-bytes to increase the limit."
    )]
    #[diagnostic(code(data_plane::config_http_response_too_large), url(docsrs))]
    ConfigHttpResponseTooLarge {
        /// The redacted URI.
        uri: String,
        /// Maximum permitted response-body bytes.
        max_bytes: usize,
    },

    /// The HTTP or HTTPS provider's underlying client could not be constructed.
    #[error(
        "Could not build HTTP client for an HTTP or HTTPS config source: {details}\n\nHint: Ensure a rustls crypto provider is installed (e.g. via `otel_arrow_dfe_otap::crypto::install_crypto_provider()` at startup)."
    )]
    #[diagnostic(code(data_plane::config_http_client_build_failed), url(docsrs))]
    ConfigHttpClientBuildFailed {
        /// A description of why client construction failed.
        details: String,
    },

    /// An env: config URI references an environment variable that is not set.
    #[error(
        "Could not resolve config from 'env:{var}': environment variable {var} is not set\n\nHint: Set the {var} environment variable with your pipeline configuration, or use:\n  --config=file:/path/to/config.yaml\n  --config=env:OTHER_VAR_NAME"
    )]
    #[diagnostic(code(data_plane::config_env_var_not_set), url(docsrs))]
    ConfigEnvVarNotSet {
        /// The name of the missing environment variable.
        var: String,
    },

    /// No config was provided and the default config file was not found.
    #[error(
        "No configuration provided and no config file found at the default path ({path}).\n\nProvide a configuration using one of:\n  --config=file:/path/to/config.yaml\n  --config=env:MY_CONFIG_VAR\n  --config=config.yaml"
    )]
    #[diagnostic(code(data_plane::config_no_file_found), url(docsrs))]
    ConfigNoFileFound {
        /// The path that was tried.
        path: String,
    },

    /// A node's declarations do not match its compiled bindings.
    #[error("Context declaration is unrecognized")]
    #[diagnostic(code(data_plane::unrecognized_context_declaration), url(docsrs))]
    UnrecognizedContextDeclaration {},

    /// A node requested a binding for a context entry it did not declare.
    #[error("Context entry `{entry}` in domain {domain:?} was not declared by this node")]
    #[diagnostic(code(data_plane::undeclared_context_entry), url(docsrs))]
    UndeclaredContextEntry {
        /// Domain of the requested entry.
        domain: ContextDomain,
        /// Name of the requested entry.
        entry: ContextEntryName,
    },
}

/// Information that all errors provide to help identify
/// the context in which they occurred.
#[derive(Debug, Default)]
pub struct Context {
    /// The pipeline group id, if applicable.
    pub pipeline_group_id: Option<PipelineGroupId>,
    /// The pipeline id, if applicable.
    pub pipeline_id: Option<PipelineId>,
}

impl Context {
    /// Creates a new context with the given pipeline group and pipeline ids.
    #[must_use]
    pub const fn new(pipeline_group_id: PipelineGroupId, pipeline_id: PipelineId) -> Self {
        Self {
            pipeline_group_id: Some(pipeline_group_id),
            pipeline_id: Some(pipeline_id),
        }
    }
}

impl Display for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(pipeline_group_id) = &self.pipeline_group_id {
            write!(f, "Pipeline group: '{pipeline_group_id}'")?;
        }
        if let Some(pipeline_id) = &self.pipeline_id {
            write!(f, " Pipeline: '{pipeline_id}'")?;
        }
        Ok(())
    }
}
